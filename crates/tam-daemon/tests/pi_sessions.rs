//! Where a daemon finds pi's sessions, and how it resumes one: by its file,
//! found where pi keeps the sessions of the agent's directory, resolved (a
//! worktree reached through a symlink), or in the directory a project's
//! `sessionDir` setting names; refused once the file is gone, and a chat's
//! session not looked for where pi keeps none.
//!
//! The session files are written here by hand, under a
//! `PI_CODING_AGENT_DIR` of the test's: kept to a single test, since it sets
//! process environment (with `HOME`, `XDG_*` and `CLAUDE_CONFIG_DIR`: no
//! real file is read).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tam_daemon::daemon::Daemon;
use tam_daemon::sessions;
use tam_proto::{AgentEnv, ChatInfo, Request, Response, ServerMessage, SessionChoice};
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
            let mut line = String::new();
            match self.reader.read_line(&mut line).await {
                Ok(0) | Err(_) => panic!("daemon closed the connection"),
                Ok(_) => {
                    if let ServerMessage::Response(resp) =
                        serde_json::from_str(line.trim()).unwrap()
                    {
                        return resp;
                    }
                }
            }
        }
    }

    async fn chat(&mut self, request: &Request) -> ChatInfo {
        match self.request(request).await {
            Response::Chat { chat, .. } => *chat,
            other => panic!("expected Chat for {request:?}, got {other:?}"),
        }
    }

    /// Start `member`'s pi agent, from a caller whose PATH has `bin` first;
    /// the session it resumed, and pi's arguments.
    async fn run(
        &mut self,
        member: &str,
        session: SessionChoice,
        bin: &Path,
        report: &Path,
    ) -> Result<(Option<String>, Vec<String>), String> {
        let _ = std::fs::remove_file(report);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let response = self
            .request(&Request::RunAgent {
                member: member.to_string(),
                provider: Some("pi".into()),
                session,
                args: vec![],
                prompt: None,
                env: AgentEnv(BTreeMap::from([("PATH".to_string(), path)])),
                wrapper: vec![],
                from: None,
            })
            .await;
        let resumed = match response {
            Response::Running { resumed, .. } => resumed,
            Response::Error { message } => return Err(message),
            other => panic!("expected Running, got {other:?}"),
        };
        let args = read_report(report).await;
        // Stopped at once: the next run starts afresh.
        assert!(matches!(
            self.request(&Request::Kill {
                id: member.to_string(),
                from: None,
            })
            .await,
            Response::Ok
        ));
        Ok((resumed, args))
    }
}

