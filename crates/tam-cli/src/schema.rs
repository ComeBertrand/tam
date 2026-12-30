//! The JSON documents tam prints for agents and scripts: `--json` of `ps`,
//! `new`, `run`, `wait`, `result`, `merge`, `split`, of the chat commands
//! (`chat`, `close`, `rename`, `keep`), of `project`, `snooze`, `wake`, `ask`,
//! `shell` and `output`, version [`SCHEMA_VERSION`]. Built from the daemon's
//! types but kept apart from them, so that the wire protocol can change
//! without changing them. Documented in `docs/scripting.md`: a change here is
//! a change there.
//!
//! Every key is always present, `null` when it has no value.

use std::path::{Path, PathBuf};

use serde::Serialize;
use tam_proto::{
    AgentError, AgentInfo, AskQuestion, Background, ChatInfo, DeniedTool, MemberHealth, MemberInfo,
    MemberOutcome, Pending, Placed, RunInfo, ShellInfo, Snooze, TaskInfo,
};

use crate::ask::Asking;
use crate::chat::Chat;
use crate::client::{Listed, Target};
use crate::project::Project;
use crate::task::{Member, Task};

/// Version of the documents. Raised when one changes incompatibly (a key
/// removed, renamed or retyped); new keys keep it.
pub const SCHEMA_VERSION: u32 = 1;

/// A failed command: what scripts read on stdout with `--json`, alone or
/// with what could still be reported.
#[derive(Debug, Serialize)]
pub struct ErrorInfo {
    /// `failed`, `unreachable`, `no_result`, `not_found`, `timeout` or
    /// `daemon` (see `script::ErrorKind`).
    pub kind: &'static str,
    pub message: String,
}

/// A failure with nothing else to report.
#[derive(Serialize)]
pub struct Failure {
    pub schema_version: u32,
    pub error: ErrorInfo,
}

/// `tam ps --json`: the tasks, most urgent first; the chats, most urgent
/// first, then in creation order; the shells, in the order they were
/// opened; the projects, in creation order. What is in a project is listed
/// with the rest, `project` saying which.
#[derive(Serialize)]
pub struct Ps {
    pub schema_version: u32,
    pub tasks: Vec<PsTask>,
    pub chats: Vec<PsChat>,
    pub shells: Vec<PsShell>,
    pub projects: Vec<PsProject>,
}

/// What a document is about: a task (`"task": NAME`), a chat (`"chat":
/// ID`, where a task's document has `task`), or a project (`"project":
/// NAME`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Subject {
    Task(String),
    Chat(String),
    Project(String),
}

impl Subject {
    pub fn of(target: &Target) -> Self {
        match target {
            Target::Member(task, _) => Self::Task(task.name.clone()),
            Target::Chat(chat, _) => Self::Chat(chat.id.clone()),
            Target::Shell(shell) => unreachable!("{} is a shell", shell.id),
        }
    }
}

/// How `tam` shows a member (`fix/api`) or a chat. A chat's is not always a
/// name tam takes back.
pub fn label(target: &Target) -> String {
    match target {
        Target::Member(task, member) => task.member_label(member),
        Target::Chat(chat, _) => chat.label(),
        Target::Shell(shell) => shell.label(),
    }
}

/// `tam ask list --json`: the questions agents wait on, the oldest first.
#[derive(Serialize)]
pub struct Asks {
    pub schema_version: u32,
    pub asks: Vec<AskView>,
}

/// `tam ask read --json`: one of them.
#[derive(Serialize)]
pub struct AskDoc {
    pub schema_version: u32,
    #[serde(flatten)]
    pub ask: AskView,
}

/// The questions an agent asks its user together.
#[derive(Serialize)]
pub struct AskView {
    /// Names it to `tam ask answer`; `null` when only the agent's terminal
    /// takes the answer.
    pub ask: Option<String>,
    /// `task`, or `chat` for a chat's agent.
    #[serde(flatten)]
    pub of: Subject,
    /// The member's id, or the chat's.
    pub id: String,
    pub label: String,
    /// The member (or chat) whose agent started it, which may answer; `null`
    /// when the user did.
    pub by: Option<String>,
    /// Whether it waits for the agent that supervises its project, which may
    /// answer too, rather than for the user.
    pub with_supervisor: bool,
    /// Unix timestamp (seconds) of when it asked.
    pub since: Option<u64>,
    pub questions: Vec<QuestionView>,
}

#[derive(Serialize)]
pub struct QuestionView {
    pub question: String,
    /// A label of a word or two.
    pub header: Option<String>,
    pub multi_select: bool,
    /// Empty when it takes an answer in one's own words only; also when `ask`
    /// is `null`, whatever the agent's terminal offers.
    pub options: Vec<OptionView>,
}

#[derive(Serialize)]
pub struct OptionView {
    pub label: String,
    pub description: Option<String>,
}

