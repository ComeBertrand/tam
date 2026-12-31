//! Shells (#81): the user's `$SHELL` on a PTY the daemon owns, in a task
//! member's worktree, a repository's main checkout, or any directory. A
//! [`Pty`] plus where it runs, its number, the name the user gave it and
//! what it is doing (its foreground command, its current directory:
//! [`Shell::observe`]): no provider, hooks, state, ledger runs, messages or
//! notifications, and nothing in the ledger. The daemon keeps
//! them apart from its agents (`DaemonState::shells`), under ids of their
//! own (`sh-xxxxxxxx`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;

use anyhow::Result;
use tam_proto::{AgentEnv, ShellInfo};

use crate::pty::{Launch, Pty};

/// What a shell's number counts in: its member (by id, so a merge or a
/// split keeps it), its main checkout, or its directory (resolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Member(String),
    Checkout(PathBuf),
    Dir(PathBuf),
}

/// The shell run when the environment has no `$SHELL`.
const FALLBACK_SHELL: &str = "/bin/sh";

/// Variables a shell never gets, whatever environment it runs in: what is
/// typed there is the user's, not an agent's (`tam msg` from a shell is
/// from the user; the cwd still tells `tam peers` the task).
const NOT_FOR_SHELLS: [&str; 2] = ["TAM_AGENT_ID", "TAM_SOCKET"];

pub struct Shell {
    pty: Pty,
    place: Place,
    dir: PathBuf,
    repo: Option<String>,
    number: u32,
    /// What the user named it (see [`name`]).
    name: Option<String>,
    /// What it was doing when last looked at.
    doing: Doing,
    /// The project it is part of (its id); none in a member's worktree.
    project: Option<String>,
    opened_at: u64,
    /// Opening order, for `ListShells`.
    seq: u64,
}

/// Where and how a shell opens (see [`Shell::open`]).
pub struct Opening {
    pub place: Place,
    /// Where it opens: in the member's worktree or the main checkout, or
    /// the directory itself.
    pub dir: PathBuf,
    /// `None` in neither a worktree nor a main checkout.
    pub repo: Option<String>,
    pub number: u32,
    pub seq: u64,
    /// See [`Shell::set_project`].
    pub project: Option<String>,
}

impl Shell {
    /// Start the shell (`$SHELL` of the environment `launch` gives, see
    /// [`program`]) on a new PTY in `opening.dir`, through the wrapper.
    pub fn open(opening: Opening, launch: &Launch) -> Result<Self> {
        let program = program(&launch.env);
        let mut cmd = Command::new(&program);
        cmd.current_dir(&opening.dir);
        for name in NOT_FOR_SHELLS {
            cmd.env_remove(name);
        }
        let pty = Pty::spawn(cmd, &opening.dir, launch, &program)?;
        let doing = Doing {
            command: None,
            cwd: Some(opening.dir.clone()),
        };
        let mut shell = Self {
            pty,
            doing,
            place: opening.place,
            dir: opening.dir,
            repo: opening.repo,
            number: opening.number,
            name: None,
            project: None,
            opened_at: crate::ledger::now(),
            seq: opening.seq,
        };
        shell.set_project(opening.project);
        Ok(shell)
    }

    pub fn info(&self, id: &str) -> ShellInfo {
        ShellInfo {
            id: id.to_string(),
            member: self.member().map(str::to_string),
            name: self.name.clone(),
            dir: self.dir.clone(),
            repo: self.repo.clone(),
            number: self.number,
            pid: self.pty.pid(),
            opened_at: self.opened_at,
            viewers: self.pty.viewers().load(Ordering::Relaxed),
            command: self.doing.command.clone(),
            cwd: self.doing.cwd.clone(),
            last_output_at: crate::ledger::now_ms()
                .saturating_sub(self.pty.silent_for().as_millis() as u64),
            project: self.project.clone(),
        }
    }

