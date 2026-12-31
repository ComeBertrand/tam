use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;
use tam_proto::{
    AgentInfo, AgentState, ChatInfo, Event, MemberHealth, MemberOutcome, MemberState, MessageInfo,
    NewMember, Request, Response, SessionChoice, TaskInfo,
};
use tam_worktree::worktree;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch, Mutex};
use tracing::{error, info, warn};

use crate::activity::{self, Activity, ConnStats};
use crate::agent::Agent;
use crate::answer::{self, Delivery};
use crate::autoclean;
use crate::background;
use crate::inbox::{self, Handover, Inbox, PromptOrigin, ReplyOutcome};
use crate::ledger::{ChatSession, Ledger, Owner};
use crate::notify::{self, Notification, NotifyConfig};
use crate::project;
use crate::provider::{self, TaskAccess};
use crate::pty::{write_pty, CatchUp, Pty};
use crate::scope;
use crate::sessions;
use crate::shell::{self, Place, Shell};
use crate::turns::{Started, Turns, HOLD};
use crate::worktrees::{self, Checked, Observation, ProjectBranch, Recorded, Removal};

mod access;
mod ask;
mod projects;
mod reports;
mod seen;
mod snooze;
mod supervisor;
mod turns;

use reports::{Gone, Reports};
use supervisor::Supervision;

pub struct Daemon {
    socket_path: PathBuf,
    ledger_path: PathBuf,
    reconcile_every: Duration,
    chat_sessions_every: Duration,
    autoclean: autoclean::Source,
    autoclean_every: Duration,
    background_hold: Duration,
    report_after: Duration,
    quiet_after: Duration,
    project_agents: Option<u32>,
    keep_turns: Option<u32>,
    hold_turns: Duration,
    idle_timeout: Duration,
    /// Where the activity log goes; `None`: next to the ledger, as the
    /// config says (see [`activity`]).
    activity: Option<Activity>,
    conn_stats_after: Duration,
}

struct DaemonState {
    agents: HashMap<String, Agent>,
    /// Shells, by id (`sh-xxxxxxxx`): apart from the agents, so that
    /// nothing about agents (hooks, state, notifications, runs, messages,
    /// autoclean) sees them. The PTY requests find either (`pty`).
    shells: HashMap<String, Shell>,
    /// The next shell's opening order.
    next_shell: u64,
    /// Task ledger — the daemon is its only writer.
    ledger: Ledger,
    /// Tasks being dropped: no agent may start in them meanwhile.
    dropping: HashSet<String>,
    /// Held while git works on members' worktrees (reconcile, repair, drop):
    /// one at a time, so a reconcile pass never reports a state a repair or a
    /// drop changed under it. Never taken while holding the state lock.
    worktrees: Arc<Mutex<()>>,
    next_id: u64,
    shutdown: bool,
    /// Why it shuts down: `idle` or `requested` (for the log).
    shutdown_reason: &'static str,
    event_tx: broadcast::Sender<Event>,
    socket_path: PathBuf,
    connected_clients: Arc<AtomicUsize>,
    /// When set, the daemon will shut down after this instant if still idle.
    idle_deadline: Option<Instant>,
    /// How long the daemon stays up with no agent, no shell and no client.
    idle_timeout: Duration,
    /// How long work in the background holds the end of a turn.
    background_hold: Duration,
    /// Message delivery state (the messages are in the ledger).
    inbox: Inbox,
    /// What the agents that started others, or supervise a project, are to be
    /// told of them.
    reports: Reports,
    supervision: Supervision,
    /// The members' turns kept for `tam diff --turn`.
    turns: Turns,
    /// What changed for an agent since it last heard (a member that joined its
    /// task, a merge, a split, its project), by member or chat id: told at its
    /// next prompt or tool call.
    peer_changes: HashMap<String, Vec<Change>>,
    /// The answers other agents gave, by the agent that asked, until it is
    /// told whose they are.
    answered: HashMap<String, ask::Answered>,
    /// Permission requests agents' hooks wait on, for clients to answer.
    asks: answer::Asks,
    /// The activity log (see [`activity`]).
    activity: Activity,
}

/// How long the daemon stays up with no agent, no shell and no client.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Capacity of the event broadcast channel. A subscriber that falls this far
/// behind misses events.
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// How often the daemon removes the activity log's old files (and when it
/// starts).
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// How often the daemon checks the members' worktrees against git.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);

/// Least time between two `ScreenUpdated` events on a connection: a busy
/// agent redraws far more often than a viewer needs.
const SCREEN_UPDATE_INTERVAL: Duration = Duration::from_millis(100);

/// The same on a connection someone types on (`Request::Keys`): what they
/// type shows at once.
const TYPING_UPDATE_INTERVAL: Duration = Duration::from_millis(15);

/// How long after its last keys a connection counts as typed on.
const TYPING_FOR: Duration = Duration::from_secs(2);

impl Daemon {
    /// A daemon serving `socket_path` and owning the ledger at `ledger_path`
    /// (see [`crate::ledger::default_path`]).
    pub fn new(socket_path: PathBuf, ledger_path: PathBuf) -> Self {
        Self {
            socket_path,
            ledger_path,
            reconcile_every: RECONCILE_INTERVAL,
            chat_sessions_every: CHAT_SESSION_INTERVAL,
            autoclean: autoclean::Source::default(),
            autoclean_every: autoclean::INTERVAL,
            background_hold: background::HOLD,
            report_after: reports::SETTLE,
            quiet_after: supervisor::QUIET,
            project_agents: None,
            keep_turns: None,
            hold_turns: HOLD,
            idle_timeout: IDLE_TIMEOUT,
            activity: None,
            conn_stats_after: CONN_STATS_AFTER,
        }
    }

    /// Log what a connection read when it closes if it lasted `after`
    /// instead of [`CONN_STATS_AFTER`].
    pub fn conn_stats_after(mut self, after: Duration) -> Self {
        self.conn_stats_after = after;
        self
    }

    /// Write the activity log to `activity` instead of next to the ledger
    /// (`log/`), and keep `[log] keep_days` days of it.
    pub fn activity(mut self, activity: Activity) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Shut down after `timeout` with no agent, no shell and no client
    /// instead of [`IDLE_TIMEOUT`].
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Have work in the background hold the end of a turn for `hold` instead
    /// of [`background::HOLD`].
    pub fn background_hold(mut self, hold: Duration) -> Self {
        self.background_hold = hold;
        self
    }

    /// Tell who started an agent, and its project's supervisor, how its turn
    /// ended `after` that instead of [`reports::SETTLE`].
    pub fn report_after(mut self, after: Duration) -> Self {
        self.report_after = after;
        self
    }

    /// Tell the chat that supervises a project `after` that long with nothing
    /// running in it instead of [`supervisor::QUIET`].
    pub fn quiet_after(mut self, after: Duration) -> Self {
        self.quiet_after = after;
        self
    }

    /// How many agents of a project may run at once when it has no number of
    /// its own, whatever `[project] agents` says.
    pub fn project_agents(mut self, agents: u32) -> Self {
        self.project_agents = Some(agents);
        self
    }

    /// Keep the last `keep` turns of each member, whatever `[turns] keep`
    /// says.
    pub fn keep_turns(mut self, keep: u32) -> Self {
        self.keep_turns = Some(keep);
        self
    }

    /// Have an agent wait `hold` for the snapshot of its worktree at the
    /// start of a turn, instead of [`crate::turns::HOLD`].
    pub fn hold_turns(mut self, hold: Duration) -> Self {
        self.hold_turns = hold;
        self
    }

    /// Read what Claude's files say of the chats' sessions every
    /// `interval` instead of [`CHAT_SESSION_INTERVAL`] (and on start).
    pub fn chat_sessions_every(mut self, interval: Duration) -> Self {
        self.chat_sessions_every = interval;
        self
    }

    /// Check the members' worktrees against git every `interval` instead of
    /// [`RECONCILE_INTERVAL`] (and on start).
    pub fn reconcile_every(mut self, interval: Duration) -> Self {
        self.reconcile_every = interval;
        self
    }

    /// Look for chats past their time every `interval` instead of
    /// [`autoclean::INTERVAL`] (and on start).
    pub fn autoclean_every(mut self, interval: Duration) -> Self {
        self.autoclean_every = interval;
        self
    }

    /// Close chats after `limit` without a turn (`None`: never), whatever
    /// `[chat] autoclean` says.
    pub fn close_chats_after(mut self, limit: Option<Duration>) -> Self {
        self.autoclean = autoclean::Source::given(match limit {
            Some(limit) => autoclean::Setting::After(limit),
            None => autoclean::Setting::Off,
        });
        self
    }

    pub async fn run(&self) -> Result<()> {
        let started = Instant::now();
        let settings = activity::settings();
        let activity = self
            .activity
            .clone()
            .unwrap_or_else(|| match settings.enabled {
                true => Activity::to_dir(activity::dir_next_to(&self.ledger_path), "daemon"),
                false => Activity::off(),
            });
        // Lock the ledger before touching the socket: a second daemon must
        // fail here rather than unlink the running daemon's socket.
        let ledger_path = self.ledger_path.clone();
        let (ledger, report) =
            tokio::task::spawn_blocking(move || Ledger::open(&ledger_path)).await??;
        for m in &report.malformed {
            warn!(
                ledger = %ledger.path().display(),
                line = m.line,
                error = %m.error,
                "malformed ledger line set aside in .rejected"
            );
        }
        if report.migrated > 0 {
            info!(
                lines = report.migrated,
                backup = ?report.backup,
                "migrated ledger to task members"
            );
        }
        for task in &report.dropped_borrowed {
            warn!(
                task = %task,
                "dropped borrowed task: tasks own their worktrees now (its directory is untouched)"
            );
        }
        if report.compacted > 0 {
            info!(removed = report.compacted, "compacted ledger");
        }

        let pruned = activity
            .dir()
            .map(|dir| activity::prune(dir, settings.keep_days));
        let (tasks, chats) = (ledger.tasks().len(), ledger.chats().len());
        let ledger_report = json!({
            "migrated": report.migrated,
            "compacted": report.compacted,
            "malformed": report.malformed.len(),
        });

        let turns = Turns::new(&self.ledger_path, self.keep_turns, self.hold_turns);
        turns.sweep(|id| ledger.member(id).is_some());

        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let state = Arc::new(Mutex::new(DaemonState {
            agents: HashMap::new(),
            shells: HashMap::new(),
            next_shell: 0,
            ledger,
            dropping: HashSet::new(),
            worktrees: Arc::new(Mutex::new(())),
            next_id: 1,
            shutdown: false,
            shutdown_reason: "",
            event_tx,
            socket_path: self.socket_path.clone(),
            connected_clients: Arc::new(AtomicUsize::new(0)),
            idle_deadline: None,
            idle_timeout: self.idle_timeout,
            background_hold: self.background_hold,
            inbox: Inbox::default(),
            reports: Reports::new(self.report_after),
            supervision: Supervision::new(self.project_agents, self.quiet_after),
            turns,
            peer_changes: HashMap::new(),
            answered: HashMap::new(),
            asks: answer::Asks::default(),
            activity: activity.clone(),
        }));

        // Snoozes that ended while no daemon ran, and what the config says of
        // projects, before a client sees them.
        state.lock().await.wake_due();
        supervisor::read_agent_limit(&state).await;
        // Chats past their time are closed before any client sees them.
        let mut autoclean = self.autoclean.clone();
        clean_chats(&state, &mut autoclean).await;

        // The chats' titles before the first client asks.
        let mut session_reads = sessions::Reads::default();
        refresh_chat_sessions(&state, &mut session_reads).await;

        // Create socket directory
        if let Some(parent) = self.socket_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Remove stale socket file
        let _ = tokio::fs::remove_file(&self.socket_path).await;

        let listener = UnixListener::bind(&self.socket_path)
            .with_context(|| format!("failed to bind socket at {:?}", self.socket_path))?;
        info!("tamd listening on {:?}", self.socket_path);
        activity.record(
            "daemon.start",
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": tam_proto::PROTOCOL_VERSION,
                "ms": activity::ms_since(started),
                "tasks": tasks,
                "chats": chats,
                "ledger": ledger_report,
                "log_files_pruned": pruned,
            }),
        );

        // Write PID file next to socket
        let pid_path = self.socket_path.with_extension("pid");
        tokio::fs::write(&pid_path, std::process::id().to_string()).await?;

        // Load notification config
        let notify_config = notify::load_notify_config();
        if let Some(ref cfg) = notify_config {
            info!(command = %cfg.command, "notifications enabled");
        }

        // Spawn background task that monitors agents for state changes and exits
        let monitor_state = state.clone();
        tokio::spawn(async move {
            state_monitor(monitor_state, notify_config).await;
        });

        // Check the members' worktrees against git now, then periodically.
        let reconcile_state = state.clone();
        let reconcile_every = self.reconcile_every;
        tokio::spawn(async move {
            reconcile_loop(reconcile_state, reconcile_every).await;
        });
        tokio::spawn(chat_session_loop(
            Arc::downgrade(&state),
            self.chat_sessions_every,
            session_reads,
        ));

        // The activity log's old files, for a daemon up for days.
        if let Some(dir) = activity.dir() {
            let (dir, keep_days) = (dir.to_path_buf(), settings.keep_days);
            tokio::spawn(async move {
                let mut every = tokio::time::interval(PRUNE_INTERVAL);
                every.tick().await;
                loop {
                    every.tick().await;
                    let dir = dir.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || activity::prune(&dir, keep_days)).await;
                }
            });
        }

        // And chats past their time, periodically.
        tokio::spawn(autoclean_loop(
            Arc::downgrade(&state),
            autoclean,
            self.autoclean_every,
        ));

        let mut connections: u64 = 0;
        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => {
                            let state = state.clone();
                            connections += 1;
                            let conn = Conn {
                                id: connections,
                                // The client's pid: its own lines carry it.
                                peer: stream.peer_cred().ok().and_then(|c| c.pid()),
                                activity: activity.clone(),
                                stats: ConnStats::default(),
                                opened: Instant::now(),
                                stats_after: self.conn_stats_after,
                            };
                            tokio::spawn(async move {
                                if let Err(e) = handle_connection(stream, state, conn).await {
                                    error!("client error: {}", e);
                                }
                            });
                        }
                        Err(e) => error!("accept error: {}", e),
                    }
                }
                _ = shutdown_signal(state.clone()) => {
                    info!("shutting down");
                    break;
                }
            }
        }

        // Cleanup
        let _ = tokio::fs::remove_file(&self.socket_path).await;
        let _ = tokio::fs::remove_file(&pid_path).await;
        let reason = state.lock().await.shutdown_reason;
        activity.record(
            "daemon.stop",
            json!({
                "reason": reason,
                "uptime_s": started.elapsed().as_secs(),
                "connections": connections,
            }),
        );

        Ok(())
    }
}

/// Poll until the shutdown flag is set.
async fn shutdown_signal(state: Arc<Mutex<DaemonState>>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if state.lock().await.shutdown {
            return;
        }
    }
}

/// Background task that periodically checks agents for state changes and exits.
/// Emits events on the daemon's broadcast channel.
async fn state_monitor(state_arc: Arc<Mutex<DaemonState>>, notify_config: Option<NotifyConfig>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    let mut context_counter: u32 = 0;

    loop {
        interval.tick().await;
        context_counter += 1;

        let mut state = state_arc.lock().await;
        if state.shutdown {
            break;
        }

        // Check for exits
        state.reap_exited();
        // What runs in the shells, and where they are.
        state.watch_shells();
        state.wake_due();
        state.wake_returned();

        // Check for state changes
        let changes: Vec<(String, AgentState, AgentState, Duration)> = state
            .agents
            .iter_mut()
            .filter_map(|(id, agent)| {
                agent
                    .check_state_change()
                    .map(|(old, new, held)| (id.clone(), old, new, held))
            })
            .collect();
        for (id, old, new, held) in changes {
            info!(id = %id, old = %old, new = %new, "state changed");
            let Some(info) = state.agent_info(&id) else {
                continue;
            };
            // Ready, but not done: told when its background work had its
            // time (below), if no other turn starts.
            let busy = info.is_busy();
            let notified = !busy && state.notify(notify_config.as_ref(), old, new, &info);
            let detail = &info.detail;
            state.activity.record(
                "agent.state",
                json!({
                    "id": id,
                    "task": info.task,
                    "from": old,
                    "to": new,
                    // How long it was `from`.
                    "prev_ms": activity::ms(held),
                    "viewers": info.viewers,
                    "notified": notified,
                    "busy": busy.then_some(true),
                    "tool": detail.pending.as_ref().and_then(|p| p.tool.clone()),
                    "error": detail.error.as_ref().map(|e| activity::cut(&e.kind, 100)),
                }),
            );
            let _ = state.event_tx.send(Event::StateChange { id, old, new });
        }
        state.see_viewed();
        state.holds_over(notify_config.as_ref());
        state.send_reports();
        state.watch_projects(notify_config.as_ref());

        // Auto-shutdown: if no agents, shells and clients, start countdown
        let has_agents = !state.agents.is_empty() || !state.shells.is_empty();
        let has_clients = state.connected_clients.load(Ordering::Relaxed) > 0;

        if has_agents || has_clients {
            state.idle_deadline = None;
        } else if state.idle_deadline.is_none() {
            let timeout = state.idle_timeout;
            info!("no agents, shells or clients, auto-shutdown in {timeout:?}");
            state.idle_deadline = Some(Instant::now() + timeout);
        } else if let Some(deadline) = state.idle_deadline {
            if Instant::now() >= deadline {
                info!("idle timeout reached, auto-shutting down");
                state.shutdown = true;
                state.shutdown_reason = "idle";
                break;
            }
        }

        // Check context usage every 10 seconds — two-phase to avoid disk IO under lock
        if context_counter >= 10 {
            context_counter = 0;

            // Phase 1: collect metadata under lock (cheap). Several chats
            // share a directory: a chat's session is known (its hooks', the
            // run's, else the chat's), never guessed (the newest transcript
            // there may be another chat's); its file is found below.
            let jobs: Vec<_> = state
                .agents
                .iter()
                .map(|(id, agent)| {
                    let job = agent.context_refresh_job(id);
                    let in_session = state.chat_in_session(id);
                    (job, in_session)
                })
                .filter(|(job, in_session)| in_session.is_some() || !state.ledger.is_chat(&job.id))
                .collect();

            let event_tx = state.event_tx.clone();
            // Release lock before disk IO
            drop(state);
            supervisor::read_agent_limit(&state_arc).await;

            // Phase 2: do file IO outside the lock
            let results: Vec<_> = jobs
                .into_iter()
                .filter_map(|(job, in_session)| {
                    let transcript = match &in_session {
                        Some(in_session) => {
                            DaemonState::chat_session_file(&job.provider, &job.dir, in_session)
                        }
                        None => job.transcript.clone(),
                    };
                    let usage = provider::resolve(&job.provider).context_usage(
                        job.pid,
                        &job.dir,
                        transcript.as_deref(),
                        job.window,
                    );
                    usage.map(|u| (job.id, u.percent()))
                })
                .collect();

            if !results.is_empty() {
                let mut state = state_arc.lock().await;
                for (id, pct) in &results {
                    if let Some(agent) = state.agents.get_mut(id) {
                        if agent.set_context_percent(Some(*pct)) {
                            let _ = event_tx.send(Event::ContextUpdate {
                                id: id.clone(),
                                context_percent: *pct,
                            });
                        }
                    }
                }
            }
        }
    }
}

impl DaemonState {
    fn broadcast(&self, event: Event) {
        let _ = self.event_tx.send(event);
    }

    /// Notify the user of an agent's change of state, if the config says to,
    /// neither its task or chat nor its project is snoozed, and it does not wait
    /// for its project's supervisor. Returns whether it did.
    fn notify(
        &self,
        config: Option<&NotifyConfig>,
        old: AgentState,
        new: AgentState,
        info: &AgentInfo,
    ) -> bool {
        let theirs = info.detail.with_supervisor || self.is_snoozed(&info.id);
        let heard = config.filter(|_| !theirs);
        heard.is_some_and(|config| {
            let name = match self.ledger.chat(&info.id) {
                Some(chat) => chat.label(),
                None => info.task.clone().unwrap_or_else(|| info.id.clone()),
            };
            notify::fire_if_matching(
                config,
                &Notification {
                    id: &info.id,
                    task: &name,
                    old,
                    new,
                    detail: &info.detail,
                    viewers: info.viewers,
                },
            )
        })
    }

