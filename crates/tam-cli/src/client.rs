use std::io::IsTerminal;
use std::os::unix::process::CommandExt;

use anyhow::{Context, Result};
use nix::sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg, Termios};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use tam_proto::{
    AgentInfo, AskAnswer, ChatInfo, MemberInfo, MemberOutcome, MemberState, NewMember, Placed,
    ProjectChange, ProjectInfo, Request, Response, RunInfo, ScreenInfo, SeenResponse,
    ServerMessage, SessionChoice, SessionInfo, ShellInfo, ShellPlace, Snooze, Supervisor, TaskInfo,
    Turn, WorktreeReport,
};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::{sleep_until, Duration, Instant};

use crate::script::{self, ErrorKind};
use crate::tui::keys::LeaveKey;

/// Minimum spacing between two PTY resizes sent while attached. Dragging a
/// window edge fires a burst of SIGWINCH; this coalesces it into a few
/// requests while still delivering the final size.
const RESIZE_THROTTLE: Duration = Duration::from_millis(40);

/// Upper bound on a resize round-trip. The relay waits on it, so an
/// unresponsive daemon must not freeze the attach session.
const RESIZE_TIMEOUT: Duration = Duration::from_millis(500);

/// How a drop request ended (a failure is an `Err`).
pub enum DropOutcome {
    /// Dropped; `warnings` tell what was left behind.
    Dropped { warnings: Vec<String> },
    /// Nothing done: the drop would lose this work. Retry with `force`.
    Refused { worktrees: Vec<WorktreeReport> },
}

/// An agent that was started (`Response::Running`).
pub struct Running {
    pub id: String,
    /// The session it resumed, if any.
    pub resumed: Option<String>,
    /// The loop guard keeps tam from telling the agent that started it how it
    /// goes.
    pub held: bool,
}

/// The agent this command runs in (`$TAM_AGENT_ID`), when tam started one;
/// `None`: the user's terminal, or a shell.
pub fn caller() -> Option<String> {
    std::env::var("TAM_AGENT_ID")
        .ok()
        .filter(|id| !id.is_empty())
}

