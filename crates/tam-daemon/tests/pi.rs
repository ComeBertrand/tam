//! A pi agent: tam writes the extension pi loads (`pi --extension <path>`),
//! names the other members' worktrees to it (read only), and pi's events,
//! in the payload shape of Claude's hooks, drive the agent's state and
//! session as Claude's do; pi's own (`Pi…`) add what Claude has hooks for:
//! a run another extension started, an interrupt, another extension's
//! dialog, and its context use. (The extension itself runs in a real pi in
//! `tam-cli`'s `pi_e2e.rs`.)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tam_daemon::daemon::Daemon;
use tam_proto::{
    AgentEnv, AgentInfo, AgentState, Event, Request, Response, ServerMessage, SessionChoice,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

struct Conn {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl Conn {
    async fn connect(sock: &Path) -> Self {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    async fn request(&mut self, request: &Request) -> Response {
        let mut json = serde_json::to_string(request).unwrap();
        json.push('\n');
        self.writer.write_all(json.as_bytes()).await.unwrap();
        loop {
            if let ServerMessage::Response(resp) = self.next().await {
                return resp;
            }
        }
    }

    async fn next(&mut self) -> ServerMessage {
        let mut line = String::new();
        match self.reader.read_line(&mut line).await {
            Ok(0) | Err(_) => panic!("daemon closed the connection"),
            Ok(_) => serde_json::from_str(line.trim()).unwrap(),
        }
    }

    /// The first event `pick` takes, on a subscribed connection.
    async fn event<T>(&mut self, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let wait = async {
            loop {
                if let ServerMessage::Event(event) = self.next().await {
                    if let Some(found) = pick(event) {
                        return found;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("no such event")
    }

    /// Play the extension's report of `event` for agent `id`.
    async fn hook(&mut self, id: &str, event: &str, payload: serde_json::Value) -> Response {
        self.request(&Request::HookEvent {
            agent_id: id.into(),
            event: event.into(),
            payload: Some(payload),
            env: Default::default(),
        })
        .await
    }

    async fn agent(&mut self, id: &str) -> AgentInfo {
        match self.request(&Request::List).await {
            Response::Agents { agents } => agents
                .into_iter()
                .find(|a| a.id == id)
                .unwrap_or_else(|| panic!("no agent {id}")),
            other => panic!("expected Agents, got {other:?}"),
        }
    }
}

async fn start_daemon(sock: &Path, ledger: &Path) {
    let daemon = Daemon::new(sock.to_path_buf(), ledger.to_path_buf())
        .reconcile_every(Duration::from_millis(200));
    tokio::spawn(async move {
        let _ = daemon.run().await;
    });
    for _ in 0..60 {
        if UnixStream::connect(sock).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("daemon did not start");
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// A fake pi: writes its arguments to `report`, then waits.
fn fake_pi(bin: &Path, report: &Path) {
    script(
        &bin.join("pi"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{r}.tmp'\nmv '{r}.tmp' '{r}'\nexec sleep 3600\n",
            r = report.display()
        ),
    );
}

async fn read_report(report: &Path) -> Vec<String> {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(report) {
            return text.lines().map(str::to_string).collect();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("pi did not start");
}

async fn agent_state(conn: &mut Conn, id: &str) -> AgentState {
    conn.agent(id).await.state
}

#[tokio::test]
async fn a_pi_agent_loads_the_extension_tam_writes_and_reports_through_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let sock = root.join("d.sock");
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    // The daemon writes the extension and the ledger here.
    std::env::set_var("XDG_DATA_HOME", &data);
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    let ledger = data.join("ledger.jsonl");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let report = root.join("report");
    fake_pi(&bin, &report);
    let work = root.join("app--feat");
    std::fs::create_dir_all(&work).unwrap();
    let peer = root.join("web--feat");
    std::fs::create_dir_all(&peer).unwrap();

    start_daemon(&sock, &ledger).await;
    let mut cmd = Conn::connect(&sock).await;
    let member = match cmd
        .request(&Request::CreateTask {
            name: "feat".into(),
            members: vec![
                tam_proto::NewMember {
                    repo_root: PathBuf::from("/src/app"),
                    branch: "feat".into(),
                    dir: work.clone(),
                },
                tam_proto::NewMember {
                    repo_root: PathBuf::from("/src/web"),
                    branch: "feat".into(),
                    dir: peer.clone(),
                },
            ],
        })
        .await
    {
        Response::Task { task, .. } => task.members[0].id.clone(),
        other => panic!("expected Task, got {other:?}"),
    };

    // pi only on the caller's PATH, as a client sends it.
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let env = AgentEnv(BTreeMap::from([("PATH".to_string(), path)]));
    match cmd
        .request(&Request::RunAgent {
            member: member.clone(),
            provider: Some("pi".into()),
            session: SessionChoice::New,
            args: vec!["--model".into(), "x".into()],
            prompt: Some("-fix the thing".into()),
            env: env.clone(),
            wrapper: vec![],
            from: None,
        })
        .await
    {
        Response::Running { id, resumed, .. } => {
            assert_eq!(id, member);
            assert_eq!(resumed, None);
        }
        other => panic!("expected Running, got {other:?}"),
    }

    // What the daemon wrote, and how pi was started: the extension first,
    // the peer's worktree it refuses edits in, on the main screen, a prompt
    // that begins with `-` after `--`.
    let args = read_report(&report).await;
    let extension = PathBuf::from(&args[1]);
    assert_eq!(
        extension.parent(),
        Some(data.join("tam").join("agents").as_path())
    );
    let js = std::fs::read_to_string(&extension).expect("the extension was not written");
    assert!(js.contains("\"hook-notify\"") && js.contains("\"inbox-wait\""));
    assert!(!js.contains("__TAM_PROGRAM__"), "{js}");
    assert_eq!(
        args,
        [
            "--extension".to_string(),
            extension.display().to_string(),
            format!("--tam-read-only=[\"{}\"]", peer.display()),
            "--tui-mode".to_string(),
            "regular".to_string(),
            "--model".to_string(),
            "x".to_string(),
            "--".to_string(),
            "-fix the thing".to_string(),
        ]
    );

    // The events the extension forwards: Claude's payloads, read by the
    // daemon whatever the agent.
    match cmd
        .request(&Request::HookEvent {
            agent_id: member.clone(),
            event: "SessionStart".into(),
            payload: Some(serde_json::json!({
                "session_id": "0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c",
                "source": "startup",
                "idle": true,
            })),
            env: Default::default(),
        })
        .await
    {
        Response::HookContext { context } => {
            assert!(context.contains("feat"), "{context}");
            assert!(
                context.contains(&peer.display().to_string())
                    && context
                        .contains("You can read the other members' worktrees, not edit them."),
                "{context}"
            );
        }
        other => panic!("expected HookContext, got {other:?}"),
    }
    assert_eq!(
        agent_state(&mut cmd, &member).await,
        AgentState::Working,
        "the prompt pi was started with follows its session start"
    );
    match cmd
        .request(&Request::HookEvent {
            agent_id: member.clone(),
            event: "UserPromptSubmit".into(),
            payload: Some(serde_json::json!({
                "session_id": "0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c",
                "prompt": "fix the thing",
            })),
            env: Default::default(),
        })
        .await
    {
        Response::Ok => {}
        other => panic!("expected Ok, got {other:?}"),
    }
    // Another extension's dialog about the tool call it gates: blocked on
    // it until it closes. Nothing to answer through tam (no ask).
    let session = "0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c";
    let gate = serde_json::json!({
        "session_id": session,
        "kind": "select",
        "title": "Dangerous command:\n\n  rm -rf build\n\nAllow?",
        "tool_name": "bash",
        "tool_input": {"command": "rm -rf build"},
    });
    assert!(matches!(
        cmd.hook(&member, "PiDialogStart", gate).await,
        Response::Ok
    ));
    let info = cmd.agent(&member).await;
    assert_eq!(info.state, AgentState::Blocked);
    let pending = info.detail.pending.expect("nothing pending");
    assert_eq!(pending.tool.as_deref(), Some("bash"));
    assert_eq!(pending.summary, "Dangerous command: rm -rf build Allow?");
    assert!(info.detail.ask.is_none());
    let end = serde_json::json!({"session_id": session, "idle": false});
    cmd.hook(&member, "PiDialogEnd", end).await;
    let info = cmd.agent(&member).await;
    assert_eq!(info.state, AgentState::Working);
    assert!(info.detail.pending.is_none());

    // The context use comes with the reports: clients are told.
    let mut events = Conn::connect(&sock).await;
    assert!(matches!(
        events.request(&Request::Subscribe).await,
        Response::Ok
    ));
    let stop = serde_json::json!({
        "session_id": session,
        "last_assistant_message": "Fixed it.",
        "context_tokens": 42_000,
        "context_window": 100_000,
    });
    assert!(matches!(
        cmd.hook(&member, "Stop", stop).await,
        Response::Ok
    ));
    let (id, percent) = events
        .event(|e| match e {
            Event::ContextUpdate {
                id,
                context_percent,
            } => Some((id, context_percent)),
            _ => None,
        })
        .await;
    assert_eq!((id.as_str(), percent), (member.as_str(), 42));
    let info = cmd.agent(&member).await;
    assert_eq!(info.state, AgentState::Ready);
    assert_eq!(info.context_percent, Some(42));

    // An interrupted run: at the prompt, without a response.
    let prompt = serde_json::json!({"session_id": session, "prompt": "and the tests"});
    cmd.hook(&member, "UserPromptSubmit", prompt).await;
    let aborted = serde_json::json!({"session_id": session});
    assert!(matches!(
        cmd.hook(&member, "PiAborted", aborted).await,
        Response::Ok
    ));
    match cmd
        .request(&Request::GetOutcomes {
            members: vec![member.clone()],
        })
        .await
    {
        Response::Outcomes { members, .. } => {
            assert_eq!(members[0].response, None, "{members:?}");
        }
        other => panic!("expected Outcomes, got {other:?}"),
    }
    assert_eq!(agent_state(&mut cmd, &member).await, AgentState::Ready);

    // The run is the member's, under pi, in the session the hooks named.
    match cmd
        .request(&Request::GetTask {
            name: "feat".into(),
        })
        .await
    {
        Response::Task { runs, .. } => {
            let run = runs.last().expect("no run");
            assert_eq!(run.provider, "pi", "{run:?}");
            assert_eq!(
                run.session_id.as_deref(),
                Some("0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c")
            );
        }
        other => panic!("expected Task, got {other:?}"),
    }

    // A message handed to a session pi leaves without taking it (it came
    // during a compaction, then `/new`) is handed to the next session.
    let sent = cmd
        .request(&Request::SendMessage {
            to: member.clone(),
            text: "hello across sessions".into(),
            from: None,
        })
        .await;
    assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    let handed = |resp: Response| match resp {
        Response::Inbox { text, ids } => (text, ids),
        other => panic!("expected Inbox, got {other:?}"),
    };
    let wait = |sock: PathBuf, member: String| async move {
        let mut waiter = Conn::connect(&sock).await;
        let resp = waiter
            .request(&Request::WaitInbox { agent_id: member })
            .await;
        resp
    };
    let (_, first) = handed(
        tokio::time::timeout(Duration::from_secs(10), wait(sock.clone(), member.clone()))
            .await
            .expect("nothing handed over"),
    );
    let end = serde_json::json!({"session_id": "0f9c1b7e-3a2d-4c5e-8b6a-1d2e3f4a5b6c"});
    cmd.hook(&member, "SessionEnd", end).await;
    let (text, again) = handed(
        tokio::time::timeout(Duration::from_secs(10), wait(sock.clone(), member.clone()))
            .await
            .expect("not handed over again"),
    );
    assert_eq!(again, first);
    let prompt = serde_json::json!({"session_id": "5e6f", "prompt": text});
    cmd.hook(&member, "UserPromptSubmit", prompt).await;
    match cmd.request(&Request::ListMessages { task: None }).await {
        Response::Messages { messages } => {
            let message = messages.iter().find(|m| m.id == first[0]).unwrap();
            assert!(message.delivered_at.is_some(), "{message:?}");
        }
        other => panic!("expected Messages, got {other:?}"),
    }

    cmd.request(&Request::Kill {
        id: member,
        from: None,
    })
    .await;
    cmd.request(&Request::Shutdown).await;
}