impl AskView {
    pub fn new(asking: &Asking) -> Self {
        let questions = match asking.questions() {
            Some((_, questions)) => questions.iter().map(QuestionView::new).collect(),
            None => vec![QuestionView {
                question: asking.summary().to_string(),
                header: None,
                multi_select: false,
                options: Vec::new(),
            }],
        };
        Self {
            ask: asking.questions().map(|(id, _)| id.to_string()),
            of: Subject::of(&asking.of),
            id: asking.agent.id.clone(),
            label: label(&asking.of),
            by: match &asking.of {
                Target::Member(_, member) => member.by.clone(),
                _ => None,
            },
            with_supervisor: asking.agent.detail.with_supervisor,
            since: asking.agent.state_since,
            questions,
        }
    }
}

impl QuestionView {
    fn new(question: &AskQuestion) -> Self {
        let options = question.options.iter().map(|o| OptionView {
            label: o.label.clone(),
            description: o.description.clone(),
        });
        Self {
            question: question.question.clone(),
            header: question.header.clone(),
            multi_select: question.multi_select,
            options: options.collect(),
        }
    }
}

/// `tam ask answer --json`: the answers, as the agent gets them.
#[derive(Serialize)]
pub struct AnswerDoc {
    pub schema_version: u32,
    pub ask: String,
    /// `task`, or `chat` for a chat's agent.
    #[serde(flatten)]
    pub of: Subject,
    pub id: String,
    pub label: String,
    pub answers: Vec<Answered>,
}

#[derive(Serialize)]
pub struct Answered {
    pub question: String,
    pub answer: String,
}

/// A task in `tam ps --json`. The keys before `created_at` are those of
/// `tam ps --json` before versions (a bare array of these).
#[derive(Serialize)]
pub struct PsTask {
    pub name: String,
    /// The most urgent of the members' statuses.
    pub status: String,
    /// The first member's worktree.
    pub dir: Option<PathBuf>,
    /// The agent (provider) running for the first member.
    pub agent: Option<String>,
    /// Context window use of the first member's agent.
    pub context_percent: Option<u8>,
    pub run_count: usize,
    /// Unix timestamp (seconds) of the latest task or run event.
    pub last_activity: Option<u64>,
    pub created_at: u64,
    /// Out of the list for a time (`tam snooze`); `null` when awake.
    pub snooze: Option<SnoozeView>,
    /// The name of the project it is part of; `null`: none.
    pub project: Option<String>,
    pub members: Vec<PsMember>,
}

#[derive(Serialize)]
pub struct SnoozeView {
    /// Unix timestamp (seconds) of when it was snoozed.
    pub at: u64,
    /// Unix timestamp (seconds) of its end; `null`: none, it lasts until
    /// something new happens.
    pub until: Option<u64>,
}

impl From<&Snooze> for SnoozeView {
    fn from(snooze: &Snooze) -> Self {
        Self {
            at: snooze.at,
            until: snooze.until,
        }
    }
}

/// `tam snooze --json` and `tam wake --json`: the task, chat or project, and
/// its snooze now.
#[derive(Serialize)]
pub struct SnoozeDoc {
    pub schema_version: u32,
    #[serde(flatten)]
    pub of: Subject,
    /// `null` when awake.
    pub snooze: Option<SnoozeView>,
}

impl SnoozeDoc {
    pub fn new(entry: &Listed) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            of: match entry {
                Listed::Task(task) => Subject::Task(task.name.clone()),
                Listed::Chat(chat) => Subject::Chat(chat.id.clone()),
                Listed::Project(project) => Subject::Project(project.name.clone()),
            },
            snooze: entry.snooze().as_ref().map(SnoozeView::from),
        }
    }
}

/// A task member in `tam ps --json`. The keys before `label` are those of
/// `tam ps --json` before versions.
#[derive(Serialize)]
pub struct PsMember {
    pub id: String,
    pub name: String,
    pub repo: String,
    pub branch: String,
    pub dir: PathBuf,
    /// `run`, `ready`, `block`, `question`, `error`, `idle`, `stale`, `gone`.
    pub status: String,
    /// The agent (provider) running for the member.
    pub agent: Option<String>,
    /// What the daemon saw of the worktree in git: `{"state": "ok"|"gone"|
    /// "broken", …}`; `null` until checked.
    pub health: Option<MemberHealth>,
    /// How to name the member: the task name, or TASK/MEMBER once the task
    /// has several.
    pub label: String,
    pub repo_root: Option<PathBuf>,
    /// The running agent's state: `working`, `blocked`, `ready`, `idle`,
    /// `question`, `error`.
    pub state: Option<String>,
    pub pid: Option<u32>,
    /// Clients attached to the agent.
    pub viewers: Option<usize>,
    pub context_percent: Option<u8>,
    /// The running agent's session as its hooks report it, else the session
    /// of the member's last run.
    pub session_id: Option<String>,
    /// What the agent waits on, while `blocked` or `question`.
    pub pending: Option<PendingView>,
    /// Why the agent's last turn failed, while `error`.
    pub turn_error: Option<TurnError>,
    /// The last tool call the agent's auto mode refused in this turn.
    pub denied: Option<Denied>,
    /// The start of the agent's last response (`tam result` has all of it).
    pub last_message: Option<String>,
    /// What still goes on after the agent's turn; `null` when nothing does, or
    /// while a turn runs.
    pub background: Option<BackgroundView>,
    /// Whether the user saw how the agent's last turn ended, while `ready`;
    /// `null` without an agent.
    pub seen: Option<bool>,
    /// Whether it is the chat that supervises its project that is to act on
    /// this state (`ready`, `question` or `error`), not the user; `null`
    /// without an agent.
    pub with_supervisor: Option<bool>,
    /// The id of the member or chat whose agent started it (it may be gone
    /// since); `null` when the user did.
    pub by: Option<String>,
    pub last_run: Option<Run>,
}

