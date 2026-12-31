//! What tests on Claude agents share: a daemon with its own files, tasks
//! and chats, and agents that are a fake `claude` (it prints a dot a second:
//! no silence fallback), found on the `PATH` sent with `RunAgent`. Their
//! hooks are played as `tam hook-notify` plays them.
//!
//! The process environment (HOME, XDG_CONFIG_HOME, CLAUDE_CONFIG_DIR) is set
//! once per test binary, before its first daemon: no notify command nor
//! Claude file of whoever runs the tests. The notify command there writes a
//! line per notification: `World::notified` reads those of one agent.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tam_daemon::daemon::Daemon;
use tam_proto::{
    AgentEnv, AgentInfo, Ask, ChatInfo, Event, MemberInfo, MessageInfo, NewMember, Request,
    Response, ServerMessage, SessionChoice, TaskInfo,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// How long what must happen may take, on a machine busy with other tests.
const PATIENCE: Duration = Duration::from_secs(30);

/// The session the played hooks are of.
pub const SESSION: &str = "0b7d4c1e-5a1f-4c37-9d0e-6f2a8b9c0d11";

/// The directory the process environment points to, for the whole binary:
/// removed as it exits (a static is never dropped).
fn process_env() -> &'static Path {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    extern "C" fn remove() {
        let _ = ROOT.get().map(std::fs::remove_dir_all);
    }
    ROOT.get_or_init(|| {
        let root = tempfile::tempdir().unwrap().keep();
        // SAFETY: `remove` neither unwinds nor needs anything of the tests'.
        unsafe { libc::atexit(remove) };
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
        std::env::set_var("CLAUDE_CONFIG_DIR", root.join("claude"));
        let config = root.join("config").join("tam");
        std::fs::create_dir_all(&config).unwrap();
        let notified = root.join("notified");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[notify]\ncommand = \"echo {{id}} {{kind}} >> {}\"\n",
                notified.display()
            ),
        )
        .unwrap();
        root
    })
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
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

pub struct World {
    _tmp: tempfile::TempDir,
    pub root: PathBuf,
    pub sock: PathBuf,
    pub ledger: PathBuf,
    /// What agents run with: the fake `claude` first on the `PATH`.
    pub env: AgentEnv,
}

impl World {
    pub async fn new() -> Self {
        Self::with(|daemon| daemon).await
    }

    /// A daemon set up by `configure`, listening.
    pub async fn with(configure: impl FnOnce(Daemon) -> Daemon) -> Self {
        let world = Self::files();
        world.start(configure).await;
        world
    }

    /// The files, no daemon yet.
    pub fn files() -> Self {
        process_env();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("claude");
        std::fs::write(&fake, "#!/bin/sh\nwhile :; do printf .; sleep 1; done\n").unwrap();
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        Self {
            sock: root.join("tam.sock"),
            ledger: root.join("ledger.jsonl"),
            env: AgentEnv(BTreeMap::from([("PATH".to_string(), path)])),
            root,
            _tmp: tmp,
        }
    }