pub struct Client {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    /// Events that arrived while waiting for a response, oldest first.
    pending_events: VecDeque<tam_proto::Event>,
    /// The message being read, kept when a read is cancelled.
    line: Vec<u8>,
    /// The agent these requests are made for ([`caller`]); `None`: the user.
    from: Option<String>,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        let (reader, writer) = stream.into_split();
        Self {
            reader: BufReader::new(reader),
            writer,
            pending_events: VecDeque::new(),
            line: Vec::new(),
            from: caller(),
        }
    }

    /// The user makes these requests, wherever this process runs: the
    /// dashboard's.
    pub fn for_the_user(mut self) -> Self {
        self.from = None;
        self
    }

    /// Whether an agent makes these requests, not the user.
    pub fn is_an_agent_s(&self) -> bool {
        self.from.is_some()
    }

    /// Try to connect without starting the daemon. Returns None if not running.
    pub async fn try_connect() -> Result<Option<Self>> {
        Self::try_connect_at(&tam_proto::default_socket_path()).await
    }

    /// Like `try_connect`, on a given socket.
    pub async fn try_connect_at(socket_path: &Path) -> Result<Option<Self>> {
        match UnixStream::connect(socket_path).await {
            Ok(stream) => {
                let mut client = Self::new(stream);
                client.handshake().await?;
                Ok(Some(client))
            }
            Err(_) => Ok(None),
        }
    }

    /// Connect to the daemon, starting it if necessary.
    pub async fn connect() -> Result<Self> {
        let mut client = Self::connect_any_version().await?;
        client.handshake().await?;
        Ok(client)
    }

    /// Like `connect`, to a daemon of any protocol version: for `tam
    /// shutdown`, what a version mismatch says to run, whose request every
    /// version reads the same.
    pub async fn connect_any_version() -> Result<Self> {
        let socket_path = tam_proto::default_socket_path();

        let stream = match UnixStream::connect(&socket_path).await {
            Ok(s) => s,
            Err(_) => {
                let started = std::time::Instant::now();
                Self::start_daemon().map_err(daemon_error)?;
                // Poll until daemon is ready (up to 2s)
                let mut attempts = 0;
                let stream = loop {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    match UnixStream::connect(&socket_path).await {
                        Ok(s) => break Ok(s),
                        Err(_) if attempts < 40 => {
                            attempts += 1;
                            continue;
                        }
                        Err(e) => break Err(e),
                    }
                };
                crate::activity::log().record(
                    "daemon.autostart",
                    serde_json::json!({
                        "ms": tam_daemon::activity::ms_since(started),
                        "ok": stream.is_ok(),
                    }),
                );
                stream.map_err(|e| {
                    daemon_error(
                        anyhow::Error::new(e)
                            .context("failed to connect to daemon after starting it"),
                    )
                })?
            }
        };

        Ok(Self::new(stream))
    }

    /// Perform protocol version handshake with the daemon.
    async fn handshake(&mut self) -> Result<()> {
        let resp = self
            .send(Request::Hello {
                protocol_version: tam_proto::PROTOCOL_VERSION,
            })
            .await?;
        match resp {
            Response::Hello { .. } => Ok(()),
            Response::Error { message } if message.contains("protocol version mismatch") => {
                Err(script::error(ErrorKind::Daemon, message))
            }
            Response::Error { .. } => {
                // Old daemon that doesn't understand Hello — suggest restart
                Err(script::error(
                    ErrorKind::Daemon,
                    "daemon is running an older version. Run 'tam shutdown' then retry.",
                ))
            }
            _ => Ok(()),
        }
    }

    /// Launch the daemon as a background process (`tam daemon`).
    fn start_daemon() -> Result<()> {
        use std::process::{Command, Stdio};

        let exe = std::env::current_exe().context("failed to determine current executable")?;

        eprintln!("Starting daemon...");

        unsafe {
            Command::new(&exe)
                .arg("daemon")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .pre_exec(|| {
                    // Detach from parent session
                    nix::unistd::setsid()
                        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
                    Ok(())
                })
                .spawn()
                .with_context(|| format!("failed to start daemon via {:?}", exe))?;
        }

        Ok(())
    }

    /// Send a request and wait for the response.
    /// Any events that arrive before the response are buffered for later retrieval.
    pub async fn send(&mut self, request: Request) -> Result<Response> {
        let mut json = serde_json::to_string(&request)?;
        json.push('\n');
        self.writer.write_all(json.as_bytes()).await.map_err(|e| {
            daemon_error(anyhow::Error::new(e).context("lost connection to daemon"))
        })?;

        loop {
            match self.next_message().await? {
                ServerMessage::Response(resp) => return Ok(resp),
                ServerMessage::Event(event) => self.pending_events.push_back(event),
            }
        }
    }

    /// Read the next message from the daemon (blocking).
    /// Returns buffered events first, then waits on the socket.
    /// Cancel-safe: a message partly read is finished by the next call.
    pub async fn read_message(&mut self) -> Result<ServerMessage> {
        if let Some(event) = self.pending_events.pop_front() {
            return Ok(ServerMessage::Event(event));
        }
        self.next_message().await
    }

    /// The next message on the socket. `read_until` keeps what it read in
    /// `self.line` when cancelled (`read_line` would drop it).
    async fn next_message(&mut self) -> Result<ServerMessage> {
        let n = self
            .reader
            .read_until(b'\n', &mut self.line)
            .await
            .context("lost connection to daemon")
            .map_err(daemon_error)?;
        if n == 0 {
            return Err(script::error(
                ErrorKind::Daemon,
                "lost connection to daemon",
            ));
        }
        let line = std::mem::take(&mut self.line);
        serde_json::from_slice(line.trim_ascii())
            .context("failed to parse daemon message")
            .map_err(daemon_error)
    }

    /// Receive pushed daemon events on this connection (see `read_message`).
    pub async fn subscribe(&mut self) -> Result<()> {
        match self.send(Request::Subscribe).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected("Subscribe", other)),
        }
    }

    pub async fn list_agents(&mut self) -> Result<Vec<AgentInfo>> {
        match self.send(Request::List).await? {
            Response::Agents { agents } => Ok(agents),
            other => Err(unexpected("List", other)),
        }
    }

    pub async fn list_tasks(&mut self) -> Result<Vec<TaskInfo>> {
        match self.send(Request::ListTasks).await? {
            Response::Tasks { tasks } => Ok(tasks),
            other => Err(unexpected("ListTasks", other)),
        }
    }

    /// A task and its run history. Errors if the task does not exist.
    pub async fn get_task(&mut self, name: &str) -> Result<(TaskInfo, Vec<RunInfo>)> {
        match self.send(Request::GetTask { name: name.into() }).await? {
            Response::Task { task, runs, .. } => Ok((*task, runs)),
            Response::Error { message } => Err(script::error(ErrorKind::NotFound, message)),
            other => Err(unexpected("GetTask", other)),
        }
    }

    /// Find one task member: from a task name, `<task>/<member>` or a member
    /// id, else from the member whose worktree contains `dir`. Run from an
    /// agent tam started (`$TAM_AGENT_ID`), also from the short name of a
    /// member of its task. Returns the member's task and runs too.
    pub async fn resolve_member(
        &mut self,
        target: Option<&str>,
        dir: Option<&Path>,
    ) -> Result<(TaskInfo, MemberInfo, Vec<RunInfo>)> {
        let request = Request::ResolveMember {
            target: target.map(str::to_string),
            dir: dir.map(Path::to_path_buf),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Member { task, member, runs } => Ok((*task, *member, runs)),
            Response::Error { message } => Err(script::error(ErrorKind::NotFound, message)),
            other => Err(unexpected("ResolveMember", other)),
        }
    }

    /// Start a member's agent in the chosen session, in our environment, through
    /// the configured wrapper (read now: a dashboard sees a change). The
    /// agent is the configured one (`[agent] program`).
    pub async fn run_agent(
        &mut self,
        member: &str,
        session: SessionChoice,
        prompt: Option<String>,
        args: Vec<String>,
    ) -> Result<Running> {
        let config = crate::config::load_config().context("cannot read tam's config")?;
        self.start_agent(&config.agent, config.wrapper, member, session, prompt, args)
            .await
    }

    /// Start a chat's agent in the chosen session: the one it was made
    /// with (`ChatInfo::provider`), whose files hold its title, history and
    /// sessions (`tam-daemon/src/sessions.rs`).
    pub async fn run_chat_agent(
        &mut self,
        chat: &ChatInfo,
        session: SessionChoice,
        prompt: Option<String>,
        args: Vec<String>,
    ) -> Result<Running> {
        let config = crate::config::load_config().context("cannot read tam's config")?;
        self.start_agent(
            &chat.provider,
            config.wrapper,
            &chat.id,
            session,
            prompt,
            args,
        )
        .await
    }

    async fn start_agent(
        &mut self,
        provider: &str,
        wrapper: Vec<String>,
        member: &str,
        session: SessionChoice,
        prompt: Option<String>,
        args: Vec<String>,
    ) -> Result<Running> {
        let request = Request::RunAgent {
            member: member.into(),
            provider: Some(provider.into()),
            session,
            args,
            prompt,
            // The agent runs where we are, not where the daemon started.
            env: crate::repos::agent_env(),
            wrapper,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Running { id, resumed, held } => Ok(Running { id, resumed, held }),
            Response::Error { message } => anyhow::bail!("{message}"),
            other => Err(unexpected("RunAgent", other)),
        }
    }

    /// Ask the daemon to drop a task (stop its agents, remove its worktrees,
    /// with `delete_branch` their branches too).
    pub async fn drop_task(
        &mut self,
        name: &str,
        force: bool,
        delete_branch: bool,
    ) -> Result<DropOutcome> {
        let request = Request::DropTask {
            name: name.into(),
            force,
            delete_branch,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Dropped { warnings } => Ok(DropOutcome::Dropped { warnings }),
            Response::DropRefused { worktrees } => Ok(DropOutcome::Refused { worktrees }),
            other => Err(unexpected("DropTask", other)),
        }
    }

    /// Have the daemon check every member's worktree against git now; the
    /// tasks with their fresh health.
    pub async fn reconcile(&mut self) -> Result<Vec<TaskInfo>> {
        match self.send(Request::Reconcile).await? {
            Response::Tasks { tasks } => Ok(tasks),
            other => Err(unexpected("Reconcile", other)),
        }
    }

    /// Recreate a gone member's worktree (`member`: what `ResolveMember`
    /// takes), git running in our environment. Returns the member, with its
    /// task.
    pub async fn repair_member(&mut self, member: &str) -> Result<(TaskInfo, MemberInfo)> {
        let request = Request::RepairMember {
            member: member.into(),
            env: crate::repos::git_env(),
        };
        match self.send(request).await? {
            Response::Member { task, member, .. } => Ok((*task, *member)),
            other => Err(unexpected("RepairMember", other)),
        }
    }

    /// Make the worktree containing `dir` a member: of a new task (`name`,
    /// default its branch) or of the existing task `join`.
    pub async fn adopt(
        &mut self,
        dir: &Path,
        name: Option<&str>,
        join: Option<&str>,
    ) -> Result<TaskInfo> {
        let request = Request::AdoptWorktree {
            dir: dir.to_path_buf(),
            name: name.map(str::to_string),
            join: join.map(str::to_string),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Task { task, .. } => Ok(*task),
            other => Err(unexpected("AdoptWorktree", other)),
        }
    }

    /// Have the daemon create worktrees as the members of a new task `task`,
    /// or with `join` new members of the existing task `task`: all or
    /// nothing, git running in our environment. A new task is part of
    /// `project` (its id or name; by default that of the agent we are).
    /// `starts`: their agents are started next. Returns the task, and what the
    /// user may not expect of the new worktrees.
    pub async fn create_members(
        &mut self,
        task: &str,
        members: Vec<NewMember>,
        source: Option<&str>,
        join: bool,
        project: Option<&str>,
        starts: bool,
    ) -> Result<(TaskInfo, Vec<String>)> {
        let request = Request::CreateMembers {
            task: task.into(),
            members,
            source: source.map(str::to_string),
            join,
            // Git runs with ours: hooks and filters see our PATH.
            env: crate::repos::git_env(),
            from: self.from.clone(),
            project: project.map(str::to_string),
            starts,
        };
        match self.send(request).await? {
            Response::Task { task, notes, .. } => Ok((*task, notes)),
            other => Err(unexpected("CreateMembers", other)),
        }
    }

    /// An agent's terminal screen: live, or scrolled back to line `from`.
    pub async fn screen(&mut self, id: &str, from: Option<u64>) -> Result<ScreenInfo> {
        let request = Request::Screen {
            id: id.into(),
            from,
        };
        match self.send(request).await? {
            Response::Screen { screen } => Ok(screen),
            other => Err(unexpected("Screen", other)),
        }
    }

    /// Receive `ScreenUpdated` events for this agent's screen (only), or
    /// with `None` for no screen.
    pub async fn watch_screen(&mut self, id: Option<&str>, viewing: bool) -> Result<()> {
        let request = Request::WatchScreen {
            id: id.map(str::to_string),
            viewing,
        };
        match self.send(request).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected("WatchScreen", other)),
        }
    }

    /// Attach to an agent from the CLI: enter raw mode, relay, restore on exit.
    /// `label` names it in the detach message. The leave key (`[tui]
    /// leave_key`) detaches.
    pub async fn attach(self, id: &str, label: &str) -> Result<()> {
        anyhow::ensure!(
            std::io::stdin().is_terminal(),
            "cannot attach: stdin is not a terminal"
        );
        let leave = crate::config::load_config()
            .context("cannot read tam's config")?
            .leave_key;

        let original = enter_raw_mode()?;
        let (cols, rows) = terminal_size();
        let result = self
            .attach_relay(id, cols, rows, leave, terminal_size)
            .await;
        restore_terminal(&original);
        reset_terminal_state();
        eprintln!("[detached from {}]", label);
        result
    }

    /// Attach handshake + raw byte relay. Does NOT change terminal mode —
    /// caller is responsible for raw mode and cleanup.
    /// Returns when the user detaches (`leave`) or the connection closes.
    ///
    /// `cols`/`rows` size the agent's PTY on attach. When the local terminal
    /// is resized, `on_resize` is called to redraw any caller chrome and
    /// return the agent's new size, which is forwarded to the daemon.
    pub async fn attach_relay(
        mut self,
        id: &str,
        cols: u16,
        rows: u16,
        leave: LeaveKey,
        on_resize: impl FnMut() -> (u16, u16),
    ) -> Result<()> {
        // Before Attach, so a tty failure doesn't abort an established attach.
        let tty = open_tty_nonblocking()?;
        // Before Attach too, so a resize racing the handshake isn't lost.
        let winch =
            signal(SignalKind::window_change()).context("failed to listen for terminal resize")?;
        let resp = self
            .send(Request::Attach {
                id: id.into(),
                cols,
                rows,
            })
            .await?;

        match resp {
            Response::Attached => {}
            Response::Error { message } => {
                anyhow::bail!("{}", message);
            }
            other => {
                anyhow::bail!("unexpected response: {:?}", other);
            }
        }

        self.raw_relay(id, &tty, winch, leave, on_resize).await
    }

    /// Bidirectional relay: stdin→socket, socket→stdout.
    /// Intercepts the leave key to break out, and forwards local
    /// terminal resizes to the agent's PTY.
    async fn raw_relay(
        &mut self,
        id: &str,
        tty: &AsyncFd<std::fs::File>,
        mut winch: tokio::signal::unix::Signal,
        leave: LeaveKey,
        mut on_resize: impl FnMut() -> (u16, u16),
    ) -> Result<()> {
        let mut stdout = tokio::io::stdout();
        let mut socket_buf = [0u8; 4096];
        let mut filter = KbdProtoFilter::new();
        let mut filtered = Vec::with_capacity(4096);
        let mut tty_buf = [0u8; 4096];
        // When set, a resize is pending and will be sent at this instant.
        let mut resize_at: Option<Instant> = None;

        loop {
            tokio::select! {
                biased;
                // Resizes first: they are rarely ready, and polled last they
                // would starve behind a steady stream of agent output.
                _ = winch.recv() => {
                    resize_at.get_or_insert_with(|| Instant::now() + RESIZE_THROTTLE);
                }
                // The deadline expression is evaluated even when the branch is
                // disabled, hence the fallback instead of an unwrap.
                _ = sleep_until(resize_at.unwrap_or_else(Instant::now)), if resize_at.is_some() => {
                    resize_at = None;
                    let (cols, rows) = on_resize();
                    send_resize(id, cols, rows).await;
                }
                // Keyboard input → agent (priority: detect detach key promptly)
                result = read_tty(tty, &mut tty_buf) => {
                    let data = match result.context("failed to read from terminal")? {
                        0 => break,
                        n => &tty_buf[..n],
                    };
                    let (typed, detach) = until_leave(data, leave);
                    if !typed.is_empty() {
                        self.writer.write_all(typed).await?;
                    }
                    if detach {
                        break;
                    }
                }
                // Agent output → terminal (filtered)
                result = self.reader.read(&mut socket_buf) => {
                    match result {
                        Ok(0) => break,
                        Ok(n) => {
                            filtered.clear();
                            filter.filter(&socket_buf[..n], &mut filtered);
                            stdout.write_all(&filtered).await?;
                            stdout.flush().await?;
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        Ok(())
    }

    /// What the agents of `members` (each what `ResolveMember` takes) are
    /// doing, and the responses that ended their last turns.
    pub async fn outcomes(&mut self, members: Vec<String>) -> Result<Vec<MemberOutcome>> {
        match self.send(Request::GetOutcomes { members }).await? {
            Response::Outcomes { members, .. } => Ok(members),
            other => Err(unexpected("GetOutcomes", other)),
        }
    }

    /// Wait until the agents of `members` settle in one of `until` (see
    /// `Request::WaitAgents`). Returns what they are doing then, and
    /// whether the time ran out first. Holds the connection meanwhile.
    pub async fn wait_agents(
        &mut self,
        members: Vec<String>,
        until: Vec<MemberState>,
        timeout_secs: Option<u64>,
    ) -> Result<(Vec<MemberOutcome>, bool)> {
        let request = Request::WaitAgents {
            members,
            until,
            timeout_secs,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Outcomes { members, timed_out } => Ok((members, timed_out)),
            other => Err(unexpected("WaitAgents", other)),
        }
    }

    /// Say that the responses of `outcomes` were shown, in full.
    pub async fn outcomes_seen(&mut self, outcomes: &[MemberOutcome]) {
        let seen = |o: &MemberOutcome| {
            let at = Some(o.response.as_ref()?.at);
            let id = o.member.clone();
            Some(SeenResponse { id, at })
        };
        self.seen(outcomes.iter().filter_map(seen).collect()).await;
    }

    /// The turns kept of the member `id`, oldest first, and why no other is
    /// kept from now on (`None`: they are).
    pub async fn list_turns(&mut self, id: &str) -> Result<(Vec<Turn>, Option<String>)> {
        let member = id.to_string();
        match self.send(Request::ListTurns { member }).await? {
            Response::Turns { turns, off } => Ok((turns, off)),
            other => Err(unexpected("ListTurns", other)),
        }
    }

    /// Answer the request `ask` of agent `id`. The error says why nothing
    /// was sent.
    pub async fn answer(&mut self, id: &str, ask: &str, answer: AskAnswer) -> Result<()> {
        let request = Request::Answer {
            agent: id.into(),
            ask: ask.into(),
            answer,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected("Answer", other)),
        }
    }

    /// Say that these responses were shown, in full. They were, whatever
    /// becomes of this: no error.
    pub async fn seen(&mut self, responses: Vec<SeenResponse>) {
        if !responses.is_empty() {
            let from = self.from.clone();
            let _ = self.send(Request::Seen { responses, from }).await;
        }
    }

    /// Stop the agent of a member or a chat; the daemon records the end of
    /// its run. The error says why it could not.
    pub async fn stop_agent(&mut self, id: &str) -> Result<()> {
        let request = Request::Kill {
            id: id.into(),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected("Kill", other)),
        }
    }
}

/// Members moved between tasks (`tam merge`, `tam split`).
pub struct Moved {
    /// The tasks involved, as they are now: the merged task; the new task,
    /// then the one it was split from.
    pub tasks: Vec<TaskInfo>,
    /// Ids of the members that moved.
    pub moved: Vec<String>,
    /// The label each member of `tasks` had before, by member id.
    pub previous: std::collections::BTreeMap<String, String>,
    /// Members whose running agents are told at their next prompt or tool
    /// call.
    pub notified: Vec<String>,
    /// The name the merged task had, when it was given another.
    pub renamed_from: Option<String>,
}

impl Client {
    /// Merge tasks `from` into task `into`, renamed `name` if given (see
    /// `Request::MergeTasks`).
    pub async fn merge_tasks(
        &mut self,
        into: &str,
        from: &[String],
        name: Option<&str>,
    ) -> Result<Moved> {
        let request = Request::MergeTasks {
            into: into.into(),
            from: from.to_vec(),
            name: name.map(str::to_string),
            by: self.from.clone(),
        };
        let mut moved = moved("MergeTasks", self.send(request).await?)?;
        let renamed = moved.tasks.first().is_some_and(|t| t.name != into);
        moved.renamed_from = renamed.then(|| into.to_string());
        Ok(moved)
    }

    /// Split member `member` (a member id, `<task>/<member>`) out of its
    /// task into a new task: `name`, else its branch.
    pub async fn split_member(&mut self, member: &str, name: Option<&str>) -> Result<Moved> {
        let request = Request::SplitMember {
            member: member.into(),
            name: name.map(str::to_string),
            by: self.from.clone(),
        };
        moved("SplitMember", self.send(request).await?)
    }
}

fn moved(request: &str, response: Response) -> Result<Moved> {
    match response {
        Response::Moved {
            tasks,
            moved,
            previous,
            notified,
        } => Ok(Moved {
            tasks,
            moved,
            previous,
            notified,
            renamed_from: None,
        }),
        other => Err(unexpected(request, other)),
    }
}

/// What a name typed at the command line names (`Client::resolve_target`).
pub enum Target {
    /// A task member, with its task.
    Member(TaskInfo, MemberInfo),
    /// A chat, with its runs.
    Chat(ChatInfo, Vec<RunInfo>),
    /// An open shell (by its id only): `tam attach` and `tam stop` take
    /// one, the other commands say it is a shell (`shell::misnamed`).
    Shell(ShellInfo),
}

/// Chats (#66): finding them by name, and their requests.
impl Client {
    /// Find the task member, chat or shell `target` names, as `tam msg`
    /// finds its recipient: a task name, `<task>/<member>`, a member id,
    /// from an agent tam started a peer's short name; then a chat's id, then
    /// its name; then a project's, for the chat that supervises it; then an
    /// open shell's id.
    pub async fn resolve_target(&mut self, target: &str) -> Result<Target> {
        let request = Request::ResolveTarget {
            target: target.into(),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Member { task, member, .. } => Ok(Target::Member(*task, *member)),
            Response::Chat { chat, runs } => Ok(Target::Chat(*chat, runs)),
            Response::Shell { shell } => Ok(Target::Shell(*shell)),
            // A shell's id no longer open: it exited, or was closed.
            Response::Error { message }
                if tam_daemon::shell::is_shell_id(target) && !is_unknown_request(&message) =>
            {
                Err(script::error(
                    ErrorKind::NotFound,
                    format!(
                        "no open shell '{target}': it exited or was closed (tam ps lists the \
                         open shells)"
                    ),
                ))
            }
            other => Err(not_found("ResolveTarget", other)),
        }
    }

    /// All chats, in creation order.
    pub async fn list_chats(&mut self) -> Result<Vec<ChatInfo>> {
        match self.send(Request::ListChats).await? {
            Response::Chats { chats } => Ok(chats),
            other => Err(unexpected("ListChats", other)),
        }
    }

    /// A chat (by id or name) and its runs. Errors if there is none.
    pub async fn get_chat(&mut self, chat: &str) -> Result<(ChatInfo, Vec<RunInfo>)> {
        let request = Request::GetChat { chat: chat.into() };
        chat_reply("GetChat", self.send(request).await?).map_err(|e| match e {
            ChatError::Refused(message) => script::error(ErrorKind::NotFound, message),
            ChatError::Other(e) => e,
        })
    }

    /// Make a chat on the repository whose main checkout is `dir`, run by
    /// the configured agent (`[agent] program`): its session files are the
    /// ones `session` names and `chat_history` lists. It is part of
    /// `project`, as a task is ([`Self::create_members`]).
    pub async fn create_chat(
        &mut self,
        dir: &Path,
        name: Option<&str>,
        session: Option<&str>,
        project: Option<&str>,
    ) -> Result<ChatInfo> {
        let config = crate::config::load_config().context("cannot read tam's config")?;
        let request = Request::CreateChat {
            dir: dir.to_path_buf(),
            name: name.map(str::to_string),
            session: session.map(str::to_string),
            provider: Some(config.agent),
            project: project.map(str::to_string),
            from: self.from.clone(),
        };
        Ok(chat_reply("CreateChat", self.send(request).await?)?.0)
    }

    /// Name a chat (`None`: unnamed).
    pub async fn rename_chat(&mut self, chat: &str, name: Option<&str>) -> Result<ChatInfo> {
        let request = Request::RenameChat {
            chat: chat.into(),
            name: name.map(str::to_string),
        };
        Ok(chat_reply("RenameChat", self.send(request).await?)?.0)
    }

    /// Keep a chat, or stop keeping it.
    pub async fn keep_chat(&mut self, chat: &str, keep: bool) -> Result<ChatInfo> {
        let request = Request::KeepChat {
            chat: chat.into(),
            keep,
        };
        Ok(chat_reply("KeepChat", self.send(request).await?)?.0)
    }

    /// Put a task (its name), a chat (its id) or a project (its id) out of
    /// the list, until `until` (`None`: no end). Returns it as it is now.
    pub async fn snooze(&mut self, target: &str, until: Option<u64>) -> Result<Listed> {
        let target = target.into();
        let response = self.send(Request::Snooze { target, until }).await?;
        listed("Snooze", response)
    }

    pub async fn wake(&mut self, target: &str) -> Result<Listed> {
        let target = target.into();
        let response = self.send(Request::Wake { target }).await?;
        listed("Wake", response)
    }

    /// The sessions of the configured agent (`[agent] program`) on the
    /// repository whose main checkout is `dir` that a chat can be made
    /// from, newest first (those a chat holds left out).
    pub async fn chat_history(&mut self, dir: &Path) -> Result<Vec<SessionInfo>> {
        let config = crate::config::load_config().context("cannot read tam's config")?;
        let request = Request::ChatHistory {
            dir: dir.to_path_buf(),
            provider: Some(config.agent),
        };
        match self.send(request).await? {
            Response::Sessions { sessions } => Ok(sessions),
            Response::Error { message } => anyhow::bail!("{message}"),
            other => Err(unexpected("ChatHistory", other)),
        }
    }

    /// Close a chat (its agent stopped and waited for). Returns it as it
    /// was, its session to make it again.
    pub async fn close_chat(&mut self, chat: &str) -> Result<(ChatInfo, Vec<RunInfo>)> {
        let request = Request::CloseChat {
            chat: chat.into(),
            from: self.from.clone(),
        };
        Ok(chat_reply("CloseChat", self.send(request).await?)?)
    }
}

/// Shells (#81): the user's `$SHELL` on a PTY the daemon owns.
impl Client {
    /// Open a shell in our environment and through `[spawn] wrapper`, as an
    /// agent we start (`RunAgent`), so that it is the worktree's dev shell. It
    /// is part of `project`, as a task is ([`Self::create_members`]), unless it
    /// is in a worktree.
    pub async fn open_shell(&mut self, on: ShellPlace, project: Option<&str>) -> Result<ShellInfo> {
        let request = Request::OpenShell {
            on,
            env: crate::repos::agent_env(),
            wrapper: crate::config::load_config()
                .context("cannot read tam's config")?
                .wrapper,
            project: project.map(str::to_string),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Shell { shell } => Ok(*shell),
            other => Err(unexpected("OpenShell", other)),
        }
    }

    /// The open shells, in the order they were opened.
    pub async fn list_shells(&mut self) -> Result<Vec<ShellInfo>> {
        match self.send(Request::ListShells).await? {
            Response::Shells { shells } => Ok(shells),
            other => Err(unexpected("ListShells", other)),
        }
    }

    /// The text of a shell's terminal: its history, then its screen, wrapped
    /// lines joined. Refused to an agent for a shell that is neither where it
    /// works nor in the project it supervises.
    pub async fn shell_text(&mut self, id: &str) -> Result<String> {
        let request = Request::Scrollback {
            id: id.into(),
            formatted: false,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Scrollback { data, .. } => Ok(data),
            other => Err(unexpected("Scrollback", other)),
        }
    }

    /// Name a shell (`None`: `Shell #3` again). Returns it named.
    pub async fn rename_shell(&mut self, id: &str, name: Option<&str>) -> Result<ShellInfo> {
        let request = Request::RenameShell {
            id: id.into(),
            name: name.map(str::to_string),
        };
        match self.send(request).await? {
            Response::Shell { shell } => Ok(*shell),
            other => Err(unexpected("RenameShell", other)),
        }
    }

    /// Close a shell (hung up, and waited for). Returns it as it was.
    pub async fn close_shell(&mut self, id: &str) -> Result<ShellInfo> {
        let request = Request::CloseShell { id: id.into() };
        match self.send(request).await? {
            Response::Shell { shell } => Ok(*shell),
            other => Err(unexpected("CloseShell", other)),
        }
    }
}

impl Client {
    /// The open projects, in creation order.
    pub async fn list_projects(&mut self) -> Result<Vec<ProjectInfo>> {
        match self.send(Request::ListProjects).await? {
            Response::Projects { projects } => Ok(projects),
            other => Err(unexpected("ListProjects", other)),
        }
    }

    /// The project `target` names, by its id or its name. Errors if there is
    /// none.
    pub async fn find_project(&mut self, target: &str) -> Result<ProjectInfo> {
        let mut projects = self.list_projects().await?;
        let found = projects
            .iter()
            .position(|p| p.id == target)
            .or_else(|| projects.iter().position(|p| p.name == target));
        match found {
            Some(i) => Ok(projects.swap_remove(i)),
            None => Err(script::error(
                ErrorKind::NotFound,
                format!("project '{target}' not found"),
            )),
        }
    }

    pub async fn create_project(
        &mut self,
        name: &str,
        supervisor: Supervisor,
    ) -> Result<ProjectInfo> {
        let request = Request::CreateProject {
            name: name.into(),
            supervisor,
            from: self.from.clone(),
        };
        project("CreateProject", self.send(request).await?)
    }

    /// Change a project, all or none of `changes`. Returns it as it is now.
    pub async fn change_project(
        &mut self,
        target: &str,
        changes: Vec<ProjectChange>,
    ) -> Result<ProjectInfo> {
        let request = Request::ChangeProject {
            project: target.into(),
            changes,
            from: self.from.clone(),
        };
        project("ChangeProject", self.send(request).await?)
    }

    /// Put tasks (by name), chats and shells (by id) in a project, or with
    /// `None` take them out of theirs. Returns those that moved.
    pub async fn place_in_project(
        &mut self,
        project: Option<&str>,
        entries: Vec<String>,
    ) -> Result<Vec<Placed>> {
        let request = Request::PlaceInProject {
            project: project.map(str::to_string),
            entries,
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Placed { moved, .. } => Ok(moved),
            other => Err(unexpected("PlaceInProject", other)),
        }
    }

    /// Close a project: what is in it stays. Returns where its file is kept,
    /// if somebody wrote in it.
    pub async fn close_project(&mut self, target: &str) -> Result<Option<PathBuf>> {
        let request = Request::CloseProject {
            project: target.into(),
            from: self.from.clone(),
        };
        match self.send(request).await? {
            Response::Project { kept, .. } => Ok(kept),
            other => Err(unexpected("CloseProject", other)),
        }
    }
}

fn project(request: &str, response: Response) -> Result<ProjectInfo> {
    match response {
        Response::Project { project, .. } => Ok(*project),
        other => Err(unexpected(request, other)),
    }
}

/// What can be snoozed: a whole task, a chat, or a whole project.
pub enum Listed {
    Task(TaskInfo),
    Chat(Box<ChatInfo>),
    Project(Box<ProjectInfo>),
}

impl Listed {
    pub fn snooze(&self) -> Option<Snooze> {
        match self {
            Self::Task(task) => task.snooze.as_deref().copied(),
            Self::Chat(chat) => chat.snooze.as_deref().copied(),
            Self::Project(project) => project.snooze.as_deref().copied(),
        }
    }
}

fn listed(request: &str, response: Response) -> Result<Listed> {
    match response {
        Response::Task { task, .. } => Ok(Listed::Task(*task)),
        Response::Chat { chat, .. } => Ok(Listed::Chat(chat)),
        Response::Project { project, .. } => Ok(Listed::Project(project)),
        other => Err(unexpected(request, other)),
    }
}

/// Why a chat request failed: the daemon refused it, or something else.
enum ChatError {
    Refused(String),
    Other(anyhow::Error),
}

impl From<ChatError> for anyhow::Error {
    fn from(e: ChatError) -> Self {
        match e {
            ChatError::Refused(message) => anyhow::anyhow!("{message}"),
            ChatError::Other(e) => e,
        }
    }
}

fn chat_reply(request: &str, response: Response) -> Result<(ChatInfo, Vec<RunInfo>), ChatError> {
    match response {
        Response::Chat { chat, runs } => Ok((*chat, runs)),
        Response::Error { message } if !is_unknown_request(&message) => {
            Err(ChatError::Refused(message))
        }
        other => Err(ChatError::Other(unexpected(request, other))),
    }
}

/// A daemon error as "not found" (exit status 3), unless the daemon is too
/// old to know the request.
fn not_found(request: &str, response: Response) -> anyhow::Error {
    match response {
        Response::Error { message } if !is_unknown_request(&message) => {
            script::error(ErrorKind::NotFound, message)
        }
        other => unexpected(request, other),
    }
}

fn is_unknown_request(message: &str) -> bool {
    message.starts_with("invalid request: unknown variant")
}

/// Turn a daemon error (or an unexpected reply) into an error.
fn unexpected(request: &str, response: Response) -> anyhow::Error {
    match response {
        // A request newer than the daemon: a new one does not always raise
        // the protocol version.
        Response::Error { message } if is_unknown_request(&message) => {
            anyhow::anyhow!(
                "{message}\nThe running tam daemon is older than this tam: restart it \
                 (tam shutdown, which stops its agents)"
            )
        }
        Response::Error { message } => anyhow::anyhow!("{message}"),
        other => script::error(
            ErrorKind::Daemon,
            format!("unexpected response to {request}: {other:?}"),
        ),
    }
}

/// The daemon could not be reached, or broke off (exit status 5).
fn daemon_error(err: anyhow::Error) -> anyhow::Error {
    script::error(ErrorKind::Daemon, format!("{err:#}"))
}

/// Resize an agent's PTY. Sent on a separate control connection because the
/// attach socket is in raw byte-relay mode. Best effort: a failed resize
/// must not break the attach session.
async fn send_resize(id: &str, cols: u16, rows: u16) {
    let request = async {
        if let Ok(Some(mut control)) = Client::try_connect().await {
            let _ = control
                .send(Request::Resize {
                    id: id.to_string(),
                    cols,
                    rows,
                })
                .await;
        }
    };
    let _ = tokio::time::timeout(RESIZE_TIMEOUT, request).await;
}

/// Strips keyboard protocol escape sequences from a byte stream.
struct KbdProtoFilter {
    pending: Vec<u8>,
    state: FilterState,
}

#[derive(Clone, Copy)]
enum FilterState {
    Normal,
    Esc,
    Csi,
    KbdProto { marker: u8 },
}

impl KbdProtoFilter {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            state: FilterState::Normal,
        }
    }

    fn filter(&mut self, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            match self.state {
                FilterState::Normal => {
                    if b == 0x1b {
                        self.state = FilterState::Esc;
                        self.pending.push(b);
                    } else {
                        out.push(b);
                    }
                }
                FilterState::Esc => {
                    if b == b'[' {
                        self.pending.push(b);
                        self.state = FilterState::Csi;
                    } else {
                        self.emit_pending_and_reprocess(b, out);
                    }
                }
                FilterState::Csi => {
                    if b == b'>' || b == b'<' || b == b'=' {
                        self.pending.push(b);
                        self.state = FilterState::KbdProto { marker: b };
                    } else {
                        self.emit_pending_and_reprocess(b, out);
                    }
                }
                FilterState::KbdProto { marker } => {
                    if self.is_kbd_final_byte(b, marker) {
                        self.pending.clear();
                        self.state = FilterState::Normal;
                    } else if b.is_ascii_digit() || b == b';' {
                        self.pending.push(b);
                    } else {
                        self.emit_pending_and_reprocess(b, out);
                    }
                }
            }
        }
    }

    fn is_kbd_final_byte(&self, b: u8, marker: u8) -> bool {
        match b {
            b'u' => true,
            b'm' if marker == b'>' => true,
            _ => false,
        }
    }

    fn emit_pending_and_reprocess(&mut self, b: u8, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.pending);
        self.pending.clear();
        if b == 0x1b {
            self.pending.push(b);
            self.state = FilterState::Esc;
        } else {
            out.push(b);
            self.state = FilterState::Normal;
        }
    }
}