    /// The turns whose end work in the background held until now (see
    /// [`background`]): the agents are done, clients and the user are told.
    fn holds_over(&mut self, config: Option<&NotifyConfig>) {
        let over: Vec<String> = self
            .agents
            .iter_mut()
            .filter_map(|(id, agent)| agent.check_hold_over().then(|| id.clone()))
            .collect();
        for id in over {
            let Some(info) = self.agent_info(&id) else {
                continue;
            };
            info!(id = %id, "background work had its time: done");
            let notified =
                !info.detail.seen && self.notify(config, AgentState::Working, info.state, &info);
            let left = info.detail.background.as_ref().map(|b| b.work.len());
            self.activity.record(
                "agent.done",
                json!({
                    "id": id,
                    "task": info.task,
                    "left": left.unwrap_or_default(),
                    "notified": notified,
                }),
            );
            self.broadcast(Event::AgentUpdated { id, info });
        }
    }

    /// An agent's info, with the task of its member (none for a chat's), and
    /// whom it waits for.
    fn agent_info(&self, id: &str) -> Option<AgentInfo> {
        let agent = self.agents.get(id)?;
        let mut info = agent.info(id);
        info.detail.with_supervisor = self.with_supervisor(id);
        info.task = agent
            .owner()
            .and_then(|m| self.ledger.member_task(m))
            .map(str::to_string);
        Some(info)
    }

    /// Remove agents whose process exited, telling clients and recording the
    /// end of their run; and shells whose process exited.
    fn reap_exited(&mut self) {
        let exited: Vec<(String, i32)> = self
            .agents
            .iter_mut()
            .filter_map(|(id, agent)| agent.check_exited().map(|code| (id.clone(), code)))
            .collect();
        for (id, exit_code) in exited {
            info!(id = %id, exit_code = %exit_code, "agent exited");
            // By itself: nobody stopped it.
            if exit_code != 0 && !self.crash_is_supervisors(&id, exit_code) {
                self.wake_agent(&id, "crash");
            }
            if let Some(agent) = self.agents.remove(&id) {
                self.agent_gone(&id, &agent, Gone::Exited(exit_code));
            }
        }
        self.reap_shells();
    }

    /// Look at what each shell runs and where it is: clients are told of a
    /// change.
    fn watch_shells(&mut self) {
        let changed: Vec<tam_proto::ShellInfo> = self
            .shells
            .iter_mut()
            .filter_map(|(id, shell)| shell.observe().then(|| shell.info(id)))
            .collect();
        for shell in changed {
            self.broadcast(Event::ShellUpdated { shell });
        }
    }

    /// Remove the shells whose process exited, telling clients.
    fn reap_shells(&mut self) {
        let exited: Vec<String> = self
            .shells
            .iter_mut()
            .filter_map(|(id, shell)| shell.has_exited().then(|| id.clone()))
            .collect();
        for id in exited {
            info!(id = %id, "shell exited");
            if let Some(shell) = self.shells.remove(&id) {
                self.activity.record(
                    "shell.exit",
                    json!({
                        "id": id,
                        "member": shell.member(),
                        "run_ms": activity::ms(shell.pty().uptime()),
                    }),
                );
            }
            self.broadcast(Event::ShellClosed { id });
        }
    }

    /// The PTY of an agent or a shell: what the requests on terminals
    /// (attach, screen, keys, size, scrollback) act on.
    fn pty(&self, id: &str) -> Option<&Pty> {
        match self.agents.get(id) {
            Some(agent) => Some(agent.pty()),
            None => self.shells.get(id).map(Shell::pty),
        }
    }

    /// Take the shells of these task members out of the table, telling
    /// clients. The caller closes them.
    fn take_shells_of(&mut self, members: &[String]) -> Vec<Shell> {
        let ids: Vec<String> = self
            .shells
            .iter()
            .filter(|(_, s)| s.member().is_some_and(|m| members.iter().any(|id| id == m)))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let shell = self.shells.remove(&id)?;
                self.broadcast(Event::ShellClosed { id });
                Some(shell)
            })
            .collect()
    }

    /// An agent was removed from the table: emit `AgentExited`, record the
    /// end of its member's (or chat's) run, and see who is to be told.
    fn agent_gone(&mut self, id: &str, agent: &Agent, gone: Gone) {
        let exit_code = gone.code();
        let mut fields = agent.run_summary();
        fields["id"] = id.into();
        fields["task"] = agent
            .owner()
            .and_then(|m| self.ledger.member_task(m))
            .into();
        // -1: tam stopped it (stop, drop, close, shutdown).
        fields["exit_code"] = exit_code.into();
        self.activity.record("agent.exit", fields);
        self.broadcast(Event::AgentExited {
            id: id.to_string(),
            exit_code,
        });
        self.inbox.agent_gone(id, agent.owner());
        self.ask_ended(id, "agent_exit", None);
        self.asks.release(id);
        let Some(member) = agent.owner() else {
            return;
        };
        self.peer_changes.remove(member);
        self.answered.remove(member);
        if matches!(gone, Gone::Exited(_)) {
            self.supervision.agent_lost(member);
        }
        self.report_gone(member, agent, gone);
        match self
            .ledger
            .run_ended_with(member, exit_code, agent.response().cloned())
        {
            Ok(Some(owner)) => self.broadcast(owner.updated()),
            Ok(None) => {}
            Err(e) => error!(member = %member, "failed to record run end: {e:#}"),
        }
    }

    /// Take the agents of the task's members out of the table, for a drop by
    /// `by`, telling clients and recording the end of their runs. The caller
    /// kills them.
    fn take_task_agents(&mut self, task: &str, by: Option<&str>) -> Vec<Agent> {
        let members = self.ledger.member_ids(task);
        let ids: Vec<String> = self
            .agents
            .iter()
            .filter(|(_, a)| a.owner().is_some_and(|m| members.iter().any(|id| id == m)))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let agent = self.agents.remove(&id)?;
                self.agent_gone(&id, &agent, Gone::Stopped(by));
                Some(agent)
            })
            .collect()
    }

    /// Record the session an agent's hooks showed a turn in as its member's
    /// current run's session (it changes on e.g. `/clear`).
    fn record_hook_session(&mut self, member: &str, session_id: &str) {
        match self.ledger.session_reported(member, session_id) {
            Ok(true) => {
                info!(member = %member, session = %session_id, "session reported by hook")
            }
            Ok(false) => {}
            Err(e) => error!(member = %member, "failed to record session: {e:#}"),
        }
    }
}

/// Guard that decrements connected_clients on drop.
struct ClientGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Next event for a subscribed connection; never resolves otherwise.
async fn next_event(
    rx: &mut Option<broadcast::Receiver<Event>>,
) -> Result<Event, broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The agent whose screen a connection watches (`Request::WatchScreen`).
struct ScreenWatch {
    id: String,
    changes: watch::Receiver<()>,
    /// No update before this instant (throttling).
    quiet_until: Option<tokio::time::Instant>,
    /// Keys came on this connection: updates come sooner until then.
    typing_until: Option<tokio::time::Instant>,
    /// The watch counts as a viewer of the agent (`WatchScreen.viewing`).
    _viewer: Option<Viewer>,
}

/// One viewer of an agent, for as long as this lives.
struct Viewer(Arc<AtomicUsize>);

