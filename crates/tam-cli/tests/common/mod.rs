//! What the command line's tests of #114 share: the real `tam` against a
//! daemon in this process, on real repositories, with temporary XDG
//! directories and HOME, no `TAM_AGENT_ID`/`TAM_SOCKET`, `/bin/sh` as
//! `$SHELL`, and a fake `claude` first on the `PATH` (it prints a dot a
//! second), whose hooks the tests play through the real `tam hook-notify`.
//!
//! One `Env` per test binary: it sets the process environment, which the
//! daemon reads its config from, so each file has a single test.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tam_daemon::daemon::Daemon;

/// The session the played hooks are of.
pub const SESSION: &str = "0b7d4c1e-5a1f-4c37-9d0e-6f2a8b9c0d11";

pub struct Env {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub sock: PathBuf,
}

impl Env {
    /// Its files, the config with `extra` in it, and the daemon.
    pub async fn start(extra: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("XDG_DATA_HOME", root.join("data"));
        std::env::set_var("CLAUDE_CONFIG_DIR", root.join("claude"));
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(
            &bin.join("claude"),
            "#!/bin/sh\nwhile :; do printf .; sleep 1; done\n",
        );
        let env = Self {
            sock: root.join("rt").join("tam").join("sock"),
            root,
            _tmp: tmp,
        };
        env.config(extra);
        let daemon = Daemon::new(env.sock.clone(), env.root.join("ledger.jsonl"))
            // How long a prompt's hook waits for the turn's snapshot: 1 s, the
            // default, is short on a machine busy with other tests.
            .hold_turns(Duration::from_secs(60));
        tokio::spawn(async move {
            let _ = daemon.run().await;
        });
        for _ in 0..200 {
            if tokio::net::UnixStream::connect(&env.sock).await.is_ok() {
                return env;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("daemon did not start");
    }

    /// Write tam's config: worktrees under `wt`, then `extra`.
    pub fn config(&self, extra: &str) {
        let dir = self.root.join("config").join("tam");
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!(
            "[worktree]\nroot = \"{}\"\n{extra}",
            self.root.join("wt").display()
        );
        std::fs::write(dir.join("config.toml"), text).unwrap();
    }

    /// `tam`, isolated in `root`, run in `dir`.
    pub fn tam(&self, dir: &Path, args: &[&str]) -> Command {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tam"));
        cmd.args(args)
            .env("XDG_RUNTIME_DIR", self.root.join("rt"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env("HOME", self.root.join("home"))
            .env("SHELL", "/bin/sh")
            .env("PATH", path)
            .env_remove("TAM_AGENT_ID")
            .env_remove("TAM_SOCKET")
            .current_dir(dir)
            .stdin(Stdio::null());
        tam_worktree::git::without_local_env(&mut cmd);
        cmd
    }

    /// `tam`, run by the agent of member (or chat) `agent`.
    pub fn as_agent(&self, agent: &str, args: &[&str]) -> Command {
        let mut cmd = self.tam(&self.root, args);
        cmd.env("TAM_AGENT_ID", agent).env("TAM_SOCKET", &self.sock);
        cmd
    }

    /// Run `tam` in the root directory, as the user (no `TAM_AGENT_ID`), and
    /// without a terminal.
    pub async fn run(&self, args: &[&str]) -> Output {
        output(self.tam(&self.root, args)).await
    }

    /// `tam …` that must succeed: what it prints.
    pub async fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args).await;
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    }

    /// `tam … --json`, which must print one document.
    pub async fn json(&self, args: &[&str]) -> (Option<i32>, Value) {
        document(output(self.tam(&self.root, args)).await)
    }

    /// Play a hook of agent `agent` as Claude runs it; returns what it prints
    /// once it ends. Not for a `PermissionRequest`: that one waits for the
    /// answer.
    pub async fn hook(&self, agent: &str, event: &str, extra: Value) -> String {
        let mut payload = json!({ "hook_event_name": event, "session_id": SESSION });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut cmd = self.as_agent(agent, &["hook-notify"]);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = tokio::task::spawn_blocking(move || {
            let mut child = cmd.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(payload.to_string().as_bytes()).unwrap();
            drop(stdin);
            child.wait_with_output().unwrap()
        })
        .await
        .unwrap();
        assert!(out.status.success(), "{event}: {}", stderr(&out));
        stdout(&out)
    }

    /// The hook of agent `agent` that waits for the answer to `request`, as
    /// Claude runs it.
    pub fn waits(&self, agent: &str, request: &Value) -> Child {
        let mut payload = json!({ "hook_event_name": "PermissionRequest", "session_id": SESSION });
        let fields = payload.as_object_mut().unwrap();
        fields.extend(request.as_object().unwrap().clone());
        let mut hook = self.as_agent(agent, &["hook-notify"]);
        hook.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut hook = hook.spawn().unwrap();
        let mut stdin = hook.stdin.take().unwrap();
        stdin.write_all(payload.to_string().as_bytes()).unwrap();
        hook
    }

    /// The user types `prompt`, and the agent ends its turn on `response`.
    pub async fn turn(&self, agent: &str, prompt: &str, response: &str) {
        self.hook(agent, "UserPromptSubmit", json!({ "prompt": prompt }))
            .await;
        self.hook(agent, "Stop", json!({ "last_assistant_message": response }))
            .await;
    }

    /// A repository with one commit, `home/src/<name>`, which tam's
    /// discovery finds.
    pub fn repo(&self, name: &str) -> PathBuf {
        let dir = self.root.join("home").join("src").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir
    }

    /// `tam ps --json`'s entry of a task.
    pub async fn task(&self, name: &str) -> Value {
        self.listed("tasks", "name", name).await
    }

    /// `tam ps --json`'s entry of a chat.
    pub async fn chat(&self, id: &str) -> Value {
        self.listed("chats", "id", id).await
    }

    async fn listed(&self, list: &str, key: &str, value: &str) -> Value {
        let (code, doc) = self.json(&["ps", "--json"]).await;
        assert_eq!(code, Some(0), "{doc}");
        let entries = doc[list].as_array().unwrap();
        let found = entries.iter().find(|e| e[key] == value);
        found
            .unwrap_or_else(|| panic!("no {value} in {doc}"))
            .clone()
    }
}

pub async fn until<T>(mut seen: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(seen) = seen().await {
            return seen;
        }
        assert!(Instant::now() < deadline, "not in 30 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Run a command off the async threads.
pub async fn output(mut cmd: Command) -> Output {
    tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap()
}

/// The one JSON document a command printed, and its exit status.
pub fn document(out: Output) -> (Option<i32>, Value) {
    let doc = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {} {}", stdout(&out), stderr(&out)));
    (out.status.code(), doc)
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A table's text, whatever its columns' widths.
pub fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = tam_worktree::git::command()
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