async fn start_daemon(sock: &Path, ledger: &Path) {
    let daemon = Daemon::new(sock.to_path_buf(), ledger.to_path_buf())
        .reconcile_every(Duration::from_millis(200))
        .chat_sessions_every(Duration::from_secs(3600));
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

/// A fake pi: writes its arguments to `report`, then waits.
fn fake_pi(bin: &Path, report: &Path) {
    let script = bin.join("pi");
    std::fs::create_dir_all(bin).unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{r}.tmp'\nmv '{r}.tmp' '{r}'\nexec sleep 3600\n",
            r = report.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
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

/// The session pi was told to open: what follows `--session`.
fn session_arg(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--session")?;
    args.get(at + 1).map(String::as_str)
}

fn git(dir: &Path, args: &[&str]) {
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
}

/// pi's session file `session` in `dir`, run in `cwd`, with `lines` after
/// its header.
fn session_file(dir: &Path, session: &str, cwd: &Path, lines: &[serde_json::Value]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join(format!("2024-12-03T14-25-00-000Z_{session}.jsonl"));
    let mut f = File::create(&file).unwrap();
    let header = serde_json::json!({
        "type": "session", "version": 3, "id": session,
        "timestamp": "2024-12-03T14:00:00.000Z", "cwd": cwd,
    });
    for line in std::iter::once(&header).chain(lines) {
        writeln!(f, "{line}").unwrap();
    }
    file
}

fn asked(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "message", "message": {"role": "user", "content": text}})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pi_sessions_are_found_where_pi_keeps_them_and_resumed_by_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let sock = root.join("d.sock");
    let data = root.join("data");
    let pi = root.join("pi");
    std::fs::create_dir_all(&data).unwrap();
    std::env::set_var("HOME", &root);
    std::env::set_var("XDG_DATA_HOME", &data);
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    std::env::set_var("PI_CODING_AGENT_DIR", &pi);
    std::env::remove_var("PI_CODING_AGENT_SESSION_DIR");
    std::env::set_var("CLAUDE_CONFIG_DIR", root.join("claude"));
    let ledger = data.join("ledger.jsonl");
    let bin = root.join("bin");
    let report = root.join("report");
    fake_pi(&bin, &report);

    // A member's worktree, reached through a symlink: pi runs in its
    // resolved path, and keeps its sessions under that path's name.
    let real = root.join("real").join("app--feat");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    let through = root.join("link").join("app--feat");
    let held = "1a2b3c4d-0000-4000-8000-000000000001";
    let file = session_file(
        &pi.join("sessions").join(sessions::pi_project_name(&real)),
        held,
        &real,
        &[asked("fix the pool")],
    );

    start_daemon(&sock, &ledger).await;
    let mut conn = Conn::connect(&sock).await;
    let member = match conn
        .request(&Request::CreateTask {
            name: "feat".into(),
            members: vec![tam_proto::NewMember {
                repo_root: PathBuf::from("/src/app"),
                branch: "feat".into(),
                dir: through.clone(),
            }],
        })
        .await
    {
        Response::Task { task, .. } => task.members[0].id.clone(),
        other => panic!("expected Task, got {other:?}"),
    };

    // A session named by the user: by its file, which pi opens as it is
    // (an id would have pi look in every project, and ask to fork).
    let (resumed, args) = conn
        .run(&member, SessionChoice::Id(held.into()), &bin, &report)
        .await
        .unwrap();
    assert_eq!(resumed.as_deref(), Some(held));
    assert_eq!(session_arg(&args), Some(file.to_str().unwrap()), "{args:?}");
    // The current one, after that run: the same, found again.
    let (resumed, args) = conn
        .run(&member, SessionChoice::Current, &bin, &report)
        .await
        .unwrap();
    assert_eq!(resumed.as_deref(), Some(held));
    assert_eq!(session_arg(&args), Some(file.to_str().unwrap()), "{args:?}");

    // An id tam does not find here is pi's to look for.
    let elsewhere = "1a2b3c4d-0000-4000-8000-000000000009";
    let (resumed, args) = conn
        .run(&member, SessionChoice::Id(elsewhere.into()), &bin, &report)
        .await
        .unwrap();
    assert_eq!(resumed.as_deref(), Some(elsewhere));
    assert_eq!(session_arg(&args), Some(elsewhere), "{args:?}");

    // A current session whose file is gone is not resumed (pi would start a
    // new one at that path, or look for the id elsewhere).
    let (_, _) = conn
        .run(&member, SessionChoice::Id(held.into()), &bin, &report)
        .await
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    let refused = conn
        .run(&member, SessionChoice::Current, &bin, &report)
        .await
        .unwrap_err();
    assert!(refused.contains("can no longer be resumed"), "{refused}");
    assert!(refused.contains(held), "{refused}");

    // A repository whose project settings keep pi's sessions in a directory
    // of their own, relative to it: its history, a chat's title (its first
    // prompt: never named), and its resume, are found there.
    let lib = root.join("src").join("lib");
    std::fs::create_dir_all(lib.join(".pi")).unwrap();
    git(&lib, &["init", "-q", "-b", "main"]);
    git(&lib, &["commit", "-q", "--allow-empty", "-m", "init"]);
    std::fs::write(
        lib.join(".pi").join("settings.json"),
        r#"{"sessionDir": "../lib-sessions"}"#,
    )
    .unwrap();
    let kept = root.join("src").join("lib-sessions");
    let mine = "1a2b3c4d-0000-4000-8000-000000000002";
    let file = session_file(&kept, mine, &lib, &[asked("why is lib slow?")]);
    // Another project's, in the same directory.
    session_file(
        &kept,
        "1a2b3c4d-0000-4000-8000-000000000003",
        &real,
        &[asked("not lib")],
    );
    let history = match conn
        .request(&Request::ChatHistory {
            dir: lib.clone(),
            provider: Some("pi".into()),
        })
        .await
    {
        Response::Sessions { sessions } => sessions,
        other => panic!("expected Sessions, got {other:?}"),
    };
    let ids: Vec<&str> = history.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [mine]);
    assert_eq!(history[0].title.as_deref(), Some("why is lib slow?"));
    let chat = conn
        .chat(&Request::CreateChat {
            dir: lib.clone(),
            name: None,
            session: Some(mine.into()),
            provider: Some("pi".into()),
            project: None,
            from: None,
        })
        .await;
    assert_eq!(chat.title.as_deref(), Some("why is lib slow?"));
    assert_eq!(chat.label(), "why is lib slow?");
    let (resumed, args) = conn
        .run(&chat.id, SessionChoice::Current, &bin, &report)
        .await
        .unwrap();
    assert_eq!(resumed.as_deref(), Some(mine));
    assert_eq!(session_arg(&args), Some(file.to_str().unwrap()), "{args:?}");
    // A session it does not have is refused, naming where tam looked.
    let refused = match conn
        .request(&Request::CreateChat {
            dir: lib.clone(),
            name: None,
            session: Some("11111111-2222-3333-4444-555555555555".into()),
            provider: Some("pi".into()),
            project: None,
            from: None,
        })
        .await
    {
        Response::Error { message } => message,
        other => panic!("expected Error, got {other:?}"),
    };
    assert!(
        refused.contains(&format!("(looked in {})", kept.display())),
        "{refused}"
    );

    // Where pi keeps a repository's sessions unknown (no home directory,
    // no PI_CODING_AGENT_DIR): not looked for, so not refused.
    std::env::remove_var("HOME");
    std::env::remove_var("PI_CODING_AGENT_DIR");
    let app = root.join("src").join("app");
    std::fs::create_dir_all(&app).unwrap();
    git(&app, &["init", "-q", "-b", "main"]);
    git(&app, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let unseen = conn
        .chat(&Request::CreateChat {
            dir: app,
            name: None,
            session: Some("11111111-2222-3333-4444-555555555555".into()),
            provider: Some("pi".into()),
            project: None,
            from: None,
        })
        .await;
    assert_eq!(
        unseen.session.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(unseen.title, None);

    conn.request(&Request::Shutdown).await;
}
