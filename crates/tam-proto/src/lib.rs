use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Protocol version. Increment on any breaking wire format change.
pub const PROTOCOL_VERSION: u32 = 10;

/// What an agent is doing right now.
/// Agents that exit (successfully or with error) are cleaned up immediately —
/// exit is an event, not a state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Actively producing output
    Working,
    /// Needs user action to continue (e.g. permission prompt)
    Blocked,
    /// Finished current task, waiting for new prompt
    /// `input` before: still read.
    #[serde(alias = "input")]
    Ready,
    /// Running but inactive (heuristic fallback)
    Idle,
    /// Asked the user a question and waits for the answer
    Question,
    /// The last turn failed (e.g. API error); waits for a new prompt
    Error,
}

impl std::fmt::Display for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Working => write!(f, "working"),
            Self::Blocked => write!(f, "blocked"),
            Self::Ready => write!(f, "ready"),
            Self::Idle => write!(f, "idle"),
            Self::Question => write!(f, "question"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// Summary info about a running agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: String,
    pub provider: String,
    pub dir: PathBuf,
    pub state: AgentState,
    pub pid: Option<u32>,
    pub uptime_secs: u64,
    #[serde(default)]
    pub viewers: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_percent: Option<u8>,
    /// Task of the member the agent runs for (resolved when asked: a member
    /// can change task).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// What the agent reported through its hooks (empty for providers
    /// without hooks).
    #[serde(default, skip_serializing_if = "AgentDetail::is_empty")]
    pub detail: Box<AgentDetail>,
    /// Unix timestamp (seconds) of when the agent entered `state`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_since: Option<u64>,
}

impl AgentInfo {
    /// Whether the agent is `ready` only until the work it left in the
    /// background gives it another turn: nothing for the user yet.
    pub fn is_busy(&self) -> bool {
        self.state == AgentState::Ready && self.detail.is_busy()
    }
}

/// Details an agent reports through its hooks, kept by the daemon per agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDetail {
    /// Agent session id (changes on e.g. `/clear`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// What the agent waits on while `blocked` or `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// Text of the agent's last response, once a turn finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    /// Why the last turn failed, while `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
    /// Last tool call refused by the agent's auto mode in the current turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied: Option<DeniedTool>,
    /// The request `pending` is about, in full, while a client can answer
    /// it (`Request::Answer`): the agent's hook waits for the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// What still goes on now that the turn is over; `None` when nothing
    /// does, or while a turn runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Background>,
    /// The user saw how the last turn ended: `ready`, the agent has nothing
    /// new for them. `false` in any other state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seen: bool,
    /// What the agent waits for now (a prompt once its turn ended or failed,
    /// the answer to a question) is with the chat that supervises its
    /// project, not with the user: that chat runs, and is told of it. `false`
    /// for a turn the user prompted, and in any other state.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_supervisor: bool,
}

/// What an agent started that outlives its turn: commands, subagents, the
/// wake-ups it scheduled. Each gives the agent a new turn when it ends or
/// comes, without the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Background {
    /// Whether it holds the end of the turn: the agent is `ready`, but not
    /// done (see [`AgentInfo::is_busy`]). For a time only, the daemon's to
    /// say: after it the agent is done, whatever still goes on.
    pub busy: bool,
    pub work: Vec<BackgroundWork>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundWork {
    /// As the agent names it: `shell`, `subagent`, `monitor`, `workflow`…;
    /// `wakeup` for a prompt it scheduled once, `schedule` for one that
    /// comes again and again.
    pub kind: String,
    /// One line: what the agent says it is, else the command; the prompt of
    /// a wake-up.
    pub summary: String,
    /// When a wake-up comes next (Unix timestamp in seconds), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

impl AgentDetail {
    /// Whether work in the background holds the end of the agent's turn.
    pub fn is_busy(&self) -> bool {
        self.background.as_ref().is_some_and(|b| b.busy)
    }
}

/// A request an agent waits on that a client can answer (`Request::Answer`)
/// instead of the user answering it in the agent's terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// Names this request in `Request::Answer`: every request gets its own,
    /// so an answer never reaches another one.
    pub id: String,
    /// The tool asking (e.g. `Bash`, `ExitPlanMode`, `AskUserQuestion`).
    pub tool: String,
    pub kind: AskKind,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AskKind {
    /// Permission to run the tool once, with this input (as text).
    Permission {
        input: String,
        /// `input` was cut: the agent's terminal shows all of it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    /// Approval of a plan (Claude's `ExitPlanMode`).
    Plan {
        plan: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cut: bool,
    },
    /// Questions to answer (Claude's `AskUserQuestion`).
    Questions { questions: Vec<AskQuestion> },
}

/// A question of `AskKind::Questions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub question: String,
    /// Short label (e.g. `Auth method`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub options: Vec<AskOption>,
    /// Several options can be chosen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multi_select: bool,
}

/// An option of an `AskQuestion`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The answer to an `Ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AskAnswer {
    /// Allow the tool call, once; approve the plan.
    Allow,
    /// Refuse it. With a reason, the agent goes on with it; without one,
    /// it is asked to stop and wait for the user.
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Answer the questions, in order: for each, the labels of the options
    /// chosen (one unless `multi_select`) and the answer in one's own words,
    /// if typed (`other`).
    Answers { answers: Vec<QuestionAnswer> },
}

/// The answer to one `AskQuestion`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chosen: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

impl AgentDetail {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A permission or a question the agent waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// Tool asking for permission (e.g. `Bash`), or the question tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// One-line summary: the command, file, or question text.
    pub summary: String,
}

/// Cause of a failed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentError {
    /// Error kind as reported by the agent (e.g. `rate_limit`).
    pub kind: String,
    /// Human-readable message, when the agent gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A tool call refused without asking the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeniedTool {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Summary of a task, as derived by the daemon from its ledger.
///
/// A task is a named unit of work with one or more members. New fields must
/// be optional (`#[serde(default)]`) so older clients keep decoding it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub name: String,
    /// Members in the order they joined the task.
    pub members: Vec<MemberInfo>,
    /// Unix timestamp (seconds) of the task's creation.
    pub created_at: u64,
    /// Number of agent runs started in this task (all members).
    #[serde(default)]
    pub run_count: usize,
    /// Unix timestamp (seconds) of the latest task or run event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<u64>,
    /// Out of the list for a time; `None`: awake, or asleep with its project
    /// (`ProjectInfo::snooze`). Boxed: keeps `Response` small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<Box<Snooze>>,
    /// The project it is part of (`ProjectInfo::id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// A task, a chat or a project the user put out of the list for a time
/// (`Request::Snooze`): not counted as needing them, and no notification
/// about its agents, which keep running. It wakes when its time is up, when
/// one of its agents asks something new, fails or crashes (unless the chat
/// that supervises its project is to see to it), when the user types a prompt
/// or an answer to one, when a member is added to the task (or an awake task
/// merged into it), or by hand (`Request::Wake`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snooze {
    /// Unix timestamp (seconds) of when it was snoozed.
    pub at: u64,
    /// Unix timestamp (seconds) of when it wakes by itself; `None`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
}

impl TaskInfo {
    pub fn member(&self, id: &str) -> Option<&MemberInfo> {
        self.members.iter().find(|m| m.id == id)
    }

    /// How to name one of the task's members to the user: the task name
    /// while it has a single member, `<task>/<member>` otherwise.
    pub fn member_label(&self, member: &MemberInfo) -> String {
        if self.members.len() == 1 {
            self.name.clone()
        } else {
            format!("{}/{}", self.name, member.name)
        }
    }
}

/// A member of a task: one worktree in one repository, with at most one
/// agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    /// Stable id, independent of the task and branch names. The member's
    /// agent runs under this id.
    pub id: String,
    /// Short name, unique within the task: the repository name, or
    /// `<repo>-<branch>` when another member already uses it.
    pub name: String,
    /// Repository name (the directory name of its main checkout).
    pub repo: String,
    /// The repository's main checkout, when known (members migrated from
    /// older ledgers may not have it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    pub branch: String,
    /// The member's worktree.
    pub dir: PathBuf,
    /// What the daemon last saw of the worktree in git; `None` until checked
    /// (unknown, not gone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<MemberHealth>,
    /// The member or chat (by id) whose agent started this one, with `tam
    /// new`: it may be gone since. `None`: the user did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// What the daemon last saw of a member's worktree, checked against `git
/// worktree list` of its repository (on start, periodically and on
/// `Reconcile`). Observed only: the daemon never acts on it by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MemberHealth {
    /// The member's directory is a worktree of its repository.
    Ok {
        /// Branch checked out there now. It may differ from the member's
        /// (switched, renamed); `None` on a detached HEAD, e.g. mid-rebase.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// The directory is gone (deleted, or removed with `git worktree remove`).
    Gone {
        /// Why `RepairMember` cannot recreate the worktree (e.g. its branch
        /// was deleted, or is checked out elsewhere); `None` when it can.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cannot_repair: Option<String>,
    },
    /// The directory exists but is not a worktree of the repository (e.g. the
    /// repository moved). A forced drop forgets it, leaving the directory.
    Broken { problem: String },
}

impl MemberHealth {
    /// Whether the worktree is gone or unusable.
    pub fn is_unhealthy(&self) -> bool {
        !matches!(self, Self::Ok { .. })
    }

    /// Whether `RepairMember` can recreate the worktree.
    pub fn is_repairable(&self) -> bool {
        matches!(
            self,
            Self::Gone {
                cannot_repair: None
            }
        )
    }
}

/// A chat: a Claude session on a repository's main checkout, started from
/// tam. It owns nothing on disk (no worktree, no branch); several can run
/// on one repository at once. Its id is its agent's id (`$TAM_AGENT_ID`).
///
/// New fields must be optional (`#[serde(default)]`) so older clients keep
/// decoding it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatInfo {
    /// `c-` and 8 hex digits, stable.
    pub id: String,
    /// The name the user gave it, unique among chats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Repository name (the directory name of its main checkout).
    pub repo: String,
    /// The repository's main checkout, where its agent runs.
    pub dir: PathBuf,
    /// The agent it runs, as `[agent] program` said when it was made:
    /// `claude` (also for chats made before pi) or `pi`. Its session's
    /// title, last prompt and history come from that agent's files.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Unix timestamp (seconds) of its creation; chats are listed in
    /// creation order.
    pub created_at: u64,
    /// Kept: never closed for want of turns.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep: bool,
    /// The session its agent resumes by default: the latest one it had a
    /// turn in, else the one it was made from. `None`: a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Unix timestamp (seconds) of the latest prompt the user gave its
    /// agent (tam messages and background notifications do not count), or
    /// answer to what it waited on (a permission, a question).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_at: Option<u64>,
    /// Unix timestamp (seconds) from which autoclean closes it, as soon as
    /// its agent is not running, or is done and at the prompt with nobody
    /// attached or typing (`[chat] autoclean` after its creation, last turn or
    /// answer, un-keep, wake-up from a snooze, move in or out of a project, or
    /// hand-over of the one it supervised). `None`: kept, snoozed (its project
    /// too), supervising a project, or autoclean is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closes_at: Option<u64>,
    /// Number of agent runs started for it.
    #[serde(default)]
    pub run_count: usize,
    /// The title of its session: in Claude the name the user gave it
    /// (`/rename`), else the one Claude generated; in pi the name the user
    /// gave it (`/name`), else its first prompt. Read from its agent's
    /// files (the daemon reads them again every 10s), never recorded;
    /// `None` until its session has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The latest prompt typed in its session, from its agent's files (one
    /// line, 200 characters at most).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    /// Out of the list for a time; `None`: awake, or asleep with its project
    /// (`ProjectInfo::snooze`). Autoclean leaves it alone meanwhile
    /// (`closes_at` is `None`), and its time starts again when it wakes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<Box<Snooze>>,
    /// The project it is part of (`ProjectInfo::id`), which it may supervise
    /// (`ProjectInfo::supervisor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl ChatInfo {
    /// How to name the chat to the user: its name, else its session's
    /// title, else its id. Only the name and the id find it again.
    pub fn label(&self) -> String {
        self.name
            .clone()
            .or_else(|| self.title.clone())
            .unwrap_or_else(|| self.id.clone())
    }
}

/// A project: a goal, with a chat that supervises the work, and the tasks,
/// chats and shells that are part of it (their `project`). Each is in one
/// project at most, and no project is in another.
///
/// A new field is optional (`#[serde(default)]`), for older clients to keep
/// decoding it, or comes with another [`PROTOCOL_VERSION`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    /// `p-` and 8 hex digits, stable.
    pub id: String,
    /// Unique among projects, without `/` nor `:`.
    pub name: String,
    /// The chat that supervises it, one of its own: never closed, by hand or
    /// by autoclean, while it does.
    pub supervisor: String,
    /// Unix timestamp (seconds) of its creation; projects are listed in
    /// creation order.
    pub created_at: u64,
    /// Out of the list for a time, with all that is in it; `None`: awake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snooze: Option<Box<Snooze>>,
    /// The project's file, on the daemon's machine: its goal, plan and
    /// decisions, which the supervising chat's agent keeps.
    pub file: PathBuf,
    /// How many of its agents may run at once, its supervisor's apart: past
    /// that, a start an agent asks for is refused, the user's never. This
    /// project's own number, else the config's.
    pub max_agents: u32,
    /// Its branch, the same name in every repository it changes: its tasks
    /// start from it, and are merged into it. `None`: they start from the
    /// default branch, each merged there by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "ProjectRules::is_empty")]
    pub rules: ProjectRules,
}

/// What a project's agents may do without asking the user, who alone says so:
/// permission rules as Claude's settings take them (`Bash(gh pr create *)`),
/// given to Claude agents when they start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRules {
    /// For the agents of its tasks; `{branch}` in one is the branch tam made
    /// for the task. They do not have it when a repository of the task had one
    /// of that name before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<String>,
    /// For the agent that supervises it, which has none of the others.
    /// `{branch}` is refused here: that agent has no branch of its own, and
    /// sets the project's itself, so it would widen what it may do.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supervisor: Vec<String>,
}

