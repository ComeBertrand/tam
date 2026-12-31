use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use tam_proto::{
    AgentInfo, AgentState, ChatInfo, MessageInfo, ProjectInfo, RunInfo, SessionInfo, ShellInfo,
    ShellPlace, Snooze, TaskInfo,
};

use crate::chat::Chat;
use crate::client::Listed;
use crate::config::{CustomCommand, ScrollMode};
use crate::task::{Member, Task, TaskStatus};

use ratatui::layout::Rect;
use tam_worktree::approval::Pending;

use super::answer::AnswerDialog;
use super::branch::{self, BranchState, Observation};
use super::editor::{self, Editor};
use super::fuzzy::fuzzy;
use super::input::TextInput;
use super::keys::LeaveKey;
use super::moves::MoveDialog;
use super::peek::Peek;
use super::projects::{Left, NameProject, ProjectPicker};
use super::seen::Looking;
use super::snooze::SnoozeDialog;

pub enum Mode {
    Normal,
    PickRepo(PickerState, Purpose),
    /// The task's name, for worktrees in these repositories (main
    /// checkouts). The name of an existing task adds them to it.
    NewTaskEnterName {
        repo_dirs: Vec<PathBuf>,
        name: TextInput,
    },
    /// A path typed: a repository's, or for a new shell any directory's.
    SpawnEnterPath(TextInput, Purpose),
    /// What a new chat starts from: a new session, or one of its
    /// repository's.
    PickSession(SessionPicker),
    /// Until when to snooze the selected task, chat or project.
    Snooze(SnoozeDialog),
    /// Which project the marked entries, or else the selected one, go to.
    PickProject(ProjectPicker),
    /// The name of a new project, or another one for a project.
    NameProject(NameProject),
    ConfirmCloseProject {
        id: String,
        name: String,
    },
    /// Merge the marked tasks into the selected one, or split the focused
    /// member off its task, under this name.
    Move(MoveDialog),
    ConfirmDropTask {
        name: String,
        /// The focused member, when the task has others: it can be dropped
        /// alone.
        member: Option<MemberChoice>,
    },
    /// The daemon refused the drop: `report` tells why (work it would lose).
    ConfirmForceDrop {
        /// What is dropped, as shown: the task name or a member label.
        name: String,
        /// What `DropTask` names: the task, or the member's id.
        target: String,
        delete_branch: bool,
        report: Vec<String>,
    },
    /// A message too long for the status line (e.g. a failed drop); any key
    /// closes it.
    Notice {
        title: String,
        lines: Vec<String>,
    },
    /// Asks to approve the `.tam.toml` commands new worktrees would run
    /// (`tam_worktree::approval`); nothing is created before.
    ConfirmCommands(CommandsDialog),
    /// A task with a worktree gone or unusable (`lines` say what): recreate
    /// the worktrees that can be (`repairable`), or drop the task. Deleting
    /// branches is offered only when some worktree is `in_place`: a drop keeps
    /// the branch of a gone one.
    ConfirmRepairOrDrop {
        name: String,
        lines: Vec<String>,
        repairable: bool,
        in_place: bool,
        /// The focused member, when the task has others: it can be dropped
        /// alone.
        member: Option<MemberChoice>,
    },
    /// The keys, custom commands included; any key closes it.
    Help,
    /// The request a member's agent waits on, to answer.
    Answer(AnswerDialog),
    /// The pane has the keyboard: what is typed goes to this agent, until
    /// the leave key (ctrl-] by default, see `keys::LeaveKey`). The dashboard is drawn as in `Normal`.
    Terminal {
        agent: String,
    },
    /// The pane scrolls through this agent's screen and history: `j`/`k`
    /// move it a line, until the leave key (back to the live screen). Keys go
    /// neither to the agent nor to the list. Drawn as in `Normal`.
    Scroll {
        agent: String,
    },
    /// A copy of this agent's text is open in nvim, in the pane (`[tui]
    /// scroll_mode = "nvim"`, see `editor`): every key but the leave key is
    /// nvim's, until nvim exits or the leave key hangs it up. `App::editor`
    /// is the editor while in this mode only.
    Editor {
        agent: String,
    },
    /// Asks to close a chat.
    ConfirmCloseChat {
        id: String,
        label: String,
    },
    /// Asks to close a shell (`label`: `Shell #3 of <where it runs>`).
    ConfirmCloseShell {
        id: String,
        label: String,
    },
    /// A chat's name; empty: its session's title (`title`) again.
    RenameChat {
        id: String,
        label: String,
        title: Option<String>,
        name: TextInput,
    },
    /// A shell's name (`label`: `Shell #3 of fix-api`); empty: its number
    /// (`number`) again.
    RenameShell {
        id: String,
        label: String,
        number: u32,
        name: TextInput,
    },
}

impl Mode {
    /// The agent whose pane has the keyboard: typed into, scrolled, or
    /// read in nvim.
    pub fn pane_agent(&self) -> Option<&str> {
        match self {
            Mode::Terminal { agent } | Mode::Scroll { agent } | Mode::Editor { agent } => {
                Some(agent)
            }
            _ => None,
        }
    }
}

/// Commands to approve, and what waits for it.
#[derive(Debug, Clone)]
pub struct CommandsDialog {
    pub pending: Vec<Pending>,
    pub then: Approved,
    /// Whether the last draw showed all of them (`None`: not drawn yet).
    /// What was not shown cannot be approved.
    pub shown: Option<bool>,
}

/// What is done once the commands are approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approved {
    /// `Action::DoNewTask`.
    NewTask { name: String, dirs: Vec<PathBuf> },
    /// `Action::RepairTask`.
    Repair { name: String },
}

/// What the repository picker picks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purpose {
    /// A new task: one repository or several (tab).
    Task,
    /// A new chat: one repository.
    Chat,
    /// A new shell: where the selection is (the first item, see
    /// [`PickerState::here`]), home, a repository or worktree, any
    /// directory.
    Shell,
    /// The chat that supervises a new project: one repository. These entries
    /// go in the project.
    Project(Vec<Pick>),
}

/// The id of the session list's first item: a new session.
pub const NEW_SESSION: &str = "__new__";

/// What a new chat in the repository whose main checkout is `dir` starts
/// from: a new session (the first item), or one of `sessions` (the
/// repository's, newest first, those a chat holds left out: the daemon's
/// `ChatHistory`), picked with the picker's filter.
pub struct SessionPicker {
    pub dir: PathBuf,
    pub sessions: Vec<SessionInfo>,
    /// Its items' ids: [`NEW_SESSION`], then the sessions' ids; their
    /// display (what the filter matches) is the title, then the last
    /// prompt (see [`SessionPicker::TITLE_GAP`]).
    pub picker: PickerState,
}

impl SessionPicker {
    /// Between a session's title and its last prompt in an item's display.
    pub const TITLE_GAP: &str = "  ";

    pub fn new(dir: PathBuf, mut sessions: Vec<SessionInfo>) -> Self {
        // pi's title is the first prompt: a session of one prompt says it
        // once, in the display and as drawn (`ui::render_session_popup`).
        for session in &mut sessions {
            if session.last_prompt.is_some() && session.last_prompt == session.title {
                session.last_prompt = None;
            }
        }
        let repo = dir.file_name().map_or_else(
            || dir.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let mut items = vec![PickerItem {
            display: "+ new chat".into(),
            id: NEW_SESSION.into(),
        }];
        items.extend(sessions.iter().map(|s| PickerItem {
            display: match (&s.title, &s.last_prompt) {
                (Some(title), Some(prompt)) => format!("{title}{}{prompt}", Self::TITLE_GAP),
                (Some(text), None) | (None, Some(text)) => text.clone(),
                (None, None) => s.id.clone(),
            },
            id: s.id.clone(),
        }));
        Self {
            picker: PickerState::new(format!("New chat in {repo}"), items),
            dir,
            sessions,
        }
    }
}

/// How the task list is ordered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// Under a header row per repository (the set of them for a task in
    /// several), the most urgent first in each.
    #[default]
    Repo,
    /// The most urgent first, all repositories together.
    Attention,
}

