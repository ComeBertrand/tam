//! A daemon started by a `tam` command of a member's agent leaves that
//! agent's systemd scope, which the member's drop kills (#113). Needs the
//! user's systemd manager, as `tam_daemon::scope` does: without one, there
//! is nothing to test.

use std::os::unix::fs::MetadataExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_daemon_leaves_the_scope_of_the_agent_that_started_it() {
    let uid = std::fs::metadata("/proc/self").map_or(0, |m| m.uid());
    let cgroup = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/cgroup"));
    let managed = cgroup("self").is_ok_and(|c| c.contains(&format!("/user@{uid}.service/")));
    let systemd_run = || {
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--collect"])
            .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null());
        cmd
    };
    let works = || systemd_run().arg("true").output();
    if !managed || !works().is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: not under a systemd user manager");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let at = |name: &str, dir: &str| format!("{name}={}", tmp.path().join(dir).display());
    // An agent's scope, as `scope.rs` names it; systemd-run then becomes
    // the daemon.
    let scope = format!("tam-m-00000000-{}-test.scope", std::process::id());
    let daemon = systemd_run()
        .arg(format!("--unit={scope}"))
        .args(["env", "-u", "TAM_AGENT_ID", "-u", "TAM_SOCKET"])
        .args([at("XDG_RUNTIME_DIR", "rt"), at("XDG_DATA_HOME", "data")])
        .args([at("XDG_CONFIG_HOME", "config"), at("HOME", "home")])
        .args([env!("CARGO_BIN_EXE_tam"), "daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let daemon = Killed(daemon);
    let sock = tmp.path().join("rt/tam/sock");
    for _ in 0..400 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "the daemon did not start");
    let own = cgroup(&daemon.0.id().to_string()).unwrap();
    assert!(own.contains("/tam-daemon-"), "{own}");
    assert!(!own.contains("tam-m-"), "{own}");
}