/// What an agent left in the background when its turn ended (#114).
#[derive(Serialize)]
pub struct BackgroundView {
    /// Whether it holds the end of the turn: the agent is `ready`, but not
    /// done. For a time only, the daemon's to say (`tam_daemon::background`).
    pub busy: bool,
    pub work: Vec<WorkView>,
}

#[derive(Serialize)]
pub struct WorkView {
    /// As the agent names it (`shell`, `subagent`, `monitor`, …); `wakeup`
    /// or `schedule` for a prompt it scheduled, once or again and again.
    pub kind: String,
    /// One line: what it is, else its command; the prompt scheduled.
    pub summary: String,
    /// Unix timestamp (seconds) at which a prompt comes next, if known.
    pub at: Option<u64>,
}

impl From<&Background> for BackgroundView {
    fn from(background: &Background) -> Self {
        let work = background.work.iter().map(|w| WorkView {
            kind: w.kind.clone(),
            summary: w.summary.clone(),
            at: w.at,
        });
        Self {
            busy: background.busy,
            work: work.collect(),
        }
    }
}

#[derive(Serialize)]
pub struct PendingView {
    /// The tool asking for permission, or the question tool.
    pub tool: Option<String>,
    /// One line: the command, file, or question.
    pub summary: String,
}

#[derive(Serialize)]
pub struct TurnError {
    /// As the agent reports it, e.g. `rate_limit`.
    pub kind: String,
    pub message: Option<String>,
}

#[derive(Serialize)]
pub struct Denied {
    pub tool: String,
    pub summary: Option<String>,
    pub reason: Option<String>,
}

/// An agent run of a member.
#[derive(Serialize)]
pub struct Run {
    pub provider: String,
    pub session_id: Option<String>,
    pub started_at: u64,
    /// `null` while it runs.
    pub ended_at: Option<u64>,
    /// -1 when it was stopped.
    pub exit_code: Option<i32>,
}

/// `tam new --json` and `tam run --json`: the task, and its members (`new`)
/// or the one started (`run`), each with the agent started for it.
#[derive(Serialize)]
pub struct Receipt {
    pub schema_version: u32,
    /// `task`, or `chat` for a chat's agent.
    #[serde(flatten)]
    pub of: Subject,
    pub members: Vec<Started>,
    /// Why an agent could not start; `null` when all did.
    pub error: Option<ErrorInfo>,
}

#[derive(Serialize)]
pub struct Started {
    pub id: String,
    /// A chat's: `null` when unnamed.
    pub name: Option<String>,
    pub label: String,
    pub repo: String,
    /// Left out for a chat (it has none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub dir: PathBuf,
    /// The agent (provider) started; `null` when none was.
    pub agent: Option<String>,
    /// The agent session it resumed; `null` for a new one (it shows in
    /// `tam ps --json` once the agent reports it).
    pub resumed_session: Option<String>,
}

/// `tam wait --json` and `tam result --json`: what the agents of the task's
/// members (or of the one named) are doing, and their last responses.
#[derive(Serialize)]
pub struct Outcomes {
    pub schema_version: u32,
    /// `task`, or `chat` for a chat's agent.
    #[serde(flatten)]
    pub of: Subject,
    pub members: Vec<Outcome>,
    /// Why the command failed (timed out, gave up, a response missing);
    /// `null` when it did not.
    pub error: Option<ErrorInfo>,
}