/// A row of the task list.
#[derive(Debug, Clone, Copy)]
pub enum Row<'a> {
    /// The header of the projects' section.
    Projects,
    /// A project, on one row whatever is in it. Selected like a task.
    Project(&'a ProjectInfo, TaskStatus),
    /// In an open project, the header above the chat that supervises it.
    Supervisor,
    /// The header of the chats' section.
    Chats,
    /// A chat. Selected like a task.
    Chat(&'a Chat),
    /// The repositories of the tasks below it.
    Group(&'a Task),
    /// A task: the row of its only member, or the head of its members'
    /// rows. Selected, as chats and shells are.
    Task(&'a Task),
    /// A member of a task with several, below the task's row.
    Member {
        task: &'a Task,
        member: &'a Member,
        last: bool,
    },
    /// The header of the section of the shells on main checkouts.
    Shells,
    /// A shell: a row of that section (`tree` `None`), or a row on a branch
    /// below its task or member, for a shell in a worktree. Selected like a
    /// task.
    Shell {
        shell: &'a ShellInfo,
        tree: Option<Branch>,
    },
    /// The head of the snoozed entries' section, the last one: how many,
    /// when the next wakes, and whether their rows follow. Selected like a
    /// task.
    Snoozed {
        count: usize,
        next: Option<u64>,
        open: bool,
    },
}

/// Where the row of a shell in a worktree hangs below its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Branch {
    /// The last of its member's shells.
    pub last: bool,
    /// Below a member's row, in a task with several: whether that member is
    /// the task's last (the task's branch goes no further). `None`: below
    /// the task's own row.
    pub member_last: Option<bool>,
}

/// What the list shows and the selection lands on: a project, a chat, a
/// task or a shell, or the head of the snoozed ones (see [`Row::Snoozed`]).
#[derive(Debug, Clone, Copy)]
pub enum Entry<'a> {
    /// With the status of what is in it (`project::status`).
    Project(&'a ProjectInfo, TaskStatus),
    Chat(&'a Chat),
    Task(&'a Task),
    Shell(&'a ShellInfo),
    Snoozed {
        count: usize,
        next: Option<u64>,
    },
}

impl Entry<'_> {
    /// Which entry it is, to find it again (a task by name, any other by id:
    /// never by label, which changes).
    pub fn pick(&self) -> Pick {
        match self {
            Entry::Project(project, _) => Pick::Project(project.id.clone()),
            Entry::Chat(chat) => Pick::Chat(chat.info.id.clone()),
            Entry::Task(task) => Pick::Task(task.name.clone()),
            Entry::Shell(shell) => Pick::Shell(shell.id.clone()),
            Entry::Snoozed { .. } => Pick::Snoozed,
        }
    }

    /// How to name it to the user.
    pub fn label(&self) -> String {
        match self {
            Entry::Project(project, _) => project.name.clone(),
            Entry::Chat(chat) => chat.info.label(),
            Entry::Task(task) => task.name.clone(),
            Entry::Shell(shell) => shell.label(),
            Entry::Snoozed { .. } => "snoozed".into(),
        }
    }

    /// A project's, task's or chat's snooze (`None`: awake; a shell has none,
    /// its task may).
    pub fn snooze(&self) -> Option<Snooze> {
        match self {
            Entry::Project(project, _) => project.snooze.as_deref().copied(),
            Entry::Chat(chat) => chat.info.snooze.as_deref().copied(),
            Entry::Task(task) => task.snooze,
            Entry::Shell(_) | Entry::Snoozed { .. } => None,
        }
    }

    /// Its status, to sort it by. `Idle` for a shell and the snoozed ones'
    /// head, which have none and are never sorted (see
    /// [`App::visible_entries`]).
    pub(super) fn status(&self) -> TaskStatus {
        match self {
            Entry::Project(_, status) => *status,
            Entry::Chat(chat) => chat.status(),
            Entry::Task(task) => task.status(),
            Entry::Shell(_) | Entry::Snoozed { .. } => TaskStatus::Idle,
        }
    }
}

/// An entry of the list, to find it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// A project, by id.
    Project(String),
    /// A chat, by id.
    Chat(String),
    /// A task, by name.
    Task(String),
    /// A shell, by id.
    Shell(String),
    /// The head of the snoozed ones.
    Snoozed,
}

impl Pick {
    /// What names it to the daemon: a task's name, any other's id. `None` for
    /// the snoozed ones' head.
    pub fn target(&self) -> Option<&str> {
        match self {
            Pick::Project(name) | Pick::Chat(name) | Pick::Task(name) | Pick::Shell(name) => {
                Some(name)
            }
            Pick::Snoozed => None,
        }
    }
}

/// What member actions (enter, attach, stop, answer, custom commands) apply
/// to, the one the pane shows: a member of the selected task, the selected
/// chat, or the selected shell.
#[derive(Debug, Clone, Copy)]
pub enum Focused<'a> {
    Member(&'a Task, &'a Member),
    Chat(&'a Chat),
    /// A shell, and the member whose worktree it runs in (`None` on a main
    /// checkout or another directory).
    Shell(&'a ShellInfo, Option<(&'a Task, &'a Member)>),
}

impl<'a> Focused<'a> {
    /// Its agent's id (a member's or chat's id), or the shell's id.
    pub fn id(&self) -> &'a str {
        match self {
            Focused::Member(_, member) => member.id(),
            Focused::Chat(chat) => &chat.info.id,
            Focused::Shell(shell, _) => &shell.id,
        }
    }

    /// How to name it to the user: a shell with where it runs (`Shell #3 ·
    /// fix-api`).
    pub fn label(&self) -> String {
        match self {
            Focused::Member(task, member) => task.member_label(member),
            Focused::Chat(chat) => chat.info.label(),
            Focused::Shell(shell, member) => {
                format!("{} · {}", shell.label(), shell_place(shell, *member))
            }
        }
    }

    /// Its running agent (a shell has none).
    pub fn agent(&self) -> Option<&'a AgentInfo> {
        match self {
            Focused::Member(_, member) => member.agent_info.as_ref(),
            Focused::Chat(chat) => chat.agent.as_ref(),
            Focused::Shell(..) => None,
        }
    }

    /// The terminal the pane shows, which `enter`, `f` and `v` act on, by
    /// id: its running agent's, or the shell.
    pub fn terminal(&self) -> Option<&'a str> {
        match self {
            Focused::Shell(shell, _) => Some(&shell.id),
            _ => self.agent().map(|agent| agent.id.as_str()),
        }
    }

    pub fn chat(&self) -> Option<&'a Chat> {
        match self {
            Focused::Chat(chat) => Some(chat),
            Focused::Member(..) | Focused::Shell(..) => None,
        }
    }

    /// What its custom commands' `{task}`, `{id}`, `{dir}` and
    /// `{provider}` stand for: its task's name, its id, its worktree and
    /// its agent's provider; a chat's label, id and main checkout. A shell
    /// in a worktree gives its member's; another its name, its id and its
    /// directory.
    pub fn command_values(&self) -> (String, &'a str, &'a std::path::Path, String) {
        let provider = |agent: Option<&AgentInfo>| agent.map(|a| a.provider.clone());
        match *self {
            Focused::Member(task, member) => (
                task.name.clone(),
                member.id(),
                member.info.dir.as_path(),
                provider(member.agent_info.as_ref()).unwrap_or_default(),
            ),
            Focused::Chat(chat) => (
                chat.info.label(),
                &chat.info.id,
                chat.info.dir.as_path(),
                // Its own agent, running or not.
                chat.info.provider.clone(),
            ),
            Focused::Shell(_, Some((task, member))) => {
                Focused::Member(task, member).command_values()
            }
            Focused::Shell(shell, None) => {
                (shell.label(), &shell.id, shell.dir.as_path(), String::new())
            }
        }
    }
}

/// Where a shell runs, as the user knows it: its member's label (the task's
/// name, or `<task>/<member>`), else its repository, else its directory
/// (`shell::place`).
pub fn shell_place(shell: &ShellInfo, member: Option<(&Task, &Member)>) -> String {
    crate::shell::place(
        shell,
        member.map(|(task, member)| task.member_label(member)),
    )
}

/// A member a drop dialog offers to drop alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberChoice {
    pub id: String,
    /// How to name it (`<task>/<member>`).
    pub label: String,
}

/// The member of the selected task that the detail pane shows and member
/// actions (attach, stop, run) apply to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Focus {
    pub task: String,
    pub member: String,
}

/// What the detail pane shows of the selected task or chat beyond the
/// list, fetched when it is selected.
#[derive(Debug)]
pub struct TaskDetail {
    pub of: Pick,
    /// The task's (or chat's) agent runs, oldest first.
    pub runs: Vec<RunInfo>,
    /// Messages to or from its members (or the chat), oldest first.
    pub messages: Vec<MessageInfo>,
    /// To fetch again (e.g. a run started or ended).
    pub stale: bool,
}