impl Viewer {
    fn of(viewers: Arc<AtomicUsize>) -> Self {
        viewers.fetch_add(1, Ordering::Relaxed);
        Self(viewers)
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Next update of the screen watched on a connection: at most one per
/// `SCREEN_UPDATE_INTERVAL`, a change during the interval comes at its end.
/// `None` once the agent is gone; never resolves without a watch.
/// Cancel-safe.
async fn next_screen_update(watch: &mut Option<ScreenWatch>) -> Option<String> {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    if let Some(until) = watch.quiet_until {
        tokio::time::sleep_until(until).await;
        watch.quiet_until = None;
    }
    watch.changes.changed().await.ok()?;
    let now = tokio::time::Instant::now();
    let interval = match watch.typing_until {
        Some(until) if now < until => TYPING_UPDATE_INTERVAL,
        _ => SCREEN_UPDATE_INTERVAL,
    };
    watch.quiet_until = Some(now + interval);
    Some(watch.id.clone())
}

/// A client's connection, as the activity log names it: its number since
/// the daemon started and the client's pid (the client's own lines carry
/// it). Counts its quiet requests, written every `ConnStats::PERIOD` and
/// when it closes, if it lasted (a command's few reads say nothing its
/// own `cli` line does not).
struct Conn {
    id: u64,
    peer: Option<i32>,
    activity: Activity,
    stats: ConnStats,
    opened: Instant,
    /// Lasted this long, it writes its stats when it closes.
    stats_after: Duration,
}

/// A connection that lasted this long says what it read when it closes.
pub const CONN_STATS_AFTER: Duration = Duration::from_secs(10);

impl Conn {
    /// Log a request answered with `response` after `took`; a quiet one is
    /// counted instead, unless it was slow.
    fn answered(&mut self, described: activity::Described, took: Duration, response: &Response) {
        let (reply, error) = activity::reply(response);
        if described.quiet {
            self.stats.add(described.kind, took, error.is_some());
            if self.stats.due() {
                self.flush();
            }
            if took < activity::SLOW {
                return;
            }
        }
        let mut fields = described.fields;
        fields.insert("req".into(), described.kind.into());
        fields.insert("ms".into(), activity::ms(took).into());
        fields.insert("reply".into(), reply.into());
        fields.insert("error".into(), error.into());
        if described.quiet {
            fields.insert("slow".into(), true.into());
        }
        self.record("request", fields);
    }

    fn record(&self, kind: &str, mut fields: serde_json::Map<String, serde_json::Value>) {
        fields.insert("conn".into(), self.id.into());
        fields.insert("peer".into(), self.peer.into());
        self.activity.record(kind, fields.into());
    }

    /// Write what was counted (`conn.stats`), if anything.
    fn flush(&mut self) {
        if let Some(serde_json::Value::Object(fields)) = self.stats.take() {
            self.record("conn.stats", fields);
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if self.opened.elapsed() >= self.stats_after {
            self.flush();
        }
    }
}

/// Handle a single client connection.
/// Starts as newline-delimited JSON request/response.
/// If the client sends an Attach request, switches to raw byte streaming.
/// After a Subscribe request, daemon events are pushed to the client as JSON
/// lines between responses.
async fn handle_connection(
    stream: UnixStream,
    state: Arc<Mutex<DaemonState>>,
    mut conn: Conn,
) -> Result<()> {
    let mut event_rx: Option<broadcast::Receiver<Event>> = None;
    let mut screen_watch: Option<ScreenWatch> = None;
    // Track connected clients for auto-shutdown
    let client_counter = state.lock().await.connected_clients.clone();
    client_counter.fetch_add(1, Ordering::Relaxed);
    let _guard = ClientGuard {
        counter: client_counter,
    };

    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    // Bytes, not a String: `read_until` keeps a partly read line when an
    // event cancels it (`read_line` would lose it).
    let mut line = Vec::new();

    loop {
        tokio::select! {
            result = buf_reader.read_until(b'\n', &mut line) => {
                if result? == 0 {
                    break; // client disconnected
                }

                let request: Request = match serde_json::from_slice(line.trim_ascii()) {
                    Ok(r) => r,
                    Err(e) => {
                        let resp = Response::Error {
                            message: format!("invalid request: {}", e),
                        };
                        // Not serde's message: it can quote the request.
                        let kind = serde_json::from_slice::<serde_json::Value>(line.trim_ascii())
                            .ok()
                            .and_then(|v| Some(activity::cut(v.get("type")?.as_str()?, 50)));
                        let mut fields = serde_json::Map::new();
                        fields.insert("req".into(), kind.into());
                        fields.insert("error".into(), format!("{:?}", e.classify()).into());
                        conn.record("request.invalid", fields);
                        write_response(&mut writer, &resp).await?;
                        line.clear();
                        continue;
                    }
                };
                let described = activity::describe(&request);
                let started = Instant::now();

                // Attach takes over the connection — handle it specially
                let response = if let Request::Attach { id, cols, rows } = request {
                    let attach_resources = {
                        let mut state_guard = state.lock().await;
                        state_guard.seen_by_user(&id, "viewer");
                        match state_guard.pty(&id) {
                            Some(pty) => {
                                // Before the replay: it is drawn at this size.
                                pty.resize(cols, rows);
                                let (replay, output_rx) = pty.attach_output();
                                Ok((output_rx, pty.catch_up(), replay, pty.master(), pty.viewers()))
                            }
                            None => Err(not_found(&id)),
                        }
                    };

                    match attach_resources {
                        Ok((output_rx, catch_up, replay, master, viewers)) => {
                            write_response(&mut writer, &Response::Attached).await?;
                            let buffered = buf_reader.buffer().to_vec();
                            let reader = buf_reader.into_inner();
                            let typed = handle_attach_session(
                                reader, writer, buffered, (replay, output_rx, catch_up), master, viewers,
                            )
                            .await;
                            // Written when it ends: `ms` is how long it lasted.
                            let mut fields = described.fields;
                            fields.insert("ms".into(), activity::ms_since(started).into());
                            fields.insert("wait".into(), true.into());
                            fields.insert("typed_bytes".into(), (*typed.as_ref().unwrap_or(&0)).into());
                            conn.record("attach", fields);
                            return typed.map(|_| ());
                        }
                        Err(message) => Response::Error { message },
                    }
                } else if let Request::Subscribe = request {
                    // Subscribe before replying: no event after the Ok is missed.
                    event_rx = Some(state.lock().await.event_tx.subscribe());
                    Response::Ok
                } else if let Request::WatchScreen { id, viewing } = request {
                    match id {
                        None => {
                            screen_watch = None;
                            Response::Ok
                        }
                        Some(id) => {
                            let mut state = state.lock().await;
                            if viewing {
                                state.seen_by_user(&id, "viewer");
                            }
                            match state.pty(&id) {
                                Some(pty) => {
                                    screen_watch = Some(ScreenWatch {
                                        changes: pty.screen_changes(),
                                        id,
                                        quiet_until: None,
                                        typing_until: None,
                                        _viewer: viewing.then(|| Viewer::of(pty.viewers())),
                                    });
                                    Response::Ok
                                }
                                None => Response::Error {
                                    message: not_found(&id),
                                },
                            }
                        }
                    }
                } else if let Request::Keys { id, data } = request {
                    let master = state.lock().await.pty(&id).map(Pty::master);
                    match master {
                        Some(master) => {
                            // Off the runtime: a PTY whose agent reads nothing blocks.
                            let written = tokio::task::spawn_blocking(move || {
                                write_pty(&master, data.as_bytes())
                            })
                            .await
                            .unwrap_or(false);
                            // What was typed shows at once, and the next
                            // changes soon after.
                            if let Some(watch) = screen_watch.as_mut().filter(|w| w.id == id) {
                                let now = tokio::time::Instant::now();
                                watch.typing_until = Some(now + TYPING_FOR);
                                watch.quiet_until = None;
                            }
                            if written {
                                Response::Ok
                            } else {
                                Response::Error {
                                    message: format!("could not type into '{id}'"),
                                }
                            }
                        }
                        None => Response::Error {
                            message: not_found(&id),
                        },
                    }
                } else if let Request::WaitInbox { agent_id } = request {
                    // Takes over the connection until messages are handed
                    // over (the log has the messages, not the wait).
                    return handle_wait_inbox(buf_reader, writer, &state, &agent_id).await;
                } else if let Request::WaitAnswer { agent_id, payload } = request {
                    // Takes over the connection until the request is over
                    // (the log has the request: `ask.open`, `ask.end`).
                    return handle_wait_answer(buf_reader, writer, &state, &agent_id, &payload).await;
                } else if let Request::WaitAgents {
                    members,
                    until,
                    timeout_secs,
                    from,
                } = request
                {
                    let from = from.as_deref();
                    let wait = handle_wait_agents(&state, &members, until, timeout_secs, from);
                    tokio::select! {
                        response = wait => response,
                        // Else a `tam wait` that was stopped would go on
                        // holding back its caller's reports.
                        () = hung_up(&mut buf_reader) => {
                            let gone = Response::Error {
                                message: "the client hung up".into(),
                            };
                            conn.answered(described, started.elapsed(), &gone);
                            return Ok(());
                        }
                    }
                } else {
                    dispatch(request, &state).await
                };
                // Before the reply: a client gone meanwhile (a `tam msg
                // --wait` interrupted) fails the write.
                conn.answered(described, started.elapsed(), &response);
                write_response(&mut writer, &response).await?;

                line.clear();

                if state.lock().await.shutdown {
                    break;
                }
            }
            event = next_event(&mut event_rx) => {
                match event {
                    Ok(event) => {
                        write_event(&mut writer, &event).await?;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(missed = n, conn = conn.id, "client lagging behind, events dropped");
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            update = next_screen_update(&mut screen_watch) => {
                match update {
                    Some(id) => write_event(&mut writer, &Event::ScreenUpdated { id }).await?,
                    // The agent is gone.
                    None => screen_watch = None,
                }
            }
        }
    }

    Ok(())
}

/// Until the client hangs up; never, once it sent its next request.
async fn hung_up(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) {
    if matches!(reader.fill_buf().await, Ok(sent) if !sent.is_empty()) {
        std::future::pending().await
    }
}

/// Bidirectional raw byte relay between a client and an agent's PTY. How
/// many bytes the client typed (for the log: never what).
async fn handle_attach_session(
    mut reader: tokio::net::unix::OwnedReadHalf,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    buffered: Vec<u8>,
    (replay, mut output_rx, catch_up): (Vec<u8>, broadcast::Receiver<Vec<u8>>, CatchUp),
    master: Arc<OwnedFd>,
    viewers: Arc<AtomicUsize>,
) -> Result<u64> {
    viewers.fetch_add(1, Ordering::Relaxed);
    // Bring the client's terminal to the agent's: history, screen, modes.
    writer.write_all(&replay).await?;

    // Forward any data buffered during the JSON handshake
    if !buffered.is_empty() {
        nix::unistd::write(&*master, &buffered)
            .map_err(|e| anyhow::anyhow!("PTY write error: {}", e))?;
    }

    let write_master = master.clone();

    // PTY output → client
    let output_task = async move {
        loop {
            let data = match output_rx.recv().await {
                Ok(data) => data,
                // Too slow: what it missed may have been drawn only once.
                Err(broadcast::error::RecvError::Lagged(_)) => catch_up.redraw(&mut output_rx),
                Err(broadcast::error::RecvError::Closed) => break,
            };
            if writer.write_all(&data).await.is_err() {
                break;
            }
        }
    };

    // Client input → PTY
    let typed = AtomicU64::new(buffered.len() as u64);
    let input_task = async {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if nix::unistd::write(&*write_master, &buf[..n]).is_err() {
                        break;
                    }
                    typed.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
    };

    tokio::select! {
        _ = output_task => {}
        _ = input_task => {}
    }

    viewers.fetch_sub(1, Ordering::Relaxed);
    Ok(typed.load(Ordering::Relaxed))
}

async fn write_response(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    response: &Response,
) -> Result<()> {
    let mut json = serde_json::to_string(response)?;
    json.push('\n');
    writer.write_all(json.as_bytes()).await?;
    Ok(())
}

async fn write_event(writer: &mut tokio::net::unix::OwnedWriteHalf, event: &Event) -> Result<()> {
    let mut json = serde_json::to_string(event)?;
    json.push('\n');
    writer.write_all(json.as_bytes()).await?;
    Ok(())
}

async fn dispatch(request: Request, state: &Arc<Mutex<DaemonState>>) -> Response {
    match request {
        Request::Spawn {
            provider,
            dir,
            id,
            args,
            resume_session,
            prompt,
            member,
        } => {
            handle_spawn(
                state,
                SpawnSpec {
                    provider,
                    dir,
                    id,
                    args,
                    resume_session,
                    prompt,
                    member,
                    from: None,
                    launch: crate::agent::Launch::default(),
                    prepared: None,
                },
            )
            .await
        }
        Request::List => handle_list(state).await,
        Request::Kill { id, from } => handle_kill(state, &id, from.as_deref()).await,
        Request::Attach { id, .. } => Response::Error {
            message: format!(
                "attach for '{}' should be handled by connection handler",
                id
            ),
        },
        Request::Scrollback {
            id,
            formatted,
            from,
        } => handle_scrollback(state, &id, formatted, from.as_deref()).await,
        Request::Resize { id, cols, rows } => handle_resize(state, &id, cols, rows).await,
        Request::HookEvent {
            agent_id,
            event,
            payload,
            env,
        } => {
            let granted = access::granted(state, &agent_id, &event, payload.as_ref()).await;
            if let Some(output) = granted {
                // It asks nobody: it goes on as if it had not asked.
                return Response::HookOutput { output };
            }
            let turn = handle_inbox_hook(state, &agent_id, &event, payload.as_ref()).await;
            let snapshot = turn.map(|turn| (turn.hold, turns::take(state, turn, env)));
            handle_answer_hook(state, &agent_id, &event, payload.as_ref()).await;
            let response = handle_hook_event(state, &agent_id, &event, payload.as_ref()).await;
            if let Some((hold, snapshot)) = snapshot {
                // Past `hold`, the snapshot goes on beside the agent.
                let _ = tokio::time::timeout(hold, snapshot).await;
            }
            response
        }
        Request::Shutdown => handle_shutdown(state).await,
        Request::CreateTask { name, members } => handle_create_task(state, &name, &members).await,
        Request::ListTasks => Response::Tasks {
            tasks: state.lock().await.ledger.tasks(),
        },
        Request::GetTask { name } => {
            let state = state.lock().await;
            match state.ledger.task(&name) {
                Some(task) => Response::Task {
                    task: Box::new(task),
                    runs: state.ledger.runs(&name),
                    notes: Vec::new(),
                },
                None => Response::Error {
                    message: format!("task '{}' not found", name),
                },
            }
        }
        Request::ResolveMember { target, dir, from } => {
            let state = state.lock().await;
            let caller = state.sender_member(from.as_deref());
            let found = match (target, dir) {
                (Some(target), _) => state.ledger.resolve_from(caller.as_deref(), &target),
                (None, Some(dir)) => state
                    .ledger
                    .member_at(&dir)
                    .ok_or_else(|| anyhow::anyhow!("no task member in {}", dir.display())),
                (None, None) => Err(anyhow::anyhow!("resolve_member needs a target or a dir")),
            };
            match found {
                Ok((task, member)) => {
                    let runs = state.ledger.runs_of(&member.id);
                    Response::Member {
                        task: Box::new(task),
                        member: Box::new(member),
                        runs,
                    }
                }
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        Request::DropTask {
            name,
            force,
            delete_branch,
            from,
        } => {
            let how = DropHow {
                force,
                delete_branch,
                by: state.lock().await.sender_member(from.as_deref()),
            };
            handle_drop(state, &name, &how).await
        }
        Request::Subscribe => Response::Error {
            message: "subscribe should be handled by connection handler".into(),
        },
        Request::Hello { protocol_version } => {
            if protocol_version == tam_proto::PROTOCOL_VERSION {
                Response::Hello {
                    protocol_version: tam_proto::PROTOCOL_VERSION,
                }
            } else {
                Response::Error {
                    message: format!(
                        "protocol version mismatch: client={}, daemon={}. Run 'tam shutdown' to restart the daemon.",
                        protocol_version,
                        tam_proto::PROTOCOL_VERSION,
                    ),
                }
            }
        }
        Request::RunAgent {
            member,
            provider,
            session,
            args,
            prompt,
            env,
            wrapper,
            from,
        } => {
            handle_run_agent(
                state,
                RunSpec {
                    member,
                    provider,
                    session,
                    args,
                    prompt,
                    from,
                    launch: crate::agent::Launch {
                        env,
                        wrapper,
                        member: None,
                    },
                },
            )
            .await
        }
        Request::Reconcile => {
            reconcile(state).await;
            Response::Tasks {
                tasks: state.lock().await.ledger.tasks(),
            }
        }
        Request::RepairMember { member, env } => handle_repair_member(state, &member, env).await,
        Request::AdoptWorktree {
            dir,
            name,
            join,
            from,
        } => handle_adopt_worktree(state, dir, name, join, from.as_deref()).await,
        Request::Screen { id, from } => match state.lock().await.pty(&id) {
            Some(pty) => Response::Screen {
                screen: pty.screen(from),
            },
            None => Response::Error {
                message: not_found(&id),
            },
        },
        Request::WatchScreen { .. } => Response::Error {
            message: "watch_screen should be handled by connection handler".into(),
        },
        Request::Keys { .. } => Response::Error {
            message: "keys should be handled by connection handler".into(),
        },
        Request::SendMessage { to, text, from } => {
            handle_send_message(state, &to, &text, from.as_deref()).await
        }
        Request::WaitInbox { .. } => Response::Error {
            message: "wait_inbox should be handled by connection handler".into(),
        },
        Request::WaitReply { id, timeout_secs } => {
            handle_wait_reply(state, &id, timeout_secs).await
        }
        Request::ListMessages { task } => {
            let state = state.lock().await;
            match task {
                // Not a task: a chat's, or those of a project's supervisor.
                Some(name) if state.ledger.task(&name).is_none() => {
                    match state.ledger.chat_or_supervisor(&name) {
                        Ok(chat) => Response::Messages {
                            messages: state.ledger.chat_messages(&chat.id),
                        },
                        Err(_) => Response::Error {
                            message: format!("task or chat '{}' not found", name),
                        },
                    }
                }
                task => Response::Messages {
                    messages: state.ledger.messages(task.as_deref()),
                },
            }
        }
        Request::GetOutcomes { members } => handle_get_outcomes(state, &members).await,
        Request::Seen { responses, from } => {
            seen::handle_seen(state, &responses, from.as_deref()).await
        }
        Request::WaitAgents { .. } => Response::Error {
            message: "wait_agents should be handled by connection handler".into(),
        },
        Request::CreateMembers {
            task,
            members,
            source,
            join,
            env,
            from,
            project,
            starts,
        } => {
            let new = NewMembers {
                task,
                members,
                source,
                join,
                from,
                project,
                starts,
            };
            handle_create_members(state, new, env).await
        }
        Request::ListTurns { member } => turns::handle_list(state, &member).await,
        Request::GetBrief { task } => handle_get_brief(state, &task).await,
        Request::SetBrief { task, brief } => handle_set_brief(state, &task, brief).await,
        Request::MergeTasks {
            into,
            from,
            name,
            by,
        } => handle_merge_tasks(state, &into, &from, name.as_deref(), by.as_deref()).await,
        Request::SplitMember { member, name, by } => {
            handle_split_member(state, &member, name.as_deref(), by.as_deref()).await
        }
        Request::WaitAnswer { .. } => Response::Error {
            message: "wait_answer should be handled by connection handler".into(),
        },
        Request::Answer {
            agent,
            ask,
            answer,
            from,
        } => handle_answer(state, &agent, &ask, answer, from.as_deref()).await,
        Request::CreateChat {
            dir,
            name,
            session,
            provider,
            project,
            from,
        } => {
            let new = NewChat {
                dir,
                name,
                session,
                provider: provider.unwrap_or_else(tam_proto::default_provider),
                project,
                from,
            };
            handle_create_chat(state, new).await
        }
        Request::ListChats => Response::Chats {
            chats: state.lock().await.ledger.chats(),
        },
        Request::GetChat { chat } => {
            let state = state.lock().await;
            match state.ledger.resolve_chat(&chat) {
                Ok(chat) => Response::Chat {
                    runs: state.ledger.runs_of(&chat.id),
                    chat: Box::new(chat),
                },
                Err(e) => Response::Error {
                    message: format!("{e:#}"),
                },
            }
        }
        Request::RenameChat { chat, name } => {
            handle_change_chat(state, &chat, |ledger, id| {
                ledger.rename_chat(id, name.as_deref())
            })
            .await
        }
        Request::KeepChat { chat, keep } => {
            handle_change_chat(state, &chat, |ledger, id| ledger.keep_chat(id, keep)).await
        }
        Request::CloseChat { chat, from } => handle_close_chat(state, &chat, from.as_deref()).await,
        Request::ChatHistory { dir, provider } => handle_chat_history(state, provider, dir).await,
        Request::ResolveTarget { target, from } => {
            handle_resolve_target(state, &target, from.as_deref()).await
        }
        Request::OpenShell {
            on,
            env,
            wrapper,
            project,
            from,
        } => {
            let launch = crate::agent::Launch {
                env,
                wrapper,
                member: None,
            };
            let project = (project.as_deref(), from.as_deref());
            handle_open_shell(state, on, launch, project).await
        }
        Request::ListShells => {
            let mut state = state.lock().await;
            state.reap_shells();
            Response::Shells {
                shells: state.shells_in_order(),
            }
        }
        Request::CloseShell { id } => handle_close_shell(state, &id).await,
        Request::RenameShell { id, name } => handle_rename_shell(state, &id, name.as_deref()).await,
        Request::Snooze { target, until } => snooze::handle_snooze(state, &target, until).await,
        Request::Wake { target } => snooze::handle_wake(state, &target).await,
        Request::ListProjects => Response::Projects {
            projects: state.lock().await.ledger.projects(),
        },
        Request::CreateProject {
            name,
            supervisor,
            from,
        } => projects::handle_create(state, &name, supervisor, from.as_deref()).await,
        Request::ChangeProject {
            project,
            changes,
            from,
        } => projects::handle_change(state, &project, &changes, from.as_deref()).await,
        Request::PlaceInProject {
            project,
            entries,
            from,
        } => projects::handle_place(state, project.as_deref(), &entries, from.as_deref()).await,
        Request::CloseProject { project, from } => {
            projects::handle_close(state, &project, from.as_deref()).await
        }
    }
}

/// The error for an id that is no running agent's or open shell's.
fn not_found(id: &str) -> String {
    match shell::is_shell_id(id) {
        true => format!("shell '{id}' not found"),
        false => format!("agent '{id}' not found"),
    }
}

struct SpawnSpec {
    provider: String,
    dir: PathBuf,
    id: Option<String>,
    args: Vec<String>,
    resume_session: Option<String>,
    prompt: Option<String>,
    member: Option<String>,
    /// The caller's agent id (`RunAgent`).
    from: Option<String>,
    /// The client's environment (`RunAgent`); never kept.
    launch: crate::agent::Launch,
    /// The start prepared in `dir` (`RunAgent`), else prepared here.
    prepared: Option<provider::Prepared>,
}

async fn handle_spawn(state: &Arc<Mutex<DaemonState>>, spec: SpawnSpec) -> Response {
    let SpawnSpec {
        provider,
        dir,
        id,
        args,
        resume_session,
        prompt,
        member,
        from,
        mut launch,
        prepared,
    } = spec;
    if from.is_some() {
        supervisor::read_agent_limit(state).await;
    }
    // Before the lock: it reads and writes files. A member's directory is
    // checked again under it.
    let prepared = match prepared {
        Some(prepared) => prepared,
        None => {
            let dir = match &member {
                Some(member) if dir.as_os_str().is_empty() => {
                    let state = state.lock().await;
                    let owner = state.ledger.owner(member);
                    owner.map(|o| o.dir().to_path_buf()).unwrap_or_default()
                }
                _ => dir.clone(),
            };
            let agents = crate::skill::agents_dir(state.lock().await.ledger.path());
            provider::Prepared::new(&provider, &dir, resume_session.as_deref(), &agents)
        }
    };
    let rules = match &member {
        Some(member) => access::rules(state, member).await,
        None => Vec::new(),
    };
    let mut state = state.lock().await;

    // A member's agent runs in its worktree, under the member id; a chat's
    // in its repository's main checkout, under the chat id.
    let (id, dir) = match &member {
        Some(member) => {
            let Some(owner) = state.ledger.owner(member) else {
                return Response::Error {
                    message: format!("task member or chat '{}' not found", member),
                };
            };
            if id.as_ref().is_some_and(|id| id != member) {
                return Response::Error {
                    message: format!("the agent of '{}' runs under its id", member),
                };
            }
            if !dir.as_os_str().is_empty() && dir != owner.dir() {
                return Response::Error {
                    message: format!(
                        "'{}' runs in {}, not {}",
                        member,
                        owner.dir().display(),
                        dir.display()
                    ),
                };
            }
            if let Owner::Member(task, _) = &owner {
                if state.dropping.contains(&task.name) {
                    return Response::Error {
                        message: format!("task '{}' is being dropped", task.name),
                    };
                }
                launch.member = Some(member.clone());
            }
            if state.agents.contains_key(member) {
                return Response::Error {
                    message: format!("'{}' already has a running agent", owner.label()),
                };
            }
            (Some(member.clone()), owner.dir().to_path_buf())
        }
        None => (id, dir),
    };

    let id = id.unwrap_or_else(|| {
        let id = format!("agent-{}", state.next_id);
        state.next_id += 1;
        id
    });

    if state.agents.contains_key(&id) || state.shells.contains_key(&id) {
        return Response::Error {
            message: format!("agent '{}' already exists", id),
        };
    }

    let socket_path = state.socket_path.to_string_lossy().to_string();
    let env_vars = [
        ("TAM_AGENT_ID", id.as_str()),
        ("TAM_SOCKET", socket_path.as_str()),
    ];

    if from.is_some() {
        // The agent that supervises a project does not count in its limit.
        let project = member.as_deref().and_then(|m| {
            let project = state.ledger.project_of(m)?;
            (project.supervisor != m).then_some(project.id)
        });
        if let Some(message) = project.and_then(|project| state.no_room(&project, 1)) {
            return Response::Error { message };
        }
    }

    // A member's task directory is there for any agent; Claude and pi
    // agents are also told what they may reach (see `daemon/access.rs`).
    let access = member
        .as_deref()
        .map(|member| TaskAccess {
            rules,
            ..state.access(member)
        })
        .filter(|_| provider::grants_access(&provider));
    let rules = access.as_ref().map(|access| access.rules.clone());
    let rules = rules.unwrap_or_default();
    let resolved = Arc::from(prepared.provider(access));
    let started = Instant::now();
    let spawned = Agent::spawn(
        resolved,
        &dir,
        &args,
        resume_session.as_deref(),
        prompt.as_deref(),
        &env_vars,
        &launch,
    );
    state.activity.record(
        "agent.spawn",
        json!({
            "id": id,
            "task": member.as_deref().and_then(|m| state.ledger.member_task(m)),
            "provider": provider,
            "dir": dir,
            "resume": resume_session.is_some(),
            "args": args.len(),
            "prompt_len": prompt.as_ref().map(|p| p.chars().count()),
            "wrapper": !launch.wrapper.is_empty(),
            "ms": activity::ms_since(started),
            "error": spawned.as_ref().err().map(|e| activity::cut(&format!("{e:#}"), 500)),
        }),
    );
    match spawned {
        Ok(mut agent) => {
            info!(id = %id, provider = %provider, dir = %dir.display(), "spawned agent");
            let by = state.sender_member(from.as_deref());
            agent.set_owner(member.clone());
            agent.set_rules(rules);
            agent.set_hold(state.background_hold);
            agent.set_prompt_given(prompt.is_some() && by.is_some());
            state.agents.insert(id.clone(), agent);
            if let Some(member) = &member {
                state.agent_started(member, prompt.is_some(), by.as_deref());
            }
            let info = state.agent_info(&id).expect("agent just inserted");
            state.broadcast(Event::AgentSpawned {
                id: id.clone(),
                info,
            });
            if let Some(member) = member {
                match state.ledger.run_started(&member, &provider, resume_session) {
                    Ok(owner) => state.broadcast(owner.updated()),
                    Err(e) => error!(member = %member, "failed to record run start: {e:#}"),
                }
            }
            Response::Spawned { id }
        }
        Err(e) => Response::Error {
            message: format!("failed to spawn agent: {}", e),
        },
    }
}

struct RunSpec {
    member: String,
    provider: Option<String>,
    session: SessionChoice,
    args: Vec<String>,
    prompt: Option<String>,
    /// The caller's agent id.
    from: Option<String>,
    /// The client's environment; never kept.
    launch: crate::agent::Launch,
}

/// Start a member's (or a chat's) agent, in its current session unless told
/// otherwise.
async fn handle_run_agent(state: &Arc<Mutex<DaemonState>>, spec: RunSpec) -> Response {
    let RunSpec {
        member,
        provider,
        session,
        args,
        prompt,
        from,
        launch,
    } = spec;

    let (label, dir, chat, provider, current) = {
        let state = state.lock().await;
        let Some(owner) = state.ledger.owner(&member) else {
            return Response::Error {
                message: format!("task member or chat '{}' not found", member),
            };
        };
        let label = owner.label();
        let dir = owner.dir().to_path_buf();
        let chat = match &owner {
            Owner::Chat(chat) => Some(chat.provider.clone()),
            Owner::Member(..) => None,
        };
        // Before looking for the session: it would not be resumed anyway.
        if state.agents.contains_key(&member) {
            return Response::Error {
                message: format!("'{}' already has a running agent", label),
            };
        }
        // The agent the client asks for, whatever the member's earlier runs
        // were: a chat's own when it names none (its session, title and
        // history are that agent's), Claude's otherwise.
        let provider = provider
            .or(chat.clone())
            .unwrap_or_else(tam_proto::default_provider);
        let current = state.ledger.current_session(&member, &provider);
        (label, dir, chat.is_some(), provider, current)
    };

    let agent = provider::resolve(&provider);
    let resume_session = match &session {
        SessionChoice::New => None,
        SessionChoice::Id(id) => {
            if !agent.can_resume() {
                return Response::Error {
                    message: format!("agent '{}' cannot resume a session", provider),
                };
            }
            Some(id.clone())
        }
        // Agents that report no sessions have no current one: tam would
        // resume the one it started them in, not the one they ended in.
        SessionChoice::Current => current.filter(|_| agent.reports_sessions()),
    };
    // Outside the lock: it reads the provider's files (and writes pi's
    // extension, or tam's skill for Claude).
    let agents = crate::skill::agents_dir(state.lock().await.ledger.path());
    let prepared = provider::Prepared::new(&provider, &dir, resume_session.as_deref(), &agents);
    if let (SessionChoice::Current, Some(id)) = (&session, &resume_session) {
        if !prepared.session_exists(&dir, id) {
            let hint = if chat {
                ""
            } else {
                " (R in the TUI, tam run --new-session)"
            };
            return Response::Error {
                message: format!(
                    "the {} session of '{}' ({}) can no longer be resumed: start a new one{}",
                    provider, label, id, hint
                ),
            };
        }
    }

    // The spawn checks the member again (e.g. no agent started meanwhile).
    let response = handle_spawn(
        state,
        SpawnSpec {
            provider,
            dir: PathBuf::new(),
            id: None,
            args,
            resume_session: resume_session.clone(),
            prompt,
            member: Some(member),
            from,
            launch,
            prepared: Some(prepared),
        },
    )
    .await;
    match response {
        Response::Spawned { id } => Response::Running {
            held: state.lock().await.holds_reports(&id),
            id,
            resumed: resume_session,
        },
        other => other,
    }
}

async fn handle_list(state: &Arc<Mutex<DaemonState>>) -> Response {
    let mut state = state.lock().await;

    // Remove exited agents — exit is an event, not a state
    state.reap_exited();

    // Use cached context values — background monitor refreshes every 10s
    let agents = state
        .agents
        .keys()
        .filter_map(|id| state.agent_info(id))
        .collect();

    Response::Agents { agents }
}

async fn handle_kill(state: &Arc<Mutex<DaemonState>>, id: &str, from: Option<&str>) -> Response {
    let mut state = state.lock().await;
    if state.shells.contains_key(id) {
        return Response::Error {
            message: format!("'{id}' is a shell, not an agent: close it (CloseShell)"),
        };
    }

    match state.agents.remove(id) {
        Some(agent) => {
            info!(id = %id, "killing agent");
            let by = state.sender_member(from);
            state.agent_gone(id, &agent, Gone::Stopped(by.as_deref()));
            // Kill process in background — don't block the lock
            tokio::task::spawn_blocking(move || {
                agent.kill_and_drop();
            });
            Response::Ok
        }
        None => Response::Error {
            message: format!("agent '{}' not found", id),
        },
    }
}

async fn handle_scrollback(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    formatted: bool,
    from: Option<&str>,
) -> Response {
    let state = state.lock().await;
    if let Some(message) = from.and_then(|from| state.refuse_reading(from, id)) {
        return Response::Error { message };
    }
    match state.pty(id) {
        Some(pty) if formatted => Response::Scrollback {
            data: pty.formatted(),
            formatted,
        },
        Some(pty) => Response::Scrollback {
            data: pty.text(),
            formatted,
        },
        None => Response::Error {
            message: not_found(id),
        },
    }
}

async fn handle_resize(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    cols: u16,
    rows: u16,
) -> Response {
    let state = state.lock().await;
    match state.pty(id) {
        Some(pty) => {
            pty.resize(cols, rows);
            Response::Ok
        }
        None => Response::Error {
            message: not_found(id),
        },
    }
}

async fn handle_hook_event(
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
    event: &str,
    payload: Option<&serde_json::Value>,
) -> Response {
    let mut state = state.lock().await;

    let Some(agent) = state.agents.get_mut(agent_id) else {
        return Response::Error {
            message: format!("agent '{}' not found", agent_id),
        };
    };
    let before = agent.info(agent_id).detail;
    let was = agent.current_state();
    let context_before = agent.context_percent();
    let was_with_supervisor = state.with_supervisor(agent_id);
    let agent = state.agents.get_mut(agent_id).expect("found above");
    let Some(result) = agent.handle_hook_event(event, payload) else {
        return Response::Error {
            message: format!("unknown hook event '{}' for agent '{}'", event, agent_id),
        };
    };
    info!(id = %agent_id, event = %event, result = ?result, "hook event");
    // Out of a wait on the user (a permission, a question): answered.
    let answered = autoclean::waits_on_user(was) && agent.current_state() != was;
    let detail = agent.info(agent_id).detail;
    let need = snooze::newly_needs(
        result,
        was,
        before.pending.as_ref(),
        detail.pending.as_ref(),
    );

    // Reported with the hook (pi's), not read by the context monitor.
    let context = agent
        .context_percent()
        .filter(|_| agent.context_percent() != context_before);
    let session = agent
        .owner()
        .zip(agent.resumable_session())
        .map(|(member, session)| (member.to_string(), session.to_string()));
    // First: whom it waits for now depends on it.
    state.report_hook(agent_id, event, payload, need);
    let with_supervisor = state.with_supervisor(agent_id);
    if detail != before || with_supervisor != was_with_supervisor {
        if let Some(info) = state.agent_info(agent_id) {
            state.broadcast(Event::AgentUpdated {
                id: agent_id.to_string(),
                info,
            });
        }
    }
    if let Some(context_percent) = context {
        state.broadcast(Event::ContextUpdate {
            id: agent_id.to_string(),
            context_percent,
        });
    }
    if let Some((member, session_id)) = session {
        state.record_hook_session(&member, &session_id);
    }
    if answered {
        state.user_answered(agent_id);
    }
    if let Some(need) = need {
        state.needs(agent_id, need);
    }
    let answer = state.take_answer_note(agent_id, event, payload);
    let length = answer
        .as_deref()
        .map_or(0, |note| project::length(note) + 2);
    let room = project::MAX_CONTEXT.saturating_sub(length);
    let changes = state.take_peer_note(agent_id, event, payload, room);
    let notes: Vec<String> = [answer, changes].into_iter().flatten().collect();
    if !notes.is_empty() {
        return Response::HookContext {
            context: notes.join("\n\n"),
        };
    }
    // Whenever a session starts (resumed, cleared, compacted too): what its
    // task is now, and its peers.
    if event == "SessionStart" {
        let owner = state.agents.get(agent_id).and_then(Agent::owner);
        if let Some(context) = owner.and_then(|owner| state.session_note(owner)) {
            return Response::HookContext { context };
        }
    }
    Response::Ok
}

async fn handle_shutdown(state: &Arc<Mutex<DaemonState>>) -> Response {
    let mut state = state.lock().await;

    // Remove all agents and shells, and stop them in background
    let agents: Vec<_> = state.agents.drain().collect();
    for (id, agent) in &agents {
        state.agent_gone(id, agent, Gone::Shutdown);
    }
    let agents: Vec<_> = agents.into_iter().map(|(_, agent)| agent).collect();
    let shells: Vec<_> = state.shells.drain().collect();
    let shells: Vec<_> = shells
        .into_iter()
        .map(|(id, shell)| {
            state.broadcast(Event::ShellClosed { id });
            shell
        })
        .collect();
    state.shutdown = true;
    state.shutdown_reason = "requested";

    if !agents.is_empty() || !shells.is_empty() {
        tokio::task::spawn_blocking(move || stop_all(agents, shells));
    }

    info!("shutdown requested");
    Response::Ok
}

async fn handle_create_task(
    state: &Arc<Mutex<DaemonState>>,
    name: &str,
    members: &[NewMember],
) -> Response {
    // Created with its worktrees' health known (git runs before the lock).
    let observed = observe(members.iter().map(Recorded::from).collect()).await;
    let mut state = state.lock().await;
    match state.ledger.create_task(name, members) {
        Ok(task) => {
            let task = state.observe_new(task, observed);
            for m in &task.members {
                info!(task = %name, member = %m.id, dir = %m.dir.display(), "task member added");
            }
            info!(task = %name, "task created");
            state.broadcast(Event::TaskCreated { task: task.clone() });
            Response::Task {
                task: Box::new(task),
                runs: Vec::new(),
                notes: Vec::new(),
            }
        }
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

/// How a drop is to go (`Request::DropTask`).
struct DropHow {
    force: bool,
    delete_branch: bool,
    /// The member or chat whose agent asks for it (`None`: the user).
    by: Option<String>,
}

/// Drop a task: check its members' worktrees, stop their agents, remove the
/// worktrees (and branches), then forget the task. Git runs and the agents
/// are waited for without holding the state lock; the task is claimed
/// meanwhile so no agent starts in it.
///
/// Refuses (changing nothing) when the drop would lose work and `force` is
/// unset. The task leaves the ledger only once its worktrees are gone: if git
/// cannot remove one, the agents are stopped but the task kept.
async fn handle_drop_task(state: &Arc<Mutex<DaemonState>>, name: &str, how: &DropHow) -> Response {
    let dirs = {
        let mut state = state.lock().await;
        let Some(task) = state.ledger.task(name) else {
            return Response::Error {
                message: format!("task '{}' not found", name),
            };
        };
        let refused = how
            .by
            .as_deref()
            .and_then(|by| state.may_not_drop(by, name, how.force));
        if let Some(message) = refused {
            return Response::Error { message };
        }
        let dirs: Vec<PathBuf> = task.members.iter().map(|m| m.dir.clone()).collect();
        if !state.dropping.insert(name.to_string()) {
            return Response::Error {
                message: format!("task '{}' is already being dropped", name),
            };
        }
        dirs
    };

    let (worktrees, activity) = {
        let state = state.lock().await;
        (state.worktrees.clone(), state.activity.clone())
    };
    let mut phases = activity::Phases::start();
    let held = worktrees.lock().await;
    phases.mark("lock_wait");
    let removal = stop_and_remove(state, name, dirs, how, &mut phases).await;
    drop(held);
    activity.record(
        "drop.steps",
        json!({ "task": name, "ok": removal.is_ok(), "steps_ms": phases.steps() }),
    );

    let mut state = state.lock().await;
    state.dropping.remove(name);
    let mut removal = match removal {
        Ok(removal) => removal,
        Err(response) => return response,
    };
    let members = state.ledger.member_ids(name);
    let project = state.ledger.task(name).and_then(|t| t.project);
    let by = how.by.as_deref();
    let who = state.who(by);
    let farewells = state.farewells(&members, by, &who);
    if let Err(e) = state.ledger.drop_task(name, removal.deleted) {
        return Response::Error {
            message: format!("cannot record the drop of '{name}': {e:#}; drop it again to finish"),
        };
    }
    let told = state.report_dropped(&members, by, farewells);
    if let Some(project) = project {
        state.dropped_from(&project, &told, by, &format!("{who} dropped task {name}."));
    }
    removal.warnings.extend(state.retire_task_dir(name));
    for warning in &removal.warnings {
        warn!(task = %name, "{warning}");
    }
    info!(task = %name, "task dropped");
    state.broadcast(Event::TaskDropped { name: name.into() });
    let turns = state.turns.forget(&members);
    drop(state);
    turns::remove(turns).await;
    Response::Dropped {
        warnings: removal.warnings,
    }
}

/// The work of a drop before the ledger: check the worktrees (`Err` with
/// `DropRefused` if work would be lost), stop the task's agents and wait for
/// them, check again (the agent may have written until it stopped), remove
/// the worktrees.
async fn stop_and_remove(
    state: &Arc<Mutex<DaemonState>>,
    name: &str,
    dirs: Vec<PathBuf>,
    how: &DropHow,
    phases: &mut activity::Phases,
) -> Result<Removal, Response> {
    let (force, delete_branch) = (how.force, how.delete_branch);
    let check = |dirs: Vec<PathBuf>| {
        blocking(move || dirs.into_iter().map(worktrees::check).collect::<Vec<_>>())
    };
    let mut checked = check(dirs.clone()).await?;
    phases.mark("check");
    if !force {
        refuse_lossy_drop(&checked, delete_branch)?;
    }

    let (members, agents, shells) = {
        let mut state = state.lock().await;
        let members = state.ledger.member_ids(name);
        let agents = state.take_task_agents(name, how.by.as_deref());
        let shells = state.take_shells_of(&members);
        (members, agents, shells)
    };
    let stopped = Stopped::of(&agents, &shells);
    if stopped.any() || !scope::of_members(&members).is_empty() {
        info!(
            task = %name,
            agents = agents.len(),
            shells = shells.len(),
            "stopping the agents and closing the shells of dropped task"
        );
        // Gone before the worktrees are removed.
        blocking(move || end_all(agents, shells, &members)).await?;
        phases.mark("stop");
        if !force {
            checked = check(dirs).await?;
            phases.mark("check");
            refuse_lossy_drop(&checked, delete_branch)?;
        }
    }

    let removed = blocking(move || worktrees::remove_all(&checked, delete_branch)).await?;
    phases.mark("remove");
    removed.map_err(|e| Response::Error {
        message: format!("Task '{name}' kept{}: {e}", stopped.note()),
    })
}

/// `DropTask`: a task, or one member of a task (`<task>/<member>`, a member
/// id). A task's last member takes the task with it.
async fn handle_drop(state: &Arc<Mutex<DaemonState>>, name: &str, how: &DropHow) -> Response {
    let target = {
        let state = state.lock().await;
        if state.ledger.task(name).is_some() {
            None
        } else {
            // Not `resolve_from`: no short name reaches a peer from here.
            match state.ledger.resolve(name) {
                Ok((task, member)) => Some((task, member)),
                Err(e) => {
                    return Response::Error {
                        message: format!("{e:#}"),
                    }
                }
            }
        }
    };
    match target {
        None => handle_drop_task(state, name, how).await,
        Some((task, member)) if task.members.len() > 1 => {
            handle_drop_member(state, &task, member, how).await
        }
        Some((task, _)) => drop_with_last_member(state, name, &task.name, how).await,
    }
}

/// Drop the task whose last member is `member`, saying so.
async fn drop_with_last_member(
    state: &Arc<Mutex<DaemonState>>,
    member: &str,
    task: &str,
    how: &DropHow,
) -> Response {
    match handle_drop_task(state, task, how).await {
        Response::Dropped { mut warnings } => {
            warnings.push(format!(
                "'{member}' was the last member of task '{task}': the task is dropped"
            ));
            Response::Dropped { warnings }
        }
        other => other,
    }
}

/// Drop one member of a task that has others, as `handle_drop_task` drops
/// all of a task's: check its worktree, stop its agent and wait for it,
/// check again, remove the worktree (and branch), then forget the member.
/// The task is claimed meanwhile: no agent starts in it, no member joins it.
async fn handle_drop_member(
    state: &Arc<Mutex<DaemonState>>,
    task: &TaskInfo,
    member: tam_proto::MemberInfo,
    how: &DropHow,
) -> Response {
    let label = task.member_label(&member);
    let is_last = {
        let mut guard = state.lock().await;
        let refused = how
            .by
            .as_deref()
            .and_then(|by| guard.may_not_drop(by, &task.name, how.force));
        if let Some(message) = refused {
            return Response::Error { message };
        }
        if !guard.dropping.insert(task.name.clone()) {
            return Response::Error {
                message: format!("task '{}' is already being dropped", task.name),
            };
        }
        // Again, under the claim: another drop may have taken the other
        // members since.
        let is_last = match guard.ledger.member(&member.id) {
            // A merge or split may have moved it since.
            Some((now, _)) if now.name == task.name => now.members.len() < 2,
            _ => {
                guard.dropping.remove(&task.name);
                return Response::Error {
                    message: format!("'{label}' is no longer a member of task '{}'", task.name),
                };
            }
        };
        if is_last {
            guard.dropping.remove(&task.name);
        }
        is_last
    };
    if is_last {
        return drop_with_last_member(state, &label, &task.name, how).await;
    }
    let (worktrees, activity) = {
        let state = state.lock().await;
        (state.worktrees.clone(), state.activity.clone())
    };
    let mut phases = activity::Phases::start();
    let held = worktrees.lock().await;
    phases.mark("lock_wait");
    let removal = stop_and_remove_member(state, &label, &member, how, &mut phases).await;
    drop(held);
    activity.record(
        "drop.steps",
        json!({
            "task": task.name,
            "member": member.id,
            "ok": removal.is_ok(),
            "steps_ms": phases.steps(),
        }),
    );

    let mut state = state.lock().await;
    state.dropping.remove(&task.name);
    let removal = match removal {
        Ok(removal) => removal,
        Err(response) => return response,
    };
    let dropped = std::slice::from_ref(&member.id);
    let by = how.by.as_deref();
    let who = state.who(by);
    let farewells = state.farewells(dropped, by, &who);
    let info = match state.ledger.drop_member(&member.id) {
        Ok(info) => info,
        Err(e) => {
            return Response::Error {
                message: format!(
                    "cannot record the drop of '{label}': {e:#}; drop it again to finish"
                ),
            }
        }
    };
    let told = state.report_dropped(dropped, by, farewells);
    if let Some(project) = &info.project {
        state.dropped_from(project, &told, by, &format!("{who} dropped {label}."));
    }
    for warning in &removal.warnings {
        warn!(member = %member.id, "{warning}");
    }
    info!(task = %task.name, member = %member.id, "member dropped");
    state.broadcast(Event::TaskUpdated { task: info });
    let turns = state.turns.forget(dropped);
    drop(state);
    turns::remove(turns).await;
    Response::Dropped {
        warnings: removal.warnings,
    }
}

/// [`stop_and_remove`] for one member: check its worktree (`Err` with
/// `DropRefused` if work would be lost), stop its agent and wait for it,
/// check again, remove the worktree.
async fn stop_and_remove_member(
    state: &Arc<Mutex<DaemonState>>,
    label: &str,
    member: &tam_proto::MemberInfo,
    how: &DropHow,
    phases: &mut activity::Phases,
) -> Result<Removal, Response> {
    let (force, delete_branch) = (how.force, how.delete_branch);
    let check = |dir: PathBuf| blocking(move || vec![worktrees::check(dir)]);
    let mut checked = check(member.dir.clone()).await?;
    phases.mark("check");
    if !force {
        refuse_lossy_drop(&checked, delete_branch)?;
    }
    let (agents, shells) = {
        let mut state = state.lock().await;
        let agent = state.take_member_agent(&member.id, how.by.as_deref());
        let shells = state.take_shells_of(std::slice::from_ref(&member.id));
        (Vec::from_iter(agent), shells)
    };
    let stopped = Stopped::of(&agents, &shells);
    let members = vec![member.id.clone()];
    if stopped.any() || !scope::of_members(&members).is_empty() {
        info!(
            member = %member.id,
            shells = shells.len(),
            "stopping the agent and closing the shells of dropped member"
        );
        // Gone before the worktree is removed.
        blocking(move || end_all(agents, shells, &members)).await?;
        phases.mark("stop");
        if !force {
            checked = check(member.dir.clone()).await?;
            phases.mark("check");
            refuse_lossy_drop(&checked, delete_branch)?;
        }
    }
    let label = label.to_string();
    let removed = blocking(move || worktrees::remove_all(&checked, delete_branch)).await?;
    phases.mark("remove");
    removed.map_err(|e| Response::Error {
        message: format!("'{label}' kept{}: {e}", stopped.note()),
    })
}

/// What a drop stopped before removing worktrees, for its error.
#[derive(Clone, Copy)]
struct Stopped {
    agents: bool,
    shells: bool,
}

impl Stopped {
    fn of(agents: &[Agent], shells: &[Shell]) -> Self {
        Self {
            agents: !agents.is_empty(),
            shells: !shells.is_empty(),
        }
    }

    fn any(self) -> bool {
        self.agents || self.shells
    }

    fn note(self) -> &'static str {
        match (self.agents, self.shells) {
            (false, false) => "",
            (true, false) => " (its agent was stopped)",
            (false, true) => " (its shells were closed)",
            (true, true) => " (its agent was stopped, its shells closed)",
        }
    }
}

/// [`stop_all`], then end what agents and shells of `members`, these or
/// earlier ones, left running (see [`scope`]). Blocking, as it is.
fn end_all(agents: Vec<Agent>, shells: Vec<Shell>, members: &[String]) {
    stop_all(agents, shells);
    let left = scope::kill_left(members);
    if left > 0 {
        info!(scopes = left, "killed what dropped members left running");
    }
}

/// Stop agents and close shells, all at once, and wait for them.
/// Blocking: off the async runtime, outside the state lock.
fn stop_all(agents: Vec<Agent>, shells: Vec<Shell>) {
    std::thread::scope(|scope| {
        for agent in agents {
            scope.spawn(move || agent.kill_and_drop());
        }
        for shell in shells {
            scope.spawn(move || shell.close());
        }
    });
}

impl DaemonState {
    /// Take a member's (or chat's) agent out of the table, for a drop by
    /// `by` or to close the chat, telling clients and recording the end of
    /// its run. The caller kills it.
    fn take_member_agent(&mut self, member: &str, by: Option<&str>) -> Option<Agent> {
        // A member's agent runs under the member id, a chat's under its id.
        let agent = self.agents.remove(member)?;
        self.agent_gone(member, &agent, Gone::Stopped(by));
        Some(agent)
    }
}

/// Refuse a drop that would lose work, or whose worktree cannot be checked.
fn refuse_lossy_drop(checked: &[Checked], delete_branch: bool) -> Result<(), Response> {
    let reports: Vec<_> = checked
        .iter()
        .filter_map(|c| c.report(delete_branch))
        .collect();
    if reports.is_empty() {
        Ok(())
    } else {
        Err(Response::DropRefused { worktrees: reports })
    }
}

/// Run blocking work (git, waiting for a process) off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Response> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Response::Error {
            message: format!("drop failed: {e}"),
        })
}

// ---------------------------------------------------------------------------
// Reconciliation with git, and the actions on members' worktrees
// ---------------------------------------------------------------------------

/// Check the members' worktrees against git on start, then every `every`.
async fn reconcile_loop(state: Arc<Mutex<DaemonState>>, every: Duration) {
    let mut interval = tokio::time::interval(every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if state.lock().await.shutdown {
            break;
        }
        reconcile(&state).await;
    }
}

/// Check every member's worktree against git and record its health,
/// pushing `TaskUpdated` for each task where it changed. Observes only:
/// nothing is created, removed, or written to the ledger file.
async fn reconcile(state: &Arc<Mutex<DaemonState>>) {
    let (worktrees, activity) = {
        let state = state.lock().await;
        (state.worktrees.clone(), state.activity.clone())
    };
    let mut phases = activity::Phases::start();
    let _held = worktrees.lock().await;
    phases.mark("lock_wait");
    let (ids, recorded): (Vec<String>, Vec<Recorded>) =
        state.lock().await.recorded_worktrees().into_iter().unzip();
    let members = ids.len();
    let observed = observe(recorded).await;
    phases.mark("git");
    state
        .lock()
        .await
        .record_health(ids.into_iter().zip(observed));
    // Every 10 s: only when slow (a change is `member.health`).
    if phases.total_ms() >= RECONCILE_SLOW_MS {
        activity.record(
            "reconcile.slow",
            json!({ "members": members, "ms": phases.total_ms(), "steps_ms": phases.steps() }),
        );
    }
}

/// A reconcile pass that took this long is logged.
const RECONCILE_SLOW_MS: f64 = 1000.0;

/// [`worktrees::observe`], off the async runtime.
async fn observe(recorded: Vec<Recorded>) -> Vec<Observation> {
    run_git(move || Ok(worktrees::observe(&recorded)))
        .await
        .unwrap_or_else(|e| {
            error!("cannot check worktrees: {e:#}");
            Vec::new()
        })
}

/// Run git work off the async runtime.
async fn run_git<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow::anyhow!("git work failed: {e}"))?
}

impl From<&NewMember> for Recorded {
    fn from(m: &NewMember) -> Self {
        Recorded {
            dir: m.dir.clone(),
            branch: m.branch.clone(),
            repo: Some(m.repo_root.clone()),
        }
    }
}

impl DaemonState {
    /// The worktrees of the members of tasks not being dropped, with their
    /// member ids.
    fn recorded_worktrees(&self) -> Vec<(String, Recorded)> {
        self.ledger
            .tasks()
            .into_iter()
            .filter(|t| !self.dropping.contains(&t.name))
            .flat_map(|t| t.members)
            .map(|m| {
                let recorded = Recorded {
                    repo: self.ledger.repo_root(&m.id),
                    dir: m.dir,
                    branch: m.branch,
                };
                (m.id, recorded)
            })
            .collect()
    }

    /// Record observed health, pushing `TaskUpdated` for each task where it
    /// changed. Members dropped, or being dropped, meanwhile are skipped.
    fn record_health(&mut self, observed: impl IntoIterator<Item = (String, Observation)>) {
        let mut changed = BTreeSet::new();
        for (member, observation) in observed {
            let Some(task) = self.ledger.member_task(&member) else {
                continue;
            };
            if self.dropping.contains(task) {
                continue;
            }
            let was_unhealthy = self
                .ledger
                .health(&member)
                .is_some_and(MemberHealth::is_unhealthy);
            let health = observation.health.clone();
            if let Some(task) = self
                .ledger
                .observe(&member, observation.health, observation.repo)
            {
                if health.is_unhealthy() {
                    warn!(task = %task, member = %member, health = ?health, "member worktree unhealthy");
                } else if was_unhealthy {
                    info!(task = %task, member = %member, "member worktree back");
                }
                self.activity.record(
                    "member.health",
                    json!({ "task": task, "member": member, "health": health }),
                );
                changed.insert(task);
            }
        }
        for name in changed {
            if let Some(task) = self.ledger.task(&name) {
                self.broadcast(Event::TaskUpdated { task });
            }
        }
    }

    /// Record the observed health of a task's new members (`observed` in
    /// member order) and return the task with it. Pushes nothing: the caller
    /// announces the task.
    fn observe_new(&mut self, task: TaskInfo, observed: Vec<Observation>) -> TaskInfo {
        for (member, o) in task.members.iter().zip(observed) {
            self.ledger.observe(&member.id, o.health, o.repo);
        }
        self.ledger.task(&task.name).unwrap_or(task)
    }
}

/// Recreate a gone member's worktree on its branch (`Request::RepairMember`).
/// Holds the worktree lock, so no reconcile pass or drop runs meanwhile;
/// [`worktree::recreate`] checks again right before acting. Git runs in the
/// client's environment `env` (the daemon's when empty).
async fn handle_repair_member(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    env: std::collections::BTreeMap<String, String>,
) -> Response {
    let error = |message: String| Response::Error { message };
    let worktrees = state.lock().await.worktrees.clone();
    let _held = worktrees.lock().await;

    let (label, member, repo) = {
        let state = state.lock().await;
        let (task, member) = match state.ledger.resolve(target) {
            Ok(found) => found,
            Err(e) => return error(format!("{e:#}")),
        };
        let label = task.member_label(&member);
        if state.dropping.contains(&task.name) {
            return error(format!("task '{}' is being dropped", task.name));
        }
        if state.agents.contains_key(&member.id) {
            return error(format!("'{label}' has a running agent: stop it first"));
        }
        let Some(repo) = state.ledger.repo_root(&member.id) else {
            return error(format!(
                "cannot recreate the worktree of '{label}': its repository is unknown \
                 (a task from an older tam)"
            ));
        };
        (label, member, repo)
    };

    let (dir, branch, at) = (member.dir.clone(), member.branch.clone(), repo.clone());
    let env = (!env.is_empty()).then_some(env);
    let recreated = run_git(move || {
        tam_worktree::git::with_env(env, || worktree::recreate(&at, &dir, &branch))
    });
    if let Err(e) = recreated.await {
        return error(format!("cannot recreate the worktree of '{label}': {e:#}"));
    }
    info!(member = %member.id, dir = %member.dir.display(), "worktree recreated");

    let observed = observe(vec![Recorded {
        dir: member.dir.clone(),
        branch: member.branch.clone(),
        repo: Some(repo),
    }])
    .await;
    let mut state = state.lock().await;
    state.record_health(observed.into_iter().map(|o| (member.id.clone(), o)));
    match state.ledger.member(&member.id) {
        Some((task, member)) => Response::Member {
            runs: state.ledger.runs_of(&member.id),
            task: Box::new(task),
            member: Box::new(member),
        },
        None => error(format!("'{label}' was dropped meanwhile")),
    }
}

/// Turn the existing worktree containing `dir` into a member: of a new task
/// (`name`, default its branch) or of the task `join`.
async fn handle_adopt_worktree(
    state: &Arc<Mutex<DaemonState>>,
    dir: PathBuf,
    name: Option<String>,
    join: Option<String>,
    from: Option<&str>,
) -> Response {
    let error = |message: String| Response::Error { message };
    if name.is_some() && join.is_some() {
        return error("adopt into a new task (name) or an existing one (join), not both".into());
    }
    let member = match run_git(move || worktrees::adoptable(&dir)).await {
        Ok(member) => member,
        Err(e) => return error(format!("cannot adopt: {e:#}")),
    };
    let observed = observe(vec![Recorded::from(&member)]).await;
    // Only a worktree its repository lists (e.g. not one of a bare
    // repository, whose root tam cannot tell).
    let why_not = match observed.first().map(|o| &o.health) {
        Some(MemberHealth::Ok { .. }) => None,
        Some(MemberHealth::Broken { problem }) => Some(problem.clone()),
        Some(MemberHealth::Gone { .. }) => Some("it is gone".into()),
        None => Some("it could not be checked".into()),
    };
    if let Some(why) = why_not {
        return error(format!("cannot adopt {}: {why}", member.dir.display()));
    }

    let mut state = state.lock().await;
    // Recorded directories may go through symlinks: compare them resolved.
    let tasks = state.ledger.tasks();
    let existing = tasks.iter().find(|t| {
        t.members
            .iter()
            .any(|m| worktree::same_path(&m.dir, &member.dir))
    });
    if let Some(task) = existing {
        return error(format!(
            "{} is already a member of task '{}'",
            member.dir.display(),
            task.name
        ));
    }
    let joined = join.as_deref().and_then(|task| state.ledger.task(task));
    let there = joined.and_then(|task| task.project);
    let project = match state.project_for(there.as_deref(), from) {
        Ok(project) => project,
        Err(why) => return error(why),
    };
    let added = match &join {
        Some(task) if state.dropping.contains(task) => {
            return error(format!("task '{task}' is being dropped"));
        }
        Some(task) => state.ledger.add_member(task, &member),
        None => {
            let name = name.unwrap_or_else(|| member.branch.clone());
            let members = std::slice::from_ref(&member);
            state
                .ledger
                .create_task_by(&name, members, &[], None, project.as_deref())
        }
    };
    let task = match added {
        Ok(task) => task,
        Err(e) => return error(format!("{e:#}")),
    };
    // The adopted worktree joined last.
    let id = task
        .members
        .last()
        .map(|m| m.id.clone())
        .unwrap_or_default();
    for o in observed {
        state.ledger.observe(&id, o.health, o.repo);
    }
    let task = state.ledger.task(&task.name).unwrap_or(task);
    info!(task = %task.name, member = %id, dir = %member.dir.display(), "worktree adopted");
    let ids = [id];
    if join.is_some() {
        state.broadcast(Event::TaskUpdated { task: task.clone() });
        state.note_joined(&task, &ids);
    } else {
        state.broadcast(Event::TaskCreated { task: task.clone() });
    }
    let by = state.sender_member(from);
    state.in_project_now(&task, &ids, by.as_deref());
    let runs = state.ledger.runs(&task.name);
    Response::Task {
        task: Box::new(task),
        runs,
        notes: Vec::new(),
    }
}

/// Create worktrees as the members of a new task, or with `join` as new
/// members of an existing one (`Request::CreateMembers`): check them all,
/// create them, record them. All or nothing: the worktrees are undone when
/// one fails or the task cannot be recorded.
///
/// Holds the worktree lock throughout (git runs outside the state lock), so
/// no reconcile pass, repair or drop runs meanwhile. A drop may still claim
/// the task while it waits for that lock: checked again before recording.
///
/// Git runs in the client's environment `env` (the daemon's when empty), as
/// it would have run in the client.
async fn handle_create_members(
    state: &Arc<Mutex<DaemonState>>,
    new: NewMembers,
    env: std::collections::BTreeMap<String, String>,
) -> Response {
    let activity = state.lock().await.activity.clone();
    let mut phases = activity::Phases::start();
    let (task, join, count) = (new.task.clone(), new.join, new.members.len());
    let response = create_members(state, new, env, &mut phases).await;
    activity.record(
        "create.steps",
        json!({
            "task": task,
            "join": join,
            "members": count,
            "ok": matches!(response, Response::Task { .. }),
            "steps_ms": phases.steps(),
        }),
    );
    response
}

/// What `CreateMembers` asks for, but the environment git runs in.
struct NewMembers {
    task: String,
    members: Vec<NewMember>,
    source: Option<String>,
    join: bool,
    /// The caller's agent id.
    from: Option<String>,
    /// The project asked for, by id or name.
    project: Option<String>,
    /// Their agents are started next.
    starts: bool,
}

/// [`handle_create_members`], its steps timed.
async fn create_members(
    state: &Arc<Mutex<DaemonState>>,
    new: NewMembers,
    env: std::collections::BTreeMap<String, String>,
    phases: &mut activity::Phases,
) -> Response {
    let NewMembers {
        task,
        members,
        source,
        join,
        from: caller,
        project,
        starts,
    } = new;
    let task = task.as_str();
    let error = |why: String| Response::Error {
        message: match join {
            true => format!("cannot add to task '{task}': {why}"),
            false => format!("cannot create task '{task}': {why}"),
        },
    };
    if members.is_empty() {
        return error("no repository given".into());
    }
    if join && project.is_some() {
        return error("a task that is there is in its project already".into());
    }
    if starts && caller.is_some() {
        supervisor::read_agent_limit(state).await;
    }
    let project = (project.as_deref(), caller.as_deref());
    let worktrees = state.lock().await.worktrees.clone();
    let _held = worktrees.lock().await;
    phases.mark("lock_wait");
    let can_create = |state: &DaemonState| {
        state.can_create_members(task, join)?;
        // The one of the task that is joined.
        let there = state.ledger.task(task).and_then(|t| t.project);
        state.project_for(there.as_deref().or(project.0), project.1)
    };
    let base = {
        let state = state.lock().await;
        let project = match can_create(&state) {
            Ok(_) if join => state.ledger.task(task).and_then(|t| t.project),
            Ok(project) => project,
            Err(why) => return error(why),
        };
        // Refused before anything is made: each start checks this too, but by
        // then its worktree is there.
        let by_agent = project.as_ref().filter(|_| starts && caller.is_some());
        if let Some(why) = by_agent.and_then(|p| state.no_room(p, members.len())) {
            return error(format!("{why}. Nothing was created."));
        }
        let project = project.and_then(|id| state.ledger.project(&id));
        let project = project.and_then(|p| {
            Some(ProjectBranch {
                branch: p.branch?,
                of: p.name,
            })
        });
        worktrees::Base { source, project }
    };

    let env = (!env.is_empty()).then_some(env);
    let (check, from, in_env) = (members.clone(), base.clone(), env.clone());
    let checked = run_git(move || {
        tam_worktree::git::with_env(in_env, || worktrees::check_new(&check, &from))
    });
    let checked = checked.await;
    phases.mark("check");
    let notes = match checked {
        Ok(notes) => notes,
        Err(e) => return error(format!("{e:#}\nNothing was created.")),
    };
    let (create, in_env) = (members.clone(), env.clone());
    let created = run_git(move || {
        Ok(tam_worktree::git::with_env(in_env, || {
            worktrees::create_all(&create, &base)
        }))
    });
    let created = created.await;
    phases.mark("create");
    let created = match created {
        Ok(Ok(created)) => created,
        Ok(Err(report)) => return error(report),
        Err(e) => return error(format!("{e:#} (worktrees may be left behind)")),
    };
    let observed = observe(members.iter().map(Recorded::from).collect()).await;
    phases.mark("observe");
    let new = created.iter().filter(|c| c.added.new_branch);
    let new: Vec<PathBuf> = new.map(|c| c.added.dir.clone()).collect();

    let mut state = state.lock().await;
    let by = state.sender_member(caller.as_deref());
    let by = by.as_deref();
    let recorded = match can_create(&state) {
        Err(why) => Err(anyhow::anyhow!(why)),
        Ok(_) if join => state.ledger.add_members_by(task, &members, &new, by),
        Ok(project) => {
            let project = project.as_deref();
            state
                .ledger
                .create_task_by(task, &members, &new, by, project)
        }
    };
    let info = match recorded {
        Ok(info) => info,
        Err(e) => {
            drop(state);
            let undone = run_git(move || {
                Ok(tam_worktree::git::with_env(env, || {
                    worktrees::undo_all(created)
                }))
            })
            .await
            .unwrap_or_else(|e| format!("{e:#} (worktrees may be left behind)"));
            return error(format!("{e:#}\n{undone}"));
        }
    };

    // The new members joined last, in order.
    let ids: Vec<String> = info.members[info.members.len() - members.len()..]
        .iter()
        .map(|m| m.id.clone())
        .collect();
    for (id, o) in ids.iter().zip(observed) {
        state.ledger.observe(id, o.health, o.repo);
    }
    let info = state.ledger.task(task).unwrap_or(info);
    for (id, m) in ids.iter().zip(&members) {
        info!(task = %task, member = %id, dir = %m.dir.display(), "worktree created");
    }
    if join {
        state.broadcast(Event::TaskUpdated { task: info.clone() });
        state.note_joined(&info, &ids);
    } else {
        info!(task = %task, "task created");
        state.broadcast(Event::TaskCreated { task: info.clone() });
    }
    let by = by.map(str::to_string);
    state.in_project_now(&info, &ids, by.as_deref());
    Response::Task {
        runs: state.ledger.runs(task),
        task: Box::new(info),
        notes,
    }
}

impl DaemonState {
    /// Why members cannot be created for `task` (see `CreateMembers`): a new
    /// task needs a free name, `join` a task that exists and is not being
    /// dropped.
    fn can_create_members(&self, task: &str, join: bool) -> Result<(), String> {
        if task.trim().is_empty() {
            return Err("a task needs a name".into());
        }
        match (self.ledger.task(task).is_some(), join) {
            (true, false) => Err("it already exists (add repositories to it with --join)".into()),
            (false, true) => Err("it does not exist".into()),
            (true, true) if self.dropping.contains(task) => Err("it is being dropped".into()),
            _ => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Messages (see `inbox.rs`)
// ---------------------------------------------------------------------------

impl DaemonState {
    /// The member (or chat) a caller's agent id stands for: the one its
    /// agent runs for, or the one with that id. `None`: the user.
    fn sender_member(&self, agent_id: Option<&str>) -> Option<String> {
        let id = agent_id?;
        match self.agents.get(id) {
            Some(agent) => agent.owner().map(str::to_string),
            None => self.ledger.owner(id).map(|o| o.id().to_string()),
        }
    }

    /// A member's messages waiting to be handed over (queued, not in flight).
    fn queued_messages(&self, member: &str) -> Vec<MessageInfo> {
        let flying = self.inbox.in_flight(member);
        self.ledger
            .pending_messages(member)
            .into_iter()
            .filter(|m| !flying.contains(&m.id))
            .collect()
    }

    /// Hand a member's queued messages to its agent's inbox hook, if one
    /// waits. (A member's agent runs under the member id.)
    fn hand_over_messages(&mut self, member: &str) {
        if !self.inbox.has_waiter(member) {
            return;
        }
        let queued = self.queued_messages(member);
        if queued.is_empty() {
            return;
        }
        let (text, ids) = inbox::batch(&queued);
        if self.inbox.hand_over(member, member, text, ids.clone()) {
            info!(member = %member, ids = ?ids, "messages handed to the inbox hook");
            self.activity
                .record("message.handed", json!({ "to": member, "messages": ids }));
        }
    }

    /// A message reached its recipient's agent: record it and tell clients.
    /// `in_turn`: the agent reports the end of the turn that got it (whose
    /// last response is the reply).
    fn record_delivery(&mut self, id: &str, in_turn: bool) {
        match self.ledger.message_delivered(id) {
            Ok(Some(message)) => {
                info!(id = %id, to = %message.to, "message delivered");
                self.activity.record(
                    "message.delivered",
                    json!({
                        "message": id,
                        "to": message.to,
                        "after_s": crate::ledger::now().saturating_sub(message.sent_at),
                        "in_turn": in_turn,
                    }),
                );
                self.reached(message.from.as_deref(), &message.to, message.hop);
                if in_turn {
                    self.inbox.delivered_this_turn(&message.to, id);
                }
                self.broadcast(Event::MessageDelivered { message });
            }
            Ok(None) => {}
            Err(e) => error!(id = %id, "failed to record a message delivery: {e:#}"),
        }
    }

    /// Why a message waits; `None` once it reached its agent.
    fn pending_note(&self, message: &MessageInfo) -> Option<String> {
        if message.delivered_at.is_some() {
            return None;
        }
        let to = &message.to_label;
        let agent = self.agents.get(&message.to);
        if let Some(first) = agent.and_then(|agent| self.waits_first(agent, to)) {
            return Some(first);
        }
        Some(match agent {
            None => format!("no agent is running in '{to}': it gets the message when one starts"),
            Some(_) if self.inbox.in_flight(&message.to).contains(&message.id) => {
                format!("handed to the agent of '{to}', which reads it at its next step")
            }
            Some(agent) if agent.inbox_hook() => format!(
                "waiting for the inbox hook of '{to}' (armed when its session starts and after each turn)"
            ),
            Some(_) => format!("the agent of '{to}' takes no messages: its next one gets it"),
        })
    }
}

async fn handle_send_message(
    state: &Arc<Mutex<DaemonState>>,
    to: &str,
    text: &str,
    from: Option<&str>,
) -> Response {
    let mut state = state.lock().await;
    match send_message(&mut state, to, text, from) {
        Ok(message) => {
            let pending = state.pending_note(&message);
            Response::Sent {
                message: Box::new(message),
                pending,
            }
        }
        Err(message) => Response::Error { message },
    }
}

/// Check, record and route a message.
fn send_message(
    state: &mut DaemonState,
    to: &str,
    text: &str,
    from: Option<&str>,
) -> Result<MessageInfo, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty message".into());
    }
    let len = text.chars().count();
    if len > inbox::MAX_TEXT {
        return Err(format!(
            "message too long: {len} characters (at most {})",
            inbox::MAX_TEXT
        ));
    }
    let sender = state.sender_member(from);
    let recipient = state
        .ledger
        .resolve_recipient(sender.as_deref(), to)
        .map_err(|e| format!("{e:#}"))?;
    if let Owner::Member(task, _) = &recipient {
        if state.dropping.contains(&task.name) {
            return Err(format!("task '{}' is being dropped", task.name));
        }
    }
    let recipient = recipient.id().to_string();
    let (hop, reply_to) = match sender.as_deref() {
        None => (0, None),
        Some(sender) if sender == recipient => {
            return Err("cannot send a message to yourself".into())
        }
        Some(sender) => {
            let hop = state.agent_sends(sender, &recipient)?;
            let since = crate::ledger::now().saturating_sub(inbox::REPLY_WINDOW_SECS);
            let answered = state.ledger.unanswered_message(&recipient, sender, since);
            (hop, answered)
        }
    };
    let message = state
        .ledger
        .send_message(
            sender.as_deref(),
            &recipient,
            text,
            hop,
            reply_to.as_deref(),
        )
        .map_err(|e| format!("cannot record the message: {e:#}"))?;
    info!(id = %message.id, from = %message.from_label, to = %message.to_label, hop, "message sent");
    state.activity.record(
        "message.sent",
        json!({
            "message": message.id,
            "from": message.from,
            "to": message.to,
            "hop": hop,
            "reply_to": message.reply_to,
            "len": text.chars().count(),
        }),
    );
    state.broadcast(Event::MessageSent {
        message: message.clone(),
    });
    if let Some(sender) = &message.from {
        state.agent_wrote(sender, &recipient);
    }
    if let Some(answered) = &message.reply_to {
        let outcome = ReplyOutcome::Reply {
            message: Some(message.clone()),
            text: message.text.clone(),
        };
        if state.inbox.replied(answered, outcome) > 0 {
            // A `tam msg --wait` of the recipient returned it: delivered,
            // in the recipient's current turn (whose response answers it in
            // turn), and not shown to its session a second time.
            state.record_delivery(&message.id, true);
            return Ok(state.ledger.message(&message.id).unwrap_or(message));
        }
    }
    state.hand_over_messages(&recipient);
    Ok(message)
}

async fn handle_wait_reply(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    timeout_secs: u64,
) -> Response {
    let rx = {
        let mut state = state.lock().await;
        if state.ledger.message(id).is_none() {
            return Response::Error {
                message: format!("message '{id}' not found"),
            };
        }
        match state.inbox.wait_reply(id) {
            Ok(outcome) => return reply_response(outcome),
            Err(rx) => rx,
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), rx).await {
        Ok(Ok(outcome)) => reply_response(outcome),
        _ => {
            state.lock().await.inbox.prune_reply_waiters(id);
            Response::Error {
                message: format!("no reply to {id} within {timeout_secs}s"),
            }
        }
    }
}

fn reply_response(outcome: ReplyOutcome) -> Response {
    match outcome {
        ReplyOutcome::Reply { message, text } => Response::Reply {
            message: message.map(Box::new),
            text,
        },
        ReplyOutcome::Failed(message) => Response::Error { message },
    }
}

/// What the hooks of a member's (or chat's) agent tell about its messages:
/// the prompt that shows them to the model (delivered), a prompt the user
/// typed (its agent-to-agent exchanges start over; a chat's last turn), the
/// end of a turn (the reply to the messages it got). Returns the turn a
/// prompt starts, for `tam diff --turn`.
async fn handle_inbox_hook(
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
    event: &str,
    payload: Option<&serde_json::Value>,
) -> Option<Started> {
    let mut state = state.lock().await;
    let (member, pi) = state.agents.get(agent_id).and_then(|agent| {
        let member = agent.owner()?.to_string();
        Some((member, agent.provider_name() == "pi"))
    })?;
    let mut turn = None;
    let field = |key: &str| {
        payload
            .and_then(|p| p.get(key))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    match event {
        "UserPromptSubmit" => {
            let prompt = field("prompt");
            let ids = inbox::ids_in(prompt, state.inbox.in_flight(&member));
            let from_user = |id: &String| {
                let message = state.ledger.message(id);
                message.is_some_and(|m| m.from.is_none())
            };
            // Whether its user asks for this turn. `None`: nobody does (its
            // own work coming back to it), it goes on with the last one.
            let by_user = if !ids.is_empty() {
                Some(ids.iter().all(from_user))
            } else {
                state.agents.get_mut(agent_id).and_then(|agent| {
                    let origin = inbox::prompt_origin(prompt, agent.scheduled_prompts());
                    (origin == PromptOrigin::User).then(|| !agent.takes_given_prompt())
                })
            };
            if by_user.is_some() {
                turn = state.turn_started(&member);
            }
            state.agent_prompted(&member, by_user);
            if !ids.is_empty() {
                state.inbox.land(&member, &ids);
                for id in &ids {
                    state.record_delivery(id, true);
                }
            } else if by_user == Some(true) {
                // Not a delivery no longer in flight (pi reports a message
                // again if it takes it twice), nor the agent's own work coming
                // back (a background task, a wake-up).
                state.reset_chains(&member);
                state.wake_agent(agent_id, "prompt");
                if state.ledger.is_chat(&member) {
                    state.chat_turn(&member);
                }
            }
        }
        // pi's session is replaced (`/new`, `/resume`, `/fork`, `/reload`)
        // or ends, its extension with it: as if the agent were gone. What
        // it was handed and pi did not take is queued again, for the next
        // session's waiter (registered after this: pi waits for this report
        // before it starts the next session); its waiter, killed, is let go.
        "SessionEnd" if pi => state.inbox.agent_gone(agent_id, Some(&member)),
        "Stop" => {
            let text = field("last_assistant_message").to_string();
            for id in state.inbox.turn_ended(&member) {
                state.inbox.replied(
                    &id,
                    ReplyOutcome::Reply {
                        message: None,
                        text: text.clone(),
                    },
                );
            }
        }
        "StopFailure" => {
            let error = match field("error") {
                "" => "unknown error",
                e => e,
            }
            .to_string();
            let label = state
                .ledger
                .message_label(&member)
                .unwrap_or_else(|| member.clone());
            for id in state.inbox.turn_ended(&member) {
                state.inbox.replied(
                    &id,
                    ReplyOutcome::Failed(format!(
                        "the turn of '{label}' that got {id} failed: {error}"
                    )),
                );
            }
        }
        _ => {}
    }
    turn
}

/// An agent's inbox hook waits for its messages: hold the connection until
/// messages are handed over (`Inbox`), a newer hook or the agent's exit
/// releases it (`Ok`), or the hook goes away (its messages stay queued).
async fn handle_wait_inbox(
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
) -> Result<()> {
    let registered = {
        let mut state = state.lock().await;
        match state
            .agents
            .get(agent_id)
            .map(|a| a.owner().map(str::to_string))
        {
            None => Err(format!("agent '{}' not found", agent_id)),
            Some(None) => Err(format!(
                "agent '{}' runs for no task member or chat",
                agent_id
            )),
            Some(Some(member)) => {
                let (token, rx) = state.inbox.register_waiter(agent_id);
                state.hand_over_messages(&member);
                Ok((member, token, rx))
            }
        }
    };
    let (member, token, mut rx) = match registered {
        Ok(registered) => registered,
        Err(message) => return write_response(&mut writer, &Response::Error { message }).await,
    };

    let mut buf = [0u8; 256];
    let handover = tokio::select! {
        handover = &mut rx => handover.ok(),
        _ = reader.read(&mut buf) => {
            // The hook went away: it takes nothing.
            let mut state = state.lock().await;
            state.inbox.unregister_waiter(agent_id, token);
            if let Ok(Handover::Messages { ids, .. }) = rx.try_recv() {
                state.inbox.land(&member, &ids);
            }
            return Ok(());
        }
    };
    match handover {
        Some(Handover::Messages { text, ids }) => {
            let response = Response::Inbox {
                text,
                ids: ids.clone(),
            };
            if write_response(&mut writer, &response).await.is_err() {
                state.lock().await.inbox.land(&member, &ids);
            }
        }
        Some(Handover::Released) | None => {
            let _ = write_response(&mut writer, &Response::Ok).await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Outcomes: what members' agents are doing (`tam wait`, `tam result`)
// ---------------------------------------------------------------------------

/// How often a wait looks at the agents again without an event: a safety
/// net, every change comes with one (hooks, the state monitor, exits).
const WAIT_RECHECK: Duration = Duration::from_secs(1);

impl DaemonState {
    /// The ids of the members (or chats) `targets` name (see
    /// `Ledger::resolve_recipient`).
    fn resolve_members(&self, targets: &[String]) -> Result<Vec<String>, String> {
        if targets.is_empty() {
            return Err("no task member given".into());
        }
        targets
            .iter()
            .map(|t| {
                self.ledger
                    .resolve_recipient(None, t)
                    .map(|owner| owner.id().to_string())
                    .map_err(|e| format!("{e:#}"))
            })
            .collect()
    }

    /// What a member's (or chat's) agent is doing, and its last response;
    /// `None` once the member is gone. Reap exited agents first: until then
    /// they look alive.
    fn outcome(&self, member: &str) -> Option<MemberOutcome> {
        let (task, label) = match self.ledger.owner(member)? {
            Owner::Member(task, info) => {
                let label = task.member_label(&info);
                (task.name, label)
            }
            Owner::Chat(chat) => (String::new(), chat.label()),
        };
        let last_run = self.ledger.runs_of(member).pop();
        let outcome = match self.agents.get(member) {
            Some(agent) => {
                let running = agent.info(member);
                let detail = *running.detail;
                MemberOutcome {
                    member: member.to_string(),
                    task,
                    label,
                    state: running.state.into(),
                    provider: Some(running.provider),
                    session_id: detail
                        .session_id
                        .or_else(|| last_run.and_then(|r| r.session_id)),
                    exit_code: None,
                    pending: detail.pending,
                    error: detail.error,
                    response: agent.response().cloned(),
                    background: detail.background,
                }
            }
            None => MemberOutcome {
                member: member.to_string(),
                task,
                label,
                state: MemberState::Exit,
                provider: last_run.as_ref().map(|r| r.provider.clone()),
                session_id: last_run.as_ref().and_then(|r| r.session_id.clone()),
                exit_code: last_run.and_then(|r| r.exit_code),
                pending: None,
                error: None,
                response: self.ledger.last_response(member),
                background: None,
            },
        };
        Some(outcome)
    }
}

async fn handle_get_outcomes(state: &Arc<Mutex<DaemonState>>, targets: &[String]) -> Response {
    let mut state = state.lock().await;
    state.reap_exited();
    match state.resolve_members(targets) {
        Ok(ids) => Response::Outcomes {
            members: ids.iter().filter_map(|id| state.outcome(id)).collect(),
            timed_out: false,
        },
        Err(message) => Response::Error { message },
    }
}

/// Whether a wait for `until` is over: every agent got there, or one exited
/// or failed its turn without `until` taking that (it would not move on
/// without someone acting).
fn wait_over(outcomes: &[MemberOutcome], until: &[MemberState]) -> bool {
    let stuck = |o: &MemberOutcome| {
        matches!(o.state, MemberState::Exit | MemberState::Error) && !o.satisfies(until)
    };
    outcomes.iter().any(stuck) || outcomes.iter().all(|o| o.satisfies(until))
}

/// Wait until the members' agents settle (`Request::WaitAgents`).
async fn handle_wait_agents(
    state: &Arc<Mutex<DaemonState>>,
    targets: &[String],
    until: Vec<MemberState>,
    timeout_secs: Option<u64>,
    from: Option<&str>,
) -> Response {
    let until = if until.is_empty() {
        MemberState::SETTLED.to_vec()
    } else {
        until
    };
    // Too far off to reckon with: no limit.
    let deadline = timeout_secs
        .and_then(|secs| tokio::time::Instant::now().checked_add(Duration::from_secs(secs)));
    // Subscribed before the first look: no change after it goes unseen.
    let (ids, mut events) = {
        let state = state.lock().await;
        match state.resolve_members(targets) {
            Ok(ids) => (ids, state.event_tx.subscribe()),
            Err(message) => return Response::Error { message },
        }
    };
    let mut outcomes: Vec<MemberOutcome> = Vec::new();
    loop {
        let over = {
            let mut state = state.lock().await;
            state.reap_exited();
            outcomes = ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| {
                    // A member dropped meanwhile runs no agent any more.
                    state.outcome(id).or_else(|| {
                        let gone = outcomes.get(i)?.clone();
                        Some(MemberOutcome {
                            state: MemberState::Exit,
                            pending: None,
                            error: None,
                            background: None,
                            ..gone
                        })
                    })
                })
                .collect();
            let over = wait_over(&outcomes, &until);
            // The caller may read these results itself: also that of one that
            // got there before the others.
            for one in &outcomes {
                if over || one.state.satisfies(&until) {
                    state.report_waited(&one.member, from);
                }
            }
            over
        };
        if over {
            return Response::Outcomes {
                members: outcomes,
                timed_out: false,
            };
        }
        // The deadline expression is evaluated even when the branch is
        // disabled, hence the fallback.
        let at = deadline.unwrap_or_else(tokio::time::Instant::now);
        tokio::select! {
            event = events.recv() => {
                if let Err(broadcast::error::RecvError::Closed) = event {
                    return Response::Error {
                        message: "the daemon is shutting down".into(),
                    };
                }
            }
            _ = tokio::time::sleep(WAIT_RECHECK) => {}
            _ = tokio::time::sleep_until(at), if deadline.is_some() => {
                return Response::Outcomes {
                    members: outcomes,
                    timed_out: true,
                };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Briefs (see `brief.rs`)
// ---------------------------------------------------------------------------

impl DaemonState {
    fn tasks_root(&self) -> PathBuf {
        crate::brief::tasks_root(self.ledger.path())
    }

    /// The task a brief request names: a task, else a member's task.
    fn brief_task(&self, target: &str) -> Result<TaskInfo, String> {
        if let Some(task) = self.ledger.task(target) {
            return Ok(task);
        }
        match self.ledger.resolve(target) {
            Ok((task, _)) => Ok(task),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// The task's brief, its directory made if missing.
    fn ensure_brief(&self, task: &TaskInfo) -> Result<tam_proto::TaskBrief> {
        let reference = self.ledger.brief(&task.name);
        crate::brief::ensure(&self.tasks_root(), task, reference)
    }

    /// Remove the directory of a task just dropped (see `brief::retire`);
    /// what to tell the user.
    fn retire_task_dir(&self, name: &str) -> Vec<String> {
        match crate::brief::retire(&self.tasks_root(), name, crate::ledger::now()) {
            Ok(kept) => kept
                .iter()
                .enumerate()
                .map(|(i, kept)| {
                    let which = match i {
                        0 => format!("the brief of task '{name}'"),
                        _ => format!("another brief of task '{name}'"),
                    };
                    format!("{which} is kept at {}", kept.display())
                })
                .collect(),
            Err(e) => vec![format!(
                "cannot remove the directory of task '{name}': {e:#}"
            )],
        }
    }

    /// Move the directories of merged tasks (see `brief::merged`): the notes
    /// the agents get say where they are. Returns that of each task of `from`,
    /// `None` when it held nothing or could not be moved (logged).
    fn merge_task_dirs(
        &self,
        into: &TaskInfo,
        from: &[(TaskInfo, Option<String>)],
        task: &TaskInfo,
    ) -> Vec<Option<PathBuf>> {
        let reference = self.ledger.brief(&task.name);
        let moved = crate::brief::merged(&self.tasks_root(), into, from, task, reference);
        let moved = moved.unwrap_or_else(|e| {
            warn!(task = %task.name, "cannot move the task's directory: {e:#}");
            Vec::new()
        });
        let mut moved = moved.into_iter();
        from.iter()
            .map(|(from, _)| {
                moved.next()?.unwrap_or_else(|e| {
                    warn!(task = %from.name, into = %task.name, "cannot move its directory: {e:#}");
                    None
                })
            })
            .collect()
    }
}

async fn handle_get_brief(state: &Arc<Mutex<DaemonState>>, target: &str) -> Response {
    let state = state.lock().await;
    let task = match state.brief_task(target) {
        Ok(task) => task,
        Err(message) => return Response::Error { message },
    };
    match state.ensure_brief(&task) {
        Ok(brief) => Response::Brief {
            task: task.name,
            brief,
        },
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

async fn handle_set_brief(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    brief: Option<String>,
) -> Response {
    let mut state = state.lock().await;
    let task = match state.brief_task(target) {
        Ok(task) => task,
        Err(message) => return Response::Error { message },
    };
    if state.dropping.contains(&task.name) {
        return Response::Error {
            message: format!("task '{}' is being dropped", task.name),
        };
    }
    if let Err(e) = state.ledger.set_brief(&task.name, brief.as_deref()) {
        return Response::Error {
            message: format!("{e:#}"),
        };
    }
    info!(task = %task.name, brief = ?brief, "brief set");
    match state.ensure_brief(&task) {
        Ok(brief) => Response::Brief {
            task: task.name,
            brief,
        },
        Err(e) => Response::Error {
            message: format!("the brief is set, but {e:#}"),
        },
    }
}

// ---------------------------------------------------------------------------
// Merge and split: members move between tasks (`Ledger::merge_tasks`,
// `Ledger::split_member`). One ledger append, no git, agents keep running.
// ---------------------------------------------------------------------------

/// Most changes an agent is told at once. Past that the oldest are left out,
/// and its whole note follows the others: it tells how things are now.
const MAX_PEER_CHANGES: usize = 5;

/// What an agent that runs is told at its next prompt or tool call.
struct Change {
    text: String,
    /// The note of a session start follows it, written when it is told.
    with_note: bool,
}

impl DaemonState {
    /// Why the membership of `tasks` cannot change now: one is unknown or
    /// being dropped (a drop removes the worktrees it listed when claimed).
    fn refuse_move(&self, tasks: &[&str]) -> Option<String> {
        tasks.iter().find_map(|t| {
            if self.ledger.task(t).is_none() {
                Some(format!("task '{t}' not found"))
            } else if self.dropping.contains(*t) {
                Some(format!("task '{t}' is being dropped"))
            } else {
                None
            }
        })
    }

    /// The labels the members of `tasks` have now, by member id.
    fn labels(&self, tasks: &[&str]) -> BTreeMap<String, String> {
        tasks
            .iter()
            .filter_map(|t| self.ledger.task(t))
            .flat_map(|task| {
                let labels: Vec<(String, String)> = task
                    .members
                    .iter()
                    .map(|m| (m.id.clone(), task.member_label(m)))
                    .collect();
                labels
            })
            .collect()
    }

    /// Tell clients the task of moved members' running agents changed (a
    /// client lists an agent under its member, by member id).
    fn agents_moved(&self, members: &[String]) {
        let ids: Vec<&String> = self
            .agents
            .iter()
            .filter(|(_, a)| a.owner().is_some_and(|m| members.iter().any(|id| id == m)))
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            if let Some(info) = self.agent_info(id) {
                self.broadcast(Event::AgentUpdated {
                    id: id.clone(),
                    info,
                });
            }
        }
    }

    /// Keep what changed for the running agents of members that have hooks
    /// (Claude, pi): `(member, change)`. Returns the members told.
    fn note_peer_changes(&mut self, changes: Vec<(String, String)>) -> Vec<String> {
        let mut told = Vec::new();
        for (member, text) in changes {
            let with_note = true;
            if self.note_change(&member, Change { text, with_note }) {
                told.push(member);
            }
        }
        told
    }

    /// Keep a change for the agent of `id` (a member or a chat), if it runs
    /// and has hooks to be told by. Returns whether it does.
    fn note_change(&mut self, id: &str, change: Change) -> bool {
        if !self.agents.get(id).is_some_and(Agent::inbox_hook) {
            return false;
        }
        let kept = self.peer_changes.entry(id.to_string()).or_default();
        kept.push(change);
        if kept.len() > MAX_PEER_CHANGES {
            kept.remove(0);
            kept[0].with_note = true;
        }
        true
    }

    /// Keep, for the agents of the members `task` had before, that `new`
    /// ones (by id) joined it.
    fn note_joined(&mut self, task: &TaskInfo, new: &[String]) {
        let (joined, before): (Vec<_>, Vec<_>) =
            task.members.iter().partition(|m| new.contains(&m.id));
        let changes = before
            .iter()
            .map(|m| {
                let joined: Vec<_> = joined
                    .iter()
                    .map(|new| (self.ledger.address(&m.id, task, new), *new))
                    .collect();
                (m.id.clone(), crate::peers::joined(&task.name, &joined))
            })
            .collect();
        self.note_peer_changes(changes);
    }

    /// What agent `agent_id` is told at this hook of what changed for it: at a
    /// prompt or a tool call (not a subagent's: its context is not the
    /// session's), the changes, and its note as it is now where one of them
    /// calls for it. A session start gets the whole note anyway: they are
    /// forgotten.
    fn take_peer_note(
        &mut self,
        agent_id: &str,
        event: &str,
        payload: Option<&serde_json::Value>,
        room: usize,
    ) -> Option<String> {
        let member = self.agents.get(agent_id)?.owner()?.to_string();
        let subagent = payload
            .and_then(|p| p.get("agent_id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| !id.is_empty());
        match event {
            "SessionStart" => {
                self.peer_changes.remove(&member);
                return None;
            }
            "UserPromptSubmit" => {}
            "PostToolUse" if !subagent => {}
            _ => return None,
        }
        let changes = self.peer_changes.remove(&member)?;
        let with_note = changes.iter().any(|c| c.with_note);
        let note = with_note.then(|| self.session_note(&member)).flatten();
        let changes = changes.into_iter().map(|c| c.text).collect();
        crate::peers::told(changes, note, room)
    }

    /// Make the directories of tasks members moved into, if missing: the
    /// note their agents get names the brief and scratch directory there.
    fn ensure_moved_dirs(&self, tasks: &[&TaskInfo]) {
        for task in tasks {
            if let Err(e) = self.ensure_brief(task) {
                warn!(task = %task.name, "cannot make the task's directory: {e:#}");
            }
        }
    }
}

/// Merge tasks `from` into task `into` (`Request::MergeTasks`), named
/// `name` from then on if given: their members join it, they are gone.
/// Refused while one of them is being dropped.
async fn handle_merge_tasks(
    state: &Arc<Mutex<DaemonState>>,
    into: &str,
    from: &[String],
    name: Option<&str>,
    by: Option<&str>,
) -> Response {
    let error = |why: String| Response::Error {
        message: format!("cannot merge into '{into}': {why}"),
    };
    let mut names = vec![into];
    names.extend(from.iter().map(String::as_str));
    // At once while a drop holds one of them; then after the creation,
    // repair or drop under way (a member joining one of them moves too).
    if let Some(why) = state.lock().await.refuse_move(&names) {
        return error(why);
    }
    let worktrees = state.lock().await.worktrees.clone();
    let _held = worktrees.lock().await;
    let mut state = state.lock().await;
    if let Some(why) = state.refuse_move(&names) {
        return error(why);
    }
    if let Some(why) = state.may_not_merge(by, into, from) {
        return error(why);
    }
    let previous = state.labels(&names);
    // Moving members, with the task each comes from.
    let origins: Vec<(String, String)> = from
        .iter()
        .flat_map(|t| {
            state
                .ledger
                .member_ids(t)
                .into_iter()
                .map(|id| (id, t.clone()))
        })
        .collect();
    let moved: Vec<String> = origins.iter().map(|(id, _)| id.clone()).collect();
    // Read before the merge: `merge_task_dirs` finds the directories by the old
    // names.
    let target = state.ledger.task(into).expect("checked above");
    let sources: Vec<(TaskInfo, Option<String>)> = from
        .iter()
        .filter_map(|t| Some((state.ledger.task(t)?, state.ledger.brief(t))))
        .collect();
    let task = match state.ledger.merge_tasks(into, from, name) {
        Ok(task) => task,
        Err(e) => return error(format!("{e:#}")),
    };
    info!(task = %into, from = ?from, name = %task.name, "tasks merged");
    // To clients a name is the task. The merged one first: they find there the
    // members of the tasks that go, before those go.
    if names.contains(&task.name.as_str()) {
        state.broadcast(Event::TaskUpdated { task: task.clone() });
    } else {
        state.broadcast(Event::TaskCreated { task: task.clone() });
    }
    if task.name == into {
        state.agents_moved(&moved);
    } else {
        let all: Vec<String> = task.members.iter().map(|m| m.id.clone()).collect();
        state.agents_moved(&all);
    }
    for name in names.iter().filter(|name| **name != task.name) {
        state.broadcast(Event::TaskDropped {
            name: name.to_string(),
        });
    }
    let dirs = state.merge_task_dirs(&target, &sources, &task);
    let projects = sources.iter().map(|(t, _)| t.project.clone());
    let projects = projects.chain([target.project.clone()]).collect();
    let named = match task.name == into {
        true => String::new(),
        false => format!(", which is now named {}", task.name),
    };
    let by = state.sender_member(by);
    let text = format!(
        "{} merged into task {into}{named}: {}.",
        state.who(by.as_deref()),
        from.join(", ")
    );
    state.tell_supervisors(projects, by.as_deref(), &text);

    let merge = crate::peers::Merge {
        into,
        from,
        name: &task.name,
    };
    let changes = task
        .members
        .iter()
        .map(|m| {
            let before = previous.get(&m.id).unwrap_or(&m.id);
            let now = task.member_label(m);
            let change = match origins.iter().find(|(id, _)| *id == m.id) {
                Some((_, origin)) => {
                    let kept = from.iter().position(|t| t == origin);
                    let kept = kept.and_then(|i| dirs.get(i)?.as_deref());
                    merge.away(origin, before, &now, kept)
                }
                None => merge.here(before, &now),
            };
            (m.id.clone(), change)
        })
        .collect();
    let notified = state.note_peer_changes(changes);
    Response::Moved {
        tasks: vec![task],
        moved,
        previous,
        notified,
    }
}

/// Split a member out of its task into a new task (`Request::SplitMember`):
/// `name`, else its branch. Refused for a task's only member, and while its
/// task is being dropped.
async fn handle_split_member(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    name: Option<&str>,
    by: Option<&str>,
) -> Response {
    let first = match state.lock().await.split_plan(target, name) {
        Ok(plan) => plan,
        Err(message) => return Response::Error { message },
    };
    let worktrees = state.lock().await.worktrees.clone();
    let _held = worktrees.lock().await;
    let mut state = state.lock().await;
    // Again, by id: it may have moved meanwhile.
    let (task, member, name) = match state.split_plan(&first.1.id, name) {
        Ok(plan) if plan.0.name == first.0.name => plan,
        Ok(_) => {
            return Response::Error {
                message: format!(
                    "cannot split '{}': it is no longer a member of task '{}'",
                    first.0.member_label(&first.1),
                    first.0.name
                ),
            }
        }
        Err(message) => return Response::Error { message },
    };
    let label = task.member_label(&member);
    let previous = state.labels(&[&task.name]);
    let created = match state.ledger.split_member(&member.id, &name) {
        Ok(created) => created,
        Err(e) => {
            return Response::Error {
                message: format!("cannot split '{label}': {e:#}"),
            }
        }
    };
    let rest = state
        .ledger
        .task(&task.name)
        .expect("the task keeps its other members");
    info!(task = %task.name, member = %member.id, into = %name, "member split");
    // As for a merge: where the member is, then where it no longer is.
    state.broadcast(Event::TaskCreated {
        task: created.clone(),
    });
    let moved = vec![member.id.clone()];
    state.agents_moved(&moved);
    state.broadcast(Event::TaskUpdated { task: rest.clone() });
    state.ensure_moved_dirs(&[&created]);
    let by = state.sender_member(by);
    let text = format!(
        "{} split {label} out of its task, into one of its own: {name}.",
        state.who(by.as_deref())
    );
    state.tell_supervisors(vec![rest.project.clone()], by.as_deref(), &text);

    let mut changes = vec![(
        member.id.clone(),
        crate::peers::split_away(&label, &task.name, &name),
    )];
    for m in &rest.members {
        changes.push((
            m.id.clone(),
            crate::peers::split_off(&label, &member.id, &name),
        ));
    }
    let notified = state.note_peer_changes(changes);
    Response::Moved {
        tasks: vec![created, rest],
        moved,
        previous,
        notified,
    }
}

impl DaemonState {
    /// The member `target` names (see `Ledger::resolve`), its task, and the
    /// name of the task it would be split into; else why it cannot be.
    fn split_plan(
        &self,
        target: &str,
        name: Option<&str>,
    ) -> Result<(TaskInfo, tam_proto::MemberInfo, String), String> {
        // Plain `resolve`, as for a drop. `tam split` sends the member id it
        // resolved as `tam run` does (from an agent, a peer's short name too).
        let (task, member) = self
            .ledger
            .resolve(target)
            .map_err(|e| format!("cannot split '{target}': {e:#}"))?;
        let label = task.member_label(&member);
        let refuse = |why: String| Err(format!("cannot split '{label}': {why}"));
        if self.dropping.contains(&task.name) {
            return refuse(format!("task '{}' is being dropped", task.name));
        }
        if task.members.len() < 2 {
            return refuse(format!(
                "it is the only member of task '{}': there is nothing to split it from",
                task.name
            ));
        }
        let name = match name {
            Some(name) if name.trim().is_empty() => return refuse("a task needs a name".into()),
            Some(name) => name.to_string(),
            None => member.branch.clone(),
        };
        if self.ledger.task(&name).is_some() {
            return refuse(match name == member.branch {
                true => format!("task '{name}' (its branch) already exists: name the new task"),
                false => format!("task '{name}' already exists"),
            });
        }
        Ok((task, member, name))
    }
}

// ---------------------------------------------------------------------------
// Answers: a client answers the permission request an agent's hook waits on
// (`answer.rs`).
// ---------------------------------------------------------------------------

/// How long an answer waits for the hook's connection to take it.
const ANSWER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

impl DaemonState {
    /// Show clients `ask` as the request of agent `id` they can answer
    /// (`None`: none).
    /// Log that the request agent `id` waits on (if any) ends without an
    /// answer from a client: `how` (`agent_exit`, `hook_event` with the
    /// `event`). (`hook_gone`, no in the terminal or the hook's timeout, and
    /// `answered` are logged where they happen.)
    fn ask_ended(&self, id: &str, how: &str, event: Option<&str>) {
        if let Some((ask, open)) = self.asks.waiting(id) {
            self.activity.record(
                "ask.end",
                json!({
                    "id": id,
                    "ask": ask,
                    "how": how,
                    "event": event,
                    "ms": activity::ms(open),
                    "wait": true,
                }),
            );
        }
    }

    fn show_ask(&mut self, id: &str, ask: Option<tam_proto::Ask>) {
        let changed = self
            .agents
            .get_mut(id)
            .is_some_and(|agent| agent.set_ask(ask));
        if changed {
            if let Some(info) = self.agent_info(id) {
                self.broadcast(Event::AgentUpdated {
                    id: id.to_string(),
                    info,
                });
            }
        }
    }

    /// The request agent `id` waited on is answered: by an agent (`given`),
    /// else by the user.
    fn request_answered(&mut self, id: &str, given: Option<ask::Answered>) {
        if let Some(agent) = self.agents.get_mut(id) {
            agent.answered();
        }
        match given {
            Some(answered) => self.answered_by(id, answered),
            None => self.user_answered(id),
        }
        self.question_over(id);
        if let Some(info) = self.agent_info(id) {
            self.broadcast(Event::AgentUpdated {
                id: id.to_string(),
                info,
            });
        }
    }
}

/// A hook event that tells the request an agent waits on is over (its tool
/// ran, a turn ended or started, another request came) releases its hook.
async fn handle_answer_hook(
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
    event: &str,
    payload: Option<&serde_json::Value>,
) {
    let mut state = state.lock().await;
    if state.asks.ended_by(agent_id, event, payload) {
        state.ask_ended(agent_id, "hook_event", Some(event));
        state.asks.release(agent_id);
        state.show_ask(agent_id, None);
    }
}

/// An agent's `PermissionRequest` hook waits for the answer: show the
/// request to clients and hold the connection until one answers it
/// (`HookOutput`), or it is over otherwise (`Ok`: the hook prints nothing),
/// or the hook goes away.
async fn handle_wait_answer(
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
    payload: &serde_json::Value,
) -> Result<()> {
    let registered = {
        let mut state = state.lock().await;
        // Only a request its provider took as one: it waits on it.
        if state.agents.get(agent_id).is_some_and(Agent::is_pending) {
            state
                .asks
                .register(agent_id, payload)
                .map(|(ask, token, rx)| {
                    let (what, cut, questions) = match &ask.kind {
                        tam_proto::AskKind::Permission { cut, .. } => ("permission", *cut, None),
                        tam_proto::AskKind::Plan { cut, .. } => ("plan", *cut, None),
                        tam_proto::AskKind::Questions { questions } => {
                            ("questions", false, Some(questions.len()))
                        }
                    };
                    let task = state.ledger.member_task(agent_id).map(str::to_string);
                    state.activity.record(
                        "ask.open",
                        json!({
                            "id": agent_id,
                            "task": task,
                            "ask": ask.id,
                            "tool": activity::cut(&ask.tool, 100),
                            "what": what,
                            "cut": cut,
                            "questions": questions,
                        }),
                    );
                    state.show_ask(agent_id, Some(ask));
                    state.look_at_question(agent_id);
                    (token, rx)
                })
        } else {
            None
        }
    };
    let Some((token, mut rx)) = registered else {
        return write_response(&mut writer, &Response::Ok).await;
    };

    let mut buf = [0u8; 256];
    tokio::select! {
        delivery = &mut rx => match delivery {
            Ok(Delivery { output, written }) => {
                let response = Response::HookOutput { output };
                let _ = written.send(write_response(&mut writer, &response).await.is_ok());
            }
            // Over otherwise: Claude keeps to its own dialog.
            Err(_) => {
                let _ = write_response(&mut writer, &Response::Ok).await;
            }
        },
        _ = reader.read(&mut buf) => {
            // The hook went away: answered "no" in the terminal, or timed out.
            let mut state = state.lock().await;
            if let Some((ask, open)) = state.asks.unregister(agent_id, token) {
                state.activity.record(
                    "ask.end",
                    json!({
                        "id": agent_id,
                        "ask": ask,
                        "how": "hook_gone",
                        "ms": activity::ms(open),
                        "wait": true,
                    }),
                );
                if answer::timed_out(open) {
                    state.show_ask(agent_id, None);
                } else {
                    // No other hook tells of a no.
                    state.request_answered(agent_id, None);
                }
            }
        }
    }
    Ok(())
}

/// A client answers the request `ask` of agent `agent_id`, for the user or
/// the agent of `from`: hand it to the hook waiting on that request, and
/// reply once the hook has it.
async fn handle_answer(
    state: &Arc<Mutex<DaemonState>>,
    agent_id: &str,
    ask: &str,
    answer: tam_proto::AskAnswer,
    from: Option<&str>,
) -> Response {
    let (written, open, by, activity) = {
        let mut state = state.lock().await;
        let open = state.asks.waiting(agent_id).map(|(_, open)| open);
        let given = match from {
            Some(from) => match state.agent_answers(from, agent_id, ask, &answer) {
                Ok(answered) => Some(answered),
                Err(message) => return Response::Error { message },
            },
            None => None,
        };
        let by = given.as_ref().map(|answered| answered.by.clone());
        match state.asks.answer(agent_id, ask, &answer) {
            Ok(written) => {
                state.request_answered(agent_id, given);
                (written, open, by, state.activity.clone())
            }
            Err(message) => return Response::Error { message },
        }
    };
    // Not the answer itself: a reason or an answer typed is the user's text.
    let kind = activity::answer_kind(&answer);
    info!(id = %agent_id, ask = %ask, answer = kind, by = ?by, "answered");
    let delivered = matches!(
        tokio::time::timeout(ANSWER_WRITE_TIMEOUT, written).await,
        Ok(Ok(true))
    );
    activity.record(
        "ask.end",
        json!({
            "id": agent_id,
            "ask": ask,
            "how": "answered",
            "answer": kind,
            "by": by,
            "delivered": delivered,
            "ms": open.map(activity::ms),
            "wait": true,
        }),
    );
    if !delivered {
        state.lock().await.answered.remove(agent_id);
        return Response::Error {
            message: "the agent's hook went away before it got the answer: answer in its terminal"
                .into(),
        };
    }
    Response::Ok
}

// ---------------------------------------------------------------------------
// Chats: Claude sessions on a repository's main checkout (see the ledger).
// Their agents start with `RunAgent` and are handled as members' are, under
// the chat id: hooks, screen, typing, messages, answers.
// ---------------------------------------------------------------------------

impl DaemonState {
    /// Close the open chat `id`: take its agent out of the table (the end of
    /// its run is recorded with it), forget the chat, tell clients. Returns
    /// the agent, for the caller to kill outside the lock, and the chat as
    /// it was, with its runs. `CloseChat` and autoclean both close this way.
    ///
    /// `by`: the member or chat whose agent asks for it (`None`: the user, or
    /// autoclean). `who`: who closes it, at the start of a sentence, for those
    /// told of the chat.
    fn close_chat(
        &mut self,
        id: &str,
        by: Option<&str>,
        who: &str,
    ) -> (
        Option<Agent>,
        Result<(tam_proto::ChatInfo, Vec<tam_proto::RunInfo>)>,
    ) {
        let agent = self.take_member_agent(id, by);
        let chat = self.ledger.chat(id).expect("the chat is still open");
        let runs = self.ledger.runs_of(id);
        let ids = [id.to_string()];
        let farewells = self.farewells(&ids, by, who);
        let closed = self.ledger.close_chat(id).map(|()| {
            self.broadcast(Event::ChatClosed { id: id.to_string() });
            let told = self.report_dropped(&ids, by, farewells);
            if let Some(project) = &chat.project {
                let text = format!("{who} closed {}.", crate::peers::chat_name(&chat));
                self.dropped_from(project, &told, by, &text);
            }
            (chat, runs)
        });
        (agent, closed)
    }

    /// Record that the user prompted the agent of chat `id`, telling clients.
    fn chat_turn(&mut self, id: &str) {
        match self.ledger.chat_turn(id) {
            Ok(()) => {
                if let Some(chat) = self.ledger.chat(id) {
                    self.broadcast(Event::ChatUpdated { chat });
                }
            }
            Err(e) => error!(chat = %id, "failed to record a turn: {e:#}"),
        }
    }
}

struct NewChat {
    dir: PathBuf,
    name: Option<String>,
    session: Option<String>,
    provider: String,
    /// The project asked for, by id or name.
    project: Option<String>,
    /// The caller's agent id.
    from: Option<String>,
}

async fn handle_create_chat(state: &Arc<Mutex<DaemonState>>, new: NewChat) -> Response {
    let NewChat {
        dir,
        name,
        session,
        provider,
        project,
        from,
    } = new;
    // Claude's or pi's files are read before the lock (as git runs).
    let agent = provider.clone();
    let given = session.clone();
    let checked = run_git(move || {
        let dir = main_checkout(&dir)?;
        let said = match given {
            Some(session) => session_of(&agent, &dir, &session)?,
            None => None,
        };
        Ok((dir, said))
    })
    .await;
    let (dir, said) = match checked {
        Ok(checked) => checked,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };
    let mut state = state.lock().await;
    let project = match state.project_for(project.as_deref(), from.as_deref()) {
        Ok(project) => project,
        Err(message) => return Response::Error { message },
    };
    let (project, name, session) = (project.as_deref(), name.as_deref(), session.as_deref());
    let ledger = &mut state.ledger;
    match ledger.create_chat_in(project, &dir, &provider, name, session) {
        Ok(chat) => {
            let chat = match said {
                Some(said) => state
                    .ledger
                    .set_chat_session(&chat.id, said)
                    .unwrap_or(chat),
                None => chat,
            };
            info!(chat = %chat.id, dir = %chat.dir.display(), session = ?chat.session, "chat created");
            state.broadcast(Event::ChatCreated { chat: chat.clone() });
            if let Some(project) = &chat.project {
                let by = state.sender_member(from.as_deref());
                let text = format!(
                    "{} opened {} in the project, on the main checkout of {}.",
                    state.who(by.as_deref()),
                    crate::peers::chat_name(&chat),
                    chat.repo
                );
                state.tell_supervisor(project, by.as_deref(), &text);
            }
            Response::Chat {
                chat: Box::new(chat),
                runs: Vec::new(),
            }
        }
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

/// Apply `change` (which says whether anything changed) to the chat
/// `target` names; reply the chat, and tell clients when it changed.
async fn handle_change_chat(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    change: impl FnOnce(&mut Ledger, &str) -> Result<bool>,
) -> Response {
    let mut state = state.lock().await;
    let id = match state.ledger.resolve_chat(target) {
        Ok(chat) => chat.id,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };
    match change(&mut state.ledger, &id) {
        Ok(changed) => {
            let chat = state.ledger.chat(&id).expect("the chat is still open");
            if changed {
                info!(chat = %id, name = ?chat.name, keep = chat.keep, "chat changed");
                state.broadcast(Event::ChatUpdated { chat: chat.clone() });
            }
            Response::Chat {
                runs: state.ledger.runs_of(&id),
                chat: Box::new(chat),
            }
        }
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

/// Close a chat: stop its agent, forget the chat. Nothing on disk is
/// touched (its directory, branch, Claude's transcript). Replies the chat
/// as it was, once its agent is gone.
async fn handle_close_chat(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    from: Option<&str>,
) -> Response {
    let (agent, response) = {
        let mut state = state.lock().await;
        let id = match state.ledger.resolve_chat(target) {
            Ok(chat) => chat.id,
            Err(e) => {
                return Response::Error {
                    message: format!("{e:#}"),
                }
            }
        };
        // The ledger refuses too, but only after its agent is stopped.
        if let Some(project) = state.ledger.supervised_by(&id) {
            return Response::Error {
                message: format!(
                    "this chat supervises project '{}': close the project first, or have another \
                     chat supervise it",
                    project.name
                ),
            };
        }
        let by = state.sender_member(from);
        let who = state.who(by.as_deref());
        let (agent, closed) = state.close_chat(&id, by.as_deref(), &who);
        let response = match closed {
            Ok((chat, runs)) => {
                info!(chat = %id, "chat closed");
                Response::Chat {
                    chat: Box::new(chat),
                    runs,
                }
            }
            Err(e) => Response::Error {
                message: format!("its agent is stopped, but the chat is kept: {e:#}"),
            },
        };
        (agent, response)
    };
    if let Some(agent) = agent {
        // Gone before the reply: the session can be taken up again at once.
        let _ = tokio::task::spawn_blocking(move || agent.kill_and_drop()).await;
    }
    response
}

// ---------------------------------------------------------------------------
// Chats' sessions in their agent's files (`crate::sessions`): each open
// chat's title and last prompt, read again every 10s and kept in the
// ledger's memory; a repository's history, for `CreateChat` to take a
// session from. The files are read off the state lock, whatever the agent.
// ---------------------------------------------------------------------------

/// How often the daemon reads again what the agent's files say of each open
/// chat's session (title, last prompt).
pub const CHAT_SESSION_INTERVAL: Duration = Duration::from_secs(10);

/// The session a chat's agent is in, from memory only: the transcript its
/// hooks reported, and the session's id when it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatInSession {
    transcript: Option<PathBuf>,
    session: Option<String>,
}

impl DaemonState {
    /// The session chat `id` is in: the transcript its agent's hooks
    /// reported, and the session itself (its open run's, its hooks', else the
    /// one the chat records). `None`: no such chat, or nothing typed in it
    /// yet.
    fn chat_in_session(&self, id: &str) -> Option<ChatInSession> {
        let chat = self.ledger.chat(id)?;
        let in_session = match self.agents.get(id) {
            Some(agent) => ChatInSession {
                transcript: agent.transcript().map(Path::to_path_buf),
                session: self
                    .ledger
                    .open_run_session(id)
                    .map(str::to_string)
                    .or_else(|| agent.session_id().map(str::to_string)),
            },
            None => ChatInSession {
                transcript: None,
                session: chat.session.clone(),
            },
        };
        (in_session.transcript.is_some() || in_session.session.is_some()).then_some(in_session)
    }

    /// The file of the session an agent is in, when it is there: the
    /// transcript its hooks reported, else the agent's file of that session.
    /// Reads the agents' directories, so: off the lock.
    fn chat_session_file(
        provider: &str,
        dir: &Path,
        in_session: &ChatInSession,
    ) -> Option<PathBuf> {
        if let Some(transcript) = &in_session.transcript {
            // Relative to where the agent runs (pi's, with a relative
            // `sessionDir`).
            let transcript = dir.join(transcript);
            return transcript.is_file().then_some(transcript);
        }
        sessions::session_file(provider, dir, in_session.session.as_deref()?)
    }
}

/// `dir` as a chat's: an absolute path to a repository's main checkout,
/// resolved. Runs git.
fn main_checkout(dir: &Path) -> Result<PathBuf> {
    if !dir.is_absolute() {
        anyhow::bail!("{}: not an absolute path", dir.display());
    }
    worktrees::check_main_checkout(dir)?;
    Ok(worktree::resolve_path(dir))
}

/// What the files of `agent` say of `session`, a session run in `dir`; an
/// error, saying where it looked, when they hold no such session. Not
/// looked for (`None`) when where the agent keeps its sessions is unknown
/// (no home directory); an empty id is the ledger's to refuse.
fn session_of(agent: &str, dir: &Path, session: &str) -> Result<Option<ChatSession>> {
    if session.trim().is_empty() {
        return Ok(None);
    }
    let looked_in = sessions::sessions_dir(agent, dir);
    if looked_in.is_none() && sessions::reads(agent) {
        return Ok(None);
    }
    match sessions::session_file(agent, dir, session) {
        Some(file) => Ok(Some(chat_session(sessions::read(agent, &file)))),
        None => anyhow::bail!(
            "{} has no session {} run in {}{}",
            agent,
            session,
            dir.display(),
            looked_in
                .map(|looked_in| format!(" (looked in {})", looked_in.display()))
                .unwrap_or_default()
        ),
    }
}

fn chat_session(read: Option<tam_proto::SessionInfo>) -> ChatSession {
    read.map(|s| ChatSession {
        title: s.title,
        last_prompt: s.last_prompt,
    })
    .unwrap_or_default()
}

/// Holds the state only while it reads: a daemon shut down lets go of its
/// ledger at once (a test starts the next one in the same process).
async fn chat_session_loop(
    state: Weak<Mutex<DaemonState>>,
    every: Duration,
    mut reads: sessions::Reads,
) {
    // The first pass ran before the daemon took clients.
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(state) = state.upgrade() else {
            break;
        };
        if state.lock().await.shutdown {
            break;
        }
        refresh_chat_sessions(&state, &mut reads).await;
    }
}

/// Read again what the agents' files say of each open chat's session (a
/// file unchanged since `reads` read it is not), and push `ChatUpdated` for
/// each chat where it changed.
async fn refresh_chat_sessions(state: &Arc<Mutex<DaemonState>>, reads: &mut sessions::Reads) {
    // What to read comes from memory, under the lock; the files are found
    // and read without it.
    let chats: Vec<(ChatInfo, Option<ChatInSession>)> = {
        let state = state.lock().await;
        state
            .ledger
            .chats()
            .into_iter()
            .map(|chat| {
                let in_session = state.chat_in_session(&chat.id);
                (chat, in_session)
            })
            .collect()
    };
    if chats.is_empty() {
        *reads = sessions::Reads::default();
        return;
    }
    let mut taken = std::mem::take(reads);
    let read = tokio::task::spawn_blocking(move || {
        let read = chats
            .into_iter()
            .map(|(chat, in_session)| {
                let file = in_session.as_ref().and_then(|in_session| {
                    DaemonState::chat_session_file(&chat.provider, &chat.dir, in_session)
                });
                let said = chat_session(
                    file.as_deref()
                        .and_then(|file| taken.read(&chat.provider, file)),
                );
                (chat, in_session, said)
            })
            .collect::<Vec<_>>();
        taken.pass_done();
        (read, taken)
    })
    .await;
    let Ok((read, taken)) = read else {
        return;
    };
    *reads = taken;
    let mut state = state.lock().await;
    for (chat, in_session, said) in read {
        // Its agent went to another session meanwhile: the next pass reads it.
        if state.chat_in_session(&chat.id) != in_session {
            continue;
        }
        if let Some(chat) = state.ledger.set_chat_session(&chat.id, said) {
            state.broadcast(Event::ChatUpdated { chat });
        }
    }
}

/// The sessions of `agent` on the repository whose main checkout is `dir`,
/// newest first, but those an open chat holds.
async fn handle_chat_history(
    state: &Arc<Mutex<DaemonState>>,
    provider: Option<String>,
    dir: PathBuf,
) -> Response {
    let provider = provider.unwrap_or_else(tam_proto::default_provider);
    let dir = match run_git(move || main_checkout(&dir)).await {
        Ok(dir) => dir,
        Err(e) => {
            return Response::Error {
                message: format!("{e:#}"),
            }
        }
    };
    // A chat holds its current session, and the one its agent is in (a
    // new session, before its first turn is recorded).
    let held: HashSet<String> = {
        let state = state.lock().await;
        let chats = state.ledger.chats();
        chats
            .into_iter()
            .flat_map(|chat| {
                let running = state
                    .chat_in_session(&chat.id)
                    .and_then(|in_session| in_session.session);
                chat.session.into_iter().chain(running)
            })
            .collect()
    };
    let history = tokio::task::spawn_blocking(move || sessions::history(&provider, &dir))
        .await
        .unwrap_or_default();
    Response::Sessions {
        sessions: history
            .into_iter()
            .filter(|s| !held.contains(&s.id))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Autoclean (#65): chats past their time closed, at start and periodically
// (see `autoclean.rs`).
// ---------------------------------------------------------------------------

impl DaemonState {
    /// The user answered what agent `agent_id` waited on (a permission, a
    /// question): its task or chat wakes if snoozed, its project too, and a
    /// chat has a turn.
    fn user_answered(&mut self, agent_id: &str) {
        self.wake_agent(agent_id, "answer");
        let chat = self.agents.get(agent_id).and_then(Agent::owner);
        if let Some(chat) = chat.filter(|id| self.ledger.is_chat(id)) {
            let chat = chat.to_string();
            self.chat_turn(&chat);
        }
    }

    /// The open chats past their time at `now` that may be closed (see
    /// [`autoclean::may_close`]).
    fn chats_due(&self, now: u64) -> Vec<tam_proto::ChatInfo> {
        self.ledger
            .chats()
            .into_iter()
            .filter(|chat| chat.closes_at.is_some_and(|at| at <= now))
            .filter(|chat| {
                let agent = self.agents.get(&chat.id).map(|a| a.info(&chat.id));
                autoclean::may_close(agent.as_ref())
            })
            .collect()
    }
}

/// Close chats past their time every `every` (the first pass is at start).
/// Holds the state only during a pass: a daemon shut down lets go of its
/// ledger at once (a test starts the next one in the same process).
async fn autoclean_loop(
    state: Weak<Mutex<DaemonState>>,
    mut source: autoclean::Source,
    every: Duration,
) {
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let Some(state) = state.upgrade() else {
            break;
        };
        if state.lock().await.shutdown {
            break;
        }
        clean_chats(&state, &mut source).await;
    }
}

/// Close the chats past their time, as `CloseChat` does: chosen and closed
/// in one hold of the lock (a turn cannot come in between), their agents
/// killed after. The setting is read again first: when it changed, every
/// chat's `closes_at` did.
async fn clean_chats(state: &Arc<Mutex<DaemonState>>, source: &mut autoclean::Source) {
    let limit = source.limit();
    let agents: Vec<Agent> = {
        let mut state = state.lock().await;
        if state.ledger.set_chat_limit(limit) {
            for chat in state.ledger.chats() {
                state.broadcast(Event::ChatUpdated { chat });
            }
        }
        let due = state.chats_due(crate::ledger::now());
        due.into_iter()
            .filter_map(|chat| {
                let (agent, closed) = state.close_chat(&chat.id, None, "tam's autoclean");
                if closed.is_ok() {
                    let now = crate::ledger::now();
                    state.activity.record(
                        "chat.autoclean",
                        json!({
                            "chat": chat.id,
                            "agent_running": agent.is_some(),
                            "since_turn_s": chat.last_turn_at.map(|t| now.saturating_sub(t)),
                            "since_created_s": now.saturating_sub(chat.created_at),
                        }),
                    );
                }
                match closed {
                    Ok(_) => info!(
                        chat = %chat.id,
                        name = ?chat.name,
                        last_turn_at = ?chat.last_turn_at,
                        closes_at = ?chat.closes_at,
                        "chat closed by autoclean: no turn for too long"
                    ),
                    Err(e) => error!(
                        chat = %chat.id,
                        "autoclean stopped the agent, but the chat is kept: {e:#}"
                    ),
                }
                agent
            })
            .collect()
    };
    if !agents.is_empty() {
        let _ = tokio::task::spawn_blocking(move || {
            for agent in agents {
                agent.kill_and_drop();
            }
        })
        .await;
    }
}

// ---------------------------------------------------------------------------
// Names typed at the command line (#66)
// ---------------------------------------------------------------------------

/// Find the member or chat `target` names (`Request::ResolveTarget`): the
/// rule `SendMessage` applies to its recipient, so a name means the same
/// thing to every command.
async fn handle_resolve_target(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    from: Option<&str>,
) -> Response {
    let state = state.lock().await;
    let caller = state.sender_member(from);
    match state.ledger.resolve_recipient(caller.as_deref(), target) {
        Ok(Owner::Member(task, member)) => Response::Member {
            runs: state.ledger.runs_of(&member.id),
            task: Box::new(task),
            member: Box::new(member),
        },
        Ok(Owner::Chat(chat)) => Response::Chat {
            runs: state.ledger.runs_of(&chat.id),
            chat: Box::new(chat),
        },
        // After every other kind: a shell's id.
        Err(_) if state.shells.contains_key(target) => Response::Shell {
            shell: Box::new(state.shells[target].info(target)),
        },
        Err(e) => Response::Error {
            message: format!("{e:#}"),
        },
    }
}

// ---------------------------------------------------------------------------
// Shells (#81): the user's `$SHELL` on a task member's worktree or a
// repository's main checkout (see `shell.rs`). In memory only.
// ---------------------------------------------------------------------------

impl DaemonState {
    /// The open shells, in the order they were opened.
    fn shells_in_order(&self) -> Vec<tam_proto::ShellInfo> {
        let mut shells: Vec<(&String, &Shell)> = self.shells.iter().collect();
        shells.sort_by_key(|(_, shell)| shell.seq());
        shells
            .into_iter()
            .map(|(id, shell)| shell.info(id))
            .collect()
    }

    /// Where a shell on task member `target` opens: its worktree, unless
    /// the worktree is gone or broken, or its task is being dropped.
    fn member_place(&self, target: &str) -> Result<(Place, PathBuf, Option<String>), String> {
        let (task, member) = self.ledger.resolve(target).map_err(|e| format!("{e:#}"))?;
        let label = task.member_label(&member);
        if self.dropping.contains(&task.name) {
            return Err(format!("task '{}' is being dropped", task.name));
        }
        match self.ledger.health(&member.id) {
            Some(MemberHealth::Gone { .. }) => {
                return Err(format!(
                    "the worktree of '{label}' is gone ({})",
                    member.dir.display()
                ))
            }
            Some(MemberHealth::Broken { problem }) => {
                return Err(format!("the worktree of '{label}' is broken: {problem}"))
            }
            Some(MemberHealth::Ok { .. }) | None => {}
        }
        Ok((Place::Member(member.id), member.dir, Some(member.repo)))
    }

    /// Where a shell asked for in `dir` (resolved; `checkout`: the main
    /// checkout holding it, if one does) belongs: to the member whose
    /// worktree holds it (refused as `member_place` refuses), else to the
    /// main checkout, else to the directory. It opens in `dir` itself.
    fn dir_place(
        &self,
        dir: PathBuf,
        checkout: Option<PathBuf>,
    ) -> Result<(Place, PathBuf, Option<String>), String> {
        if let Some((_, member)) = self.ledger.member_at(&dir) {
            let (place, _, repo) = self.member_place(&member.id)?;
            return Ok((place, dir, repo));
        }
        Ok(match checkout {
            Some(root) => {
                let repo = repo_name(&root);
                (Place::Checkout(root), dir, Some(repo))
            }
            None => (Place::Dir(dir.clone()), dir, None),
        })
    }
}

impl DaemonState {
    /// Why the agent `from` may not read terminal `id` (`tam output`, #122);
    /// `None`: it may. It reads shells, never an agent's terminal: those in its
    /// task's worktrees, or for a chat those on its main checkout, and all of
    /// the project it supervises. As for `tam
    /// ask`, who calls is what `$TAM_AGENT_ID` says: an agent that unsets it
    /// passes for the user.
    fn refuse_reading(&self, from: &str, id: &str) -> Option<String> {
        let Some(shell) = self.shells.get(id) else {
            return Some(match self.agents.contains_key(id) {
                true => format!("'{id}' is an agent, not a shell"),
                false => not_found(id),
            });
        };
        let reader = self.sender_member(Some(from));
        let supervised = reader.as_deref().and_then(|r| self.ledger.supervised_by(r));
        if supervised.is_some_and(|project| self.shell_project(shell) == Some(project.id)) {
            return None;
        }
        match (reader.and_then(|r| self.ledger.owner(&r)), shell.place()) {
            (Some(Owner::Member(task, _)), Place::Member(member))
                if task.members.iter().any(|m| m.id == *member) =>
            {
                None
            }
            (Some(Owner::Chat(chat)), Place::Checkout(root))
                if worktree::same_path(root, &chat.dir) =>
            {
                None
            }
            (Some(Owner::Member(..)), _) => Some(format!(
                "shell {id} is not in a worktree of your task: an agent reads the shells of its \
                 own and its peers' worktrees (tam peers lists them)"
            )),
            (Some(Owner::Chat(chat)), _) => Some(format!(
                "shell {id} is not on the main checkout of {}: a chat's agent reads the shells \
                 open there",
                chat.repo
            )),
            (None, _) => Some(format!(
                "agent '{from}' is no task member's nor chat's: it reads no shell"
            )),
        }
    }
}

/// The name of the repository whose main checkout is `root`: its
/// directory's.
fn repo_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string())
}

/// A directory a shell is asked to open in, resolved, and the main
/// checkout holding it when one does (not when it is in a linked
/// worktree). Runs git.
fn shell_dir(dir: &Path) -> Result<(PathBuf, Option<PathBuf>)> {
    if !dir.is_absolute() {
        anyhow::bail!("{}: not an absolute path", dir.display());
    }
    if !dir.is_dir() {
        anyhow::bail!("{}: no such directory", dir.display());
    }
    let dir = worktree::resolve_path(dir);
    let checkout = tam_worktree::git::toplevel(&dir)
        .and_then(|top| Ok((top, tam_worktree::git::repo_root(&dir)?)))
        .ok()
        .filter(|(top, root)| worktree::same_path(top, root))
        .map(|(_, root)| worktree::resolve_path(&root));
    Ok((dir, checkout))
}

/// Open a shell on a member's worktree, a main checkout or a directory,
/// numbered in its place: the highest number open there plus one.
/// `project`: the one asked for, and the caller's agent id.
async fn handle_open_shell(
    state: &Arc<Mutex<DaemonState>>,
    on: tam_proto::ShellPlace,
    launch: crate::agent::Launch,
    project: (Option<&str>, Option<&str>),
) -> Response {
    let error = |message: String| Response::Error {
        message: format!("cannot open a shell: {message}"),
    };
    let place = match on {
        tam_proto::ShellPlace::Member(target) => {
            let state = state.lock().await;
            return match state.member_place(&target) {
                Ok(place) => open_shell(state, place, launch, project),
                Err(why) => error(why),
            };
        }
        // Git runs before the lock.
        tam_proto::ShellPlace::Checkout(dir) => match run_git(move || main_checkout(&dir)).await {
            Ok(dir) => {
                let repo = repo_name(&dir);
                (Place::Checkout(dir.clone()), dir, Some(repo))
            }
            Err(e) => return error(format!("{e:#}")),
        },
        tam_proto::ShellPlace::Dir(dir) => {
            let (dir, checkout) = match run_git(move || shell_dir(&dir)).await {
                Ok(found) => found,
                Err(e) => return error(format!("{e:#}")),
            };
            let state = state.lock().await;
            return match state.dir_place(dir, checkout) {
                Ok(place) => open_shell(state, place, launch, project),
                Err(why) => error(why),
            };
        }
    };
    open_shell(state.lock().await, place, launch, project)
}

/// Open the shell, in one hold of the lock: its task cannot be claimed by a
/// drop in between, nor its number taken.
fn open_shell(
    mut state: tokio::sync::MutexGuard<'_, DaemonState>,
    (place, dir, repo): (Place, PathBuf, Option<String>),
    mut launch: crate::agent::Launch,
    (project, from): (Option<&str>, Option<&str>),
) -> Response {
    let project = match state.project_for(project, from) {
        Ok(project) => project,
        Err(why) => {
            return Response::Error {
                message: format!("cannot open a shell: {why}"),
            }
        }
    };
    // A shell that exited no longer holds its number.
    state.reap_shells();
    let number = shell::next_number(
        state
            .shells
            .values()
            .filter(|s| *s.place() == place)
            .map(Shell::number),
    );
    let id = shell::new_id(|id| state.shells.contains_key(id) || state.agents.contains_key(id));
    let seq = state.next_shell;
    let opening = shell::Opening {
        place,
        dir,
        repo,
        number,
        seq,
        project,
    };
    launch.member = match &opening.place {
        Place::Member(id) => Some(id.clone()),
        Place::Checkout(_) | Place::Dir(_) => None,
    };
    match Shell::open(opening, &launch) {
        Ok(opened) => {
            let info = opened.info(&id);
            info!(
                id = %id,
                member = ?info.member,
                dir = %info.dir.display(),
                number,
                "shell opened"
            );
            state.next_shell += 1;
            state.shells.insert(id, opened);
            state.broadcast(Event::ShellOpened {
                shell: info.clone(),
            });
            Response::Shell {
                shell: Box::new(info),
            }
        }
        Err(e) => Response::Error {
            message: format!("cannot open a shell: {e:#}"),
        },
    }
}

/// Name a shell (blank: `Shell #3` again). Replies the shell; clients are
/// told.
async fn handle_rename_shell(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    name: Option<&str>,
) -> Response {
    let name = match shell::name(name) {
        Ok(name) => name,
        Err(why) => {
            return Response::Error {
                message: format!("cannot rename shell '{id}': {why}"),
            }
        }
    };
    let mut state = state.lock().await;
    state.reap_shells();
    let Some(shell) = state.shells.get_mut(id) else {
        return Response::Error {
            message: not_found(id),
        };
    };
    shell.rename(name);
    let info = shell.info(id);
    state.broadcast(Event::ShellUpdated {
        shell: info.clone(),
    });
    Response::Shell {
        shell: Box::new(info),
    }
}

/// Close a shell: take it out of the table (clients are told), hang it up
/// and wait for it outside the lock. Replies the shell as it was.
async fn handle_close_shell(state: &Arc<Mutex<DaemonState>>, id: &str) -> Response {
    let (shell, info) = {
        let mut state = state.lock().await;
        let Some(shell) = state.shells.remove(id) else {
            return Response::Error {
                message: not_found(id),
            };
        };
        let info = shell.info(id);
        state.broadcast(Event::ShellClosed { id: id.to_string() });
        (shell, info)
    };
    info!(id = %id, "closing shell");
    let _ = tokio::task::spawn_blocking(move || shell.close()).await;
    Response::Shell {
        shell: Box::new(info),
    }
}