#[derive(Serialize)]
pub struct Outcome {
    pub id: String,
    /// A chat's: `null` when unnamed.
    pub name: Option<String>,
    pub label: String,
    /// `working`, `blocked`, `ready`, `idle`, `question`, `error`, or `exit`
    /// when no agent runs for the member.
    pub state: String,
    /// The running agent (provider), else the agent of the last run.
    pub agent: Option<String>,
    pub session_id: Option<String>,
    /// How the last run ended (-1: stopped), while no agent runs.
    pub exit_code: Option<i32>,
    pub pending: Option<PendingView>,
    pub turn_error: Option<TurnError>,
    /// The response that ended the last turn of the member's latest run, in
    /// full.
    pub response: Option<String>,
    /// Unix timestamp (seconds) of the end of that turn.
    pub response_at: Option<u64>,
    /// What still goes on after that turn; `null` when nothing does, or while
    /// a turn runs.
    pub background: Option<BackgroundView>,
}

impl Ps {
    pub fn new(
        tasks: Vec<(TaskInfo, Vec<RunInfo>)>,
        chats: Vec<(ChatInfo, Vec<RunInfo>)>,
        shells: Vec<ShellInfo>,
        agents: &[AgentInfo],
        projects: &[Project],
    ) -> Self {
        let named = |id: Option<&str>| {
            let project = projects.iter().find(|p| Some(&*p.info.id) == id)?;
            Some(project.info.name.clone())
        };
        let task_of = |member: &str| {
            tasks
                .iter()
                .find(|(t, _)| t.member(member).is_some())
                .map(|(t, _)| t)
        };
        let shells: Vec<PsShell> = shells
            .iter()
            .map(|shell| {
                let task = shell.member.as_deref().and_then(task_of);
                // A shell in a worktree has no project of its own: its task's.
                let project = match task {
                    Some(task) => named(task.project.as_deref()),
                    None => named(shell.project.as_deref()),
                };
                PsShell::new(shell, task.map(|t| t.name.clone()), project)
            })
            .collect();
        let mut tasks: Vec<(u8, PsTask)> = tasks
            .into_iter()
            .map(|(info, runs)| {
                let created_at = info.created_at;
                let task = Task::from_info(info, agents);
                let entry = PsTask {
                    name: task.name.clone(),
                    status: task.status().to_string(),
                    dir: task.dir().map(|d| d.to_path_buf()),
                    agent: task.agent_info().map(|a| a.provider.clone()),
                    context_percent: task.agent_info().and_then(|a| a.context_percent),
                    run_count: task.run_count,
                    last_activity: task.last_activity,
                    created_at,
                    snooze: task.snooze.as_ref().map(SnoozeView::from),
                    project: named(task.project.as_deref()),
                    members: task
                        .members
                        .iter()
                        .map(|m| PsMember::new(&task, m, &runs))
                        .collect(),
                };
                (task.status().sort_priority(), entry)
            })
            .collect();
        tasks.sort_by(|(a, x), (b, y)| (a, &x.name).cmp(&(b, &y.name)));
        let mut chats: Vec<(Chat, Vec<RunInfo>)> = chats
            .into_iter()
            .map(|(info, runs)| (Chat::new(info, agents), runs))
            .collect();
        // Stable: creation order among equals.
        chats.sort_by_key(|(chat, _)| chat.status().sort_priority());
        Self {
            schema_version: SCHEMA_VERSION,
            tasks: tasks.into_iter().map(|(_, t)| t).collect(),
            chats: chats
                .iter()
                .map(|(chat, runs)| PsChat::new(chat, runs, named(chat.info.project.as_deref())))
                .collect(),
            shells,
            projects: projects.iter().map(PsProject::new).collect(),
        }
    }
}

impl PsMember {
    fn new(task: &Task, member: &Member, runs: &[RunInfo]) -> Self {
        let info = &member.info;
        let last_run = runs.iter().rev().find(|r| r.member == info.id);
        let agent = member.agent_info.as_ref();
        let detail = agent.map(|a| a.detail.as_ref());
        Self {
            id: info.id.clone(),
            name: info.name.clone(),
            repo: info.repo.clone(),
            branch: info.branch.clone(),
            dir: info.dir.clone(),
            status: task.member_status(member).to_string(),
            agent: agent.map(|a| a.provider.clone()),
            health: info.health.clone(),
            label: task.member_label(member),
            repo_root: info.repo_root.clone(),
            state: agent.map(|a| a.state.to_string()),
            pid: agent.and_then(|a| a.pid),
            viewers: agent.map(|a| a.viewers),
            context_percent: agent.and_then(|a| a.context_percent),
            session_id: detail
                .and_then(|d| d.session_id.clone())
                .or_else(|| last_run.and_then(|r| r.session_id.clone())),
            pending: detail
                .and_then(|d| d.pending.as_ref())
                .map(PendingView::from),
            turn_error: detail.and_then(|d| d.error.as_ref()).map(TurnError::from),
            denied: detail.and_then(|d| d.denied.as_ref()).map(Denied::from),
            last_message: detail.and_then(|d| d.last_message.clone()),
            background: detail
                .and_then(|d| d.background.as_ref())
                .map(BackgroundView::from),
            seen: detail.map(|d| d.seen),
            with_supervisor: detail.map(|d| d.with_supervisor),
            by: info.by.clone(),
            last_run: last_run.map(Run::from),
        }
    }
}