impl TaskDetail {
    /// Of this task or chat, with no runs or messages.
    pub fn of(of: Pick) -> Self {
        Self {
            of,
            runs: Vec::new(),
            messages: Vec::new(),
            stale: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PickerItem {
    pub display: String,
    pub id: String,
}

/// The id of the item that stands for [`PickerState::here`].
pub const HERE: &str = "__here__";

pub struct PickerState {
    pub title: String,
    pub items: Vec<PickerItem>,
    pub filter: TextInput,
    /// The filter holds text the dashboard put there, untouched yet (see
    /// [`PickerState::prefill`]): typing replaces it, backspace clears it.
    pub prefilled: bool,
    /// What the item [`HERE`] stands for: for a new shell, where the selection
    /// was; for a new project's chat, the repository of the first entry that
    /// goes in the project.
    pub here: Option<ShellPlace>,
    /// Index in the filtered items.
    pub selected: usize,
    /// Ids of the items picked with tab, in the order picked.
    pub marked: Vec<String>,
    /// More items are on their way (repositories being discovered).
    pub loading: bool,
    /// The first item on screen (kept between draws).
    pub offset: usize,
}

impl PickerState {
    pub fn new(title: impl Into<String>, items: Vec<PickerItem>) -> Self {
        Self {
            title: title.into(),
            items,
            filter: TextInput::default(),
            prefilled: false,
            here: None,
            selected: 0,
            marked: Vec::new(),
            loading: false,
            offset: 0,
        }
    }

    /// Replace the items, keeping the highlighted one (by id) when it is
    /// still there, and the filter and picks.
    pub fn set_items(&mut self, items: Vec<PickerItem>) {
        let selected = self.selected_item().map(|item| item.id.clone());
        self.items = items;
        self.selected = selected
            .and_then(|id| self.filtered_items().iter().position(|item| item.id == id))
            .unwrap_or(0);
    }

    /// Put `text` in the filter, as if typed but untouched: the first
    /// character typed (or pasted) replaces it, backspace or `delete`
    /// clears it; a key that moves the cursor keeps it, to edit.
    pub fn prefill(&mut self, text: &str) {
        self.filter = TextInput::from(text);
        self.prefilled = !text.is_empty();
        self.selected = 0;
    }

    /// Apply an editing key to the filter: `false` when it is not one.
    pub fn edit(&mut self, key: KeyEvent) -> bool {
        let before = self.filter.value().to_string();
        if std::mem::take(&mut self.prefilled) {
            let plain = !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
            match key.code {
                KeyCode::Backspace | KeyCode::Delete => {
                    self.filter.clear();
                    self.selected = 0;
                    return true;
                }
                KeyCode::Char(_) if plain => self.filter.clear(),
                _ => {}
            }
        }
        if !self.filter.handle(key) {
            return false;
        }
        if self.filter.value() != before {
            self.selected = 0;
        }
        true
    }

    /// Pick the highlighted item (or unpick it), then move down. Items whose
    /// id starts with `__` other than `__cwd__` are actions: not picked.
    pub fn toggle_mark(&mut self) {
        let Some(id) = self.selected_item().map(|item| item.id.clone()) else {
            return;
        };
        if id.starts_with("__") && id != "__cwd__" {
            return;
        }
        match self.marked.iter().position(|m| *m == id) {
            Some(pos) => {
                self.marked.remove(pos);
            }
            None => self.marked.push(id),
        }
        self.select_next();
    }

    /// The items the filter matches, the best matches first (in their
    /// order when they match as well), with the characters matched; the
    /// item [`HERE`] first whenever it matches.
    pub fn filtered(&self) -> Vec<(&PickerItem, Vec<usize>)> {
        if self.filter.is_empty() {
            return self.items.iter().map(|item| (item, Vec::new())).collect();
        }
        let mut matched: Vec<(&PickerItem, i32, Vec<usize>)> = self
            .items
            .iter()
            .filter_map(|item| {
                fuzzy(self.filter.value(), &item.display).map(|m| (item, m.score, m.positions))
            })
            .collect();
        // Stable: equal scores keep the items' order.
        matched.sort_by_key(|(item, score, _)| (item.id != HERE, std::cmp::Reverse(*score)));
        matched
            .into_iter()
            .map(|(item, _, positions)| (item, positions))
            .collect()
    }

    pub fn filtered_items(&self) -> Vec<&PickerItem> {
        self.filtered().into_iter().map(|(item, _)| item).collect()
    }

    pub fn selected_item(&self) -> Option<&PickerItem> {
        let filtered = self.filtered_items();
        filtered.get(self.selected).copied()
    }

    pub fn select_next(&mut self) {
        let count = self.filtered_items().len();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
        }
    }

    pub fn select_prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }
}

/// Where the last draw put what the mouse can act on.
#[derive(Debug, Default)]
pub struct Hits {
    /// The task list's rows (below its column names).
    pub list: Rect,
    /// For each row of `list` from its top: the visible entry it belongs
    /// to (its index), and the member it is about.
    pub rows: Vec<Option<(usize, Option<String>)>>,
    /// The detail pane.
    pub pane: Option<Rect>,
    /// The items of the picker open, or the snooze dialog's choices, and the
    /// index of the first one shown.
    pub picker: Option<(Rect, usize)>,
}

/// How long without a key before the dashboard takes keys again after the
/// pane lost the keyboard (see `App::stop_typing`).
const TYPING_PAUSE: std::time::Duration = std::time::Duration::from_millis(700);

pub struct App {
    /// In creation order.
    pub projects: Vec<ProjectInfo>,
    /// The open project, by id: the list shows what is in it alone. `None`:
    /// the main view, with a row per project and what is in none.
    pub project: Option<String>,
    /// How the views not shown were left (see [`Left`]), by project (`None`:
    /// the main one).
    pub(super) left: HashMap<Option<String>, Left>,
    pub tasks: Vec<Task>,
    /// In creation order.
    pub chats: Vec<Chat>,
    /// In opening order (the daemon's `ListShells`).
    pub shells: Vec<ShellInfo>,
    /// Index in [`App::visible_entries`].
    pub selected: usize,
    pub status: Option<(String, Instant)>,
    pub mode: Mode,
    /// The preview pane, when shown.
    pub peek: Peek,
    /// The running agents' spinner: its frame, `None` for a still mark
    /// (tests).
    pub spin: Option<usize>,
    /// The pane lost the keyboard while one was typing (its agent exited,
    /// say): keys are dropped until typing pauses, so that what was meant
    /// for the agent does not run as the dashboard's own keys.
    pub dropping_keys_until: Option<std::time::Instant>,
    pub filter: TextInput,
    pub filter_active: bool,
    pub commands: Vec<CustomCommand>,
    /// The key that gives the keyboard back (`[tui] leave_key`).
    pub leave: LeaveKey,
    /// What `v` does (`[tui] scroll_mode`).
    pub scroll_mode: ScrollMode,
    /// nvim, open on an agent's text in `Mode::Editor` (see `check_editor`).
    pub editor: Option<Editor>,
    /// See [`App::focused_member`].
    pub focus: Option<Focus>,
    /// What is marked with `space`, in the order it was: `M` merges the tasks,
    /// `P` puts all of it in a project. What goes away loses its mark. Only
    /// what the view has counts (see [`App::marks`]).
    pub marked: Vec<Pick>,
    /// The task a merge or split just made: its name and its members' ids.
    /// Selected once the list has it with those members (see
    /// [`App::await_task`]), unless the user moves the selection first.
    arriving: Option<(String, Vec<String>)>,
    /// A first `g` was pressed: a second one goes to the first task.
    pub pending_g: bool,
    /// The selected task's runs and messages, while the pane is shown.
    pub detail: Option<TaskDetail>,
    /// Git's view of members' worktrees, by member id.
    pub branches: HashMap<String, Observation>,
    pub order: Order,
    /// The list shows the snoozed entries below their section's head (see
    /// [`App::snoozed_shown`]).
    pub snoozed_open: bool,
    /// The first row of the task list on screen (kept between draws, so
    /// the list scrolls only when the selection would leave it).
    pub table_offset: usize,
    /// The repositories found under `$HOME` last time (for the picker, while
    /// they are looked for again).
    pub repos: Option<Vec<PickerItem>>,
    /// Repositories are being looked for.
    pub discovering: bool,
    pub hits: Hits,
    /// The agent of this member or chat was just started for the pane to type into:
    /// the pane keeps the keyboard until it shows up (see
    /// [`App::check_typing`]).
    pub starting: Option<String>,
    /// The agent [`App::next_request`] went to last: again from there, it
    /// goes on to the next one, not back to it.
    pub request_shown: Option<String>,
    /// The tasks whose new worktrees are being set up (`.tam.toml`, off the
    /// UI thread): the header says so.
    pub setting_up: Vec<String>,
    /// `q` said that a set-up is still running: the next one quits.
    pub quit_asked: bool,
    /// A notice that came while the user was doing something else, title and
    /// lines (see [`App::show_notice`]).
    pub notices: Vec<(String, Vec<String>)>,
    /// What the user looks at (see [`App::result_shown`]).
    pub looking: Looking,
}

impl App {
    pub fn new() -> Self {
        Self {
            projects: Vec::new(),
            project: None,
            left: HashMap::new(),
            tasks: Vec::new(),
            chats: Vec::new(),
            shells: Vec::new(),
            selected: 0,
            status: None,
            mode: Mode::Normal,
            peek: Peek::default(),
            spin: None,
            dropping_keys_until: None,
            filter: TextInput::default(),
            filter_active: false,
            commands: Vec::new(),
            leave: LeaveKey::default(),
            scroll_mode: ScrollMode::default(),
            editor: None,
            focus: None,
            marked: Vec::new(),
            arriving: None,
            pending_g: false,
            detail: None,
            branches: HashMap::new(),
            order: Order::default(),
            snoozed_open: false,
            table_offset: 0,
            repos: None,
            discovering: false,
            hits: Hits::default(),
            starting: None,
            request_shown: None,
            setting_up: Vec::new(),
            quit_asked: false,
            notices: Vec::new(),
            looking: Looking::default(),
        }
    }

