//! What a task member's agents and shells leave running, for a drop (#113):
//! a process that detached itself (`setsid`, `nohup … &`) is in no process
//! group or terminal of theirs any more. Each of them runs in a systemd
//! scope of its own (a control group: a process cannot leave it by
//! detaching), named after the member, and a drop kills what is left in the
//! member's scopes. Nothing else does: stopping an agent or closing a shell
//! leaves what was detached on purpose.
//!
//! The scopes are found by name, so those of agents that ended, or of the
//! daemon before this one, are too; systemd removes them once empty.
//!
//! Only where the daemon itself runs under the user's systemd manager, which
//! may move its processes, and ends them all when it stops: agents then
//! outlive no less than the daemon does. Elsewhere (macOS, no systemd, a
//! daemon started from an ssh session) processes run as they always did.

use std::fs;
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::warn;

const CGROUPS: &str = "/sys/fs/cgroup";

/// How long systemd has to answer, then to move the process.
const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a new process waits to be in its scope (a few milliseconds,
/// unless systemd is busy). Its start holds the daemon's state: past this it
/// goes on and is moved when systemd gets to it, only what it started
/// meanwhile staying out.
const GATE_TIMEOUT_MS: i32 = 300;

/// How long the processes killed have to be gone.
const KILL_WAIT: Duration = Duration::from_secs(2);

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// The control group of process `pid` (`self`), below [`CGROUPS`]. `None`
/// without the unified hierarchy.
fn cgroup_of(pid: &str) -> Option<String> {
    let groups = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = groups.lines().find_map(|l| l.strip_prefix("0::/"))?;
    Some(path.to_string())
}

/// The user manager's control group, in the control group `own` of a process
/// it runs.
fn manager_of(own: &str) -> Option<&str> {
    let start = own.split('/').find(|part| {
        part.strip_prefix("user@")
            .and_then(|rest| rest.strip_suffix(".service"))
            .is_some_and(|id| id.parse() == Ok(uid()))
    })?;
    Some(&own[..own.find(start)? + start.len()])
}

/// Where the scopes are. `None` where there are none (see the module).
fn slice() -> Option<PathBuf> {
    let own = cgroup_of("self")?;
    Some(Path::new(CGROUPS).join(manager_of(&own)?).join("app.slice"))
}

/// The user's systemd manager, called through `busctl` (part of systemd),
/// wherever this process's `XDG_RUNTIME_DIR` points.
fn busctl() -> Command {
    let mut cmd = Command::new("busctl");
    cmd.args(["--user", "--quiet"])
        .arg(format!("--timeout={}", SYSTEMD_TIMEOUT.as_secs()))
        .env("XDG_RUNTIME_DIR", format!("/run/user/{}", uid()))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::null());
    cmd
}