impl ProjectRules {
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.supervisor.is_empty()
    }
}

/// The chat that supervises a new project (`Request::CreateProject`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Supervisor {
    /// This chat (its id or name), which supervises no other project. It
    /// leaves the one it is part of.
    Chat(String),
    /// A new chat, on the repository whose main checkout is `dir`.
    New {
        dir: PathBuf,
        /// As `CreateChat` takes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectChange {
    Name(String),
    /// Another chat supervises it (its id or name): one that supervises no
    /// other project. The one before stays in the project.
    Supervisor(String),
    /// Another `ProjectInfo::max_agents`, at least 1.
    Agents(u32),
    /// Another `ProjectInfo::branch`; `None`: it has none.
    Branch(Option<String>),
    /// Give these rules (`ProjectInfo::rules`) to the agents of its tasks, or
    /// to the one that supervises it (`supervisor`); or take them away
    /// (`off`): refused when one of them is not there.
    Rules {
        rules: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supervisor: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        off: bool,
    },
}

/// A session of a repository's main checkout, from its agent's own files
/// (`ChatHistory`): one a chat can be made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// The agent's session id (`CreateChat::session`).
    pub id: String,
    /// In Claude the name the user gave it (`/rename`), else the title
    /// Claude generated; in pi the name the user gave it (`/name`), else
    /// its first prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The latest prompt typed in it (one line, 200 characters at most).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    /// Unix timestamp (seconds) of its last write (its file's).
    pub modified_at: u64,
}

/// A shell: the user's `$SHELL` on a PTY the daemon runs, in a task
/// member's worktree, a repository's main checkout, or any directory. Not
/// an agent: no
/// state, hooks, runs or messages, and nothing of it in the ledger (a
/// daemon restart closes it). Its screen, keys, attach and size go through
/// the requests an agent's do, with its id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellInfo {
    /// `sh-` and 8 hex digits.
    pub id: String,
    /// The task member whose worktree it runs in: it stays the member's
    /// when the member moves to another task (merge, split). `None` on a
    /// main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
    /// The name the user gave it (`RenameShell`); `None`: it is `Shell #3`.
    /// Kept by the daemon only, as the shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Where it opened: the directory asked for (the member's worktree,
    /// the main checkout, or a directory in either), or any directory.
    pub dir: PathBuf,
    /// Repository name (the directory name of its main checkout); `None`
    /// for a directory in neither a member's worktree nor a main checkout
    /// (`$HOME`, say).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Its number among the shells of its place (a member, a main
    /// checkout, a directory): the highest one open there when it opened,
    /// plus one; 1 when none was. It never changes: `Shell #3` stays
    /// `Shell #3`.
    pub number: u32,
    /// Pid of its process (of the wrapper, which should `exec` the shell).
    pub pid: u32,
    /// Unix timestamp (seconds) of when it was opened.
    pub opened_at: u64,
    /// Clients attached to it, or typing into it (`WatchScreen.viewing`).
    #[serde(default)]
    pub viewers: usize,
    /// What runs in its foreground when that is not the shell itself: the
    /// command line (`cargo test`; on macOS the program's name only).
    /// `None` at the prompt. The daemon looks every second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Where it is now: the shell's current directory, as it `cd`s (`dir`
    /// is where it opened). `None` when it cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Unix timestamp in milliseconds of its last output, as of this reply:
    /// `tam output` takes the latest of several shells. No event is sent when
    /// it changes.
    #[serde(default)]
    pub last_output_at: u64,
    /// The project it is part of (`ProjectInfo::id`). Always `None` for one in
    /// a member's worktree, which is where its task is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl ShellInfo {
    /// How to name it to the user: its name, else `Shell #3`.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None => format!("Shell #{}", self.number),
        }
    }
}

/// Where a shell opens (`Request::OpenShell`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellPlace {
    /// A task member's worktree: what `ResolveMember` takes as a target (a
    /// member id, a task name for its only member, `<task>/<member>`).
    Member(String),
    /// A repository's main checkout (an absolute path, not a linked
    /// worktree nor a directory inside the checkout).
    Checkout(PathBuf),
    /// A directory (absolute): the shell opens there, and belongs to the
    /// member whose worktree holds it (as `Member`, refused alike), else to
    /// the main checkout holding it, else to the directory itself.
    Dir(PathBuf),
}

/// A new task member's worktree: one the client created (`CreateTask`), or
/// one for the daemon to create (`CreateMembers`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMember {
    /// The repository's main checkout. Its directory name is the repo name.
    pub repo_root: PathBuf,
    pub branch: String,
    /// The worktree.
    pub dir: PathBuf,
}

/// One agent run of a task member or a chat, from the daemon's ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    /// Id of the member (or chat) the run belongs to.
    pub member: String,
    pub provider: String,
    /// Agent session id, once known (resumed session or reported by the agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub started_at: u64,
    /// `None` while the run is still going (or if the daemon died under it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// Exit code of the agent; -1 when it was killed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Why the daemon refused to drop one worktree without `force`: the work the
/// drop would lose (only what is at risk), or why it cannot be checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeReport {
    pub path: PathBuf,
    /// Branch checked out in the worktree, `None` on a detached HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Uncommitted changes, as `git status --porcelain` lines, those in the
    /// repositories inside the worktree included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncommitted: Vec<String>,
    /// Commits and stashes (`<path>: <short sha> <subject>`) only the
    /// repositories inside the worktree hold (submodules, repositories in
    /// ignored directories), lost with it whether its branch is kept or not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested: Vec<String>,
    /// Commits (`<short sha> <subject>`) no other branch, tag or remote
    /// branch holds, lost with the branch (or with a detached HEAD).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmerged: Vec<String>,
    /// Why the directory cannot be checked (e.g. not a git worktree). A
    /// forced drop forgets the task and leaves the directory in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// An agent's terminal screen, from the daemon's emulator of its PTY: a
/// window of `rows` lines, the live screen or history above it.
///
/// Lines are numbered in the order the agent wrote them: `live` is the
/// first line of the live screen, `oldest..live` the history kept above it.
/// A line keeps its number as output scrolls it into history, so a viewer
/// scrolled back stays on the same lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// Size of the agent's PTY.
    pub cols: u16,
    pub rows: u16,
    /// Escape sequences that draw the window on a blank terminal of that
    /// size (cursor and attributes included).
    pub contents: String,
    /// Line on the window's first row.
    pub top: u64,
    /// Oldest line kept in history.
    pub oldest: u64,
    /// First line of the live screen.
    pub live: u64,
}

/// A message to the agent of a task member or a chat, as the daemon
/// recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageInfo {
    /// `msg-` and 8 hex digits.
    pub id: String,
    /// Id of the sending member or chat, or of what a report is about (a
    /// member, a chat, a project); `None` when the user sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// How to name the sender: `user`, or its member label (see
    /// `TaskInfo::member_label`), a chat's id, a project's name, or its id
    /// once it no longer exists. `tam msg` takes it as a recipient.
    pub from_label: String,
    /// Id of the recipient member or chat.
    pub to: String,
    /// How to name the recipient (its member label, a chat's id).
    pub to_label: String,
    pub text: String,
    /// Agent-to-agent hops leading to this message (0 when the user sent
    /// it): the loop guard refuses messages past a limit.
    #[serde(default)]
    pub hop: u32,
    /// The message this one answers, when the sender had an unanswered
    /// message from the recipient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Unix timestamp (seconds).
    pub sent_at: u64,
    /// When the recipient's agent got it; `None` while queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<u64>,
    /// Set on a report: tam wrote the message, not the agent of `from`, to
    /// tell the agent that started that one, and the chat that supervises its
    /// project, how it goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<ReportKind>,
}

/// What a report tells an agent (see `MessageInfo::report`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    /// Its agent ended a turn: its last message.
    Finished,
    /// Its agent's turn failed (an API error, a usage limit).
    Failed,
    /// Its agent is gone (exited, stopped, dropped) with its work unfinished.
    Exited,
    /// Its agent asks its user a question.
    Question,
    /// To the chat that supervises a project: nothing in it runs any more
    /// (`MessageInfo::from` is the project's id).
    Quiet,
}

/// A response a client showed (see `Request::Seen`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenResponse {
    /// The task member or chat whose agent gave it.
    pub id: String,
    /// Which one: when its turn ended (`AgentResponse::at`). `None`: the
    /// last one there is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