    /// Show the next notice kept in [`App::notices`], once the list has the
    /// keyboard: never over a dialog, nor taking the pane from who types in
    /// it. It comes unasked: the keys still coming are dropped until typing
    /// pauses, not to close it unread.
    pub fn show_notice(&mut self) {
        if matches!(self.mode, Mode::Normal) && !self.filter_active && !self.notices.is_empty() {
            let (title, lines) = self.notices.remove(0);
            self.mode = Mode::Notice { title, lines };
            self.dropping_keys_until = Some(Instant::now() + TYPING_PAUSE);
        }
    }

    /// Whether `q` quits: while worktrees are being set up, only the second
    /// time (the commands still to run, and their agents' start, go with
    /// the dashboard).
    pub fn may_quit(&mut self) -> bool {
        if self.setting_up.is_empty() || self.quit_asked {
            return true;
        }
        self.quit_asked = true;
        self.set_status(
            format!(
                "Still setting up '{}': its next steps and agents won't start, q again to quit",
                self.setting_up.join("', '")
            ),
            std::time::Duration::from_secs(5),
        );
        false
    }

    /// Replace the task list, preserving selection.
    pub fn set_tasks(&mut self, tasks: Vec<Task>) {
        let prev = self.pick();
        self.tasks = tasks;
        self.sort_tasks();
        self.prune_marks();
        self.reselect(prev);
    }

    /// Replace the chats (in creation order), preserving selection.
    pub fn set_chats(&mut self, chats: Vec<Chat>) {
        let prev = self.pick();
        self.chats = chats;
        self.reselect(prev);
    }

    /// Replace the shells (in opening order), preserving selection.
    pub fn set_shells(&mut self, shells: Vec<ShellInfo>) {
        let prev = self.pick();
        self.shells = shells;
        self.reselect(prev);
    }

    pub(super) fn sort_tasks(&mut self) {
        let looking = &self.looking;
        let place = |t: &Task| {
            let place = looking.place(&Pick::Task(t.name.clone()), t.status());
            (place, t.name.to_lowercase())
        };
        match self.order {
            Order::Repo => self
                .tasks
                .sort_by_cached_key(|t| (repo_group(t).to_lowercase(), place(t))),
            Order::Attention => self.tasks.sort_by_cached_key(place),
        }
    }

    /// Group the list by repository, or show the most urgent first.
    pub fn toggle_order(&mut self) {
        let prev = self.pick();
        self.order = match self.order {
            Order::Repo => Order::Attention,
            Order::Attention => Order::Repo,
        };
        self.sort_tasks();
        self.reselect(prev);
    }

    /// The list's rows: [`App::visible_entries`], in its order, with header
    /// rows when grouped by repository: above each section (the chat that
    /// supervises the open project, the projects, the chats, the shells on main
    /// checkouts) and each repository's tasks, none below the snoozed ones'
    /// head. Below a task with several members, a row per member; below a
    /// member (or a task of one), a row per shell in its worktree.
    pub fn rows(&self) -> Vec<Row<'_>> {
        let mut grouped = self.order == Order::Repo;
        let mut rows = Vec::new();
        // The kind of header above, and its repositories.
        let mut section = None;
        for entry in self.visible_entries() {
            let head = match entry {
                Entry::Project(..) => Row::Projects,
                Entry::Chat(chat) if self.is_supervisor(chat) => Row::Supervisor,
                Entry::Chat(_) => Row::Chats,
                Entry::Task(task) => Row::Group(task),
                // On its task's branch (below).
                Entry::Shell(shell) if shell.member.is_some() => continue,
                Entry::Shell(_) => Row::Shells,
                Entry::Snoozed { count, next } => {
                    let open = self.snoozed_shown();
                    rows.push(Row::Snoozed { count, next, open });
                    grouped = false;
                    continue;
                }
            };
            if grouped {
                let repos = match head {
                    Row::Group(task) => repo_group(task),
                    _ => String::new(),
                };
                let of = Some((std::mem::discriminant(&head), repos));
                if section != of {
                    rows.push(head);
                    section = of;
                }
            }
            match entry {
                Entry::Project(project, status) => rows.push(Row::Project(project, status)),
                Entry::Chat(chat) => rows.push(Row::Chat(chat)),
                Entry::Shell(shell) => rows.push(Row::Shell { shell, tree: None }),
                Entry::Task(task) => self.push_task_rows(&mut rows, task),
                Entry::Snoozed { .. } => {}
            }
        }
        rows
    }