/// Move process `pid`, and what it starts from now on, to a new scope named
/// `unit`. Blocking.
fn start(unit: &str, pid: u32) -> Result<()> {
    let pid = pid.to_string();
    // SIGHUP when the session ends: an interactive shell ignores SIGTERM.
    let mut properties = vec![
        ["Slice", "s", "app.slice"],
        ["CollectMode", "s", "inactive-or-failed"],
        ["SendSIGHUP", "b", "true"],
        // One process out of memory must not end the agent with it.
        ["OOMPolicy", "s", "continue"],
    ];
    let call = |properties: &[[&str; 3]]| -> Result<()> {
        let output = busctl()
            .args(["call", "org.freedesktop.systemd1"])
            .args([
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
            ])
            .args(["StartTransientUnit", "ssa(sv)a(sa(sv))", unit, "fail"])
            .arg((properties.len() + 1).to_string())
            .args(["PIDs", "au", "1", &pid])
            .args(properties.concat())
            .arg("0")
            .output()
            .context("cannot run busctl")?;
        if !output.status.success() {
            bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    };
    match call(&properties) {
        // systemd before 253 has no OOMPolicy for scopes, and does that.
        Err(e) if e.to_string().contains("OOMPolicy") => {
            properties.pop();
            call(&properties)?;
        }
        result => result?,
    }
    // The answer comes before the move.
    let deadline = Instant::now() + SYSTEMD_TIMEOUT;
    let moved = loop {
        match cgroup_of(&pid) {
            Some(c) if c.ends_with(&format!("/{unit}")) => break true,
            Some(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            _ => break false,
        }
    };
    if moved && cgroup_of(&pid).is_some() {
        return Ok(());
    }
    // The process ended meanwhile: systemd may not notice that the scope is
    // empty, and would keep it.
    let _ = busctl()
        .args(["call", "org.freedesktop.systemd1"])
        .args([
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        ])
        .args(["StopUnit", "ss", unit, "replace"])
        .output();
    bail!("systemd did not move process {pid}")
}

/// A name no other scope has, also once `pid` is another process's.
fn unit_name(what: &str, pid: u32) -> String {
    format!("tam-{what}-{pid}-{:08x}.scope", crate::ledger::random_u32())
}

/// Holds a new process, between fork and exec, until it is in its scope: so
/// nothing it starts can be out of it.
pub struct Gate {
    /// The new process's end: it says its pid, then waits for a byte.
    pid: PipeWriter,
    go: PipeReader,
}

impl Gate {
    /// For a process of task member `member`. `None` where there are no
    /// scopes.
    pub fn new(member: &str) -> Option<Self> {
        slice()?;
        let (mut pid_reader, pid) = std::io::pipe().ok()?;
        let (go, mut go_writer) = std::io::pipe().ok()?;
        let member = member.to_string();
        std::thread::Builder::new()
            .name("scope".to_string())
            .spawn(move || {
                let mut pid = [0; 4];
                // Ends without one when the process could not be started.
                if pid_reader.read_exact(&mut pid).is_err() {
                    return;
                }
                let pid = u32::from_ne_bytes(pid);
                let started = start(&unit_name(&member, pid), pid);
                // One that ended at once has nothing to say.
                let gone = cgroup_of(&pid.to_string()).is_none();
                if let (Err(e), false) = (started, gone) {
                    warn!(member = %member, "no systemd scope, a drop will not stop what is detached: {e:#}");
                }
                let _ = go_writer.write_all(&[1]);
            })
            .ok()?;
        Some(Self { pid, go })
    }

    /// Called in the new process: only what is safe after a fork.
    pub fn wait(&self) {
        let pid = std::process::id().to_ne_bytes();
        let mut go = libc::pollfd {
            fd: self.go.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe {
            if libc::write(self.pid.as_raw_fd(), pid.as_ptr().cast(), pid.len()) > 0 {
                libc::poll(&mut go, 1, GATE_TIMEOUT_MS);
            }
        }
    }
}

/// The scopes of these members' agents and shells that still have processes.
pub fn of_members(members: &[String]) -> Vec<PathBuf> {
    let Some(entries) = slice().and_then(|slice| fs::read_dir(slice).ok()) else {
        return Vec::new();
    };
    let own = Path::new(CGROUPS).join(cgroup_of("self").unwrap_or_default());
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".scope")
                && members
                    .iter()
                    .any(|m| name.starts_with(&format!("tam-{m}-")))
        })
        .map(|entry| entry.path())
        // Never the daemon's own (see `leave_member_scope`).
        .filter(|scope| !own.starts_with(scope) && populated(scope))
        .collect()
}

fn populated(scope: &Path) -> bool {
    fs::read_to_string(scope.join("cgroup.events")).is_ok_and(|e| e.contains("populated 1"))
}

/// Kill what still runs in these members' scopes, and wait for it. How many
/// scopes there were. Blocking.
pub fn kill_left(members: &[String]) -> usize {
    let scopes = of_members(members);
    for scope in &scopes {
        if let Err(e) = fs::write(scope.join("cgroup.kill"), "1") {
            warn!(scope = %scope.display(), "cannot kill what is left in a scope: {e}");
        }
    }
    let deadline = Instant::now() + KILL_WAIT;
    while scopes.iter().any(|s| populated(s)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    scopes.len()
}

/// Move this process, the daemon, out of the scope of the agent or shell
/// whose `tam` command started it: a drop of that member must not end it.
pub fn leave_member_scope() {
    let own = cgroup_of("self").unwrap_or_default();
    if slice().is_none() || !own.split('/').any(|part| part.starts_with("tam-m-")) {
        return;
    }
    let pid = std::process::id();
    if let Err(e) = start(&unit_name("daemon", pid), pid) {
        warn!("the daemon stays in the scope of the agent that started it: {e:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_under_the_users_manager() {
        let uid = super::uid();
        let root = format!("user.slice/user-{uid}.slice/user@{uid}.service");
        for below in [
            "",
            "/app.slice/kitty-1.scope",
            "/app.slice/tam-m-1-2-3.scope",
        ] {
            assert_eq!(manager_of(&format!("{root}{below}")), Some(root.as_str()));
        }
        for other in [
            "",
            "system.slice/ssh.service",
            &format!("user.slice/user-{uid}.slice/session-3.scope"),
            "user.slice/user-4242424.slice/user@4242424.service/app.slice/a.scope",
        ] {
            assert_eq!(manager_of(other), None, "{other}");
        }
    }

    /// Systemd does not notice that a scope is empty when its process ended
    /// while it was started.
    #[test]
    fn a_process_that_ended_meanwhile_leaves_no_scope() {
        let Some(slice) = slice().filter(|_| {
            busctl()
                .arg("status")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            eprintln!("skipped: not under a systemd user manager");
            return;
        };
        let mut units = Vec::new();
        for i in 0..20 {
            let mut child = Command::new("sleep")
                .arg(format!("0.00{}", i / 4))
                .spawn()
                .unwrap();
            let pid = child.id();
            units.push(unit_name("test", pid));
            let reaper = std::thread::spawn(move || child.wait());
            let _ = start(&units[i], pid);
            let _ = reaper.join();
        }
        std::thread::sleep(Duration::from_millis(500));
        let left: Vec<_> = units.iter().filter(|u| slice.join(u).exists()).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