impl From<&Pending> for PendingView {
    fn from(p: &Pending) -> Self {
        Self {
            tool: p.tool.clone(),
            summary: p.summary.clone(),
        }
    }
}

impl From<&AgentError> for TurnError {
    fn from(e: &AgentError) -> Self {
        Self {
            kind: e.kind.clone(),
            message: e.message.clone(),
        }
    }
}

impl From<&DeniedTool> for Denied {
    fn from(d: &DeniedTool) -> Self {
        Self {
            tool: d.tool.clone(),
            summary: d.summary.clone(),
            reason: d.reason.clone(),
        }
    }
}

impl From<&RunInfo> for Run {
    fn from(r: &RunInfo) -> Self {
        Self {
            provider: r.provider.clone(),
            session_id: r.session_id.clone(),
            started_at: r.started_at,
            ended_at: r.ended_at,
            exit_code: r.exit_code,
        }
    }
}

impl Started {
    /// A member with no agent started (yet).
    pub fn new(task: &TaskInfo, member: &MemberInfo) -> Self {
        Self {
            id: member.id.clone(),
            name: Some(member.name.clone()),
            label: task.member_label(member),
            repo: member.repo.clone(),
            branch: Some(member.branch.clone()),
            dir: member.dir.clone(),
            agent: None,
            resumed_session: None,
        }
    }

    /// A chat, with no agent started (yet).
    pub fn chat(chat: &ChatInfo) -> Self {
        Self {
            id: chat.id.clone(),
            name: chat.name.clone(),
            label: chat.label(),
            repo: chat.repo.clone(),
            branch: None,
            dir: chat.dir.clone(),
            agent: None,
            resumed_session: None,
        }
    }
}

impl Outcomes {
    pub fn new(task: &TaskInfo, outcomes: &[MemberOutcome], error: Option<ErrorInfo>) -> Self {
        let name = |o: &MemberOutcome| {
            task.member(&o.member)
                .map(|m| m.name.clone())
                .unwrap_or_else(|| o.label.clone())
        };
        Self {
            schema_version: SCHEMA_VERSION,
            of: Subject::Task(task.name.clone()),
            members: outcomes
                .iter()
                .map(|o| Outcome::new(Some(name(o)), o))
                .collect(),
            error,
        }
    }

    /// A chat's agent: the chat is the one entry of `members`.
    pub fn chat(chat: &ChatInfo, outcomes: &[MemberOutcome], error: Option<ErrorInfo>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            of: Subject::Chat(chat.id.clone()),
            members: outcomes
                .iter()
                .map(|o| Outcome::new(chat.name.clone(), o))
                .collect(),
            error,
        }
    }
}

impl Outcome {
    fn new(name: Option<String>, o: &MemberOutcome) -> Self {
        Self {
            id: o.member.clone(),
            name,
            label: o.label.clone(),
            state: o.state.to_string(),
            agent: o.provider.clone(),
            session_id: o.session_id.clone(),
            exit_code: o.exit_code,
            pending: o.pending.as_ref().map(PendingView::from),
            turn_error: o.error.as_ref().map(TurnError::from),
            response: o.response.as_ref().map(|r| r.text.clone()),
            response_at: o.response.as_ref().map(|r| r.at),
            background: o.background.as_ref().map(BackgroundView::from),
        }
    }
}

/// `tam merge --json` and `tam split --json`: the task the members moved
/// into, the tasks they came from, and the members of the tasks involved.
#[derive(Serialize)]
pub struct Moved {
    pub schema_version: u32,
    /// The merged task, or the new one.
    pub task: String,
    /// The tasks merged into it (gone now), or the task split from.
    pub from: Vec<String>,
    /// The name the task had before, when the merge gave it another.
    pub renamed_from: Option<String>,
    /// The merged task's members; the member split out, then those left in
    /// the task it came from.
    pub members: Vec<MovedMember>,
    /// `null`: a merge or split is all or nothing (a failure is the error
    /// document).
    pub error: Option<ErrorInfo>,
}

#[derive(Serialize)]
pub struct MovedMember {
    pub id: String,
    /// Its task now.
    pub task: String,
    pub name: String,
    pub label: String,
    /// Its label before: names that went with it no longer resolve.
    pub previous_label: Option<String>,
    /// Whether it moved to `task` (else it was there already, or stayed in
    /// the task split from).
    pub moved: bool,
    pub repo: String,
    pub branch: String,
    pub dir: PathBuf,
    /// The agent (provider) running for the member: it keeps running.
    pub agent: Option<String>,
    /// Whether its agent is told of the change at its next prompt or tool
    /// call (agents with hooks).
    pub notified: bool,
}