    fn push_task_rows<'a>(&'a self, rows: &mut Vec<Row<'a>>, task: &'a Task) {
        rows.push(Row::Task(task));
        let count = task.members.len();
        let several = count > 1;
        for (i, member) in task.members.iter().enumerate() {
            let last = i + 1 == count;
            if several {
                rows.push(Row::Member { task, member, last });
            }
            let shells = self.member_shells(member.id());
            let n = shells.len();
            rows.extend(shells.into_iter().enumerate().map(|(j, shell)| Row::Shell {
                shell,
                tree: Some(Branch {
                    last: j + 1 == n,
                    member_last: several.then_some(last),
                }),
            }));
        }
    }

    /// What the list shows, in its order. Grouped by repository: the projects
    /// and the chats (in creation order), the shells on main checkouts (in
    /// opening order), then the tasks. Attention first: projects, chats and
    /// tasks in one list, the most urgent first, then those shells, which have
    /// no status to sort by. An open project has what is in it alone, the chat
    /// that supervises it first in either order; grouped, its tasks come before
    /// its other chats and its shells. A shell in a worktree follows its task:
    /// its members' shells, in join order, each one's by number. Last, one
    /// entry for all that is snoozed, followed by them when
    /// [`App::snoozed_shown`].
    pub fn visible_entries(&self) -> Vec<Entry<'_>> {
        let mut heads = self.visible_heads(false);
        if self.order == Order::Attention {
            heads.sort_by_cached_key(|e| {
                let place = self.looking.place(&e.pick(), e.status());
                let first = matches!(e, Entry::Chat(chat) if self.is_supervisor(chat));
                (!first, place, e.label().to_lowercase())
            });
        }
        let mut checkouts = Some(self.visible_checkout_shells());
        let mut entries = Vec::with_capacity(heads.len() + self.shells.len());
        let before_tasks = self.order == Order::Repo && self.project.is_none();
        for head in heads {
            if before_tasks && matches!(head, Entry::Task(_)) {
                entries.extend(checkouts.take().into_iter().flatten().map(Entry::Shell));
            }
            self.push_entry(&mut entries, head);
        }
        entries.extend(checkouts.into_iter().flatten().map(Entry::Shell));
        let snoozed = self.snoozed_entries();
        if !snoozed.is_empty() {
            let next = snoozed.iter().filter_map(|e| e.snooze()?.until).min();
            let count = snoozed.len();
            entries.push(Entry::Snoozed { count, next });
            if self.snoozed_shown() {
                for head in snoozed {
                    self.push_entry(&mut entries, head);
                }
            }
        }
        entries
    }

    /// The projects, the chats, then the tasks, that the view has and the
    /// filter matches: those snoozed, or the others. In an open project, the
    /// chat that supervises it, the tasks, then the other chats.
    fn visible_heads(&self, snoozed: bool) -> Vec<Entry<'_>> {
        let projects = self.visible_projects().into_iter();
        let projects = projects.map(|p| Entry::Project(p, self.project_status(&p.id)));
        let chats = self.visible_chats().into_iter().map(Entry::Chat);
        let tasks = self.visible_tasks().into_iter().map(Entry::Task);
        let mut heads: Vec<Entry> = projects.chain(chats).chain(tasks).collect();
        heads.retain(|e| e.snooze().is_some() == snoozed);
        if self.project.is_some() {
            heads.sort_by_key(|e| match e {
                Entry::Chat(chat) if self.is_supervisor(chat) => 0,
                Entry::Task(_) => 1,
                _ => 2,
            });
        }
        heads
    }

    /// The snoozed entries that the filter matches, the next to wake first,
    /// those without an end last.
    pub fn snoozed_entries(&self) -> Vec<Entry<'_>> {
        let mut snoozed = self.visible_heads(true);
        snoozed.sort_by_cached_key(|e| {
            let until = e.snooze().and_then(|s| s.until);
            (until.unwrap_or(u64::MAX), e.label().to_lowercase())
        });
        snoozed
    }

    /// Whether the list shows the snoozed entries: once their head is
    /// unfolded, or the filter looks for one.
    pub fn snoozed_shown(&self) -> bool {
        self.snoozed_open || !self.filter.is_empty()
    }

    /// Show the snoozed entries below their head, or fold them away (the
    /// selection stays on the head).
    pub fn fold_snoozed(&mut self, open: bool) {
        let prev = self.pick();
        self.snoozed_open = open;
        self.reselect(prev);
    }

    /// Add `head` and, below a task, the shells in its worktrees.
    fn push_entry<'a>(&'a self, entries: &mut Vec<Entry<'a>>, head: Entry<'a>) {
        entries.push(head);
        if let Entry::Task(task) = head {
            for member in &task.members {
                let shells = self.member_shells(member.id());
                entries.extend(shells.into_iter().map(Entry::Shell));
            }
        }
    }

    /// The shells in a member's worktree, by number.
    pub fn member_shells(&self, member: &str) -> Vec<&ShellInfo> {
        let mut shells: Vec<&ShellInfo> = self
            .shells
            .iter()
            .filter(|s| s.member.as_deref() == Some(member))
            .collect();
        shells.sort_by_key(|s| s.number);
        shells
    }

    /// The shells on main checkouts and other directories that the view has
    /// and the filter matches, in opening order. (A shell in a worktree shows
    /// with its task.)
    fn visible_checkout_shells(&self) -> Vec<&ShellInfo> {
        let query = self.filter.value();
        self.shells
            .iter()
            .filter(|s| s.member.is_none() && self.in_view(&s.project))
            .filter(|s| shell_matches(s, query))
            .collect()
    }

    /// The tasks that the view has and the filter matches, in the list's
    /// order.
    pub fn visible_tasks(&self) -> Vec<&Task> {
        let query = self.filter.value();
        self.tasks
            .iter()
            .filter(|t| self.in_view(&t.project) && self.task_matches(t, query))
            .collect()
    }

    /// The chats that the view has and the filter matches, in creation order.
    pub fn visible_chats(&self) -> Vec<&Chat> {
        let query = self.filter.value();
        self.chats
            .iter()
            .filter(|c| self.in_view(&c.info.project) && chat_matches(c, query))
            .collect()
    }

    pub(super) fn task_matches(&self, task: &Task, query: &str) -> bool {
        let matches = |text: &str| fuzzy(query, text).is_some();
        matches(&task.name)
            || task.members.iter().any(|m| {
                matches(&m.info.name)
                    || matches(&m.info.repo)
                    || matches(&m.info.branch)
                    || self.member_shells(m.id()).iter().any(|s| {
                        s.name.as_deref().is_some_and(matches)
                            || crate::shell::doing(s).is_some_and(|d| matches(&d))
                    })
            })
    }

    /// Empty the filter, the entry found with it still selected (a snoozed
    /// one: its section unfolds).
    pub fn clear_filter(&mut self) {
        let prev = self.pick();
        self.filter.clear();
        if let Some(prev) = &prev {
            self.reveal(prev);
        }
        self.reselect(prev);
    }

    pub(super) fn is_visible(&self, pick: &Pick) -> bool {
        self.visible_entries().iter().any(|e| e.pick() == *pick)
    }

    /// Take away what hides an entry: the view of another project, or of
    /// none, then the filter, then the fold of the snoozed ones. An entry the
    /// list does not have changes nothing of the view nor of the fold.
    pub fn reveal(&mut self, pick: &Pick) {
        if let Some(view) = self.view_of(pick) {
            self.show_view(view);
        }
        if !self.is_visible(pick) {
            self.filter.clear();
            self.filter_active = false;
        }
        if !self.is_visible(pick) {
            let open = std::mem::replace(&mut self.snoozed_open, true);
            self.snoozed_open = open || self.is_visible(pick);
        }
    }

    /// The repository list was looked for: keep it, and show it in the picker
    /// if it is open.
    pub fn set_repos(&mut self, repos: Vec<PickerItem>) {
        self.discovering = false;
        if let Mode::PickRepo(picker, _) = &mut self.mode {
            let mut items: Vec<PickerItem> = picker
                .items
                .iter()
                .filter(|item| item.id.starts_with("__"))
                .cloned()
                .collect();
            items.extend(repos.iter().cloned());
            picker.set_items(items);
            picker.loading = false;
        }
        self.repos = Some(repos);
    }

    /// Select the visible entry at `index` (e.g. clicked), focusing
    /// `member` (of a task) when the pane shows one.
    pub fn select_at(&mut self, index: usize, member: Option<String>) {
        self.arriving = None;
        if index >= self.visible_entries().len() {
            return;
        }
        self.selected = index;
        self.sync_focus();
        let Some(member) = member else {
            return;
        };
        if let Some(task) = self.selected_task().map(|t| t.name.clone()) {
            self.focus = Some(Focus { task, member });
        }
    }

    /// Select an entry (if visible).
    pub fn select(&mut self, pick: &Pick) {
        if let Some(pos) = self
            .visible_entries()
            .iter()
            .position(|e| e.pick() == *pick)
        {
            self.selected = pos;
            self.sync_focus();
        }
    }

    pub fn select_next(&mut self) {
        self.arriving = None;
        let count = self.visible_entries().len();
        if count > 0 {
            self.selected = (self.selected + 1).min(count - 1);
        }
    }

    pub fn select_prev(&mut self) {
        self.arriving = None;
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn select_first(&mut self) {
        self.arriving = None;
        self.selected = 0;
    }

    pub fn select_last(&mut self) {
        self.arriving = None;
        self.selected = self.visible_entries().len().saturating_sub(1);
    }

    pub fn selected_entry(&self) -> Option<Entry<'_>> {
        self.visible_entries().get(self.selected).copied()
    }

    /// The selected task (`None` when the selection is on anything else).
    pub fn selected_task(&self) -> Option<&Task> {
        match self.selected_entry()? {
            Entry::Task(task) => Some(task),
            _ => None,
        }
    }

    /// The selected chat (`None` when the selection is on anything else).
    pub fn selected_chat(&self) -> Option<&Chat> {
        match self.selected_entry()? {
            Entry::Chat(chat) => Some(chat),
            _ => None,
        }
    }

    /// The selected shell (`None` when the selection is on anything else).
    pub fn selected_shell(&self) -> Option<&ShellInfo> {
        match self.selected_entry()? {
            Entry::Shell(shell) => Some(shell),
            _ => None,
        }
    }

    /// The project whose row is selected (not the open one: [`App::opened`]).
    pub fn selected_project(&self) -> Option<&ProjectInfo> {
        match self.selected_entry()? {
            Entry::Project(project, _) => Some(project),
            _ => None,
        }
    }

    /// The selected entry, to find it again.
    pub fn pick(&self) -> Option<Pick> {
        self.selected_entry().map(|e| e.pick())
    }

    pub(super) fn clamp_selection(&mut self) {
        let count = self.visible_entries().len();
        if count == 0 {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(count - 1);
        }
    }

    /// A task the daemon made, or another version of one the list has.
    pub fn upsert_task(&mut self, info: TaskInfo) {
        let prev = self.pick();
        let (agents, shown) = self.take_moved(&info);
        match self.tasks.iter_mut().find(|t| t.name == info.name) {
            Some(existing) => existing.update_info(info, &agents),
            None => self.tasks.push(Task::from_info(info, &agents)),
        }
        self.sort_tasks();
        self.reselect(prev);
        self.follow(shown);
        self.take_arrived();
    }

    /// Take the members of `info` out of the other tasks of the list: a merge
    /// or a split moved them, and a member is in one task. A task left with
    /// none goes. Returns their agents, and the one of them the pane shows, if
    /// any, in its task of now.
    fn take_moved(&mut self, info: &TaskInfo) -> (Vec<AgentInfo>, Option<Focus>) {
        let moves = |m: &Member| info.members.iter().any(|i| i.id == m.info.id);
        let shown = self
            .focused_member()
            .filter(|(task, member)| task.name != info.name && moves(member))
            .map(|(_, member)| Focus {
                task: info.name.clone(),
                member: member.info.id.clone(),
            });
        let mut agents = Vec::new();
        let mut empty = Vec::new();
        for task in self.tasks.iter_mut().filter(|t| t.name != info.name) {
            let (moved, stay): (Vec<Member>, _) = task.members.drain(..).partition(|m| moves(m));
            task.members = stay;
            if !moved.is_empty() && task.members.is_empty() {
                empty.push(task.name.clone());
            }
            agents.extend(moved.into_iter().filter_map(|m| m.agent_info));
        }
        self.tasks.retain(|t| !empty.contains(&t.name));
        self.prune_marks();
        (agents, shown)
    }

    /// Keep the selection, and so the pane and the keyboard, on a member that
    /// moved to another task. The list goes to another view for it (that task's
    /// project, or out of one) only while the pane has the keyboard.
    fn follow(&mut self, member: Option<Focus>) {
        if let Some(focus) = member {
            let pick = Pick::Task(focus.task.clone());
            let here = self.view_of(&pick).is_some_and(|v| v == self.project);
            if here || self.mode.pane_agent().is_some() {
                self.focus = Some(focus);
                self.reveal(&pick);
                self.select(&pick);
            }
        }
    }

    /// Select `task`, which a merge or split made, as soon as the list has it
    /// with these members. The reply may come before the daemon's events:
    /// until they do, the list may have an old task of that name.
    pub fn await_task(&mut self, task: &TaskInfo) {
        let members = task.members.iter().map(|m| m.id.clone()).collect();
        self.arriving = Some((task.name.clone(), members));
        self.take_arrived();
    }

    fn take_arrived(&mut self) {
        let Some((name, members)) = &self.arriving else {
            return;
        };
        let there = self.tasks.iter().any(|t| {
            t.name == *name
                && t.members
                    .iter()
                    .map(|m| m.id())
                    .eq(members.iter().map(|m| &**m))
        });
        if there {
            let pick = Pick::Task(name.clone());
            self.arriving = None;
            self.reveal(&pick);
            self.select(&pick);
        }
    }

    /// Apply the daemon's latest summary of a task.
    pub fn update_task_info(&mut self, info: TaskInfo) {
        if let Some(detail) = self.detail.as_mut() {
            if detail.of == Pick::Task(info.name.clone()) {
                detail.stale = true;
            }
        }
        if self.tasks.iter().any(|t| t.name == info.name) {
            self.upsert_task(info);
        }
    }

    pub fn remove_task(&mut self, name: &str) {
        let prev = self.pick();
        self.tasks.retain(|t| t.name != name);
        self.prune_marks();
        self.reselect(prev);
    }

    /// Add a chat (last: chats are in creation order), or take the daemon's
    /// latest view of it, keeping its running agent.
    pub fn upsert_chat(&mut self, info: ChatInfo) {
        let prev = self.pick();
        if let Some(detail) = self.detail.as_mut() {
            // A run started or ended.
            if detail.of == Pick::Chat(info.id.clone()) {
                detail.stale = true;
            }
        }
        match self.chats.iter_mut().find(|c| c.info.id == info.id) {
            Some(chat) => chat.info = info,
            None => self.chats.push(Chat::new(info, &[])),
        }
        self.reselect(prev);
    }

    pub fn remove_chat(&mut self, id: &str) {
        let prev = self.pick();
        self.chats.retain(|c| c.info.id != id);
        self.prune_marks();
        if self.starting.as_deref() == Some(id) {
            self.starting = None;
        }
        self.reselect(prev);
    }

    /// Add a shell (last: shells are in opening order), or take the
    /// daemon's latest view of it.
    pub fn upsert_shell(&mut self, shell: ShellInfo) {
        let prev = self.pick();
        match self.shells.iter_mut().find(|s| s.id == shell.id) {
            Some(known) => *known = shell,
            None => self.shells.push(shell),
        }
        self.reselect(prev);
    }

    /// A shell is gone (it exited, was closed, or went with its member).
    /// The pane gives back the keyboard it had for it (see
    /// [`App::stop_typing`]). Selected, the selection goes to its task, its
    /// member focused, for a shell in a worktree; to the entry now in its
    /// place for one on a main checkout, as for a closed chat.
    pub fn remove_shell(&mut self, id: &str) {
        let Some(pos) = self.shells.iter().position(|s| s.id == id) else {
            return;
        };
        let prev = self.pick();
        let shell = self.shells.remove(pos);
        self.prune_marks();
        if self.mode.pane_agent() == Some(id) {
            self.stop_typing("the shell closed");
        }
        let focus = (prev == Some(Pick::Shell(shell.id)))
            .then(|| shell.member.as_deref().and_then(|m| self.find_member(m)))
            .flatten()
            .map(|(task, member)| Focus {
                task: task.name.clone(),
                member: member.id().to_string(),
            });
        match focus {
            Some(focus) if self.is_visible(&Pick::Task(focus.task.clone())) => {
                self.select(&Pick::Task(focus.task.clone()));
                self.focus = Some(focus);
            }
            _ => self.reselect(prev),
        }
    }

    /// A shell just opened from the dashboard: listed, selected (what would
    /// hide it taken away: see [`App::reveal`]), and given the keyboard.
    pub fn take_shell(&mut self, shell: ShellInfo) {
        let id = shell.id.clone();
        self.upsert_shell(shell);
        let pick = Pick::Shell(id.clone());
        self.reveal(&pick);
        self.select(&pick);
        // Not shown (its member is in no task we know of yet): the pane
        // would show something else.
        if self.pick() == Some(pick) {
            self.mode = Mode::Terminal { agent: id };
        }
    }

    /// The daemon's view of what it just snoozed or woke.
    pub fn update_listed(&mut self, entry: Listed) {
        match entry {
            Listed::Task(info) => self.update_task_info(info),
            Listed::Chat(info) => self.upsert_chat(*info),
            Listed::Project(info) => self.upsert_project(*info),
        }
    }

    /// The selected entry was snoozed: the selection goes to the
    /// entry now in its place, as for a closed chat, never with it to the
    /// snoozed ones (several are often snoozed in a row).
    pub fn take_snoozed(&mut self, entry: Listed) {
        let place = self.selected;
        self.update_listed(entry);
        self.selected = place;
        self.clamp_selection();
        self.sync_focus();
    }

    /// Where a shell runs, as the user knows it (see [`shell_place`]).
    pub fn shell_place(&self, shell: &ShellInfo) -> String {
        let member = shell.member.as_deref().and_then(|m| self.find_member(m));
        shell_place(shell, member)
    }

    /// Keep the selection on this entry if it is still visible. One that is
    /// now in another view (put in a project, or taken out of one) is followed
    /// there while the pane has the keyboard; else the selection goes to the
    /// row of the project it went into, if it is one of this view's.
    pub(super) fn reselect(&mut self, pick: Option<Pick>) {
        let place = |app: &App, pick: &Pick| {
            let entries = app.visible_entries();
            entries.iter().position(|e| e.pick() == *pick)
        };
        if let Some(pick) = pick {
            if let Some(pos) = place(self, &pick) {
                self.selected = pos;
                return;
            }
            if let Some(view) = self.view_of(&pick).filter(|v| *v != self.project) {
                if self.mode.pane_agent().is_some() {
                    self.reveal(&pick);
                    self.selected = place(self, &pick).unwrap_or(self.selected);
                } else if let Some(pos) = view.and_then(|id| place(self, &Pick::Project(id))) {
                    self.selected = pos;
                    return;
                }
            }
        }
        self.clamp_selection();
    }

    /// The answer dialog's request is no longer the one its agent waits on
    /// (answered or changed meanwhile, or the agent is gone): it can take
    /// no answer.
    pub fn answer_stale(&self) -> bool {
        let Mode::Answer(dialog) = &self.mode else {
            return false;
        };
        let current = self
            .find_agent(&dialog.agent)
            .and_then(|a| a.detail.ask.as_ref());
        current.is_none_or(|ask| ask.id != dialog.ask.id)
    }

    /// Where an agent's info is kept: the member or chat it runs for (agent
    /// ids are member and chat ids).
    pub(super) fn agent_slot(&mut self, id: &str) -> Option<&mut Option<AgentInfo>> {
        if let Some(member) = self.tasks.iter_mut().find_map(|t| t.member_mut(id)) {
            return Some(&mut member.agent_info);
        }
        self.chats
            .iter_mut()
            .find(|c| c.info.id == id)
            .map(|c| &mut c.agent)
    }

    /// A member and its task, by member id.
    pub fn find_member(&self, id: &str) -> Option<(&Task, &Member)> {
        self.tasks.iter().find_map(|t| t.member(id).map(|m| (t, m)))
    }

    /// A chat, by id.
    pub fn find_chat(&self, id: &str) -> Option<&Chat> {
        self.chats.iter().find(|c| c.info.id == id)
    }

    /// A running agent, by id (a member's or a chat's).
    pub fn find_agent(&self, id: &str) -> Option<&AgentInfo> {
        match self.find_member(id) {
            Some((_, member)) => member.agent_info.as_ref(),
            None => self.find_chat(id).and_then(|c| c.agent.as_ref()),
        }
    }

    /// The agents of every task and chat (also those the filter hides, or in
    /// another view; not the snoozed ones: put aside) that wait on the user for
    /// an answer, to a question or a permission: the one that has waited the
    /// longest first.
    pub fn requests(&self) -> Vec<&AgentInfo> {
        let awake = |project| !self.is_project_snoozed(project);
        let tasks = self.tasks.iter();
        let tasks = tasks.filter(|t| t.snooze.is_none() && awake(&t.project));
        let chats = self.chats.iter();
        let chats = chats.filter(|c| c.info.snooze.is_none() && awake(&c.info.project));
        let mut agents: Vec<&AgentInfo> = tasks
            .flat_map(|t| &t.members)
            .filter_map(|m| m.agent_info.as_ref())
            .chain(chats.filter_map(|c| c.agent.as_ref()))
            .filter(|a| matches!(a.state, AgentState::Blocked | AgentState::Question))
            .filter(|a| !a.detail.with_supervisor)
            .collect();
        agents.sort_by_key(|a| a.state_since.unwrap_or(u64::MAX));
        agents
    }

    /// Select the agent that has waited the longest on an answer, and give
    /// its pane the keyboard: its own dialog is answered there. Pressed on
    /// the one it went to last, still waiting (skipped, or its approved tool
    /// still runs), it goes on to the next, round. `false`: none waits.
    pub fn next_request(&mut self) -> bool {
        let requests = self.requests();
        let last = self.request_shown.as_deref();
        let here = self
            .focused()
            .filter(|f| last == Some(f.id()))
            .and_then(|f| requests.iter().position(|a| a.id == f.id()));
        let next = here.map_or(0, |i| (i + 1) % requests.len());
        let Some(id) = requests.get(next).map(|a| a.id.clone()) else {
            return false;
        };
        let (pick, focus) = match self.find_member(&id) {
            Some((task, _)) => (
                Pick::Task(task.name.clone()),
                Some(Focus {
                    task: task.name.clone(),
                    member: id.clone(),
                }),
            ),
            None => (Pick::Chat(id.clone()), None),
        };
        self.reveal(&pick);
        self.select(&pick);
        if focus.is_some() {
            self.focus = focus;
        }
        self.request_shown = Some(id.clone());
        // The dialog is on the live screen.
        self.peek.from = None;
        self.mode = Mode::Terminal { agent: id };
        true
    }

    /// Update the agent info of the member or chat it runs for.
    pub fn update_agent(&mut self, info: AgentInfo) {
        let prev = self.pick();
        if self.starting.as_deref() == Some(info.id.as_str()) {
            self.starting = None;
        }
        if let Some(slot) = self.agent_slot(&info.id) {
            *slot = Some(info);
            self.sort_tasks();
            // The selection stays on its entry, wherever the order puts it.
            self.reselect(prev);
        }
    }

    pub fn update_state(&mut self, id: &str, new_state: tam_proto::AgentState) {
        let prev = self.pick();
        if let Some(slot) = self.agent_slot(id) {
            if let Some(info) = slot {
                // Already taken from the daemon's info (with its time)
                // when a hook changed it.
                if info.state != new_state {
                    info.state = new_state;
                    info.state_since = Some(crate::task::now());
                    info.detail.seen = false;
                }
            }
            self.sort_tasks();
            self.reselect(prev);
        }
        // A turn ended or began: its changes are worth a new look.
        self.branch_changed(id);
    }

    pub fn update_context(&mut self, id: &str, context_percent: u8) {
        if let Some(Some(info)) = self.agent_slot(id) {
            info.context_percent = Some(context_percent);
        }
    }

    /// Remove agent info from a member or chat (agent exited: idle).
    pub fn remove_agent(&mut self, id: &str) {
        let prev = self.pick();
        if self.starting.as_deref() == Some(id) {
            self.starting = None;
        }
        if let Some(slot) = self.agent_slot(id) {
            *slot = None;
            self.sort_tasks();
            self.reselect(prev);
        }
        self.clamp_selection();
        self.branch_changed(id);
    }

    pub fn set_status(&mut self, msg: String, duration: std::time::Duration) {
        self.status = Some((msg, Instant::now() + duration));
    }

    pub fn status_message(&mut self) -> Option<&str> {
        if let Some((_, expiry)) = &self.status {
            if Instant::now() >= *expiry {
                self.status = None;
                return None;
            }
        }
        self.status.as_ref().map(|(msg, _)| msg.as_str())
    }

    /// The terminal the preview pane should show: the focused member's or
    /// chat's agent, or the selected shell (by its id).
    pub fn peek_agent(&self) -> Option<String> {
        self.focused()
            .and_then(|f| f.terminal())
            .map(str::to_string)
    }

    /// The preview pane shows another agent than the one it should.
    pub fn peek_stale(&self) -> bool {
        self.peek.agent != self.peek_agent()
    }

    /// The pane keeps the keyboard (typed into or scrolled) only for the
    /// agent it took it for: while the pane shows it, or while it starts
    /// for the member or chat the pane is on.
    pub fn check_typing(&mut self) {
        let Some(agent) = self.mode.pane_agent() else {
            return;
        };
        let starting = self.starting.as_deref() == Some(agent)
            && self.focused().is_some_and(|f| f.id() == agent);
        match self.peek_agent() {
            Some(shown) if shown == agent => {}
            Some(_) => self.stop_typing("the pane shows another agent"),
            None if starting => {}
            None => self.stop_typing("the agent exited"),
        }
    }

    /// The pane gives the keyboard back to the list, asked to (the leave
    /// key, a click in the list): scrolled, it shows the live screen again (the
    /// event loop fetches it when `peek.from` changed).
    pub fn leave_pane(&mut self) {
        if matches!(self.mode, Mode::Scroll { .. } | Mode::Editor { .. }) {
            self.peek.from = None;
        }
        self.mode = Mode::Normal;
    }

    /// The editor runs in its mode only: whatever left it (the leave key, a
    /// click in the list, the pane giving the keyboard back, a dialog), it
    /// is hung up and its copy removed. Exited (`:q`), it leaves its mode:
    /// back to the list, the pane live again; or typing into the agent
    /// ([`editor::TYPE_STATUS`]: `enter`, its signal missed).
    pub fn check_editor(&mut self) {
        if !matches!(self.mode, Mode::Editor { .. }) {
            self.editor = None;
            return;
        }
        let Some(status) = self.editor.as_mut().and_then(Editor::exited) else {
            return;
        };
        if status == editor::TYPE_STATUS {
            self.type_from_editor();
            return;
        }
        self.editor = None;
        self.mode = Mode::Normal;
        self.peek.from = None;
        if status != 0 {
            self.set_status(
                format!("nvim exited with status {status}"),
                std::time::Duration::from_secs(4),
            );
        }
    }

    /// `enter` in nvim's normal mode (`editor::Event::Type`, or its exit
    /// status): the pane types into the agent nvim read, at its live
    /// screen, as `enter` from scrolling does. nvim, quitting, is hung up
    /// with its copy.
    pub fn type_from_editor(&mut self) {
        let Mode::Editor { agent } = &self.mode else {
            return;
        };
        self.mode = Mode::Terminal {
            agent: agent.clone(),
        };
        self.editor = None;
        self.peek.from = None;
    }

    /// The pane gives the keyboard back without having been asked to
    /// (`why`): said in the status line, and the keys still coming are
    /// dropped (see `dropping_keys_until`): a held `j` scrolling the pane
    /// would move the selection otherwise.
    pub fn stop_typing(&mut self, why: &str) {
        if self.mode.pane_agent().is_some() {
            self.mode = Mode::Normal;
            self.dropping_keys_until = Some(std::time::Instant::now() + TYPING_PAUSE);
            self.set_status(
                format!("Back to the list: {why}"),
                std::time::Duration::from_secs(4),
            );
        }
    }

    /// Whether a key typed now is to be dropped (see `stop_typing`); each
    /// one pushes the pause back.
    pub fn drops_key(&mut self) -> bool {
        let now = std::time::Instant::now();
        match self.dropping_keys_until {
            Some(until) if now < until => {
                self.dropping_keys_until = Some(now + TYPING_PAUSE);
                true
            }
            _ => {
                self.dropping_keys_until = None;
                false
            }
        }
    }

    /// The custom command that took one of the dashboard's keys a custom
    /// command may still bind (`config::YIELDING_KEYS`): the key is the
    /// command's then.
    pub fn key_taken(&self, key: char) -> Option<&CustomCommand> {
        if !crate::config::YIELDING_KEYS.contains(&key) {
            return None;
        }
        self.commands.iter().find(|c| c.key_char() == key)
    }

    /// Whether an agent works in this view, or in a project this view has a
    /// row for, the snoozed ones left out: the spinners turn.
    pub fn any_running(&self) -> bool {
        let shown = |project: &Option<String>| match &self.project {
            None => !self.is_project_snoozed(project),
            Some(_) => self.in_view(project),
        };
        let run = |status| status == TaskStatus::Run;
        let tasks = self.tasks.iter();
        let mut tasks = tasks.filter(|t| t.snooze.is_none() && shown(&t.project));
        let chats = self.chats.iter();
        let mut chats = chats.filter(|c| c.info.snooze.is_none() && shown(&c.info.project));
        tasks.any(|t| t.members.iter().any(|m| run(t.member_status(m))))
            || chats.any(|c| run(c.status()))
    }

    /// What the detail pane shows and member actions apply to: the selected
    /// chat or shell, or the member focused in the selected task, else the
    /// one that most needs the user. `None` on a project's row and on the
    /// snoozed ones' head: those actions do nothing there.
    pub fn focused(&self) -> Option<Focused<'_>> {
        let task = match self.selected_entry()? {
            Entry::Chat(chat) => return Some(Focused::Chat(chat)),
            Entry::Shell(shell) => {
                let member = shell.member.as_deref().and_then(|m| self.find_member(m));
                return Some(Focused::Shell(shell, member));
            }
            Entry::Task(task) => task,
            Entry::Project(..) | Entry::Snoozed { .. } => return None,
        };
        let focused = self
            .focus
            .as_ref()
            .filter(|f| f.task == task.name)
            .and_then(|f| task.member(&f.member));
        Some(Focused::Member(
            task,
            focused.or_else(|| most_urgent(task))?,
        ))
    }

    /// The focused member of the selected task (`None` when the selection is
    /// on anything else).
    pub fn focused_member(&self) -> Option<(&Task, &Member)> {
        match self.focused()? {
            Focused::Member(task, member) => Some((task, member)),
            Focused::Chat(_) | Focused::Shell(..) => None,
        }
    }

    /// Focus the selected task's most urgent member when the selection is on
    /// another task than the focus (or the focused member left it). The focus
    /// then stays while the task is selected, whatever becomes more urgent: a
    /// key never acts on a member the pane did not show. First, an entry the
    /// selection left gives up the place it held ([`App::hold_place`]).
    pub fn sync_focus(&mut self) {
        self.hold_place();
        let Some(task) = self.selected_task() else {
            self.focus = None;
            return;
        };
        let current = self
            .focus
            .as_ref()
            .is_some_and(|f| f.task == task.name && task.member(&f.member).is_some());
        if !current {
            self.focus = most_urgent(task).map(|m| Focus {
                task: task.name.clone(),
                member: m.id().to_string(),
            });
        }
    }

    /// Focus the next (`step` 1) or previous (-1) member of the selected
    /// task, wrapping around.
    pub fn cycle_member(&mut self, step: isize) {
        let Some((task, member)) = self.focused_member() else {
            return;
        };
        let count = task.members.len() as isize;
        let Some(pos) = task.members.iter().position(|m| m.id() == member.id()) else {
            return;
        };
        let next = (pos as isize + step).rem_euclid(count) as usize;
        self.focus = Some(Focus {
            task: task.name.clone(),
            member: task.members[next].id().to_string(),
        });
    }

    /// The pane shows another entry's runs and messages than the selected
    /// one's, or they changed.
    pub fn detail_stale(&self) -> bool {
        let selected = self.pick();
        match &self.detail {
            Some(detail) => detail.stale || Some(&detail.of) != selected.as_ref(),
            None => selected.is_some(),
        }
    }

    /// A message was sent or delivered: keep it if it is to or from a
    /// member of the task shown, or the chat shown.
    pub fn note_message(&mut self, message: MessageInfo) {
        let Some(detail) = self.detail.as_mut() else {
            return;
        };
        let ours = |id: &str| match &detail.of {
            Pick::Chat(chat) => chat == id,
            // None of these gets messages.
            Pick::Project(_) | Pick::Shell(_) | Pick::Snoozed => false,
            Pick::Task(name) => self
                .tasks
                .iter()
                .find(|t| t.name == *name)
                .is_some_and(|t| t.member(id).is_some()),
        };
        if !ours(&message.to) && !message.from.as_deref().is_some_and(ours) {
            return;
        }
        match detail.messages.iter_mut().find(|m| m.id == message.id) {
            Some(known) => *known = message,
            None => detail.messages.push(message),
        }
    }

    /// Message `id` was taken back.
    pub fn forget_message(&mut self, id: &str) {
        if let Some(detail) = self.detail.as_mut() {
            detail.messages.retain(|m| m.id != id);
        }
    }

    /// The next member worktree git should be asked about (marked as being
    /// looked at), one at a time: `(member id, dir, target)`, the last as
    /// [`branch::observe`] takes it. The focused member while the pane shows
    /// it, every [`branch::REFRESH`]; else the member looked at longest ago
    /// (never, or before its agent's state changed, first), every
    /// [`branch::BACKGROUND`]; either at once when its target is another one.
    /// Gone worktrees are left out, those of snoozed tasks folded away, and
    /// those of another view.
    pub fn branch_due(&mut self) -> Option<(String, PathBuf, Option<String>)> {
        if self.branches.values().any(|o| o.running) {
            return None;
        }
        let due = |task: &Task, member: &Member, every| {
            let seen = self.branches.get(member.id());
            !member.is_unhealthy()
                && seen.is_none_or(|o| o.due(every) || o.target != self.target(task, member))
        };
        let focused = self.focused_member();
        let focused = focused.filter(|(t, m)| due(t, m, branch::REFRESH));
        let snoozed = self.snoozed_shown();
        let (task, member) = focused.or_else(|| {
            self.tasks
                .iter()
                .filter(|t| self.in_view(&t.project) && (snoozed || t.snooze.is_none()))
                .flat_map(|t| t.members.iter().map(move |m| (t, m)))
                .filter(|(t, m)| due(t, m, branch::BACKGROUND))
                .min_by_key(|(_, m)| self.branches.get(m.id()).and_then(|o| o.at))
        })?;
        let target = self.target(task, member);
        let (id, dir) = (member.id().to_string(), member.info.dir.clone());
        let observation = self.branches.entry(id.clone()).or_default();
        observation.running = true;
        observation.target = target.clone();
        Some((id, dir, target))
    }

    /// The branch the work of a member goes to: its project's, unless it is on
    /// that very one; `None`: the default branch.
    fn target(&self, task: &Task, member: &Member) -> Option<String> {
        let project = self.find_project(task.project.as_deref()?)?;
        let branch = project.branch.as_ref();
        branch.filter(|b| **b != member.info.branch).cloned()
    }

    /// What git said of a member's worktree.
    pub fn set_branch(&mut self, id: String, state: Result<BranchState, String>) {
        let observation = self.branches.entry(id).or_default();
        observation.state = Some(state);
        observation.at = Some(Instant::now());
        observation.running = false;
    }

    /// Look at a member's worktree again when it is next shown.
    fn branch_changed(&mut self, id: &str) {
        if let Some(observation) = self.branches.get_mut(id) {
            observation.at = None;
        }
    }
}