    /// Look at what runs in its foreground and where it is now: `true`
    /// when that changed since the last look. Cheap (a few system calls):
    /// the daemon looks every second.
    pub fn observe(&mut self) -> bool {
        let pid = self.pty.pid() as i32;
        let foreground = nix::unistd::tcgetpgrp(&*self.pty.master())
            .ok()
            .map(|pgrp| pgrp.as_raw());
        let doing = Doing {
            // The shell itself at its prompt: nothing to say.
            command: foreground.filter(|&pgrp| pgrp != pid).and_then(os::command),
            cwd: os::cwd(pid).or_else(|| self.doing.cwd.clone()),
        };
        let changed = doing != self.doing;
        self.doing = doing;
        changed
    }

    /// Its process on its PTY, and its screen.
    pub fn pty(&self) -> &Pty {
        &self.pty
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    /// The task member whose worktree it runs in.
    pub fn member(&self) -> Option<&str> {
        match &self.place {
            Place::Member(id) => Some(id),
            Place::Checkout(_) | Place::Dir(_) => None,
        }
    }

    /// The project it is part of (its id).
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// `project` is ignored for one in a member's worktree: it is where its
    /// task is.
    pub fn set_project(&mut self, project: Option<String>) {
        self.project = project.filter(|_| self.member().is_none());
    }

    /// Name it (`None`: `Shell #3` again; see [`name`]).
    pub fn rename(&mut self, name: Option<String>) {
        self.name = name;
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether its process exited (`exit`, ctrl-d).
    pub fn has_exited(&mut self) -> bool {
        self.pty.check_exited().is_some()
    }

    /// Hang it up and wait for it (see [`Pty::hang_up`]). Blocking: off
    /// the async runtime, outside the state lock.
    pub fn close(mut self) {
        self.pty.hang_up();
    }
}

/// The program a shell runs: `$SHELL` of the environment it runs in (the
/// client's; the daemon's when the client sent none), else `/bin/sh`.
/// Found on that environment's `PATH` when it is a bare name.
pub fn program(env: &AgentEnv) -> String {
    let shell = match env.is_empty() {
        true => std::env::var("SHELL").ok(),
        false => env.0.get("SHELL").cloned(),
    };
    shell
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| FALLBACK_SHELL.to_string())
}

/// What a shell is doing (see [`Shell::observe`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Doing {
    command: Option<String>,
    cwd: Option<PathBuf>,
}

/// The longest command line kept (in characters): a label, not a record.
const COMMAND_MAX: usize = 200;