/// A chat in `tam ps --json` (#66). The keys from `agent` on are those of a
/// task member (`PsMember`).
#[derive(Serialize)]
pub struct PsChat {
    /// `c-` and 8 hex digits: how to name the chat to tam.
    pub id: String,
    /// The name the user gave it; `null` when unnamed.
    pub name: Option<String>,
    /// How tam shows it (its name, else `title`, else its id): not always
    /// a name tam takes back.
    pub label: String,
    /// The name of its session: in Claude the user's `/rename`, else the
    /// title Claude generated; in pi the user's `/name`, else its first
    /// prompt; `null` when it has none. From the files of its agent.
    pub title: Option<String>,
    /// The latest prompt in its session, from the files of its agent.
    pub last_prompt: Option<String>,
    pub repo: String,
    /// The repository's main checkout, where its agent runs.
    pub dir: PathBuf,
    /// The agent it runs: `claude`, or `pi`.
    pub provider: String,
    /// `run`, `ready`, `block`, `question`, `error` or `idle`.
    pub status: String,
    /// Kept: never closed for want of turns.
    pub keep: bool,
    /// Unix timestamp (seconds) from which autoclean closes it (once its
    /// agent is not running, or done and at the prompt with nobody attached);
    /// `null` when kept, snoozed (or its project is), or supervising a project,
    /// or autoclean is off.
    pub closes_at: Option<u64>,
    /// Out of the list for a time (`tam snooze`); `null` when awake.
    pub snooze: Option<SnoozeView>,
    /// The name of the project it is part of; `null`: none.
    pub project: Option<String>,
    pub created_at: u64,
    /// Unix timestamp (seconds) of the latest prompt the user gave its
    /// agent.
    pub last_turn_at: Option<u64>,
    pub run_count: usize,
    pub agent: Option<String>,
    pub state: Option<String>,
    pub pid: Option<u32>,
    pub viewers: Option<usize>,
    pub context_percent: Option<u8>,
    /// The running agent's session as its hooks report it, else the session
    /// its agent resumes next.
    pub session_id: Option<String>,
    pub pending: Option<PendingView>,
    pub turn_error: Option<TurnError>,
    pub denied: Option<Denied>,
    pub last_message: Option<String>,
    pub background: Option<BackgroundView>,
    pub seen: Option<bool>,
    pub with_supervisor: Option<bool>,
    pub last_run: Option<Run>,
}

impl PsChat {
    fn new(chat: &Chat, runs: &[RunInfo], project: Option<String>) -> Self {
        let info = &chat.info;
        let agent = chat.agent.as_ref();
        let detail = agent.map(|a| a.detail.as_ref());
        Self {
            id: info.id.clone(),
            name: info.name.clone(),
            label: info.label(),
            title: info.title.clone(),
            last_prompt: info.last_prompt.clone(),
            repo: info.repo.clone(),
            dir: info.dir.clone(),
            provider: info.provider.clone(),
            status: chat.status().to_string(),
            keep: info.keep,
            closes_at: info.closes_at,
            snooze: info.snooze.as_deref().map(SnoozeView::from),
            project,
            created_at: info.created_at,
            last_turn_at: info.last_turn_at,
            run_count: info.run_count,
            agent: agent.map(|a| a.provider.clone()),
            state: agent.map(|a| a.state.to_string()),
            pid: agent.and_then(|a| a.pid),
            viewers: agent.map(|a| a.viewers),
            context_percent: agent.and_then(|a| a.context_percent),
            session_id: detail
                .and_then(|d| d.session_id.clone())
                .or_else(|| info.session.clone()),
            pending: detail
                .and_then(|d| d.pending.as_ref())
                .map(PendingView::from),
            turn_error: detail.and_then(|d| d.error.as_ref()).map(TurnError::from),
            denied: detail.and_then(|d| d.denied.as_ref()).map(Denied::from),
            last_message: detail.and_then(|d| d.last_message.clone()),
            background: detail
                .and_then(|d| d.background.as_ref())
                .map(BackgroundView::from),
            seen: detail.map(|d| d.seen),
            with_supervisor: detail.map(|d| d.with_supervisor),
            last_run: runs.last().map(Run::from),
        }
    }
}

/// `tam close --json`, `tam rename --json` and `tam keep --json`: the chat,
/// as it is now (as it was, for `close`: its session makes it again).
#[derive(Serialize)]
pub struct ChatDoc {
    pub schema_version: u32,
    /// The chat's id.
    pub chat: String,
    /// `null` when unnamed.
    pub name: Option<String>,
    pub label: String,
    pub repo: String,
    pub dir: PathBuf,
    pub keep: bool,
    /// The session its agent resumes (`tam chat REPO --session ID` makes a
    /// closed chat again); `null` before its first turn.
    pub session_id: Option<String>,
    pub created_at: u64,
    pub last_turn_at: Option<u64>,
    pub run_count: usize,
    /// Whether the chat is still open (`false` after `tam close`).
    pub open: bool,
}