/// What an attach relays of `data`, read from the terminal, and whether the
/// leave key is in it: the bytes before it go to the agent, those after it
/// nowhere.
fn until_leave(data: &[u8], leave: LeaveKey) -> (&[u8], bool) {
    match data.iter().position(|&b| b == leave.byte()) {
        Some(pos) => (&data[..pos], true),
        None => (data, false),
    }
}

/// Reopen stdin's terminal as a fresh, non-blocking file description.
///
/// Reading through tokio's `stdin()` would park a blocking-pool thread in
/// `read(0)` that cannot be cancelled: after detach it lingers and steals the
/// next keystroke, and it competes with any other reader of the tty. A
/// separate open of the tty device lets us set O_NONBLOCK without touching
/// fd 0's flags, and the reader goes away as soon as the `AsyncFd` is dropped.
///
/// Falls back to `/dev/tty` when stdin's device can't be reopened (e.g. a pty
/// owned by another user under `sudo -u`).
fn open_tty_nonblocking() -> Result<AsyncFd<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let open = |path: &std::path::Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
    };
    let file = nix::unistd::ttyname(std::io::stdin())
        .map_err(std::io::Error::from)
        .and_then(|path| open(&path))
        .or_else(|_| open(std::path::Path::new("/dev/tty")))
        .context("failed to open the terminal")?;
    AsyncFd::new(file).context("failed to register the terminal with the reactor")
}