    pub async fn start(&self, configure: impl FnOnce(Daemon) -> Daemon) {
        // Reconciling often: a daemon shut down lets go of the ledger at its
        // next pass.
        let daemon = Daemon::new(self.sock.clone(), self.ledger.clone())
            .reconcile_every(Duration::from_millis(200))
            .hold_turns(PATIENCE);
        let daemon = configure(daemon);
        tokio::spawn(async move {
            let _ = daemon.run().await;
        });
        for _ in 0..100 {
            if UnixStream::connect(&self.sock).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("daemon did not start");
    }

    /// Shut the daemon down and wait until it let go of its files. Drop the
    /// connections first: an open one holds the daemon's state, ledger
    /// included.
    pub async fn stop(&self) {
        self.conn().await.ok(&Request::Shutdown).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.sock.exists() || tam_daemon::ledger::Ledger::open(&self.ledger).is_err() {
            assert!(Instant::now() < deadline, "daemon did not stop");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn conn(&self) -> Conn {
        Conn::connect(&self.sock).await
    }

    /// A connection that gets the events.
    pub async fn events(&self) -> Conn {
        let mut conn = self.conn().await;
        conn.ok(&Request::Subscribe).await;
        conn
    }

    /// A repository with one commit: `src/<name>`.
    pub fn repo(&self, name: &str) -> PathBuf {
        let dir = self.root.join("src").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir
    }

    /// The ledger's lines of one type.
    pub fn lines(&self, kind: &str) -> Vec<Value> {
        std::fs::read_to_string(&self.ledger)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|l| l["type"] == kind)
            .collect()
    }

    /// What the user was notified of about agent `id` so far.
    pub fn notified(&self, id: &str) -> Vec<String> {
        std::fs::read_to_string(process_env().join("notified"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix(id).map(|kind| kind.trim().to_string()))
            .collect()
    }

    /// Wait until the user was notified `count` times about agent `id`.
    pub async fn notifications(&self, id: &str, count: usize) -> Vec<String> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let notified = self.notified(id);
            if notified.len() >= count {
                return notified;
            }
            assert!(Instant::now() < deadline, "notified of {notified:?} only");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Create a task with a member per name in `repos`, in plain
    /// directories (no git), and start their agents. Returns the task.
    pub async fn task(&self, conn: &mut Conn, name: &str, repos: &[&str]) -> TaskInfo {
        let members = repos
            .iter()
            .map(|repo| {
                let dir = self.root.join("w").join(format!("{repo}--{name}"));
                std::fs::create_dir_all(&dir).unwrap();
                NewMember {
                    repo_root: self.root.join("src").join(repo),
                    branch: name.into(),
                    dir,
                }
            })
            .collect();
        let task = conn
            .task(&Request::CreateTask {
                name: name.into(),
                members,
            })
            .await;
        for member in &task.members {
            self.run(conn, &member.id).await;
        }
        task
    }

    /// Create task `name` on repository `repo`, a worktree of it, as `tam
    /// new` does when the agent of `from` runs it (`None`: the user).
    /// Returns its member; no agent runs yet.
    pub async fn new_task(
        &self,
        conn: &mut Conn,
        from: Option<&str>,
        repo: &Path,
        name: &str,
    ) -> MemberInfo {
        let task = conn.task(&self.create(from, repo, name, false)).await;
        task.members[0].clone()
    }

    /// The request for a worktree of `repo` in task `name`: a new task, or with
    /// `join` one that is there.
    pub fn create(&self, from: Option<&str>, repo: &Path, name: &str, join: bool) -> Request {
        let repo_name = repo.file_name().unwrap().to_string_lossy();
        let dir = self.root.join("w").join(format!("{repo_name}--{name}"));
        Request::CreateMembers {
            task: name.into(),
            members: vec![NewMember {
                repo_root: repo.into(),
                branch: name.into(),
                dir,
            }],
            source: None,
            join,
            env: BTreeMap::new(),
            from: from.map(str::to_string),
            project: None,
            starts: false,
        }
    }

    /// Start the fake `claude` of a member or a chat, at its prompt.
    pub async fn run(&self, conn: &mut Conn, id: &str) {
        let resp = conn
            .request(&Request::RunAgent {
                member: id.into(),
                provider: Some("claude".into()),
                session: SessionChoice::New,
                args: Vec::new(),
                prompt: None,
                env: self.env.clone(),
                wrapper: Vec::new(),
                from: None,
            })
            .await;
        assert!(matches!(resp, Response::Running { .. }), "{resp:?}");
        conn.hook(id, "SessionStart", json!({ "source": "startup" }))
            .await;
    }

    /// Start the fake `claude` of a member or a chat on `prompt`, as `tam
    /// new -p` and `tam run -p` do when the agent of `from` runs them
    /// (`None`: the user): it is in its first turn. Returns whether the loop
    /// guard holds back what its starter is told of it.
    pub async fn run_on(
        &self,
        conn: &mut Conn,
        id: &str,
        prompt: &str,
        from: Option<&str>,
    ) -> bool {
        let held = self.start_on(conn, id, prompt, from).await;
        conn.hook(id, "UserPromptSubmit", json!({ "prompt": prompt }))
            .await;
        held
    }

    /// [`World::run_on`], before the agent takes the prompt.
    pub async fn start_on(
        &self,
        conn: &mut Conn,
        id: &str,
        prompt: &str,
        from: Option<&str>,
    ) -> bool {
        let resp = conn
            .request(&Request::RunAgent {
                member: id.into(),
                provider: Some("claude".into()),
                session: SessionChoice::New,
                args: Vec::new(),
                prompt: Some(prompt.into()),
                env: self.env.clone(),
                wrapper: Vec::new(),
                from: from.map(str::to_string),
            })
            .await;
        let Response::Running { held, .. } = resp else {
            panic!("{resp:?}");
        };
        conn.hook(id, "SessionStart", json!({ "source": "startup" }))
            .await;
        held
    }

    /// The inbox hook of an agent, waiting for its messages as `tam
    /// inbox-wait` does; [`Conn::inbox`] reads what it is handed.
    pub async fn waits_for_messages(&self, agent: &str) -> Conn {
        let mut hook = self.conn().await;
        hook.write(&Request::WaitInbox {
            agent_id: agent.into(),
        })
        .await;
        hook
    }

    /// An agent's (or its subagent's) `PermissionRequest` hook, waiting for
    /// its answer as `tam hook-notify` does; [`Conn::response`] reads it.
    pub async fn permission(&self, agent: &str, extra: Value) -> Conn {
        let event = "PermissionRequest";
        let mut hook = self.conn().await;
        hook.hook(agent, event, extra.clone()).await;
        let mut payload = json!({ "hook_event_name": event, "session_id": SESSION });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        hook.write(&Request::WaitAnswer {
            agent_id: agent.into(),
            payload,
        })
        .await;
        hook
    }

    /// Make a chat on repository `repo` and start its agent.
    pub async fn chat(&self, conn: &mut Conn, repo: &Path, name: &str) -> ChatInfo {
        let chat = self.chat_without_agent(conn, repo, name).await;
        self.run(conn, &chat.id).await;
        chat
    }

    pub async fn chat_without_agent(&self, conn: &mut Conn, repo: &Path, name: &str) -> ChatInfo {
        conn.chat(&Request::CreateChat {
            dir: repo.into(),
            name: Some(name.into()),
            session: None,
            provider: None,
            project: None,
            from: None,
        })
        .await
    }

    /// The lines of one kind in the daemon's activity log.
    pub fn logged(&self, kind: &str) -> Vec<Value> {
        let log = std::fs::read_dir(self.root.join("log")).unwrap();
        log.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
            .collect::<String>()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|l| l["kind"] == kind)
            .collect()
    }
}

pub struct Conn {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    pub events: Vec<Event>,
}

impl Conn {
    pub async fn connect(sock: &Path) -> Self {
        let (reader, writer) = UnixStream::connect(sock).await.unwrap().into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
            events: Vec::new(),
        }
    }

    pub async fn read(&mut self) -> Option<ServerMessage> {
        let mut line = Vec::new();
        match self.reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_slice(&line).unwrap()),
        }
    }

    pub async fn write(&mut self, request: &Request) {
        let mut json = serde_json::to_string(request).unwrap();
        json.push('\n');
        self.writer.write_all(json.as_bytes()).await.unwrap();
    }

    pub async fn response(&mut self) -> Response {
        loop {
            match self.read().await.expect("daemon closed the connection") {
                ServerMessage::Response(resp) => return resp,
                ServerMessage::Event(event) => self.events.push(event),
            }
        }
    }

    pub async fn request(&mut self, request: &Request) -> Response {
        self.write(request).await;
        self.response().await
    }

    pub async fn ok(&mut self, request: &Request) {
        let resp = self.request(request).await;
        assert!(matches!(resp, Response::Ok), "{request:?}: {resp:?}");
    }

    /// The message of a refusal.
    pub async fn refused(&mut self, request: &Request) -> String {
        match self.request(request).await {
            Response::Error { message } => message,
            other => panic!("expected an error for {request:?}, got {other:?}"),
        }
    }

    pub async fn task(&mut self, request: &Request) -> TaskInfo {
        match self.request(request).await {
            Response::Task { task, .. } => *task,
            other => panic!("expected Task for {request:?}, got {other:?}"),
        }
    }

    pub async fn get_task(&mut self, name: &str) -> TaskInfo {
        self.task(&Request::GetTask { name: name.into() }).await
    }

    pub async fn chat(&mut self, request: &Request) -> ChatInfo {
        match self.request(request).await {
            Response::Chat { chat, .. } => *chat,
            other => panic!("expected Chat for {request:?}, got {other:?}"),
        }
    }

    pub async fn get_chat(&mut self, chat: &str) -> ChatInfo {
        self.chat(&Request::GetChat { chat: chat.into() }).await
    }

    pub async fn agent(&mut self, id: &str) -> AgentInfo {
        match self.request(&Request::List).await {
            Response::Agents { agents } => agents
                .into_iter()
                .find(|a| a.id == id)
                .unwrap_or_else(|| panic!("no agent {id}")),
            other => panic!("expected Agents, got {other:?}"),
        }
    }

    /// The request agent `id` waits on, once its hook waits for the answer.
    pub async fn ask(&mut self, id: &str) -> Ask {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(ask) = self.agent(id).await.detail.ask {
                return ask;
            }
            assert!(Instant::now() < deadline, "{id} asks nothing");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn messages(&mut self) -> Vec<MessageInfo> {
        match self.request(&Request::ListMessages { task: None }).await {
            Response::Messages { messages } => messages,
            other => panic!("expected Messages, got {other:?}"),
        }
    }

    /// The text an inbox hook ([`World::waits_for_messages`]) is handed.
    pub async fn inbox(&mut self) -> String {
        let handed = tokio::time::timeout(PATIENCE, self.response()).await;
        match handed.expect("no message came") {
            Response::Inbox { text, .. } => text,
            other => panic!("expected Inbox, got {other:?}"),
        }
    }

    /// Send a message to the agent of `to`, from that of `from` (`None`: the
    /// user).
    pub async fn sends(&mut self, from: Option<&str>, to: &str, text: &str) -> MessageInfo {
        let request = Request::SendMessage {
            to: to.into(),
            text: text.into(),
            from: from.map(str::to_string),
        };
        match self.request(&request).await {
            Response::Sent { message, .. } => *message,
            other => panic!("expected Sent, got {other:?}"),
        }
    }

    /// Play one of an agent's hooks; returns what the hook would print.
    pub async fn hook(&mut self, agent: &str, event: &str, extra: Value) -> Option<String> {
        let mut payload = json!({ "hook_event_name": event, "session_id": SESSION });
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let request = Request::HookEvent {
            agent_id: agent.into(),
            event: event.into(),
            payload: Some(payload),
            env: Default::default(),
        };
        match self.request(&request).await {
            Response::Ok => None,
            Response::HookContext { context } => Some(context),
            other => panic!("{event}: {other:?}"),
        }
    }

    /// The user types `prompt` and the agent ends its turn with `response`.
    pub async fn turn(&mut self, agent: &str, prompt: &str, response: &str) {
        self.hook(agent, "UserPromptSubmit", json!({ "prompt": prompt }))
            .await;
        self.ends_turn(agent, response).await;
    }

    /// The agent ends its turn with `response`, nothing in the background.
    pub async fn ends_turn(&mut self, agent: &str, response: &str) {
        self.hook(
            agent,
            "Stop",
            json!({ "last_assistant_message": response, "background_tasks": [], "session_crons": [] }),
        )
        .await;
    }

    /// The agent asks its user `question` (as Claude reports it: twice).
    pub async fn asks(&mut self, agent: &str, question: &str) {
        let input = json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
            { "question": question, "header": "Choice", "multiSelect": false,
              "options": [{ "label": "yes" }, { "label": "no" }] } ] } });
        self.hook(agent, "PreToolUse", input.clone()).await;
        self.hook(agent, "PermissionRequest", input).await;
    }

    pub async fn answered(&mut self, agent: &str) {
        self.hook(
            agent,
            "PostToolUse",
            json!({ "tool_name": "AskUserQuestion", "tool_input": {} }),
        )
        .await;
    }

    /// Wait for events until `pred` takes one; returns what it gives.
    pub async fn event<T>(&mut self, pred: impl Fn(&Event) -> Option<T>) -> T {
        if let Some(i) = self.events.iter().position(|e| pred(e).is_some()) {
            let event = self.events.remove(i);
            return pred(&event).expect("taken above");
        }
        tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(ServerMessage::Event(event)) = self.read().await {
                    if let Some(found) = pred(&event) {
                        return found;
                    }
                }
            }
        })
        .await
        .expect("no such event")
    }

    /// The next `TaskUpdated` of `name` that `pred` takes.
    pub async fn task_updated(&mut self, name: &str, pred: impl Fn(&TaskInfo) -> bool) -> TaskInfo {
        self.event(|e| match e {
            Event::TaskUpdated { task } if task.name == name && pred(task) => Some(task.clone()),
            _ => None,
        })
        .await
    }

    /// The next `ChatUpdated` of chat `id` that `pred` takes.
    pub async fn chat_updated(&mut self, id: &str, pred: impl Fn(&ChatInfo) -> bool) -> ChatInfo {
        self.event(|e| match e {
            Event::ChatUpdated { chat } if chat.id == id && pred(chat) => Some(chat.clone()),
            _ => None,
        })
        .await
    }

    /// The next `AgentUpdated` of agent `id` that `pred` takes.
    pub async fn agent_updated(
        &mut self,
        id: &str,
        pred: impl Fn(&AgentInfo) -> bool,
    ) -> AgentInfo {
        self.event(|e| match e {
            Event::AgentUpdated { id: of, info } if of == id && pred(info) => Some(info.clone()),
            _ => None,
        })
        .await
    }
}

/// Wait until the daemon has surely looked at its agents, which it does
/// every second: to check that something does not happen.
pub async fn a_look_later() {
    tokio::time::sleep(Duration::from_millis(1600)).await;
}