impl ChatDoc {
    pub fn new(chat: &ChatInfo, open: bool) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            chat: chat.id.clone(),
            name: chat.name.clone(),
            label: chat.label(),
            repo: chat.repo.clone(),
            dir: chat.dir.clone(),
            keep: chat.keep,
            session_id: chat.session.clone(),
            created_at: chat.created_at,
            last_turn_at: chat.last_turn_at,
            run_count: chat.run_count,
            open,
        }
    }
}

/// A shell in `tam ps --json` (#83): the user's `$SHELL` on a task
/// member's worktree, a repository's main checkout or another directory.
/// No status: a shell runs until it exits or is closed.
#[derive(Serialize)]
pub struct PsShell {
    /// `sh-` and 8 hex digits: how to name the shell to tam.
    pub id: String,
    /// The name it was given (`tam rename`), else `Shell #3`.
    pub name: String,
    /// Its number among the shells of its place (a member, a main
    /// checkout, a directory).
    pub number: u32,
    /// The task of the member whose worktree it runs in; `null` on a main
    /// checkout.
    pub task: Option<String>,
    /// That member's id; `null` on a main checkout.
    pub member: Option<String>,
    /// The name of the project it is part of (in a worktree, its task's);
    /// `null`: none.
    pub project: Option<String>,
    /// `null` in a directory in no repository.
    pub repo: Option<String>,
    /// Where it runs: the member's worktree, or the main checkout.
    pub dir: PathBuf,
    /// Of its process (of the wrapper, which `exec`s the shell).
    pub pid: u32,
    /// Clients attached to it, or typing into it.
    pub viewers: usize,
    /// Unix timestamp (seconds) of when it was opened.
    pub opened_at: u64,
    /// What runs in its foreground (`cargo test`); `null` at its prompt.
    pub command: Option<String>,
    /// Its current directory, as it `cd`s; `null` when unknown.
    pub cwd: Option<PathBuf>,
}

impl PsShell {
    fn new(shell: &ShellInfo, task: Option<String>, project: Option<String>) -> Self {
        Self {
            id: shell.id.clone(),
            name: shell.label(),
            number: shell.number,
            task,
            member: shell.member.clone(),
            project,
            repo: shell.repo.clone(),
            dir: shell.dir.clone(),
            pid: shell.pid,
            viewers: shell.viewers,
            opened_at: shell.opened_at,
            command: shell.command.clone(),
            cwd: shell.cwd.clone(),
        }
    }
}

/// A project in `tam ps --json` and `tam project --json` (#116): a goal, with
/// the chat that supervises it and what is part of it.
#[derive(Serialize)]
pub struct PsProject {
    /// `p-` and 8 hex digits: how to name the project to tam, whatever its
    /// name.
    pub id: String,
    pub name: String,
    /// The most urgent status of what is in it, but what is snoozed.
    pub status: String,
    /// The id of the chat that supervises it.
    pub supervisor: String,
    /// The names of its tasks.
    pub tasks: Vec<String>,
    /// The ids of its chats, the supervisor's first.
    pub chats: Vec<String>,
    /// The ids of its shells, but those in its tasks' worktrees.
    pub shells: Vec<String>,
    /// Unix timestamp (seconds) of the latest activity of its tasks and prompt
    /// to its chats; a chat never prompted counts by its creation.
    pub last_activity: Option<u64>,
    pub created_at: u64,
    /// Out of the list for a time (`tam snooze`); `null` when awake.
    pub snooze: Option<SnoozeView>,
    /// The project's file: its goal, plan and decisions, which the agent that
    /// supervises it keeps. Of a project just closed, where it was moved;
    /// `null` when it was not, as when nobody wrote in it.
    pub file: Option<String>,
    /// How many of its agents may run at once, the one that supervises it
    /// apart: past that no agent starts another, but the user may.
    pub max_agents: u32,
    /// Its branch, from which its tasks start and where they are merged, the
    /// same name in each repository; `null`: none.
    pub branch: Option<String>,
    pub rules: RulesView,
}

/// What the user lets a project's agents do without asking (`tam project
/// allow`): permission rules, as Claude Code's settings take them.
#[derive(Serialize)]
pub struct RulesView {
    /// Those of its tasks: `{branch}` is the branch of the agent's worktree.
    pub tasks: Vec<String>,
    pub supervisor: Vec<String>,
}

impl PsProject {
    fn new(project: &Project) -> Self {
        let info = &project.info;
        Self {
            id: info.id.clone(),
            name: info.name.clone(),
            status: project.status().to_string(),
            supervisor: info.supervisor.clone(),
            tasks: project.tasks.iter().map(|t| t.name.clone()).collect(),
            chats: project.chats.iter().map(|c| c.info.id.clone()).collect(),
            shells: project.own_shells().map(|s| s.id.clone()).collect(),
            last_activity: project.last(),
            created_at: info.created_at,
            snooze: info.snooze.as_deref().map(SnoozeView::from),
            file: Some(info.file.display().to_string()),
            max_agents: info.max_agents,
            branch: info.branch.clone(),
            rules: RulesView {
                tasks: info.rules.tasks.clone(),
                supervisor: info.rules.supervisor.clone(),
            },
        }
    }
}

