//! A drop ends what a member's agents and shells left running, detached
//! from their terminal and process group (#113); stopping an agent or
//! closing a shell does not. Needs the user's systemd manager (see
//! `scope.rs`): without one, there is nothing to test.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tam_daemon::daemon::Daemon;
use tam_proto::{AgentEnv, NewMember, Request, Response, ShellPlace, TaskInfo};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn request(sock: &Path, request: &Request) -> Response {
    let mut stream = UnixStream::connect(sock).await.unwrap();
    let mut json = serde_json::to_string(request).unwrap();
    json.push('\n');
    stream.write_all(json.as_bytes()).await.unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = tam_worktree::git::command()
        .args(["-c", "user.name=Test", "-c", "user.email=test@test.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never: {what}");
}

/// The pid a detached process wrote in `file`, once it did.
async fn detached(file: PathBuf) -> i32 {
    let read = || std::fs::read_to_string(&file).unwrap_or_default();
    until("the detached process started", || read().ends_with('\n')).await;
    read().trim().parse().unwrap()
}

fn runs(pid: i32) -> bool {
    // Not a zombie: it is another process's to reap.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.rsplit(')').next().unwrap().starts_with(" Z"))
}

/// Kills the process a failed test would leave.
struct Reap(i32);

impl Drop for Reap {
    fn drop(&mut self) {
        let pid = nix::unistd::Pid::from_raw(self.0);
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    }
}

/// `script` detaches a process ignoring SIGHUP and SIGTERM, whose pid goes
/// to `file`.
fn detach(file: &Path) -> String {
    format!(
        "setsid sh -c 'trap \"\" HUP TERM; echo $$ > \"{}\"; while :; do sleep 1; done' \
         </dev/null >/dev/null 2>&1 &",
        file.display()
    )
}

/// Whether a scope can be made here at all, as `scope.rs` decides it.
fn has_scopes() -> bool {
    let uid = unsafe { libc::getuid() };
    std::fs::read_to_string("/proc/self/cgroup")
        .is_ok_and(|c| c.contains(&format!("/user@{uid}.service/")))
        && std::process::Command::new("busctl")
            .args(["--user", "--quiet", "status"])
            .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()
            .is_ok_and(|o| o.status.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_ends_what_was_detached_and_a_stop_does_not() {
    if !has_scopes() {
        eprintln!("skipped: not under a systemd user manager");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let sock = root.join("test.sock");
    let daemon = Daemon::new(sock.clone(), root.join("ledger.jsonl"));
    tokio::spawn(async move {
        let _ = daemon.run().await;
    });
    until("the daemon listens", || sock.exists()).await;

    let members = ["api", "web"].map(|name| {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        git(&path, &["init", "-q", "-b", "main"]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "init"]);
        NewMember {
            repo_root: path,
            branch: "feat".into(),
            dir: root.join(format!("{name}--feat")),
        }
    });
    let create = Request::CreateMembers {
        task: "feat".into(),
        members: members.to_vec(),
        source: None,
        join: false,
        env: Default::default(),
        from: None,
        project: None,
        starts: false,
    };
    let task: TaskInfo = match request(&sock, &create).await {
        Response::Task { task, .. } => *task,
        other => panic!("{other:?}"),
    };
    let [api, web] = [&task.members[0], &task.members[1]];

    // api: an agent that is stopped, its detached process then left, and an
    // open shell. web: an agent that runs.
    let start = |member: &str, file: PathBuf| Request::RunAgent {
        member: member.into(),
        provider: Some("sh".into()),
        args: vec!["-c".into(), format!("{} sleep 1000", detach(&file))],
        prompt: None,
        session: Default::default(),
        env: Default::default(),
        wrapper: Vec::new(),
        from: None,
    };
    let resp = request(&sock, &start(&api.id, root.join("stopped"))).await;
    assert!(matches!(resp, Response::Running { .. }), "{resp:?}");
    let stopped = Reap(detached(root.join("stopped")).await);
    let resp = request(&sock, &start(&web.id, root.join("running"))).await;
    assert!(matches!(resp, Response::Running { .. }), "{resp:?}");
    let running = Reap(detached(root.join("running")).await);

    let kill = Request::Kill {
        id: api.id.clone(),
        from: None,
    };
    request(&sock, &kill).await;
    let mut env: std::collections::BTreeMap<_, _> = std::env::vars().collect();
    env.insert("SHELL".into(), "sh".into());
    let open = Request::OpenShell {
        on: ShellPlace::Member(api.id.clone()),
        env: AgentEnv(env),
        wrapper: Vec::new(),
        project: None,
        from: None,
    };
    let shell = match request(&sock, &open).await {
        Response::Shell { shell } => shell,
        other => panic!("{other:?}"),
    };
    let keys = Request::Keys {
        id: shell.id.clone(),
        data: format!("{}\n", detach(&root.join("shell"))),
    };
    request(&sock, &keys).await;
    let from_shell = Reap(detached(root.join("shell")).await);
    request(&sock, &Request::CloseShell { id: shell.id }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(runs(stopped.0), "a stop left what was detached");
    assert!(runs(from_shell.0), "so did closing a shell");

    // A refused drop ends nothing.
    std::fs::write(api.dir.join("work"), "x").unwrap();
    let drop_it = |name: &str, force| Request::DropTask {
        name: name.into(),
        force,
        delete_branch: false,
        from: None,
    };
    let resp = request(&sock, &drop_it("feat/api", false)).await;
    assert!(matches!(resp, Response::DropRefused { .. }), "{resp:?}");
    assert!(runs(stopped.0) && runs(from_shell.0));

    // One member's drop ends its own, with no agent nor shell left there.
    let resp = request(&sock, &drop_it("feat/api", true)).await;
    assert!(matches!(resp, Response::Dropped { .. }), "{resp:?}");
    assert!(!runs(stopped.0), "left by the stopped agent");
    assert!(!runs(from_shell.0), "left by the closed shell");
    assert!(runs(running.0), "the other member's");

    let resp = request(&sock, &drop_it("feat", false)).await;
    assert!(matches!(resp, Response::Dropped { .. }), "{resp:?}");
    assert!(!runs(running.0), "left by the agent the drop stopped");
}