pub(super) fn chat_matches(chat: &Chat, query: &str) -> bool {
    let matches = |text: &str| fuzzy(query, text).is_some();
    let info = &chat.info;
    info.name.as_deref().is_some_and(matches)
        || info.title.as_deref().is_some_and(matches)
        || matches(&info.id)
        || matches(&info.repo)
}

/// For a shell in no worktree: one in a worktree is found with its task
/// ([`App::task_matches`]).
pub(super) fn shell_matches(shell: &ShellInfo, query: &str) -> bool {
    let matches = |text: &str| fuzzy(query, text).is_some();
    matches(&crate::shell::where_(shell))
        || shell.name.as_deref().is_some_and(matches)
        || crate::shell::doing(shell).is_some_and(|d| matches(&d))
}

/// The member that most needs the user (the first one, in join order, of
/// the most urgent status): the one the task's status is about.
pub fn most_urgent(task: &Task) -> Option<&Member> {
    task.members
        .iter()
        .min_by_key(|m| task.member_status(m).sort_priority())
}

/// The repositories of a task's members, as its group in the task list
/// names them: `api`, or `api + web` for a task in both.
pub fn repo_group(task: &Task) -> String {
    let mut repos: Vec<&str> = task.members.iter().map(|m| m.info.repo.as_str()).collect();
    repos.sort_unstable();
    repos.dedup();
    repos.join(" + ")
}