/// `tam project list --json`: the projects, in creation order.
#[derive(Serialize)]
pub struct Projects {
    pub schema_version: u32,
    pub projects: Vec<PsProject>,
}

impl Projects {
    pub fn new(projects: &[Project]) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            projects: projects.iter().map(PsProject::new).collect(),
        }
    }
}

/// `tam project new`, `show`, `set`, `allow` and `close --json`: the project
/// as it is now (as it was, for `close`, but for its `file`).
#[derive(Serialize)]
pub struct ProjectDoc {
    pub schema_version: u32,
    #[serde(flatten)]
    pub project: PsProject,
    /// Whether it is still open (`false` after `close`).
    pub open: bool,
}

impl ProjectDoc {
    pub fn new(project: &Project) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            project: PsProject::new(project),
            open: true,
        }
    }

    /// One that was closed; `kept`: where its file is.
    pub fn closed(project: &Project, kept: Option<&Path>) -> Self {
        let mut project = PsProject::new(project);
        project.file = kept.map(|file| file.display().to_string());
        Self {
            schema_version: SCHEMA_VERSION,
            project,
            open: false,
        }
    }
}

/// `tam project add --json` and `tam project remove --json`: what moved.
#[derive(Serialize)]
pub struct PlacedDoc {
    pub schema_version: u32,
    /// The name of the project they are part of now; `null`: none.
    pub project: Option<String>,
    /// Those that were not there already.
    pub moved: Vec<PlacedView>,
}

#[derive(Serialize)]
pub struct PlacedView {
    /// How tam shows it: a task's name, a chat's or a shell's label.
    pub label: String,
    /// The name of the project it was part of; `null`: none.
    pub from: Option<String>,
}

impl PlacedDoc {
    pub fn new(project: Option<&str>, moved: &[Placed]) -> Self {
        let view = |placed: &Placed| PlacedView {
            label: placed.label.clone(),
            from: placed.was.clone(),
        };
        Self {
            schema_version: SCHEMA_VERSION,
            project: project.map(str::to_string),
            moved: moved.iter().map(view).collect(),
        }
    }
}

/// `tam output --json`: the last lines of a shell.
#[derive(Serialize)]
pub struct OutputDoc {
    pub schema_version: u32,
    /// The shell's id.
    pub shell: String,
    /// The name it was given, else `Shell #3`.
    pub name: String,
    /// The task and the member (its id) whose worktree it runs in; `null` on
    /// a main checkout.
    pub task: Option<String>,
    pub member: Option<String>,
    /// `null` in a directory in no repository.
    pub repo: Option<String>,
    /// Where it opened.
    pub dir: PathBuf,
    /// What runs in its foreground; `null` at its prompt.
    pub command: Option<String>,
    pub text: String,
    /// How many lines `text` has, and how many tam keeps of this shell.
    pub lines: usize,
    pub kept: usize,
}

impl OutputDoc {
    pub fn new(shell: &ShellInfo, task: Option<String>, lines: &[&str], kept: usize) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            shell: shell.id.clone(),
            name: shell.label(),
            task,
            member: shell.member.clone(),
            repo: shell.repo.clone(),
            dir: shell.dir.clone(),
            command: shell.command.clone(),
            text: lines.join("\n"),
            lines: lines.len(),
            kept,
        }
    }
}

/// `tam shell --json`: the shell opened, `shell` its id.
#[derive(Serialize)]
pub struct ShellDoc {
    pub schema_version: u32,
    /// The shell's id.
    pub shell: String,
    pub name: String,
    pub number: u32,
    /// `null` on a main checkout.
    pub task: Option<String>,
    /// `null` on a main checkout.
    pub member: Option<String>,
    /// `null` in a directory in no repository.
    pub repo: Option<String>,
    pub dir: PathBuf,
    pub pid: u32,
    pub opened_at: u64,
    pub command: Option<String>,
    pub cwd: Option<PathBuf>,
}

impl ShellDoc {
    /// `shell`, opened on a member of `task` (`None`: on a main checkout).
    pub fn new(shell: &ShellInfo, task: Option<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            shell: shell.id.clone(),
            name: shell.label(),
            number: shell.number,
            task,
            member: shell.member.clone(),
            repo: shell.repo.clone(),
            dir: shell.dir.clone(),
            pid: shell.pid,
            opened_at: shell.opened_at,
            command: shell.command.clone(),
            cwd: shell.cwd.clone(),
        }
    }
}