/// A command line from its arguments as `/proc/<pid>/cmdline` holds them
/// (each ended by a NUL): the program by its file name (a login shell's
/// `-` taken off), then its arguments, by spaces; control characters as
/// spaces; at most [`COMMAND_MAX`] characters. `None` when empty.
fn command_line(raw: &[u8]) -> Option<String> {
    let mut args = raw
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(String::from_utf8_lossy);
    let program = args.next()?;
    let program = program.rsplit('/').next().unwrap_or(&program);
    let program = program.strip_prefix('-').unwrap_or(program);
    let line: String = std::iter::once(program.to_string())
        .chain(args.map(|a| a.into_owned()))
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(COMMAND_MAX)
        .collect();
    let line = line.trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// What a process is, and where: from `/proc` on Linux, `libproc` on
/// macOS; nothing elsewhere.
mod os {
    use std::path::PathBuf;

    /// The command line of process `pid` (see [`super::command_line`]).
    #[cfg(target_os = "linux")]
    pub fn command(pid: i32) -> Option<String> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        super::command_line(&raw).or_else(|| {
            let comm = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
            super::command_line(comm.trim_ascii())
        })
    }

    /// The current directory of process `pid`.
    #[cfg(target_os = "linux")]
    pub fn cwd(pid: i32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    /// The name of process `pid` (macOS keeps no command line to read
    /// cheaply).
    #[cfg(target_os = "macos")]
    pub fn command(pid: i32) -> Option<String> {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is writable for its length, which is passed.
        let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
        super::command_line(&buf[..n.min(buf.len())])
    }

    #[cfg(target_os = "macos")]
    pub fn cwd(pid: i32) -> Option<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        // SAFETY: a plain C struct, all zeroes a valid value; filled by
        // the kernel up to the size passed.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        // SAFETY: `vip_path` is MAXPATHLEN bytes, NUL-terminated.
        let path: &[u8] = unsafe {
            std::slice::from_raw_parts(
                info.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
                std::mem::size_of_val(&info.pvi_cdir.vip_path),
            )
        };
        let path = &path[..path.iter().position(|&b| b == 0)?];
        (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn command(_pid: i32) -> Option<String> {
        None
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub fn cwd(_pid: i32) -> Option<PathBuf> {
        None
    }
}

/// A shell's name as typed: trimmed, blank for none. A label only (no
/// command takes it), so neither unique nor checked against other names;
/// control characters are refused (it is drawn in a terminal).
pub fn name(typed: Option<&str>) -> Result<Option<String>, String> {
    let Some(name) = typed.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if name.chars().any(char::is_control) {
        return Err("a shell's name cannot hold control characters".into());
    }
    Ok(Some(name.to_string()))
}

/// The number of a new shell in a place where `open` are the numbers of
/// the shells open: the highest plus one, 1 when none is open. A number
/// never moves to another shell while one has it.
pub fn next_number(open: impl IntoIterator<Item = u32>) -> u32 {
    open.into_iter().max().map_or(1, |n| n + 1)
}

/// A fresh shell id (`sh-` and 8 hex digits) for which `taken` is false.
pub fn new_id(taken: impl Fn(&str) -> bool) -> String {
    loop {
        let id = format!("sh-{:08x}", crate::ledger::random_u32());
        if !taken(&id) {
            return id;
        }
    }
}

/// Whether `s` has the shape of a shell id.
pub fn is_shell_id(s: &str) -> bool {
    s.strip_prefix("sh-")
        .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(vars: &[(&str, &str)]) -> AgentEnv {
        AgentEnv(
            vars.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    #[test]
    fn the_shell_is_the_clients_shell_else_sh() {
        assert_eq!(program(&env(&[("SHELL", "/usr/bin/zsh")])), "/usr/bin/zsh");
        assert_eq!(program(&env(&[("SHELL", "fish")])), "fish");
        assert_eq!(program(&env(&[("PATH", "/bin")])), "/bin/sh");
        assert_eq!(program(&env(&[("SHELL", " ")])), "/bin/sh");
    }

    #[test]
    fn a_shell_takes_the_number_after_the_highest_open() {
        assert_eq!(next_number([]), 1);
        assert_eq!(next_number([1]), 2);
        // #1 closed, #2 open: #3, never #1 again while #2 shows.
        assert_eq!(next_number([2]), 3);
        assert_eq!(next_number([3, 1]), 4);
    }

    #[test]
    fn a_name_is_trimmed_and_blank_is_none() {
        assert_eq!(name(Some("  logs ")), Ok(Some("logs".into())));
        assert_eq!(name(Some("build server")), Ok(Some("build server".into())));
        assert_eq!(name(Some("   ")), Ok(None));
        assert_eq!(name(None), Ok(None));
        assert!(name(Some("a\x1b[2Jb")).is_err());
    }

    #[test]
    fn a_command_line_reads_as_typed() {
        assert_eq!(
            command_line(b"/usr/bin/cargo\0test\0--workspace\0"),
            Some("cargo test --workspace".into())
        );
        assert_eq!(
            command_line(b"nvim\0src/a b.rs\0"),
            Some("nvim src/a b.rs".into())
        );
        // A login shell's `-`; a name alone (`comm`, macOS).
        assert_eq!(command_line(b"-bash\0"), Some("bash".into()));
        assert_eq!(command_line(b"htop"), Some("htop".into()));
        // Control characters are no text to draw; nothing is nothing.
        assert_eq!(command_line(b"echo\0a\x1b[2J\0"), Some("echo a [2J".into()));
        assert_eq!(command_line(b""), None);
        assert_eq!(command_line(b"\0\0"), None);
        let long = format!("cat\0{}\0", "x".repeat(500));
        assert_eq!(
            command_line(long.as_bytes()).unwrap().chars().count(),
            COMMAND_MAX
        );
    }

    #[test]
    fn shell_ids() {
        let id = new_id(|_| false);
        assert!(is_shell_id(&id), "{id}");
        assert!(!is_shell_id("sh-1234"));
        assert!(!is_shell_id("c-0000abcd"));
        assert!(!is_shell_id("sh-0000abcg"));
        // Taken ids are skipped.
        let first = new_id(|_| false);
        let other = new_id(|id| id == first);
        assert_ne!(first, other);
    }
}
