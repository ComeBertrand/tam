//! A config tam refuses (a typo in `[agent] program`, say) stops the
//! commands that read it, never what running agents run: `tam hook-notify`
//! still forwards their hooks and `tam inbox-wait` still hands them their
//! messages.
//!
//! Kept to a single test: it sets process environment (XDG_DATA_HOME, where
//! the daemon writes pi's extension, and XDG_CONFIG_HOME), which must not
//! race other tests in this binary.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use tam_daemon::daemon::Daemon;
use tam_proto::{AgentEnv, Request, Response, ServerMessage, SessionChoice};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn send(stream: &mut UnixStream, request: &Request) -> Response {
    let mut json = serde_json::to_string(request).unwrap();
    json.push('\n');
    stream.write_all(json.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(&mut *stream);
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        match serde_json::from_str::<ServerMessage>(line.trim()).unwrap() {
            ServerMessage::Response(resp) => return resp,
            ServerMessage::Event(_) => continue,
        }
    }
}

/// `tam`, reading the test's config, as the agent `agent` runs it.
fn tam(root: &Path, agent: &str, sock: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tam"));
    cmd.env("XDG_RUNTIME_DIR", root.join("rt"))
        .env("HOME", root.join("home"))
        .env("TAM_AGENT_ID", agent)
        .env("TAM_SOCKET", sock)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tam_worktree::git::without_local_env(&mut cmd);
    cmd
}

/// Run `cmd` with `input` on its stdin, to completion off the runtime.
async fn run(mut cmd: Command, input: &str) -> Output {
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap());
    tokio::time::timeout(Duration::from_secs(10), out)
        .await
        .expect("tam still running")
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_agents_hooks_and_inbox_need_no_config() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let data = root.join("data");
    std::env::set_var("XDG_DATA_HOME", &data);
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    std::fs::create_dir_all(root.join("config").join("tam")).unwrap();
    std::fs::write(
        root.join("config").join("tam").join("config.toml"),
        "[agent]\nprogram = \"/usr/local/bin/claude\"\n",
    )
    .unwrap();

    let sock = root.join("d.sock");
    let daemon = Daemon::new(sock.clone(), data.join("ledger.jsonl"));
    tokio::spawn(async move {
        let _ = daemon.run().await;
    });
    let mut stream = loop {
        if let Ok(s) = UnixStream::connect(&sock).await {
            break s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let work = root.join("app--feat");
    std::fs::create_dir_all(&work).unwrap();
    let member = match send(
        &mut stream,
        &Request::CreateTask {
            name: "feat".into(),
            members: vec![tam_proto::NewMember {
                repo_root: PathBuf::from("/src/app"),
                branch: "feat".into(),
                dir: work,
            }],
        },
    )
    .await
    {
        Response::Task { task, .. } => task.members[0].id.clone(),
        other => panic!("expected Task, got {other:?}"),
    };
    // A pi agent (one with hooks), started before the config went bad.
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("pi"), "#!/bin/sh\nexec sleep 3600\n").unwrap();
    std::fs::set_permissions(
        bin.join("pi"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let resp = send(
        &mut stream,
        &Request::RunAgent {
            member: member.clone(),
            provider: Some("pi".into()),
            session: SessionChoice::New,
            args: vec![],
            prompt: None,
            env: AgentEnv(BTreeMap::from([("PATH".to_string(), path)])),
            wrapper: vec![],
            from: None,
        },
    )
    .await;
    assert!(matches!(resp, Response::Running { .. }), "{resp:?}");

    // The config is refused by the commands that read it.
    let mut ps = tam(&root, &member, &sock);
    ps.env_remove("TAM_AGENT_ID").arg("ps");
    let out = run(ps, "").await;
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("agent.program"), "{out:?}");

    // A hook still reaches the daemon: the session's start gets its note.
    let mut hook = tam(&root, &member, &sock);
    hook.arg("hook-notify");
    let payload = serde_json::json!({
        "hook_event_name": "SessionStart",
        "session_id": "1a2b3c4d-0000-4000-8000-000000000001",
        "source": "startup",
    });
    let out = run(hook, &payload.to_string()).await;
    assert!(out.status.success(), "{out:?}");
    let printed = text(&out.stdout);
    assert!(
        printed.contains("additionalContext") && printed.contains("feat"),
        "{printed}"
    );

    // The inbox still hands a message over.
    let mut inbox = tam(&root, &member, &sock);
    inbox.arg("inbox-wait");
    let waiting = tokio::spawn(run(inbox, r#"{"hook_event_name":"Stop"}"#));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let resp = send(
        &mut stream,
        &Request::SendMessage {
            to: member.clone(),
            text: "which port?".into(),
            from: None,
        },
    )
    .await;
    assert!(matches!(resp, Response::Sent { .. }), "{resp:?}");
    let out = waiting.await.unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(text(&out.stderr).contains("which port?"), "{out:?}");
}