/// Cancel-safe read from the tty: bytes are only consumed once it's readable.
async fn read_tty(tty: &AsyncFd<std::fs::File>, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;
    tty.async_io(Interest::READABLE, |mut file| file.read(buf))
        .await
}

/// Get the current terminal dimensions.
pub(crate) fn terminal_size() -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ret = unsafe {
        libc::ioctl(
            libc::STDOUT_FILENO,
            libc::TIOCGWINSZ as libc::c_ulong,
            &mut ws,
        )
    };
    if ret == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col, ws.ws_row)
    } else {
        (80, 24)
    }
}

fn enter_raw_mode() -> Result<Termios> {
    let stdin_fd = std::io::stdin();
    let original = tcgetattr(&stdin_fd).context("failed to get terminal attributes")?;
    let mut raw = original.clone();
    cfmakeraw(&mut raw);
    tcsetattr(&stdin_fd, SetArg::TCSAFLUSH, &raw).context("failed to set raw mode")?;
    Ok(original)
}

fn restore_terminal(original: &Termios) {
    let stdin_fd = std::io::stdin();
    let _ = tcsetattr(&stdin_fd, SetArg::TCSAFLUSH, original);
}

pub(crate) fn reset_terminal_state() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(
        concat!(
            "\x1b[<u",
            "\x1b[>4m",
            "\x1b[?1049l",
            "\x1b[?1000l",
            "\x1b[?1002l",
            "\x1b[?1003l",
            "\x1b[?1006l",
            "\x1b[?2004l",
            "\x1b[?1l",
            "\x1b[?7h",
            "\x1b[r",
            "\x1b[m",
            "\x1b[?25h",
            "\x1b[H",
            "\x1b[2J",
        )
        .as_bytes(),
    );
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attach_leaves_on_its_leave_key_and_relays_what_came_before() {
        let bracket = LeaveKey::default();
        assert_eq!(until_leave(b"ls\r", bracket), (&b"ls\r"[..], false));
        assert_eq!(until_leave(b"ab\x1dcd", bracket), (&b"ab"[..], true));
        assert_eq!(until_leave(b"\x1d", bracket), (&b""[..], true));
        // Another leave key: ctrl-] is the agent's (nvim's jump to tag).
        let o = LeaveKey::parse("ctrl-o").unwrap();
        assert_eq!(until_leave(b"\x1d", o), (&b"\x1d"[..], false));
        assert_eq!(until_leave(b"x\x0fy", o), (&b"x"[..], true));
        // An arrow key holds no leave key.
        assert_eq!(until_leave(b"\x1b[A", o), (&b"\x1b[A"[..], false));
    }

    #[test]
    fn a_request_the_daemon_does_not_know_says_to_restart_it() {
        let old = Response::Error {
            message: "invalid request: unknown variant `create_members`, expected one of `spawn`"
                .into(),
        };
        let err = unexpected("CreateMembers", old).to_string();
        assert!(err.contains("older than this tam"), "{err}");
        let other = Response::Error {
            message: "task 'x' not found".into(),
        };
        assert_eq!(
            unexpected("GetTask", other).to_string(),
            "task 'x' not found"
        );
    }

    fn filtered(input: &[u8]) -> Vec<u8> {
        let mut f = KbdProtoFilter::new();
        let mut out = Vec::new();
        f.filter(input, &mut out);
        out
    }

    #[test]
    fn filter_passes_plain_text() {
        assert_eq!(filtered(b"hello world"), b"hello world");
    }

    #[test]
    fn filter_passes_normal_csi() {
        assert_eq!(filtered(b"\x1b[1;1H"), b"\x1b[1;1H");
        assert_eq!(filtered(b"\x1b[31m"), b"\x1b[31m");
    }

    #[test]
    fn filter_strips_kbd_push() {
        assert_eq!(filtered(b"\x1b[>1u"), b"");
        assert_eq!(filtered(b"\x1b[>1;1u"), b"");
    }

    #[test]
    fn filter_strips_kbd_pop() {
        assert_eq!(filtered(b"\x1b[<u"), b"");
    }

    #[test]
    fn filter_strips_modify_other_keys() {
        assert_eq!(filtered(b"\x1b[>4;2m"), b"");
        assert_eq!(filtered(b"\x1b[>4m"), b"");
    }

    #[test]
    fn filter_preserves_surrounding_data() {
        assert_eq!(filtered(b"before\x1b[>1uafter"), b"beforeafter");
    }

    #[test]
    fn filter_handles_split_across_calls() {
        let mut f = KbdProtoFilter::new();
        let mut out = Vec::new();
        f.filter(b"\x1b[>", &mut out);
        f.filter(b"1u", &mut out);
        assert_eq!(out, b"");
    }

    #[test]
    fn filter_emits_incomplete_on_non_match() {
        assert_eq!(filtered(b"\x1b[>1c"), b"\x1b[>1c");
    }
}