/// A turn of a task member's agent, for `tam diff --turn`: its worktree as it
/// was at the prompt that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    /// From 1: they go on from one agent of the member to the next.
    pub number: u32,
    /// When its prompt came (Unix seconds).
    pub at: u64,
    /// The git tree the worktree was then; `None`: no snapshot (see `note`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The directory that has what the repository lacks of that tree
    /// (`tam_worktree::snapshot`).
    pub store: PathBuf,
    /// Why there is no tree, or what the turn's diff may lack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Client -> Daemon request.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Spawn {
        provider: String,
        /// Working directory. Empty for a member spawn.
        #[serde(default)]
        dir: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_session: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// Id of the task member (or chat) the agent runs for. The daemon
        /// runs it in the member's worktree (the chat's main checkout) under
        /// that id (leave `dir` empty and `id` unset, or give the same
        /// values) and records the run in the ledger (start, session, end).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        member: Option<String>,
    },
    List,
    Kill {
        id: String,
        /// The caller's agent id (`$TAM_AGENT_ID`), as `SendMessage` takes
        /// it: an agent told of this one (`MessageInfo::report`) needs no
        /// report of what it did itself. `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Relay an agent's or a shell's terminal on this connection, at this
    /// size: replies `Attached`, then raw bytes both ways.
    Attach {
        id: String,
        cols: u16,
        rows: u16,
    },
    /// The text of an agent's (or a shell's) terminal: its history, then
    /// its screen. Replies `Scrollback`.
    Scrollback {
        id: String,
        /// Its rows with their attributes (`Response::Scrollback`'s
        /// `formatted`) instead of plain text. A daemon older than this
        /// field replies plain text, unflagged.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        formatted: bool,
        /// The caller's agent id (`$TAM_AGENT_ID`), as `SendMessage` takes
        /// it: an agent reads shells only, those in its task's worktrees (a
        /// chat's, those on its main checkout, and those of the project it
        /// supervises). `None`: the user, who reads any terminal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Resize an agent's (or a shell's) PTY (e.g. when a viewer's terminal
    /// changes size).
    Resize {
        id: String,
        cols: u16,
        rows: u16,
    },
    /// Hook callback from an agent process (e.g. Claude Code hooks).
    HookEvent {
        agent_id: String,
        /// Hook event name (e.g. `Stop`, `PermissionRequest`).
        event: String,
        /// The hook's JSON input, as the agent passed it (bulky fields such
        /// as tool output stripped by `tam hook-notify`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<serde_json::Value>,
        /// With a prompt, the hook's environment, which is the agent's: git
        /// runs with it for the snapshot of its worktree, as with that of
        /// `CreateMembers`. Empty: with the daemon's.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Shutdown,
    /// Version handshake — sent by client on connect.
    Hello {
        protocol_version: u32,
    },
    /// Record a new task with its members (worktrees the client created).
    /// Replies `Task`; pushes `TaskCreated`. Clients create tasks with
    /// `CreateMembers`; this records worktrees made otherwise (tests).
    CreateTask {
        name: String,
        members: Vec<NewMember>,
    },
    /// All active tasks. Replies `Tasks`.
    ListTasks,
    /// One task with its run history. Replies `Task`.
    GetTask {
        name: String,
    },
    /// Find one task member. Replies `Member`.
    ///
    /// `target` is a task name (the task's only member), `<task>/<member>`
    /// (member short name) or a member id; for a caller `from` a task, also
    /// the short name of a member of that task. Without a target, `dir`
    /// picks the member whose worktree contains it.
    ResolveMember {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<PathBuf>,
        /// The caller's agent id (`$TAM_AGENT_ID`): a target that names no
        /// task and no member id may be a short name in its member's task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Drop a task: stop its agents, remove its members' worktrees and
    /// forget it. Replies `Dropped` and pushes `TaskDropped`; or replies
    /// `DropRefused`, changing nothing, when the drop would lose work and
    /// `force` is unset; or replies `Error` when a worktree cannot be
    /// removed (the agents are stopped then, the task kept).
    ///
    /// `name` may also name one member of a task (`<task>/<member>` or a
    /// member id, not a bare short name): that member alone goes the same
    /// way, and `TaskUpdated` is pushed. A task's last member takes the task
    /// with it.
    DropTask {
        name: String,
        /// Drop even if uncommitted changes or unmerged commits are lost.
        #[serde(default)]
        force: bool,
        /// Also delete the worktree's branch (`git branch -D`). Without
        /// `force`, refused while it has unmerged commits.
        #[serde(default)]
        delete_branch: bool,
        /// Who drops it, as `Kill` takes it. The agent that supervises a
        /// project drops that project's tasks only, never with `force`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Receive pushed `Event`s on this connection from now on. Replies `Ok`.
    Subscribe,
    /// Start the agent of a task member, in the member's current session by
    /// default. Replies `Running`; refused while the member has an agent.
    /// A chat's agent starts the same way: `member` is then the chat's id,
    /// and its current session (`ChatInfo::session`) is resumed by default.
    RunAgent {
        /// A member id, or a chat id.
        member: String,
        /// The agent to start: `claude` or `pi` (a program, for tam's
        /// tests). `None`: a chat's own provider (`ChatInfo::provider`),
        /// else the default one (`default_provider`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default)]
        session: SessionChoice,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// The client's environment: the agent runs with exactly this, plus
        /// `TAM_AGENT_ID` and `TAM_SOCKET` (see `AgentEnv`). Empty: the
        /// daemon's.
        #[serde(default, skip_serializing_if = "AgentEnv::is_empty")]
        env: AgentEnv,
        /// A command the agent's command is given to as trailing arguments,
        /// run in the member's worktree with `env` (e.g. `direnv exec .`):
        /// it adds the worktree's own environment and runs the agent in its
        /// place (`exec`). Empty: the agent's command alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        wrapper: Vec<String>,
        /// The caller's agent id (`$TAM_AGENT_ID`), as `SendMessage` takes
        /// it: `prompt` is then that agent's, not one the user typed, and the
        /// start is refused when the project has no room for it
        /// (`ProjectInfo::max_agents`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Check every member's worktree against git now (the daemon also does on
    /// start and periodically). Replies `Tasks` once done, and pushes
    /// `TaskUpdated` for each task whose members' health changed. Observes
    /// only: nothing is created or removed.
    Reconcile,
    /// Recreate the worktree of a member whose worktree is gone, on the
    /// member's branch. Refused, changing nothing, unless its health allows
    /// it (`MemberHealth::is_repairable`, checked again first) and no agent
    /// runs for it. Replies `Member`; pushes `TaskUpdated`.
    RepairMember {
        /// What `ResolveMember` takes as a target: a member id, a task name
        /// (its only member) or `<task>/<member>`.
        member: String,
        /// The client's environment, for git (see `CreateMembers`). Empty:
        /// the daemon's.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Turn an existing linked worktree, the one containing `dir`, into a
    /// task member on the branch it has checked out: a new task named `name`
    /// (default: the branch), or a new member of the task `join`. Refused for
    /// a main checkout, a detached HEAD, or a worktree a task already has.
    /// Replies `Task`; pushes `TaskCreated` (new task) or `TaskUpdated`.
    AdoptWorktree {
        dir: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        join: Option<String>,
        /// The caller's agent id (`$TAM_AGENT_ID`): a new task is part of its
        /// project.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// An agent's (or a shell's) terminal screen. Replies `Screen`.
    Screen {
        id: String,
        /// Scroll back: the line to show first (see `ScreenInfo`), clamped
        /// to the history kept. `None`: the live screen.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<u64>,
    },
    /// Receive `ScreenUpdated` events on this connection when this agent's
    /// (or shell's) screen changes, in place of the one watched so far;
    /// `None` stops them. They stop too when it exits. Replies `Ok`.
    WatchScreen {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// The user is at this agent's screen (typing into it, or
        /// scrolling through it): the watch counts as a viewer, as an
        /// attach does (no notification), until the connection watches
        /// something else or closes.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        viewing: bool,
    },
    /// Type into an agent's (or a shell's) terminal: `data` is written to
    /// its PTY as it is (keys as a terminal sends them). Replies `Ok`. For
    /// a while after, the screen this connection watches is reported
    /// sooner (typing shows at once).
    Keys {
        id: String,
        data: String,
    },
    /// Send a message to the agent of a task member or a chat. Replies
    /// `Sent`; pushes `MessageSent`, then `MessageDelivered` once the agent
    /// has it. A member with no running agent gets it when its next agent
    /// starts.
    SendMessage {
        /// Recipient: a task name (its only member), `<task>/<member>` or a
        /// member id; from a member's agent, also the short name of another
        /// member of its task; then a chat's id or name; then a project's (the
        /// chat that supervises it). In that order, so that no name changes
        /// meaning.
        to: String,
        text: String,
        /// The caller's agent id (`$TAM_AGENT_ID`): the message comes from
        /// that agent's member or chat. Without one (or an unknown one),
        /// from the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Wait for an agent's messages (sent by its inbox hook, `tam
    /// inbox-wait`). Holds the connection: replies `Inbox` once messages are
    /// handed over, `Ok` when a newer waiter or the agent's exit releases it.
    WaitInbox {
        agent_id: String,
    },
    /// Wait for the reply to a message: the recipient's next message to the
    /// sender, or its last response at the end of the turn that got the
    /// message, whichever comes first. Replies `Reply`, or `Error` once
    /// `timeout_secs` have passed.
    WaitReply {
        id: String,
        timeout_secs: u64,
    },
    /// Messages to or from the members of a task (of all tasks and chats
    /// without one), oldest first. Replies `Messages`. A name that is no
    /// task may be a chat's id or name, or a project's (the chat that
    /// supervises it): that chat's messages.
    ListMessages {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task: Option<String>,
    },
    /// What the agents of task members (or chats) are doing now, with the
    /// responses that ended their last turns. Replies `Outcomes`, in the
    /// order asked.
    GetOutcomes {
        /// What `ResolveMember` takes as a target, each: a member id, a task
        /// name (its only member) or `<task>/<member>`; then a chat's id or
        /// name, then a project's (as `ResolveTarget`).
        members: Vec<String>,
    },
    /// Wait until the agents of task members (or chats) settle: each one's state is
    /// one of `until` (see `MemberOutcome::satisfies`: not while work in the
    /// background holds the end of its turn). Gives up as soon as
    /// an agent exits or its turn fails (`exit`, `error`) when `until` does
    /// not take that state: it would not move on without someone acting.
    /// Replies `Outcomes` then, or with `timed_out` once `timeout_secs` have
    /// passed. The reply may take long: send it on a connection of its own.
    WaitAgents {
        /// As `GetOutcomes` takes them.
        members: Vec<String>,
        /// Empty: any state but `working` (`MemberState::SETTLED`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        until: Vec<MemberState>,
        /// `None`: no limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
        /// The caller's agent id (`$TAM_AGENT_ID`): what it waited for is
        /// not reported to it at once, so that it can read it itself
        /// (`Seen`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// The caller was shown these responses. A client sends it for an agent
    /// only where that agent got them in full (`tam result`, `tam wait
    /// --json`, `tam msg --wait`): tam does not report them to it as well
    /// (`MessageInfo::report`). For the user (`tam result`, `tam msg --wait`,
    /// the dashboard's pane), they are no longer new (`AgentDetail::seen`).
    /// Replies `Ok`.
    Seen {
        responses: Vec<SeenResponse>,
        /// The caller's agent id (`$TAM_AGENT_ID`); `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Create a worktree for each of `members` (in its repository, at its
    /// `dir`, which must not exist, on its `branch`) and make them the
    /// members of a new task `task`, or with `join` new members of the
    /// existing task `task`. A branch is checked out if it exists, locally
    /// or on `origin`, else created from `source` (default: the branch of the
    /// project the task is part of, which must be in the repository, else the
    /// repository's default branch; `origin`'s when the local one is only
    /// behind it). The daemon does not fetch: the client does, beforehand.
    ///
    /// All or nothing: every worktree is checked before the first is
    /// created; when one cannot be created after all, those created before
    /// it are removed again, with the branches created with them (unless
    /// that would lose work), and nothing is recorded. The error says what
    /// failed and what is left behind. Replies `Task`; pushes `TaskCreated`
    /// (new task) or `TaskUpdated`.
    CreateMembers {
        task: String,
        members: Vec<NewMember>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default)]
        join: bool,
        /// The client's environment: git runs with it rather than the
        /// daemon's (started from another shell, maybe long ago), so hooks
        /// and filters such as git-lfs see the caller's `PATH` and
        /// credentials. Empty: the daemon's. Never recorded or logged.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        /// The caller's agent id (`$TAM_AGENT_ID`), as `SendMessage` takes
        /// it: its member or chat is recorded as who started the new
        /// members (`MemberInfo::by`). `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// The project (its id or name) a new task is part of; `None`: the
        /// one of the caller (`from`), if it has one. Not with `join`: the
        /// task is where it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// Their agents are to be started next: refused, with nothing
        /// created, when an agent asks (`from`) and the project has no room
        /// for as many (`ProjectInfo::max_agents`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        starts: bool,
    },
    /// The turns tam keeps of a task member (`tam diff --turn`), oldest
    /// first. Replies `Turns`.
    ListTurns {
        /// The member's id.
        member: String,
    },
    /// A task's brief and directory (see `TaskBrief`), which the daemon
    /// creates if missing. Replies `Brief`.
    GetBrief {
        /// A task name, or what `ResolveMember` takes as a target (the
        /// member's task).
        task: String,
    },
    /// Change a task's brief: a reference (`None`: back to the local file
    /// `brief.md`). Members' agents learn it at their next session start,
    /// and from `tam peers`. Replies `Brief`.
    SetBrief {
        /// As `GetBrief` takes it.
        task: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        brief: Option<String>,
    },
    /// Move the members of tasks `from` into task `into`, where they join
    /// last, in order, and forget the `from` tasks (`tam merge`). No
    /// worktree, branch or agent is touched. Replies `Moved`.
    MergeTasks {
        into: String,
        from: Vec<String>,
        /// The name the merged task has from then on: a free one, or that of
        /// one of these tasks. `None`: `into` keeps its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The calling agent's id (`$TAM_AGENT_ID`); `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// Move one member (`<task>/<member>` or a member id) out of its task
    /// into a new task `name`, by default named after the member's branch
    /// (`tam split`). Its task keeps its other members. Replies `Moved`.
    SplitMember {
        member: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// The calling agent's id (`$TAM_AGENT_ID`); `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// Wait for the answer to a permission request (sent by the agent's
    /// `PermissionRequest` hook, `tam hook-notify`, after its `HookEvent`):
    /// the request becomes the agent's `AgentDetail::ask`. Holds the
    /// connection: replies `HookOutput` once a client answers it, `Ok` when
    /// it is over otherwise (answered in the agent's terminal, a newer
    /// request, the agent's exit).
    WaitAnswer {
        agent_id: String,
        /// The hook's JSON input.
        payload: serde_json::Value,
    },
    /// Answer the request `ask` (`Ask::id`) of agent `agent`. Replies `Ok`
    /// once the agent's hook has the answer, else `Error` (the request was
    /// answered or changed meanwhile: nothing was sent). Only the user
    /// answers a permission request or a plan; the agent that started this
    /// one, and the one that supervises its project, may answer its questions
    /// (`tam ask answer`).
    Answer {
        agent: String,
        ask: String,
        answer: AskAnswer,
        /// Agent id of the caller (`$TAM_AGENT_ID`), when an agent answers;
        /// absent: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Make a chat on the repository whose main checkout is `dir` (no
    /// worktree, no branch: its agent runs there). Records it only:
    /// `RunAgent` with its id starts its agent. Replies `Chat`; pushes
    /// `ChatCreated`.
    CreateChat {
        /// A repository's main checkout (not a linked worktree).
        dir: PathBuf,
        /// Unique among chats; `None`: unnamed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// An existing session of that repository, of the chat's agent, for
        /// it to resume instead of a new one (`ChatHistory` lists them).
        /// Refused when that agent's files have no such session run in
        /// `dir`, and when a chat holds it as its session already. Checked
        /// again when the agent starts (both agents delete old sessions).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// The agent to run: `claude` (the default, and what a client that
        /// names none gets) or `pi`. Its sessions are the ones `session`
        /// and `ChatHistory` mean, and where the title and last prompt
        /// come from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        /// The project it is part of, as `CreateMembers` takes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// The caller's agent id (`$TAM_AGENT_ID`). `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// All chats, in creation order. Replies `Chats`.
    ListChats,
    /// One chat with its runs. Replies `Chat`.
    GetChat {
        /// The chat's id or name.
        chat: String,
    },
    /// Name a chat (`None`: unnamed). Replies `Chat`; pushes `ChatUpdated`.
    RenameChat {
        /// The chat's id or name.
        chat: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Keep a chat (never closed for want of turns), or stop keeping it.
    /// Replies `Chat`; pushes `ChatUpdated`.
    KeepChat {
        /// The chat's id or name.
        chat: String,
        keep: bool,
    },
    /// Close a chat: stop its agent (waited for) and forget the chat. Its
    /// directory, branch and Claude transcript are left as they are: a chat
    /// can be made again from its session. Refused for one that supervises a
    /// project. Replies `Chat`, the chat as it was (its `session` too);
    /// pushes `ChatClosed`.
    CloseChat {
        /// The chat's id or name.
        chat: String,
        /// Who closes it, as `Kill` takes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// The Claude sessions of the repository whose main checkout is `dir`,
    /// newest first, but those an open chat holds (its `session`): what
    /// `CreateChat` can make a chat from. Read from that agent's files; a
    /// session with neither title nor prompt is left out. Replies
    /// `Sessions`.
    ChatHistory {
        /// A repository's main checkout (not a linked worktree).
        dir: PathBuf,
        /// The agent whose sessions to list (`claude` when a client names
        /// none): the one the chat would run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Find the task member or chat a user named, as `SendMessage` finds
    /// its recipient: what `ResolveMember` takes, then a chat's id or name,
    /// then a project's (the chat that supervises it); then an open shell's
    /// id. A target naming a task (or `<task>/…` of one) never reaches a chat
    /// or a shell. Replies `Member`, `Chat` or `Shell`.
    ResolveTarget {
        target: String,
        /// The caller's agent id (`$TAM_AGENT_ID`), as for `ResolveMember`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Open a shell on a task member's worktree, a repository's main
    /// checkout or a directory: `$SHELL` of `env` (of the daemon's environment when
    /// empty), else `/bin/sh`, through `wrapper`. Refused for a member
    /// whose worktree is gone or broken, or whose task is being dropped.
    /// Replies `Shell`; pushes `ShellOpened`.
    OpenShell {
        on: ShellPlace,
        /// The client's environment: the shell runs with exactly this,
        /// without `TAM_AGENT_ID` and `TAM_SOCKET` (what is typed there is
        /// the user's, not an agent's). Empty: the daemon's. Never kept.
        #[serde(default, skip_serializing_if = "AgentEnv::is_empty")]
        env: AgentEnv,
        /// As `RunAgent`'s: run in the shell's directory with `env`, given
        /// the shell as trailing arguments; it should `exec` it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        wrapper: Vec<String>,
        /// The project it is part of, as `CreateMembers` takes it. For one in
        /// a member's worktree it is checked, then ignored: such a shell is
        /// where its task is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// The caller's agent id (`$TAM_AGENT_ID`). `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// The open shells, in the order they were opened. Replies `Shells`.
    ListShells,
    /// Close a shell: hang it up (SIGHUP: an interactive shell hangs up its
    /// jobs), kill its process group if it is still there, and wait for
    /// it. Replies `Shell`, the shell as it was; pushes `ShellClosed`.
    CloseShell {
        id: String,
    },
    /// Name a shell (`None`, or blank: `Shell #3` again). The name is a
    /// label, never a target. Replies `Shell`; pushes `ShellUpdated`.
    RenameShell {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Put a task, a project or a chat out of the list for a time (see
    /// `Snooze`), or change when it wakes. Replies `Task`, `Project` or
    /// `Chat`; pushes `TaskUpdated`, `ChatUpdated`, or `ProjectUpdated` then
    /// `ChatUpdated` for each of its chats (their `closes_at`).
    Snooze {
        /// A task's name, a project's id or name, or a chat's id or name.
        /// Never one member of a task that has others, nor the chat that
        /// supervises a project.
        target: String,
        /// Unix timestamp (seconds) of when it wakes by itself, to come;
        /// `None`: never.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    /// Bring a snoozed task, project or chat back to the list (nothing
    /// changes for one that is awake). Replies as `Snooze`.
    Wake {
        /// As `Snooze` takes it.
        target: String,
    },
    /// All projects, in creation order. Replies `Projects`.
    ListProjects,
    /// Make a project named `name`, with the chat that supervises it, or
    /// neither. An agent makes one of its own chat only. Replies `Project`;
    /// pushes `ProjectCreated`, then `ChatCreated` or `ChatUpdated`.
    CreateProject {
        name: String,
        supervisor: Supervisor,
        /// The caller's agent id (`$TAM_AGENT_ID`). `None`: the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Change a project, all or none of `changes`. The agent that supervises
    /// it may change its name and its branch; the rest is the user's. Replies
    /// `Project`; pushes `ProjectUpdated`, then `ChatUpdated` for both chats
    /// when another one supervises it.
    ChangeProject {
        /// Its id or name.
        project: String,
        changes: Vec<ProjectChange>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Put tasks, chats and shells in a project, out of the one they are
    /// part of, or out of any (`project` `None`): all or none. An agent does
    /// so in the project it supervises only, never out of another one.
    /// Replies `Placed`; pushes `TaskUpdated`, `ChatUpdated` and
    /// `ShellUpdated`.
    PlaceInProject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        /// A task's name, a chat's id or name or a shell's id, each. Neither
        /// one member of a task that has others, nor a shell in a worktree
        /// (where its task is), nor the chat that supervises a project.
        entries: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Close a project, which the user alone does: what is in it is on its
    /// own again, its supervising chat too, and nothing else changes (agents
    /// go on). Its directory goes, unless somebody wrote in it: it is kept
    /// elsewhere then. Replies `Project`, the project as it was, with where
    /// its file is now (`kept`); pushes `ProjectClosed`, then what was in it
    /// (`TaskUpdated`, …).
    CloseProject {
        /// Its id or name.
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
}

/// What the agent of a task member is doing: its state, or `Exit` when no
/// agent runs for the member (it exited, was stopped, or never started).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    Working,
    Blocked,
    /// `input` before: still read.
    #[serde(alias = "input")]
    Ready,
    Idle,
    Question,
    Error,
    Exit,
}

impl MemberState {
    /// Every state but `Working`: the agent waits on someone, or is gone.
    pub const SETTLED: [MemberState; 6] = [
        Self::Blocked,
        Self::Ready,
        Self::Idle,
        Self::Question,
        Self::Error,
        Self::Exit,
    ];

    /// Whether a member in this state is one `until` waits for. `Ready`
    /// takes in `Idle`: agents tam knows only by their output (no hooks)
    /// are never `ready`, they go `idle` once quiet.
    pub fn satisfies(self, until: &[MemberState]) -> bool {
        until.contains(&self) || (self == Self::Idle && until.contains(&Self::Ready))
    }
}

impl From<AgentState> for MemberState {
    fn from(state: AgentState) -> Self {
        match state {
            AgentState::Working => Self::Working,
            AgentState::Blocked => Self::Blocked,
            AgentState::Ready => Self::Ready,
            AgentState::Idle => Self::Idle,
            AgentState::Question => Self::Question,
            AgentState::Error => Self::Error,
        }
    }
}

impl std::fmt::Display for MemberState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Working => write!(f, "working"),
            Self::Blocked => write!(f, "blocked"),
            Self::Ready => write!(f, "ready"),
            Self::Idle => write!(f, "idle"),
            Self::Question => write!(f, "question"),
            Self::Error => write!(f, "error"),
            Self::Exit => write!(f, "exit"),
        }
    }
}

/// The response that ended an agent's turn, as its hooks reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentResponse {
    /// The text, in full (`AgentDetail::last_message` is an excerpt).
    pub text: String,
    /// Unix timestamp (seconds) of the end of the turn.
    pub at: u64,
}

/// A task member's agent, as `GetOutcomes` and `WaitAgents` report it: what
/// it is doing, and the response that ended its last turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberOutcome {
    /// Member id (a chat's id, for a chat).
    pub member: String,
    /// The member's task; empty for a chat.
    pub task: String,
    /// How to name the member (see `TaskInfo::member_label`); a chat's
    /// label (`ChatInfo::label`).
    pub label: String,
    pub state: MemberState,
    /// The running agent, else the agent of the member's last run; `None`
    /// when the member never ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The running agent's session as its hooks report it, else the
    /// session of the member's last run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// How the member's last run ended (-1: stopped), while no agent runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// What the agent waits on, while `blocked` or `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    /// Why the last turn failed, while `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentError>,
    /// The response that ended the last turn of the member's latest run,
    /// kept once the run is over. `None` while a turn runs (a prompt clears
    /// it), until the run's first turn ends, when the turn failed or was
    /// interrupted, and for agents whose hooks report none (all but Claude).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<AgentResponse>,
    /// What still goes on after the agent's turn (`AgentDetail::background`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Background>,
}

impl MemberOutcome {
    /// Whether the agent is `ready` only until the work it left in the
    /// background gives it another turn ([`AgentInfo::is_busy`]).
    pub fn is_busy(&self) -> bool {
        self.state == MemberState::Ready && self.background.as_ref().is_some_and(|b| b.busy)
    }

    /// Whether the member is where a wait for `until` wants it
    /// ([`MemberState::satisfies`]): not while it is busy, which is as good
    /// as working.
    pub fn satisfies(&self, until: &[MemberState]) -> bool {
        !self.is_busy() && self.state.satisfies(until)
    }
}

/// Which session a member's agent starts in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionChoice {
    /// The member's current session for that agent: the last one the agent
    /// had a turn in (or was resumed into). A new session when there is
    /// none, or when the agent cannot report its sessions (no hooks).
    #[default]
    Current,
    /// A new session. It becomes current once the agent has a turn in it.
    New,
    /// This session, whatever the member's current one.
    Id(String),
}

/// The environment an agent starts with: its caller's (`tam run`, `tam new`,
/// the dashboard), so that it gets that shell's `PATH`, tools and
/// credentials, not the daemon's (inherited from whichever shell started it,
/// maybe days ago). It holds secrets: the daemon starts the agent with it
/// and keeps nothing (no ledger, no log, no event), and its `Debug` shows
/// only how many variables it has.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentEnv(pub BTreeMap<String, String>);

impl AgentEnv {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for AgentEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AgentEnv({} variables)", self.0.len())
    }
}

/// Daemon -> Client response.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Spawned {
        id: String,
    },
    Agents {
        agents: Vec<AgentInfo>,
    },
    Attached,
    Scrollback {
        data: String,
        /// `data` is the terminal's rows, one per line (wrapped rows are not
        /// joined: line N is the Nth row kept), each with its attributes as
        /// SGR sequences (`ESC [ … m`), from the default attributes and back
        /// to them by its end; nothing else but characters and `\n`. Else
        /// plain text, wrapped rows joined.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        formatted: bool,
    },
    Ok,
    Error {
        message: String,
    },
    Hello {
        protocol_version: u32,
    },
    Tasks {
        tasks: Vec<TaskInfo>,
    },
    Task {
        /// Boxed: keeps `Response` small.
        task: Box<TaskInfo>,
        #[serde(default)]
        runs: Vec<RunInfo>,
        /// To `CreateMembers`: what the user may not expect of the new
        /// worktrees, a line each (a branch that starts without `origin`'s
        /// latest commits).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notes: Vec<String>,
    },
    /// A task member, its task, and the member's runs.
    Member {
        task: Box<TaskInfo>,
        member: Box<MemberInfo>,
        #[serde(default)]
        runs: Vec<RunInfo>,
    },
    /// The task was dropped. `warnings` tell what was left behind (e.g. a
    /// branch git refused to delete).
    Dropped {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<String>,
    },
    /// The drop would lose work: nothing was done. Retry with `force`.
    DropRefused {
        worktrees: Vec<WorktreeReport>,
    },
    /// A member's agent started (`id` is the member id).
    Running {
        id: String,
        /// The session it resumed; `None` for a new session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed: Option<String>,
        /// The loop guard holds back what the agent that started the member
        /// is told of it, until the user, or the agent that supervises its
        /// project, writes to one of them.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        held: bool,
    },
    Screen {
        screen: ScreenInfo,
    },
    /// A message was recorded.
    Sent {
        message: Box<MessageInfo>,
        /// Why it is not delivered yet, while it waits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending: Option<String>,
    },
    /// Messages handed to an agent's inbox hook: `text` is what the agent
    /// is shown.
    Inbox {
        text: String,
        ids: Vec<String>,
    },
    /// The reply to a message.
    Reply {
        /// The reply message, when the recipient answered with a message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Box<MessageInfo>>,
        /// The reply message's text, or the recipient's last response.
        text: String,
    },
    Messages {
        messages: Vec<MessageInfo>,
    },
    /// Text for the agent's model, which the hook that sent the `HookEvent`
    /// adds to its context (Claude: `additionalContext`). Replied to the
    /// `SessionStart` of a member's or a chat's agent (what it is, its task,
    /// the other members), to its next `UserPromptSubmit` or `PostToolUse`
    /// after its task or its project changed (a member joined, a merge, a new
    /// branch), and to the `PostToolUse` of a question another agent answered.
    HookContext {
        context: String,
    },
    /// What members' agents are doing (`GetOutcomes`, `WaitAgents`).
    Outcomes {
        members: Vec<MemberOutcome>,
        /// `WaitAgents` ran out of time before they settled.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        timed_out: bool,
    },
    /// The turns kept of a member (`ListTurns`).
    Turns {
        turns: Vec<Turn>,
        /// Why no other is kept from now on; `None`: they are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        off: Option<String>,
    },
    /// A task's brief (`GetBrief`, `SetBrief`).
    Brief {
        task: String,
        brief: TaskBrief,
    },
    /// Members moved to another task (`MergeTasks`, `SplitMember`).
    Moved {
        /// The tasks involved, as they are now: the merged task; the new
        /// task, then the one it was split from.
        tasks: Vec<TaskInfo>,
        /// Ids of the members that moved.
        moved: Vec<String>,
        /// The label (`TaskInfo::member_label`) each member of `tasks` had
        /// before, by member id.
        previous: BTreeMap<String, String>,
        /// Members whose running agents are told at their next prompt or
        /// tool call (agents with hooks: Claude and pi).
        #[serde(default)]
        notified: Vec<String>,
    },
    /// What the hook prints for its agent, as the agent reads it: the decision
    /// a client took (to `WaitAnswer`), or tam's own (to the `HookEvent` of a
    /// request for a file it lets the agent reach).
    HookOutput {
        output: String,
    },
    /// All chats, in creation order (`ListChats`).
    Chats {
        chats: Vec<ChatInfo>,
    },
    /// One chat and its runs, oldest first.
    Chat {
        /// Boxed: keeps `Response` small.
        chat: Box<ChatInfo>,
        #[serde(default)]
        runs: Vec<RunInfo>,
    },
    /// A repository's Claude sessions, newest first (`ChatHistory`).
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    /// One shell (`OpenShell`, `CloseShell`, `ResolveTarget`).
    Shell {
        /// Boxed: keeps `Response` small.
        shell: Box<ShellInfo>,
    },
    /// The open shells, in the order they were opened (`ListShells`).
    Shells {
        shells: Vec<ShellInfo>,
    },
    /// All projects, in creation order (`ListProjects`).
    Projects {
        projects: Vec<ProjectInfo>,
    },
    Project {
        /// Boxed: keeps `Response` small.
        project: Box<ProjectInfo>,
        /// Where the file of a project just closed is kept; `None` when
        /// nobody wrote in it, or it could not be moved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<PathBuf>,
    },
    Placed {
        /// The project they are part of now; `None`: of none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<Box<ProjectInfo>>,
        /// What moved, in the order asked: those that were there already are
        /// left out.
        moved: Vec<Placed>,
    },
}

/// A task, a chat or a shell that `PlaceInProject` moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    /// How to name it to the user: a task's name, a chat's or a shell's
    /// label.
    pub label: String,
    /// The project it was part of (its name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
}

/// Daemon -> Client pushed event (unsolicited).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    AgentSpawned {
        id: String,
        info: AgentInfo,
    },
    StateChange {
        id: String,
        old: AgentState,
        new: AgentState,
    },
    AgentExited {
        id: String,
        exit_code: i32,
    },
    ContextUpdate {
        id: String,
        context_percent: u8,
    },
    /// An agent's hook details changed (pending action, last message, error…).
    AgentUpdated {
        id: String,
        info: AgentInfo,
    },
    /// A task is there. Members another task had moved to it (a merge under
    /// another name, a split): the events that take them from there follow.
    TaskCreated {
        task: TaskInfo,
    },
    /// A task's summary changed (e.g. a run started or ended), or its members:
    /// those of the tasks merged into it, whose `TaskDropped` follow.
    TaskUpdated {
        task: TaskInfo,
    },
    TaskDropped {
        name: String,
    },
    /// The screen of the agent watched on this connection changed (see
    /// `Request::WatchScreen`); throttled, the last change always comes.
    ScreenUpdated {
        id: String,
    },
    /// A message was sent (queued for its recipient).
    MessageSent {
        message: MessageInfo,
    },
    /// A message reached its recipient's agent.
    MessageDelivered {
        message: MessageInfo,
    },
    /// A report its recipient's agent did not get yet is taken back: a newer
    /// one replaces it, its question is over, the result was read, the
    /// recipient dropped the member, or the project is at work again.
    MessageWithdrawn {
        id: String,
        to: String,
    },
    ChatCreated {
        chat: ChatInfo,
    },
    /// A chat changed: renamed, kept, a run started or ended, a turn.
    ChatUpdated {
        chat: ChatInfo,
    },
    ChatClosed {
        id: String,
    },
    ShellOpened {
        shell: ShellInfo,
    },
    /// A shell changed: renamed, put in or out of a project, or what runs in it
    /// or where it is.
    ShellUpdated {
        shell: ShellInfo,
    },
    /// A shell is gone: it exited, was closed, or went with its member's
    /// drop or the daemon's shutdown.
    ShellClosed {
        id: String,
    },
    ProjectCreated {
        project: ProjectInfo,
    },
    /// A project changed: what a `ProjectChange` changes, its `max_agents`
    /// with the config, or its snooze.
    ProjectUpdated {
        project: ProjectInfo,
    },
    /// A project is closed. What was in it follows, on its own again
    /// (`TaskUpdated`, `ChatUpdated`, `ShellUpdated`).
    ProjectClosed {
        id: String,
    },
}

/// Any message sent from daemon to client (response or pushed event).
/// Uses untagged serde — tries Response first, then Event.
/// The type values don't overlap so deserialization is unambiguous.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServerMessage {
    Response(Response),
    Event(Event),
}

/// The agent a chat runs when nothing said otherwise: Claude Code's, for
/// chats made before tam ran pi.
pub fn default_provider() -> String {
    "claude".to_string()
}

/// Default socket path for daemon communication.
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(runtime_dir).join("tam").join("sock")
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(".tam").join("sock")
    }
}

/// What a task's members work from, and where they keep notes: the task's
/// brief and its directory, outside the worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskBrief {
    /// The brief the user gave: a URL, a ticket id, a path. tam neither
    /// fetches nor interprets it. `None`: the local file `brief.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The task's directory: `brief.md` (the brief without a reference) and
    /// `scratch/`.
    pub dir: PathBuf,
}

impl TaskBrief {
    /// The local brief, `brief.md` in the task's directory; `None` while the
    /// brief is a reference.
    pub fn file(&self) -> Option<PathBuf> {
        self.reference.is_none().then(|| self.dir.join("brief.md"))
    }

    /// The members' scratch directory, for transient notes.
    pub fn scratch(&self) -> PathBuf {
        self.dir.join("scratch")
    }

    /// Where the brief is: its reference, else the local file's path.
    pub fn location(&self) -> String {
        match (&self.reference, self.file()) {
            (Some(reference), _) => reference.clone(),
            (None, file) => file.unwrap_or_default().display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_state_display() {
        assert_eq!(AgentState::Working.to_string(), "working");
        assert_eq!(AgentState::Blocked.to_string(), "blocked");
        assert_eq!(AgentState::Ready.to_string(), "ready");
        assert_eq!(AgentState::Idle.to_string(), "idle");
        assert_eq!(AgentState::Question.to_string(), "question");
        assert_eq!(AgentState::Error.to_string(), "error");
    }

    #[test]
    fn agent_state_serde_roundtrip() {
        for state in [
            AgentState::Working,
            AgentState::Blocked,
            AgentState::Ready,
            AgentState::Idle,
            AgentState::Question,
            AgentState::Error,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: AgentState = serde_json::from_str(&json).unwrap();
            assert_eq!(state, back);
        }
    }

    #[test]
    fn agent_state_serde_values() {
        assert_eq!(
            serde_json::to_string(&AgentState::Working).unwrap(),
            "\"working\""
        );
        assert_eq!(
            serde_json::to_string(&AgentState::Blocked).unwrap(),
            "\"blocked\""
        );
        assert_eq!(
            serde_json::to_string(&AgentState::Ready).unwrap(),
            "\"ready\""
        );
        // Its name before is still read.
        assert_eq!(
            serde_json::from_str::<AgentState>("\"input\"").unwrap(),
            AgentState::Ready
        );
        assert_eq!(
            serde_json::from_str::<MemberState>("\"input\"").unwrap(),
            MemberState::Ready
        );
    }

    #[test]
    fn request_spawn_roundtrip() {
        let req = Request::Spawn {
            provider: "claude".into(),
            dir: PathBuf::from("/tmp"),
            id: Some("fix-auth".into()),
            args: vec!["--verbose".into()],
            resume_session: None,
            prompt: None,
            member: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: Request = serde_json::from_str(&json).unwrap();
        match back {
            Request::Spawn {
                provider,
                dir,
                id,
                args,
                ..
            } => {
                assert_eq!(provider, "claude");
                assert_eq!(dir, PathBuf::from("/tmp"));
                assert_eq!(id, Some("fix-auth".into()));
                assert_eq!(args, vec!["--verbose"]);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn request_spawn_omits_none_id() {
        let req = Request::Spawn {
            provider: "claude".into(),
            dir: PathBuf::from("/tmp"),
            id: None,
            args: vec![],
            resume_session: None,
            prompt: None,
            member: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(
            !json.contains("\"id\""),
            "id:None should be omitted: {}",
            json
        );
    }

    #[test]
    fn request_list_serde() {
        let json = serde_json::to_string(&Request::List).unwrap();
        assert_eq!(json, r#"{"type":"list"}"#);
        let back: Request = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, Request::List));
    }

    #[test]
    fn request_kill_serde() {
        let req = Request::Kill {
            id: "test".into(),
            from: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: Request = serde_json::from_str(&json).unwrap();
        match back {
            Request::Kill { id, from: None } => assert_eq!(id, "test"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn request_shutdown_serde() {
        let json = serde_json::to_string(&Request::Shutdown).unwrap();
        assert_eq!(json, r#"{"type":"shutdown"}"#);
    }

    #[test]
    fn request_hook_event_serde() {
        let req = Request::HookEvent {
            agent_id: "fix-auth".into(),
            event: "Stop".into(),
            payload: Some(serde_json::json!({"last_assistant_message": "done"})),
            env: BTreeMap::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"type\":\"hook_event\"") && !json.contains("env"));
        let back: Request = serde_json::from_str(&json).unwrap();
        match back {
            Request::HookEvent {
                agent_id,
                event,
                payload,
                env,
            } => {
                assert!(env.is_empty());
                assert_eq!(agent_id, "fix-auth");
                assert_eq!(event, "Stop");
                assert_eq!(payload.unwrap()["last_assistant_message"], "done");
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn request_hook_event_without_payload() {
        let json = r#"{"type":"hook_event","agent_id":"a","event":"stop"}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::HookEvent { payload, .. } => assert!(payload.is_none()),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn agent_detail_omitted_when_empty() {
        let mut info = AgentInfo {
            id: "a".into(),
            provider: "claude".into(),
            dir: PathBuf::from("/tmp"),
            state: AgentState::Question,
            pid: None,
            uptime_secs: 0,
            viewers: 0,
            context_percent: None,
            task: None,
            detail: Default::default(),
            state_since: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("detail"), "{json}");
        assert!(json.contains("\"state\":\"question\""));

        info.detail.pending = Some(Pending {
            tool: Some("AskUserQuestion".into()),
            summary: "Tea or coffee?".into(),
        });
        let json = serde_json::to_string(&info).unwrap();
        let back: AgentInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.detail, info.detail);
    }

    #[test]
    fn response_spawned_serde() {
        let resp = Response::Spawned {
            id: "fix-auth".into(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        match back {
            Response::Spawned { id } => assert_eq!(id, "fix-auth"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn response_agents_serde() {
        let resp = Response::Agents {
            agents: vec![AgentInfo {
                id: "test".into(),
                provider: "claude".into(),
                dir: PathBuf::from("/tmp"),
                state: AgentState::Working,
                pid: Some(1234),
                uptime_secs: 60,
                viewers: 0,
                context_percent: None,
                task: None,
                detail: Default::default(),
                state_since: None,
            }],
        };
        let json = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&json).unwrap();
        match back {
            Response::Agents { agents } => {
                assert_eq!(agents.len(), 1);
                assert_eq!(agents[0].id, "test");
                assert_eq!(agents[0].state, AgentState::Working);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn response_ok_serde() {
        let json = serde_json::to_string(&Response::Ok).unwrap();
        assert_eq!(json, r#"{"type":"ok"}"#);
    }

    #[test]
    fn response_error_serde() {
        let resp = Response::Error {
            message: "boom".into(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("boom"));
    }

    #[test]
    fn deserialize_from_wire_format() {
        // Pin the exact wire format expected by clients
        let json = r#"{"type":"spawn","provider":"claude","dir":"/tmp","args":[]}"#;
        let req: Request = serde_json::from_str(json).unwrap();
        match req {
            Request::Spawn {
                provider,
                dir,
                id,
                args,
                resume_session,
                prompt,
                member,
            } => {
                assert_eq!(provider, "claude");
                assert_eq!(dir, PathBuf::from("/tmp"));
                assert_eq!(id, None);
                assert!(args.is_empty());
                // Backward compat: missing fields default correctly
                assert!(resume_session.is_none());
                assert!(prompt.is_none());
                assert!(member.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn request_attach_serde() {
        let req = Request::Attach {
            id: "test".into(),
            cols: 120,
            rows: 40,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: Request = serde_json::from_str(&json).unwrap();
        match back {
            Request::Attach { id, cols, rows } => {
                assert_eq!(id, "test");
                assert_eq!(cols, 120);
                assert_eq!(rows, 40);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn request_resize_serde() {
        let req = Request::Resize {
            id: "test".into(),
            cols: 100,
            rows: 30,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(
            json,
            r#"{"type":"resize","id":"test","cols":100,"rows":30}"#
        );
        let back: Request = serde_json::from_str(&json).unwrap();
        match back {
            Request::Resize { id, cols, rows } => {
                assert_eq!(id, "test");
                assert_eq!(cols, 100);
                assert_eq!(rows, 30);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn response_attached_serde() {
        let json = serde_json::to_string(&Response::Attached).unwrap();
        assert_eq!(json, r#"{"type":"attached"}"#);
    }

    #[test]
    fn event_state_change_serde() {
        let event = Event::StateChange {
            id: "fix-auth".into(),
            old: AgentState::Working,
            new: AgentState::Ready,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"state_change\""));
        let back: Event = serde_json::from_str(&json).unwrap();
        match back {
            Event::StateChange { id, old, new } => {
                assert_eq!(id, "fix-auth");
                assert_eq!(old, AgentState::Working);
                assert_eq!(new, AgentState::Ready);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn event_agent_exited_serde() {
        let event = Event::AgentExited {
            id: "test".into(),
            exit_code: 1,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"agent_exited\""));
        let back: Event = serde_json::from_str(&json).unwrap();
        match back {
            Event::AgentExited { id, exit_code } => {
                assert_eq!(id, "test");
                assert_eq!(exit_code, 1);
            }
            _ => panic!("wrong variant"),
        }
    }

    fn sample_member(id: &str, name: &str) -> MemberInfo {
        MemberInfo {
            id: id.into(),
            name: name.into(),
            repo: "myapp".into(),
            repo_root: Some(PathBuf::from("/src/myapp")),
            branch: "feat".into(),
            dir: PathBuf::from("/tmp/myapp--feat"),
            health: None,
            by: None,
        }
    }

    fn sample_task() -> TaskInfo {
        TaskInfo {
            name: "feat".into(),
            members: vec![sample_member("m-1", "myapp")],
            created_at: 100,
            run_count: 2,
            last_activity: Some(200),
            snooze: None,
            project: None,
        }
    }

    #[test]
    fn member_label_is_qualified_only_with_several_members() {
        let mut task = sample_task();
        assert_eq!(task.member_label(&task.members[0]), "feat");
        task.members.push(sample_member("m-2", "api"));
        assert_eq!(task.member_label(&task.members[1]), "feat/api");
        assert_eq!(task.member("m-2").unwrap().name, "api");
        assert!(task.member("m-3").is_none());
    }

    #[test]
    fn member_info_omits_unknown_repo_root() {
        let mut member = sample_member("m-1", "myapp");
        member.repo_root = None;
        let json = serde_json::to_string(&member).unwrap();
        assert!(!json.contains("repo_root"), "{json}");
        let back: MemberInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, member);
    }

    #[test]
    fn event_task_created_serde() {
        let event = Event::TaskCreated {
            task: sample_task(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"task_created\""));
        let back: Event = serde_json::from_str(&json).unwrap();
        match back {
            Event::TaskCreated { task } => assert_eq!(task, sample_task()),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn event_task_updated_serde() {
        let event = Event::TaskUpdated {
            task: sample_task(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"task_updated\""));
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            ServerMessage::Event(Event::TaskUpdated { .. })
        ));
    }

    #[test]
    fn task_requests_wire_format() {
        let json = serde_json::to_string(&Request::CreateTask {
            name: "feat".into(),
            members: vec![NewMember {
                repo_root: PathBuf::from("/src/app"),
                branch: "feat".into(),
                dir: PathBuf::from("/tmp/app--feat"),
            }],
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"create_task","name":"feat","members":[{"repo_root":"/src/app","branch":"feat","dir":"/tmp/app--feat"}]}"#
        );
        let req: Request =
            serde_json::from_str(r#"{"type":"resolve_member","target":"feat/app"}"#).unwrap();
        match req {
            Request::ResolveMember { target, dir, from } => {
                assert_eq!(target.as_deref(), Some("feat/app"));
                assert!(dir.is_none());
                assert!(from.is_none());
            }
            _ => panic!("wrong variant"),
        }
        assert_eq!(
            serde_json::to_string(&Request::ListTasks).unwrap(),
            r#"{"type":"list_tasks"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Subscribe).unwrap(),
            r#"{"type":"subscribe"}"#
        );
        let req: Request = serde_json::from_str(r#"{"type":"drop_task","name":"feat"}"#).unwrap();
        match req {
            Request::DropTask {
                name,
                force,
                delete_branch,
                from,
            } => {
                assert_eq!(name, "feat");
                assert!(!force);
                assert!(!delete_branch);
                assert!(from.is_none());
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn drop_responses_wire_format() {
        assert_eq!(
            serde_json::to_string(&Response::Dropped { warnings: vec![] }).unwrap(),
            r#"{"type":"dropped"}"#
        );
        let refused = Response::DropRefused {
            worktrees: vec![WorktreeReport {
                path: PathBuf::from("/wt/app--feat"),
                branch: Some("feat".into()),
                uncommitted: vec!["?? notes.txt".into()],
                nested: vec![],
                unmerged: vec![],
                problem: None,
            }],
        };
        let json = serde_json::to_string(&refused).unwrap();
        assert_eq!(
            json,
            r#"{"type":"drop_refused","worktrees":[{"path":"/wt/app--feat","branch":"feat","uncommitted":["?? notes.txt"]}]}"#
        );
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::DropRefused { worktrees }) => {
                assert_eq!(worktrees[0].uncommitted, vec!["?? notes.txt"]);
                assert!(worktrees[0].unmerged.is_empty());
            }
            other => panic!("wrong message: {other:?}"),
        }
    }

    #[test]
    fn response_task_is_not_mistaken_for_an_event() {
        let resp = Response::Task {
            task: Box::new(sample_task()),
            runs: vec![RunInfo {
                member: "m-1".into(),
                provider: "claude".into(),
                session_id: Some("s1".into()),
                started_at: 150,
                ended_at: None,
                exit_code: None,
            }],
            notes: Vec::new(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(
            !json.contains("ended_at"),
            "open run omits ended_at: {json}"
        );
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Task { task, runs, notes }) => {
                assert_eq!(task, Box::new(sample_task()));
                assert!(notes.is_empty());
                assert_eq!(runs.len(), 1);
                assert_eq!(runs[0].session_id.as_deref(), Some("s1"));
            }
            other => panic!("wrong message: {other:?}"),
        }
    }

    #[test]
    fn spawn_member_field_roundtrip() {
        let req = Request::Spawn {
            provider: "claude".into(),
            dir: PathBuf::new(),
            id: None,
            args: vec![],
            resume_session: None,
            prompt: None,
            member: Some("m-1".into()),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"member\":\"m-1\""));
        match serde_json::from_str::<Request>(&json).unwrap() {
            Request::Spawn { member, .. } => assert_eq!(member.as_deref(), Some("m-1")),
            _ => panic!("wrong variant"),
        }
        // A member spawn may leave out the directory.
        let json = r#"{"type":"spawn","provider":"claude","member":"m-1"}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::Spawn { dir, .. } => assert!(dir.as_os_str().is_empty()),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn response_member_is_not_mistaken_for_an_event() {
        let resp = Response::Member {
            task: Box::new(sample_task()),
            member: Box::new(sample_member("m-1", "myapp")),
            runs: vec![],
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"type\":\"member\""));
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Member { member, .. }) => {
                assert_eq!(member.id, "m-1")
            }
            other => panic!("wrong message: {other:?}"),
        }
    }

    #[test]
    fn member_health_wire_format() {
        let mut member = sample_member("m-1", "myapp");
        let json = serde_json::to_string(&member).unwrap();
        assert!(
            !json.contains("health"),
            "unknown health is omitted: {json}"
        );

        for (health, wire) in [
            (
                MemberHealth::Ok {
                    branch: Some("feat".into()),
                },
                r#"{"state":"ok","branch":"feat"}"#,
            ),
            (MemberHealth::Ok { branch: None }, r#"{"state":"ok"}"#),
            (
                MemberHealth::Gone {
                    cannot_repair: None,
                },
                r#"{"state":"gone"}"#,
            ),
            (
                MemberHealth::Gone {
                    cannot_repair: Some("branch 'feat' no longer exists".into()),
                },
                r#"{"state":"gone","cannot_repair":"branch 'feat' no longer exists"}"#,
            ),
            (
                MemberHealth::Broken {
                    problem: "not a worktree".into(),
                },
                r#"{"state":"broken","problem":"not a worktree"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&health).unwrap(), wire);
            member.health = Some(health.clone());
            let back: MemberInfo =
                serde_json::from_str(&serde_json::to_string(&member).unwrap()).unwrap();
            assert_eq!(back.health, Some(health));
        }
    }

    #[test]
    fn member_health_predicates() {
        let ok = MemberHealth::Ok { branch: None };
        let repairable = MemberHealth::Gone {
            cannot_repair: None,
        };
        let lost = MemberHealth::Gone {
            cannot_repair: Some("no branch".into()),
        };
        let broken = MemberHealth::Broken {
            problem: "x".into(),
        };
        assert!(!ok.is_unhealthy() && !ok.is_repairable());
        assert!(repairable.is_unhealthy() && repairable.is_repairable());
        assert!(lost.is_unhealthy() && !lost.is_repairable());
        assert!(broken.is_unhealthy() && !broken.is_repairable());
    }

    #[test]
    fn reconcile_requests_wire_format() {
        assert_eq!(
            serde_json::to_string(&Request::Reconcile).unwrap(),
            r#"{"type":"reconcile"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::RepairMember {
                member: "feat/api".into(),
                env: BTreeMap::new(),
            })
            .unwrap(),
            r#"{"type":"repair_member","member":"feat/api"}"#
        );
        let json = serde_json::to_string(&Request::AdoptWorktree {
            dir: PathBuf::from("/w/app--fix"),
            name: None,
            join: None,
            from: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"adopt_worktree","dir":"/w/app--fix"}"#);
        let req: Request =
            serde_json::from_str(r#"{"type":"adopt_worktree","dir":"/w/web--feat","join":"feat"}"#)
                .unwrap();
        match req {
            Request::AdoptWorktree {
                dir,
                name,
                join,
                from,
            } => {
                assert_eq!(dir, PathBuf::from("/w/web--feat"));
                assert!(name.is_none() && from.is_none());
                assert_eq!(join.as_deref(), Some("feat"));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn event_task_dropped_serde() {
        let event = Event::TaskDropped {
            name: "feat".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"type\":\"task_dropped\""));
        let back: Event = serde_json::from_str(&json).unwrap();
        match back {
            Event::TaskDropped { name } => assert_eq!(name, "feat"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn deserialize_unknown_type_fails() {
        let json = r#"{"type":"explode"}"#;
        assert!(serde_json::from_str::<Request>(json).is_err());
    }

    #[test]
    fn deserialize_garbage_fails() {
        assert!(serde_json::from_str::<Request>("not json").is_err());
    }

    #[test]
    fn agent_info_task_field_optional() {
        // task field should be omitted when None
        let info = AgentInfo {
            id: "test".into(),
            provider: "claude".into(),
            dir: PathBuf::from("/tmp"),
            state: AgentState::Working,
            pid: Some(1234),
            uptime_secs: 60,
            viewers: 0,
            context_percent: None,
            task: None,
            detail: Default::default(),
            state_since: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("\"task\""));

        // task field should be present when Some
        let info_with_task = AgentInfo {
            task: Some("feat".into()),
            ..info
        };
        let json = serde_json::to_string(&info_with_task).unwrap();
        assert!(json.contains("\"task\":\"feat\""));
    }

    #[test]
    fn scrollback_asks_and_says_formatted_and_older_peers_read_plain_text() {
        // An older client's request: plain text. Plain stays off the wire.
        match serde_json::from_str::<Request>(r#"{"type":"scrollback","id":"m-1"}"#).unwrap() {
            Request::Scrollback {
                id,
                formatted,
                from,
            } => {
                assert_eq!((id.as_str(), formatted, from), ("m-1", false, None))
            }
            other => panic!("{other:?}"),
        }
        let plain = Request::Scrollback {
            id: "m-1".into(),
            formatted: false,
            from: None,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"type":"scrollback","id":"m-1"}"#
        );
        let asked = Request::Scrollback {
            id: "m-1".into(),
            formatted: true,
            from: None,
        };
        let json = serde_json::to_string(&asked).unwrap();
        assert!(json.contains(r#""formatted":true"#), "{json}");
        // An older daemon's reply: unflagged, plain text.
        match serde_json::from_str::<Response>(r#"{"type":"scrollback","data":"x"}"#).unwrap() {
            Response::Scrollback { data, formatted } => {
                assert_eq!((data.as_str(), formatted), ("x", false))
            }
            other => panic!("{other:?}"),
        }
        let reply = Response::Scrollback {
            data: "\x1b[0;31mx\x1b[m".into(),
            formatted: true,
        };
        let json = serde_json::to_string(&reply).unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&json).unwrap(),
            Response::Scrollback {
                formatted: true,
                ..
            }
        ));
        // A field a peer does not know is ignored, not refused: an older
        // daemon reads `formatted` as it reads this.
        let json = r#"{"type":"resize","id":"m-1","cols":80,"rows":24,"formatted":true}"#;
        assert!(matches!(
            serde_json::from_str::<Request>(json).unwrap(),
            Request::Resize { .. }
        ));
    }

    #[test]
    fn agent_info_backward_compat_no_task() {
        // Old wire format without task field should deserialize fine
        let json = r#"{"id":"test","provider":"claude","dir":"/tmp","state":"working","pid":1234,"uptime_secs":60,"viewers":0}"#;
        let info: AgentInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.id, "test");
        assert!(info.task.is_none());
    }

    #[test]
    fn request_run_agent_serde() {
        // Defaults: the current session, no args, no prompt.
        let json = r#"{"type":"run_agent","member":"m-1"}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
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
                assert_eq!(member, "m-1");
                assert_eq!(provider, None);
                assert_eq!(session, SessionChoice::Current);
                assert!(args.is_empty());
                assert_eq!(prompt, None);
                assert!(env.is_empty());
                assert!(wrapper.is_empty());
                assert_eq!(from, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        for (session, wire) in [
            (SessionChoice::Current, r#""current""#),
            (SessionChoice::New, r#""new""#),
            (SessionChoice::Id("abc".into()), r#"{"id":"abc"}"#),
        ] {
            let req = Request::RunAgent {
                member: "m-1".into(),
                provider: Some("sh".into()),
                session: session.clone(),
                args: vec![],
                prompt: None,
                env: AgentEnv::default(),
                wrapper: vec![],
                from: None,
            };
            let json = serde_json::to_string(&req).unwrap();
            assert!(json.contains(&format!("\"session\":{wire}")), "{json}");
            assert!(!json.contains("env") && !json.contains("wrapper"), "{json}");
            match serde_json::from_str::<Request>(&json).unwrap() {
                Request::RunAgent {
                    session: back,
                    provider,
                    ..
                } => {
                    assert_eq!(back, session);
                    assert_eq!(provider.as_deref(), Some("sh"));
                }
                other => panic!("wrong variant: {other:?}"),
            }
        }
    }

    #[test]
    fn run_agent_env_is_a_plain_object_never_debug_printed() {
        let env = AgentEnv(BTreeMap::from([
            ("PATH".to_string(), "/bin".to_string()),
            ("API_TOKEN".to_string(), "s3cret".to_string()),
        ]));
        let req = Request::RunAgent {
            member: "m-1".into(),
            provider: None,
            session: SessionChoice::New,
            args: vec![],
            prompt: None,
            env: env.clone(),
            wrapper: vec!["direnv".into(), "exec".into(), ".".into()],
            from: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(
            json.ends_with(
                r#""env":{"API_TOKEN":"s3cret","PATH":"/bin"},"wrapper":["direnv","exec","."]}"#
            ),
            "{json}"
        );
        match serde_json::from_str::<Request>(&json).unwrap() {
            Request::RunAgent { env: back, .. } => assert_eq!(back, env),
            other => panic!("wrong variant: {other:?}"),
        }
        // A request logged with `{:?}` shows no name or value.
        let debug = format!("{req:?}");
        assert!(debug.contains("AgentEnv(2 variables)"), "{debug}");
        assert!(!debug.contains("s3cret") && !debug.contains("API_TOKEN"));
    }

    #[test]
    fn screen_requests_wire_format() {
        let live = Request::Screen {
            id: "m-1".into(),
            from: None,
        };
        assert_eq!(
            serde_json::to_string(&live).unwrap(),
            r#"{"type":"screen","id":"m-1"}"#
        );
        match serde_json::from_str::<Request>(r#"{"type":"screen","id":"m-1","from":42}"#).unwrap()
        {
            Request::Screen { id, from } => {
                assert_eq!(id, "m-1");
                assert_eq!(from, Some(42));
            }
            _ => panic!("wrong variant"),
        }
        assert_eq!(
            serde_json::to_string(&Request::WatchScreen {
                id: None,
                viewing: false,
            })
            .unwrap(),
            r#"{"type":"watch_screen"}"#
        );
        match serde_json::from_str::<Request>(r#"{"type":"watch_screen","id":"m-1"}"#).unwrap() {
            Request::WatchScreen { id, .. } => assert_eq!(id.as_deref(), Some("m-1")),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn response_running_serde() {
        let json = serde_json::to_string(&Response::Running {
            id: "m-1".into(),
            resumed: None,
            held: false,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"running","id":"m-1"}"#);

        let resp = Response::Running {
            id: "m-1".into(),
            resumed: Some("s1".into()),
            held: true,
        };
        let json = serde_json::to_string(&resp).unwrap();
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Running { id, resumed, held }) => {
                assert_eq!(id, "m-1");
                assert_eq!(resumed.as_deref(), Some("s1"));
                assert!(held);
            }
            other => panic!("wrong message: {other:?}"),
        }
    }

    #[test]
    fn screen_reply_and_update_are_told_apart() {
        let screen = ScreenInfo {
            cols: 80,
            rows: 24,
            contents: "\x1b[H\x1b[Jhello".into(),
            top: 10,
            oldest: 0,
            live: 10,
        };
        let json = serde_json::to_string(&Response::Screen {
            screen: screen.clone(),
        })
        .unwrap();
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Screen { screen: back }) => assert_eq!(back, screen),
            other => panic!("wrong message: {other:?}"),
        }
        let json = serde_json::to_string(&Event::ScreenUpdated { id: "m-1".into() }).unwrap();
        assert_eq!(json, r#"{"type":"screen_updated","id":"m-1"}"#);
        assert!(matches!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            ServerMessage::Event(Event::ScreenUpdated { .. })
        ));
    }

    fn sample_message() -> MessageInfo {
        MessageInfo {
            id: "msg-0000002a".into(),
            from: None,
            from_label: "user".into(),
            to: "m-1".into(),
            to_label: "feat".into(),
            text: "hello".into(),
            hop: 0,
            reply_to: None,
            sent_at: 100,
            delivered_at: None,
            report: None,
        }
    }

    #[test]
    fn message_requests_wire_format() {
        let req = Request::SendMessage {
            to: "feat/api".into(),
            text: "hi".into(),
            from: None,
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"type":"send_message","to":"feat/api","text":"hi"}"#
        );
        let req: Request =
            serde_json::from_str(r#"{"type":"send_message","to":"a","text":"t","from":"m-1"}"#)
                .unwrap();
        assert!(matches!(req, Request::SendMessage { from: Some(f), .. } if f == "m-1"));
        let req: Request =
            serde_json::from_str(r#"{"type":"wait_inbox","agent_id":"m-1"}"#).unwrap();
        assert!(matches!(req, Request::WaitInbox { agent_id } if agent_id == "m-1"));
        let req: Request =
            serde_json::from_str(r#"{"type":"wait_reply","id":"msg-1","timeout_secs":5}"#).unwrap();
        assert!(matches!(
            req,
            Request::WaitReply {
                timeout_secs: 5,
                ..
            }
        ));
        let req: Request = serde_json::from_str(r#"{"type":"list_messages"}"#).unwrap();
        assert!(matches!(req, Request::ListMessages { task: None }));
    }

    #[test]
    fn message_info_omits_empty_fields() {
        let json = serde_json::to_string(&sample_message()).unwrap();
        for field in ["\"from\"", "reply_to", "delivered_at", "report"] {
            assert!(!json.contains(field), "{field} in {json}");
        }
        let back: MessageInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, sample_message());
    }

    /// `ServerMessage` is untagged and tries `Response` first: message
    /// events must not decode as a response, nor message responses as events.
    #[test]
    fn message_events_and_responses_are_told_apart() {
        for event in [
            Event::MessageSent {
                message: sample_message(),
            },
            Event::MessageDelivered {
                message: MessageInfo {
                    report: Some(ReportKind::Finished),
                    ..sample_message()
                },
            },
            Event::MessageWithdrawn {
                id: "msg-1".into(),
                to: "m-1".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Event(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
        for resp in [
            Response::Sent {
                message: Box::new(sample_message()),
                pending: Some("no agent".into()),
            },
            Response::Inbox {
                text: "hi".into(),
                ids: vec!["msg-1".into()],
            },
            Response::Reply {
                message: None,
                text: "done".into(),
            },
            Response::Messages {
                messages: vec![sample_message()],
            },
        ] {
            let json = serde_json::to_string(&resp).unwrap();
            assert!(
                matches!(
                    serde_json::from_str::<ServerMessage>(&json).unwrap(),
                    ServerMessage::Response(_)
                ),
                "{json}"
            );
        }
    }

    #[test]
    fn peers_wire_format() {
        let json = serde_json::to_string(&Response::HookContext {
            context: "[tam] note".into(),
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"hook_context","context":"[tam] note"}"#);
        assert!(matches!(
            serde_json::from_str::<ServerMessage>(&json).unwrap(),
            ServerMessage::Response(Response::HookContext { .. })
        ));
        let req: Request =
            serde_json::from_str(r#"{"type":"resolve_member","target":"web","from":"m-00000001"}"#)
                .unwrap();
        assert!(matches!(
            req,
            Request::ResolveMember { target: Some(t), dir: None, from: Some(f) }
                if t == "web" && f == "m-00000001"
        ));
    }

    #[test]
    fn outcome_requests_wire_format() {
        let req = Request::WaitAgents {
            members: vec!["feat".into()],
            until: vec![],
            timeout_secs: None,
            from: None,
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"type":"wait_agents","members":["feat"]}"#
        );
        let req = Request::Seen {
            responses: vec![SeenResponse {
                id: "m-1".into(),
                at: None,
            }],
            from: Some("c-1".into()),
        };
        assert_eq!(
            serde_json::to_string(&req).unwrap(),
            r#"{"type":"seen","responses":[{"id":"m-1"}],"from":"c-1"}"#
        );
        let req: Request = serde_json::from_str(
            r#"{"type":"wait_agents","members":["m-1"],"until":["ready","exit"],"timeout_secs":30}"#,
        )
        .unwrap();
        match req {
            Request::WaitAgents {
                members,
                until,
                timeout_secs,
                from: None,
            } => {
                assert_eq!(members, ["m-1"]);
                assert_eq!(until, [MemberState::Ready, MemberState::Exit]);
                assert_eq!(timeout_secs, Some(30));
            }
            other => panic!("wrong variant: {other:?}"),
        }
        assert_eq!(
            serde_json::to_string(&Request::GetOutcomes {
                members: vec!["feat/api".into()]
            })
            .unwrap(),
            r#"{"type":"get_outcomes","members":["feat/api"]}"#
        );
    }

    #[test]
    fn member_states_follow_agent_states() {
        for state in [
            AgentState::Working,
            AgentState::Blocked,
            AgentState::Ready,
            AgentState::Idle,
            AgentState::Question,
            AgentState::Error,
        ] {
            let member = MemberState::from(state);
            assert_eq!(member.to_string(), state.to_string());
            assert_eq!(
                serde_json::to_string(&member).unwrap(),
                serde_json::to_string(&state).unwrap()
            );
        }
        assert_eq!(
            serde_json::to_string(&MemberState::Exit).unwrap(),
            r#""exit""#
        );
        assert!(!MemberState::SETTLED.contains(&MemberState::Working));
    }

    #[test]
    fn idle_satisfies_a_wait_for_input() {
        use MemberState::*;
        assert!(Idle.satisfies(&[Ready]));
        assert!(Ready.satisfies(&[Ready, Exit]));
        assert!(!Ready.satisfies(&[Idle]));
        assert!(!Working.satisfies(&MemberState::SETTLED));
        assert!(Exit.satisfies(&MemberState::SETTLED));
    }

    #[test]
    fn outcomes_reply_is_a_response() {
        let outcome = MemberOutcome {
            member: "m-1".into(),
            task: "feat".into(),
            label: "feat".into(),
            state: MemberState::Exit,
            provider: Some("claude".into()),
            session_id: None,
            exit_code: Some(0),
            pending: None,
            error: None,
            response: Some(AgentResponse {
                text: "done".into(),
                at: 7,
            }),
            background: None,
        };
        let resp = Response::Outcomes {
            members: vec![outcome.clone()],
            timed_out: false,
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("timed_out"), "{json}");
        assert!(!json.contains("session_id"), "{json}");
        assert!(!json.contains("background"), "{json}");
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Outcomes { members, timed_out }) => {
                assert_eq!(members, [outcome]);
                assert!(!timed_out);
            }
            other => panic!("wrong message: {other:?}"),
        }
        let json = serde_json::to_string(&Response::Outcomes {
            members: vec![],
            timed_out: true,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"outcomes","members":[],"timed_out":true}"#);
    }

    #[test]
    fn work_in_the_background_holds_a_ready_agent() {
        let work = r#"{"busy":true,"work":[{"kind":"wakeup","summary":"check","at":9},{"kind":"shell","summary":"make"}]}"#;
        let background: Background = serde_json::from_str(work).unwrap();
        assert_eq!(serde_json::to_string(&background).unwrap(), work);
        assert_eq!(background.work[0].at, Some(9));

        let json = r#"{"id":"m-1","provider":"claude","dir":"/w","state":"ready","uptime_secs":1,"viewers":0}"#;
        let mut agent: AgentInfo = serde_json::from_str(json).unwrap();
        assert!(!agent.is_busy());
        agent.detail.background = Some(background.clone());
        assert!(agent.is_busy());
        agent.state = AgentState::Question;
        assert!(!agent.is_busy());

        let json = r#"{"member":"m-1","task":"t","label":"t","state":"ready"}"#;
        let mut outcome: MemberOutcome = serde_json::from_str(json).unwrap();
        assert!(outcome.satisfies(&MemberState::SETTLED));
        outcome.background = Some(background);
        assert!(!outcome.satisfies(&MemberState::SETTLED));
        assert!(!outcome.satisfies(&[MemberState::Ready]));
        outcome.background.as_mut().unwrap().busy = false;
        assert!(outcome.satisfies(&[MemberState::Ready]));
        outcome.state = MemberState::Exit;
        assert!(!outcome.is_busy());
    }

    #[test]
    fn create_members_wire_format() {
        let json = serde_json::to_string(&Request::CreateMembers {
            task: "feat".into(),
            members: vec![NewMember {
                repo_root: PathBuf::from("/src/api"),
                branch: "feat".into(),
                dir: PathBuf::from("/wt/api--feat"),
            }],
            source: None,
            join: false,
            env: BTreeMap::new(),
            from: None,
            project: None,
            starts: false,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"create_members","task":"feat","members":[{"repo_root":"/src/api","branch":"feat","dir":"/wt/api--feat"}],"join":false}"#
        );
        let req: Request = serde_json::from_str(
            r#"{"type":"create_members","task":"feat","members":[],"source":"dev","join":true,"env":{"PATH":"/bin"}}"#,
        )
        .unwrap();
        match req {
            Request::CreateMembers {
                source, join, env, ..
            } => {
                assert_eq!(source.as_deref(), Some("dev"));
                assert!(join);
                assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn brief_wire_format() {
        let json = serde_json::to_string(&Request::SetBrief {
            task: "feat".into(),
            brief: Some("CS-12".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"set_brief","task":"feat","brief":"CS-12"}"#
        );
        let req: Request = serde_json::from_str(r#"{"type":"set_brief","task":"feat"}"#).unwrap();
        assert!(matches!(req, Request::SetBrief { brief: None, .. }));

        let local = TaskBrief {
            reference: None,
            dir: PathBuf::from("/data/tasks/feat"),
        };
        let json = serde_json::to_string(&Response::Brief {
            task: "feat".into(),
            brief: local.clone(),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"brief","task":"feat","brief":{"dir":"/data/tasks/feat"}}"#
        );
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Brief { brief, .. }) => assert_eq!(brief, local),
            other => panic!("wrong message: {other:?}"),
        }
        assert_eq!(local.location(), "/data/tasks/feat/brief.md");
        assert_eq!(local.scratch(), PathBuf::from("/data/tasks/feat/scratch"));
        let linked = TaskBrief {
            reference: Some("https://tickets/CS-12".into()),
            ..local
        };
        assert_eq!(linked.file(), None);
        assert_eq!(linked.location(), "https://tickets/CS-12");
    }

    #[test]
    fn merge_and_split_wire_format() {
        let json = serde_json::to_string(&Request::MergeTasks {
            into: "feat".into(),
            from: vec!["ui".into()],
            name: None,
            by: None,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"merge_tasks","into":"feat","from":["ui"]}"#
        );
        let json = serde_json::to_string(&Request::MergeTasks {
            into: "feat".into(),
            from: vec!["ui".into()],
            name: Some("all".into()),
            by: None,
        });
        assert_eq!(
            json.unwrap(),
            r#"{"type":"merge_tasks","into":"feat","from":["ui"],"name":"all"}"#
        );
        let json = serde_json::to_string(&Request::SplitMember {
            member: "feat/web".into(),
            name: None,
            by: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"split_member","member":"feat/web"}"#);
        let reply: Response = serde_json::from_str(
            r#"{"type":"moved","tasks":[],"moved":["m-1"],"previous":{"m-1":"ui"}}"#,
        )
        .unwrap();
        match reply {
            Response::Moved {
                moved,
                previous,
                notified,
                ..
            } => {
                assert_eq!(moved, ["m-1"]);
                assert_eq!(previous["m-1"], "ui");
                assert!(notified.is_empty());
            }
            _ => panic!("wrong variant"),
        }
    }

    fn sample_chat() -> ChatInfo {
        ChatInfo {
            id: "c-0000abcd".into(),
            name: None,
            repo: "api".into(),
            dir: PathBuf::from("/src/api"),
            provider: "claude".into(),
            created_at: 100,
            keep: false,
            session: None,
            last_turn_at: None,
            closes_at: None,
            run_count: 0,
            title: None,
            last_prompt: None,
            snooze: None,
            project: None,
        }
    }

    #[test]
    fn chat_info_omits_unset_fields_and_labels_by_name_then_title_then_id() {
        let chat = sample_chat();
        assert_eq!(
            serde_json::to_string(&chat).unwrap(),
            r#"{"id":"c-0000abcd","repo":"api","dir":"/src/api","provider":"claude","created_at":100,"run_count":0}"#
        );
        assert_eq!(chat.label(), "c-0000abcd");
        let named = ChatInfo {
            name: Some("debug".into()),
            keep: true,
            ..chat.clone()
        };
        assert_eq!(named.label(), "debug");
        let back: ChatInfo = serde_json::from_str(&serde_json::to_string(&named).unwrap()).unwrap();
        assert_eq!(back, named);
        let closing = ChatInfo {
            last_turn_at: Some(200),
            closes_at: Some(200 + 3 * 86_400),
            ..chat
        };
        let json = serde_json::to_string(&closing).unwrap();
        assert!(json.contains(r#""closes_at":259400"#), "{json}");
        assert_eq!(serde_json::from_str::<ChatInfo>(&json).unwrap(), closing);
        // Claude's title comes between the name and the id.
        let titled = ChatInfo {
            title: Some("Fix the pool leak".into()),
            last_prompt: Some("and fix it".into()),
            ..sample_chat()
        };
        assert_eq!(titled.label(), "Fix the pool leak");
        let json = serde_json::to_string(&titled).unwrap();
        assert!(
            json.ends_with(r#""title":"Fix the pool leak","last_prompt":"and fix it"}"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<ChatInfo>(&json).unwrap(), titled);
        assert_eq!(
            ChatInfo {
                name: Some("leak".into()),
                ..titled
            }
            .label(),
            "leak"
        );
    }

    #[test]
    fn chat_history_wire_format() {
        let json = serde_json::to_string(&Request::ChatHistory {
            provider: None,
            dir: PathBuf::from("/src/api"),
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"chat_history","dir":"/src/api"}"#);
        let sessions = Response::Sessions {
            sessions: vec![
                SessionInfo {
                    id: "s-2".into(),
                    title: Some("Deploy".into()),
                    last_prompt: Some("go".into()),
                    modified_at: 200,
                },
                SessionInfo {
                    id: "s-1".into(),
                    title: None,
                    last_prompt: None,
                    modified_at: 100,
                },
            ],
        };
        let json = serde_json::to_string(&sessions).unwrap();
        assert_eq!(
            json,
            r#"{"type":"sessions","sessions":[{"id":"s-2","title":"Deploy","last_prompt":"go","modified_at":200},{"id":"s-1","modified_at":100}]}"#
        );
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::Response(Response::Sessions { sessions: back }) => {
                assert_eq!(back.len(), 2);
                assert_eq!(back[0].title.as_deref(), Some("Deploy"));
            }
            other => panic!("{json} decoded as {other:?}"),
        }
    }

    #[test]
    fn chat_requests_wire_format() {
        let json = serde_json::to_string(&Request::CreateChat {
            provider: None,
            dir: PathBuf::from("/src/api"),
            name: None,
            session: Some("s-1".into()),
            project: None,
            from: None,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"create_chat","dir":"/src/api","session":"s-1"}"#
        );
        let json = serde_json::to_string(&Request::RenameChat {
            chat: "c-0000abcd".into(),
            name: Some("debug".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"rename_chat","chat":"c-0000abcd","name":"debug"}"#
        );
        let json = serde_json::to_string(&Request::KeepChat {
            chat: "debug".into(),
            keep: true,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"keep_chat","chat":"debug","keep":true}"#);
        for (request, json) in [
            (Request::ListChats, r#"{"type":"list_chats"}"#),
            (
                Request::GetChat { chat: "x".into() },
                r#"{"type":"get_chat","chat":"x"}"#,
            ),
            (
                Request::CloseChat {
                    chat: "x".into(),
                    from: None,
                },
                r#"{"type":"close_chat","chat":"x"}"#,
            ),
            (
                Request::ResolveTarget {
                    target: "debug".into(),
                    from: None,
                },
                r#"{"type":"resolve_target","target":"debug"}"#,
            ),
            (
                Request::ResolveTarget {
                    target: "api".into(),
                    from: Some("m-1".into()),
                },
                r#"{"type":"resolve_target","target":"api","from":"m-1"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), json);
        }
    }

    /// `ServerMessage` is untagged and tries `Response` first: chat events
    /// must not decode as a response, nor chat responses as events.
    #[test]
    fn chat_events_and_responses_are_told_apart() {
        for event in [
            Event::ChatCreated {
                chat: sample_chat(),
            },
            Event::ChatUpdated {
                chat: sample_chat(),
            },
            Event::ChatClosed {
                id: "c-0000abcd".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Event(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
        for resp in [
            Response::Chats {
                chats: vec![sample_chat()],
            },
            Response::Chat {
                chat: Box::new(sample_chat()),
                runs: Vec::new(),
            },
        ] {
            let json = serde_json::to_string(&resp).unwrap();
            assert!(
                matches!(
                    serde_json::from_str::<ServerMessage>(&json).unwrap(),
                    ServerMessage::Response(_)
                ),
                "{json}"
            );
        }
    }

    fn sample_shell() -> ShellInfo {
        ShellInfo {
            id: "sh-0000abcd".into(),
            member: Some("m-1".into()),
            name: None,
            dir: PathBuf::from("/w/api--fix"),
            repo: Some("api".into()),
            number: 3,
            pid: 42,
            opened_at: 100,
            viewers: 0,
            command: None,
            cwd: None,
            last_output_at: 0,
            project: None,
        }
    }

    #[test]
    fn shell_wire_format() {
        let shell = sample_shell();
        assert_eq!(shell.label(), "Shell #3");
        let json = serde_json::to_string(&shell).unwrap();
        assert_eq!(
            json,
            r#"{"id":"sh-0000abcd","member":"m-1","dir":"/w/api--fix","repo":"api","number":3,"pid":42,"opened_at":100,"viewers":0,"last_output_at":0}"#
        );
        assert_eq!(serde_json::from_str::<ShellInfo>(&json).unwrap(), shell);
        // On a main checkout: no member.
        let checkout = ShellInfo {
            member: None,
            ..sample_shell()
        };
        let json = serde_json::to_string(&checkout).unwrap();
        assert!(!json.contains("member"), "{json}");
        assert_eq!(serde_json::from_str::<ShellInfo>(&json).unwrap(), checkout);
        // Named, in a directory no repository has.
        let home = ShellInfo {
            member: None,
            name: Some("logs".into()),
            repo: None,
            ..sample_shell()
        };
        assert_eq!(home.label(), "logs");
        let json = serde_json::to_string(&home).unwrap();
        assert_eq!(
            json,
            r#"{"id":"sh-0000abcd","name":"logs","dir":"/w/api--fix","number":3,"pid":42,"opened_at":100,"viewers":0,"last_output_at":0}"#
        );
        assert_eq!(serde_json::from_str::<ShellInfo>(&json).unwrap(), home);
        // What it is doing.
        let busy = ShellInfo {
            command: Some("cargo test".into()),
            cwd: Some(PathBuf::from("/w/api--fix/src")),
            ..sample_shell()
        };
        let json = serde_json::to_string(&busy).unwrap();
        assert!(
            json.ends_with(
                r#""viewers":0,"command":"cargo test","cwd":"/w/api--fix/src","last_output_at":0}"#
            ),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<ShellInfo>(&json).unwrap(), busy);

        for (request, json) in [
            (
                Request::OpenShell {
                    on: ShellPlace::Member("fix/api".into()),
                    env: AgentEnv::default(),
                    wrapper: Vec::new(),
                    project: None,
                    from: None,
                },
                r#"{"type":"open_shell","on":{"member":"fix/api"}}"#,
            ),
            (
                Request::OpenShell {
                    on: ShellPlace::Checkout(PathBuf::from("/src/api")),
                    env: AgentEnv(BTreeMap::from([("SHELL".into(), "zsh".into())])),
                    wrapper: vec!["direnv".into(), "exec".into(), ".".into()],
                    project: None,
                    from: None,
                },
                r#"{"type":"open_shell","on":{"checkout":"/src/api"},"env":{"SHELL":"zsh"},"wrapper":["direnv","exec","."]}"#,
            ),
            (
                Request::OpenShell {
                    on: ShellPlace::Dir(PathBuf::from("/home/u")),
                    env: AgentEnv::default(),
                    wrapper: Vec::new(),
                    project: None,
                    from: None,
                },
                r#"{"type":"open_shell","on":{"dir":"/home/u"}}"#,
            ),
            (Request::ListShells, r#"{"type":"list_shells"}"#),
            (
                Request::RenameShell {
                    id: "sh-0000abcd".into(),
                    name: Some("logs".into()),
                },
                r#"{"type":"rename_shell","id":"sh-0000abcd","name":"logs"}"#,
            ),
            (
                Request::RenameShell {
                    id: "sh-0000abcd".into(),
                    name: None,
                },
                r#"{"type":"rename_shell","id":"sh-0000abcd"}"#,
            ),
            (
                Request::CloseShell {
                    id: "sh-0000abcd".into(),
                },
                r#"{"type":"close_shell","id":"sh-0000abcd"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), json);
            let back: Request = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    /// `ServerMessage` is untagged and tries `Response` first: shell events
    /// must not decode as a response, nor shell responses as events.
    #[test]
    fn shell_events_and_responses_are_told_apart() {
        for event in [
            Event::ShellOpened {
                shell: sample_shell(),
            },
            Event::ShellUpdated {
                shell: sample_shell(),
            },
            Event::ShellClosed {
                id: "sh-0000abcd".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Event(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
        for resp in [
            Response::Shell {
                shell: Box::new(sample_shell()),
            },
            Response::Shells {
                shells: vec![sample_shell()],
            },
        ] {
            let json = serde_json::to_string(&resp).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Response(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
    }

    fn sample_project() -> ProjectInfo {
        ProjectInfo {
            id: "p-0000abcd".into(),
            name: "checkout".into(),
            supervisor: "c-0000abcd".into(),
            created_at: 100,
            snooze: None,
            file: PathBuf::from("/data/projects/p-0000abcd/project.md"),
            max_agents: 4,
            branch: None,
            rules: ProjectRules::default(),
        }
    }

    #[test]
    fn project_requests_round_trip() {
        let name = || "checkout".to_string();
        for (request, json) in [
            (Request::ListProjects, r#"{"type":"list_projects"}"#),
            (
                Request::CreateProject {
                    name: name(),
                    supervisor: Supervisor::Chat("c-0000abcd".into()),
                    from: Some("c-0000abcd".into()),
                },
                r#"{"type":"create_project","name":"checkout","supervisor":{"chat":"c-0000abcd"},"from":"c-0000abcd"}"#,
            ),
            (
                Request::CreateProject {
                    name: name(),
                    supervisor: Supervisor::New {
                        dir: PathBuf::from("/src/api"),
                        provider: Some("pi".into()),
                    },
                    from: None,
                },
                r#"{"type":"create_project","name":"checkout","supervisor":{"new":{"dir":"/src/api","provider":"pi"}}}"#,
            ),
            (
                Request::ChangeProject {
                    project: name(),
                    changes: vec![
                        ProjectChange::Name("shop".into()),
                        ProjectChange::Supervisor("c-0000beef".into()),
                    ],
                    from: None,
                },
                r#"{"type":"change_project","project":"checkout","changes":[{"name":"shop"},{"supervisor":"c-0000beef"}]}"#,
            ),
            (
                Request::ChangeProject {
                    project: name(),
                    changes: vec![
                        ProjectChange::Branch(Some("goal".into())),
                        ProjectChange::Branch(None),
                        ProjectChange::Rules {
                            rules: vec!["Bash(gh pr create *)".into()],
                            supervisor: false,
                            off: true,
                        },
                    ],
                    from: None,
                },
                r#"{"type":"change_project","project":"checkout","changes":[{"branch":"goal"},{"branch":null},{"rules":{"rules":["Bash(gh pr create *)"],"off":true}}]}"#,
            ),
            (
                Request::PlaceInProject {
                    project: Some(name()),
                    entries: vec!["form".into(), "sh-0000abcd".into()],
                    from: None,
                },
                r#"{"type":"place_in_project","project":"checkout","entries":["form","sh-0000abcd"]}"#,
            ),
            (
                Request::PlaceInProject {
                    project: None,
                    entries: vec!["form".into()],
                    from: None,
                },
                r#"{"type":"place_in_project","entries":["form"]}"#,
            ),
            (
                Request::CloseProject {
                    project: "p-0000abcd".into(),
                    from: None,
                },
                r#"{"type":"close_project","project":"p-0000abcd"}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&request).unwrap(), json);
            let back: Request = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&back).unwrap(), json);
        }
    }

    #[test]
    fn project_events_and_responses_are_told_apart() {
        let project = sample_project;
        for event in [
            Event::ProjectCreated { project: project() },
            Event::ProjectUpdated { project: project() },
            Event::ProjectClosed {
                id: "p-0000abcd".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Event(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
        for resp in [
            Response::Projects {
                projects: vec![project()],
            },
            Response::Project {
                project: Box::new(project()),
                kept: None,
            },
            Response::Project {
                project: Box::new(project()),
                kept: Some(PathBuf::from(
                    "/data/projects/.dropped/checkout-2026-12-30/project.md",
                )),
            },
            Response::Placed {
                project: Some(Box::new(project())),
                moved: vec![Placed {
                    label: "form".into(),
                    was: Some("shop".into()),
                }],
            },
            Response::Placed {
                project: None,
                moved: Vec::new(),
            },
        ] {
            let json = serde_json::to_string(&resp).unwrap();
            match serde_json::from_str::<ServerMessage>(&json).unwrap() {
                ServerMessage::Response(back) => {
                    assert_eq!(serde_json::to_string(&back).unwrap(), json)
                }
                other => panic!("{json} decoded as {other:?}"),
            }
        }
        // In no project: no `project` key on the wire.
        let shell = serde_json::to_string(&sample_shell()).unwrap();
        assert!(!shell.contains("project"), "{shell}");
    }
}
