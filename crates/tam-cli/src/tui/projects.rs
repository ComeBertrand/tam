//! Projects in the dashboard (#116). The main view has a row per project,
//! then what is in none; an open project has what is in it alone. Here: which
//! view the list shows and how one goes from one to the other, what `P` asks
//! (which project the marked entries go to, who supervises a new one, its
//! name), and what the pane shows on a project's row. What a project is, and
//! what may be in one, is the daemon's (`daemon/projects.rs`), as for `tam
//! project`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::Frame;
use tam_proto::{ProjectChange, ProjectInfo, SessionChoice, ShellInfo, ShellPlace, Supervisor};

use super::app::{
    chat_matches, repo_group, shell_matches, App, Entry, Mode, Pick, PickerItem, PickerState,
    Purpose,
};
use super::fuzzy::fuzzy;
use super::input::TextInput;
use super::table::{ellipsize, status_cell};
use super::{moves, theme, ui, Action};
use crate::chat::Chat;
use crate::client::Client;
use crate::project;
use crate::task::{Task, TaskStatus};

const STATUS: Duration = Duration::from_secs(4);

/// How a view was left, to find it so again.
#[derive(Debug, Default)]
pub struct Left {
    pick: Option<Pick>,
    offset: usize,
}

impl App {
    pub fn find_project(&self, id: &str) -> Option<&ProjectInfo> {
        self.projects.iter().find(|p| p.id == id)
    }

    pub fn opened(&self) -> Option<&ProjectInfo> {
        self.find_project(self.project.as_deref()?)
    }

    pub fn supervised(&self, chat: &str) -> Option<&ProjectInfo> {
        self.projects.iter().find(|p| p.supervisor == chat)
    }

    pub(super) fn is_supervisor(&self, chat: &Chat) -> bool {
        self.supervised(&chat.info.id).is_some()
    }

    /// An entry's project, as the list has it: one it does not have (yet, or
    /// any more) is as none.
    fn known<'a>(&self, project: &'a Option<String>) -> Option<&'a str> {
        project
            .as_deref()
            .filter(|p| self.find_project(p).is_some())
    }

    /// Whether the view shown lists what is in `project` (`None`: in none).
    pub(super) fn in_view(&self, project: &Option<String>) -> bool {
        self.known(project) == self.project.as_deref()
    }

    pub(super) fn is_project_snoozed(&self, project: &Option<String>) -> bool {
        let project = project.as_deref().and_then(|p| self.find_project(p));
        project.is_some_and(|p| p.snooze.is_some())
    }

    /// The view that has an entry: a project's, or (`Some(None)`) the main
    /// one. `None`: the list does not have the entry.
    pub(super) fn view_of(&self, pick: &Pick) -> Option<Option<String>> {
        let project = match pick {
            Pick::Project(id) => return self.find_project(id).map(|_| None),
            Pick::Task(name) => &self.tasks.iter().find(|t| t.name == *name)?.project,
            Pick::Chat(id) => &self.find_chat(id)?.info.project,
            Pick::Shell(id) => {
                let shell = self.shells.iter().find(|s| s.id == *id)?;
                match &shell.member {
                    Some(member) => &self.find_member(member)?.0.project,
                    None => &shell.project,
                }
            }
            // Each view has its own.
            Pick::Snoozed => return Some(self.project.clone()),
        };
        Some(self.known(project).map(str::to_string))
    }

    /// Show another view, as it was left; which entry is selected in it is
    /// the caller's to say.
    pub(super) fn show_view(&mut self, view: Option<String>) {
        if view == self.project {
            return;
        }
        let left = Left {
            pick: self.pick(),
            offset: self.table_offset,
        };
        self.left.insert(self.project.take(), left);
        self.project = view;
        self.table_offset = self.left.get(&self.project).map_or(0, |l| l.offset);
        self.selected = 0;
    }

    /// Open a project, on the entry it was left on (the first time, the chat
    /// that supervises it). The filter stays, its first match selected, only
    /// when it matches something in the project and not the project's name.
    pub fn open_project(&mut self, id: &str) {
        let Some(project) = self.find_project(id) else {
            return;
        };
        let query = self.filter.value();
        let stays = !query.is_empty()
            && fuzzy(query, &project.name).is_none()
            && self.finds_inside(id, query);
        let supervisor = Pick::Chat(project.supervisor.clone());
        self.show_view(Some(id.to_string()));
        self.filter_active = false;
        if stays {
            let entries = self.visible_entries();
            let first = entries
                .iter()
                .map(Entry::pick)
                .find(|p| *p != Pick::Snoozed);
            if let Some(first) = first {
                self.select(&first);
            }
            return;
        }
        self.filter.clear();
        let left = self.left.get(&self.project).and_then(|l| l.pick.clone());
        let left = left.filter(|pick| self.is_visible(pick));
        self.select(&left.unwrap_or(supervisor));
    }

    /// Back to the main view, on the row of the project that was open.
    pub fn leave_project(&mut self) {
        if let Some(id) = self.project.clone() {
            let row = Pick::Project(id);
            self.reveal(&row);
            self.select(&row);
        }
    }

    /// `esc` in the list (and the leave key), one thing at a time: the filter,
    /// then the marks, then the open project.
    pub fn step_back(&mut self) {
        if !self.filter.is_empty() {
            self.clear_filter();
        } else if !self.marks().is_empty() {
            self.clear_marks();
        } else {
            self.leave_project();
        }
    }

    pub fn set_projects(&mut self, projects: Vec<ProjectInfo>) {
        let prev = self.pick();
        self.projects = projects;
        self.prune_marks();
        self.reselect(prev);
    }

    pub fn upsert_project(&mut self, info: ProjectInfo) {
        let prev = self.pick();
        match self.projects.iter_mut().find(|p| p.id == info.id) {
            Some(project) => *project = info,
            None => self.projects.push(info),
        }
        self.prune_marks();
        self.reselect(prev);
    }

    /// The project was closed: what was in it is in the main view, which shows
    /// if the project was open, the same entry selected.
    pub fn remove_project(&mut self, id: &str) {
        let Some(pos) = self.projects.iter().position(|p| p.id == id) else {
            return;
        };
        let prev = self.pick();
        let name = self.projects.remove(pos).name;
        // Known at once: the daemon tells of each of them after.
        let leave = |project: &mut Option<String>| {
            if project.as_deref() == Some(id) {
                *project = None;
            }
        };
        self.tasks.iter_mut().for_each(|t| leave(&mut t.project));
        let chats = self.chats.iter_mut();
        chats.for_each(|c| leave(&mut c.info.project));
        self.shells.iter_mut().for_each(|s| leave(&mut s.project));
        if self.project.as_deref() == Some(id) {
            self.show_view(None);
            self.set_status(format!("Project '{name}' was closed"), STATUS);
        }
        self.left.remove(&Some(id.to_string()));
        self.prune_marks();
        self.reselect(prev);
    }

    /// The projects that the view has (the main one alone) and the filter
    /// matches: by their name, or by something in them.
    pub(super) fn visible_projects(&self) -> Vec<&ProjectInfo> {
        if self.project.is_some() {
            return Vec::new();
        }
        let query = self.filter.value();
        let matches =
            |p: &&ProjectInfo| fuzzy(query, &p.name).is_some() || self.finds_inside(&p.id, query);
        self.projects.iter().filter(matches).collect()
    }

    fn finds_inside(&self, id: &str, query: &str) -> bool {
        self.tasks_of(id).any(|t| self.task_matches(t, query))
            || self.chats_of(id).any(|c| chat_matches(c, query))
            || self.shells_of(id).any(|s| shell_matches(s, query))
    }

    fn tasks_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Task> {
        let inside = move |t: &&Task| t.project.as_deref() == Some(id);
        self.tasks.iter().filter(inside)
    }

    fn chats_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Chat> {
        let inside = move |c: &&Chat| c.info.project.as_deref() == Some(id);
        self.chats.iter().filter(inside)
    }

    /// Those that are not in a worktree.
    fn shells_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a ShellInfo> {
        let inside = move |s: &&ShellInfo| s.member.is_none() && s.project.as_deref() == Some(id);
        self.shells.iter().filter(inside)
    }

    pub(super) fn project_status(&self, id: &str) -> TaskStatus {
        project::status(self.tasks_of(id), self.chats_of(id))
    }

    /// Since when: the agent of that status that has been in its state the
    /// longest, else (no agent has it) the last activity in the project.
    pub(super) fn project_since(&self, id: &str) -> Option<u64> {
        let status = self.project_status(id);
        let tasks = self.tasks_of(id).filter(|t| t.snooze.is_none());
        let members = tasks.flat_map(|t| {
            let mut of = t.members.iter();
            std::iter::from_fn(move || of.find(|m| t.member_status(m) == status))
        });
        let members = members.filter_map(|m| m.agent_info.as_ref());
        let chats = self.chats_of(id).filter(|c| c.info.snooze.is_none());
        let chats = chats.filter(|c| c.status() == status);
        let agents = members.chain(chats.filter_map(|c| c.agent.as_ref()));
        agents.filter_map(|a| a.state_since).min().or_else(|| {
            let tasks = self.tasks_of(id).filter_map(|t| t.last_activity);
            tasks.chain(self.chats_of(id).map(Chat::last)).max()
        })
    }

    /// The projects, chats and tasks that the view has, whatever the filter:
    /// what the header counts.
    pub fn heads(&self) -> Vec<Entry<'_>> {
        let projects = self.projects.iter().filter(|_| self.project.is_none());
        let projects = projects.map(|p| Entry::Project(p, self.project_status(&p.id)));
        let chats = self.chats.iter();
        let chats = chats.filter(|c| self.in_view(&c.info.project));
        let tasks = self.tasks.iter().filter(|t| self.in_view(&t.project));
        let rest = chats.map(Entry::Chat).chain(tasks.map(Entry::Task));
        projects.chain(rest).collect()
    }

    /// How many of those need the user ([`TaskStatus::needs_attention`]),
    /// never a snoozed one: a project counts once.
    pub fn needs_attention_count(&self) -> usize {
        let awake = |e: &Entry| e.snooze().is_none();
        let heads = self.heads().into_iter().filter(awake);
        heads.filter(|e| e.status().needs_attention()).count()
    }

    /// What is marked in the view shown, whatever the filter, in the order it
    /// was: tasks, chats, and shells that are not in a worktree.
    pub fn marks(&self) -> Vec<Pick> {
        let here = |mark: &&Pick| self.view_of(mark).as_ref() == Some(&self.project);
        self.marked.iter().filter(here).cloned().collect()
    }

    pub(super) fn clear_marks(&mut self) {
        let marks = self.marks();
        self.marked.retain(|m| !marks.contains(m));
    }

    /// Unmark what the list no longer has, and a chat that came to supervise a
    /// project, which it cannot leave.
    pub(super) fn prune_marks(&mut self) {
        let mut marked = std::mem::take(&mut self.marked);
        marked.retain(|mark| match mark {
            Pick::Chat(id) if self.supervised(id).is_some() => false,
            _ => self.view_of(mark).is_some(),
        });
        self.marked = marked;
    }

    /// How to name an entry in a sentence.
    fn named(&self, pick: &Pick) -> String {
        match pick {
            Pick::Project(id) => {
                let name = self.find_project(id).map(|p| p.name.as_str());
                format!("'{}'", name.unwrap_or(id))
            }
            Pick::Task(name) => format!("'{name}'"),
            Pick::Chat(id) => {
                let label = self.find_chat(id).map(|c| c.info.label());
                format!("'{}'", label.unwrap_or_else(|| id.clone()))
            }
            Pick::Shell(id) => match self.shells.iter().find(|s| s.id == *id) {
                Some(shell) => crate::shell::named(shell, &self.shell_place(shell)),
                None => id.clone(),
            },
            Pick::Snoozed => "the snoozed ones".into(),
        }
    }

    /// The same for several: how many of each.
    fn named_all(&self, picks: &[Pick]) -> String {
        if let [one] = picks {
            return self.named(one);
        }
        let count = |is: fn(&Pick) -> bool| picks.iter().filter(|p| is(p)).count();
        project::counts(
            count(|p| matches!(p, Pick::Task(_))),
            count(|p| matches!(p, Pick::Chat(_))),
            count(|p| matches!(p, Pick::Shell(_))),
        )
    }
}

/// `P`: which project some entries go to: a new one, one that is there, or
/// (in a project) none.
pub struct ProjectPicker {
    /// What goes there: all from the view shown when it was asked.
    pub entries: Vec<Pick>,
    /// Its items' ids: [`NEW`], the projects' own, then [`OUT`].
    pub picker: PickerState,
}

const NEW: &str = "__new__";
const OUT: &str = "__out__";

pub struct NameProject {
    pub what: Naming,
    pub name: TextInput,
    /// Why the last `enter` did nothing.
    pub refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Naming {
    New {
        supervisor: Supervisor,
        entries: Vec<Pick>,
    },
    Rename {
        id: String,
        was: String,
    },
}

/// `P`: ask which project the marked entries go to, or without marks the
/// selected one. With nothing to put in one (a project's row), make one.
pub fn ask(app: &mut App) -> Action {
    let marks = app.marks();
    let selected = app.selected_entry();
    let why_not = match selected {
        _ if !marks.is_empty() => None,
        Some(Entry::Chat(chat)) => app.supervised(&chat.info.id).map(|p| {
            format!(
                "It supervises '{}': it stays in it (tam project set --supervisor names another)",
                p.name
            )
        }),
        Some(Entry::Shell(shell)) if shell.member.is_some() => {
            Some("A shell in a worktree is where its task is: P on the task moves both".into())
        }
        _ => None,
    };
    let highlighted = app.selected_project().map(|p| p.id.clone());
    let entries = match selected {
        _ if !marks.is_empty() => marks,
        Some(entry @ (Entry::Task(_) | Entry::Chat(_) | Entry::Shell(_))) => vec![entry.pick()],
        _ => Vec::new(),
    };
    if let Some(why) = why_not {
        app.set_status(why, STATUS);
        return Action::None;
    }
    if entries.is_empty() {
        return new_project(app, entries);
    }

    let item = |id: &str, display: String| PickerItem {
        display,
        id: id.into(),
    };
    let mut items = vec![item(NEW, "+ new project".into())];
    let open = app.project.as_deref();
    let others = app.projects.iter().filter(|p| Some(p.id.as_str()) != open);
    items.extend(others.map(|p| item(&p.id, p.name.clone())));
    if let Some(open) = app.opened() {
        items.push(item(OUT, format!("take out of {}", open.name)));
    }
    let title = format!("Put {} in a project", app.named_all(&entries));
    let mut picker = PickerState::new(title, items);
    // The row `P` was pressed on.
    if let Some(at) = highlighted.and_then(|id| picker.items.iter().position(|i| i.id == id)) {
        picker.selected = at;
    }
    app.mode = Mode::PickProject(ProjectPicker { entries, picker });
    Action::None
}

pub fn handle_pick_key(key: KeyEvent, app: &mut App) -> Action {
    if key.code != KeyCode::Enter {
        super::picker_key(key, app);
        return Action::None;
    }
    let Mode::PickProject(ProjectPicker { picker, .. }) = &app.mode else {
        return Action::None;
    };
    let Some(id) = picker.selected_item().map(|item| item.id.clone()) else {
        return Action::None;
    };
    let mode = std::mem::replace(&mut app.mode, Mode::Normal);
    let Mode::PickProject(ProjectPicker { entries, .. }) = mode else {
        unreachable!("picking a project");
    };
    match id.as_str() {
        NEW => new_project(app, entries),
        OUT => Action::PlaceInProject {
            into: None,
            entries,
        },
        _ => Action::PlaceInProject {
            into: Some(id),
            entries,
        },
    }
}

/// A new project with `entries` in it. A chat among them supervises it (of
/// several, the selected one); else one made for it does, on a repository to
/// pick.
fn new_project(app: &mut App, mut entries: Vec<Pick>) -> Action {
    let chats = entries.iter().filter(|e| matches!(e, Pick::Chat(_)));
    let chats: Vec<Pick> = chats.cloned().collect();
    let supervisor = match &chats[..] {
        [one] => Some(one.clone()),
        _ => app.pick().filter(|selected| chats.contains(selected)),
    };
    let Some(Pick::Chat(id)) = &supervisor else {
        return Action::PickRepo(Purpose::Project(entries));
    };
    entries.retain(|e| Some(e) != supervisor.as_ref());
    let name = app.find_chat(id).and_then(|c| c.info.name.clone());
    let supervisor = Supervisor::Chat(id.clone());
    let what = Naming::New {
        supervisor,
        entries,
    };
    ask_name(app, what, &name.unwrap_or_default());
    Action::None
}

/// The repository picked for the chat of a new project: its main checkout.
pub fn picked(app: &mut App, dir: PathBuf, entries: Vec<Pick>) {
    let supervisor = Supervisor::New {
        dir,
        provider: None,
    };
    let what = Naming::New {
        supervisor,
        entries,
    };
    ask_name(app, what, "");
}

/// Where the first of `entries` is, and how to name it: the repository its
/// project's chat most likely goes to.
pub fn here(app: &App, entries: &[Pick]) -> Option<(ShellPlace, String)> {
    match entries.first()? {
        Pick::Task(name) => {
            let task = app.tasks.iter().find(|t| t.name == *name)?;
            let member = &task.members.first()?.info;
            let root = member.repo_root.clone()?;
            Some((ShellPlace::Checkout(root), member.repo.clone()))
        }
        Pick::Chat(id) => {
            let chat = &app.find_chat(id)?.info;
            Some((ShellPlace::Checkout(chat.dir.clone()), chat.repo.clone()))
        }
        Pick::Shell(id) => {
            let shell = app.shells.iter().find(|s| s.id == *id)?;
            let repo = shell.repo.clone()?;
            Some((ShellPlace::Dir(shell.dir.clone()), repo))
        }
        Pick::Project(_) | Pick::Snoozed => None,
    }
}

pub fn ask_rename(app: &mut App, project: &ProjectInfo) {
    let what = Naming::Rename {
        id: project.id.clone(),
        was: project.name.clone(),
    };
    ask_name(app, what, &project.name);
}

fn ask_name(app: &mut App, what: Naming, name: &str) {
    // The dialog's keys are in the footer, where a status would hide them.
    app.status = None;
    app.mode = Mode::NameProject(NameProject {
        what,
        name: TextInput::from(name),
        refused: None,
    });
}

/// A key in the name's dialog. `enter` sends it; the dialog stays until the
/// daemon said yes.
pub fn handle_name_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::NameProject(dialog) = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let name = dialog.name.value().trim().to_string();
            if !name.is_empty() {
                let what = dialog.what.clone();
                return Action::NameProject { what, name };
            }
            dialog.refused = Some("A project needs a name".into());
        }
        _ => {
            if dialog.name.handle(key) {
                dialog.refused = None;
            }
        }
    }
    Action::None
}

pub fn handle_close_key(key: KeyEvent, app: &mut App) -> Action {
    let mode = std::mem::replace(&mut app.mode, Mode::Normal);
    match (mode, key.code) {
        (Mode::ConfirmCloseProject { id, name }, KeyCode::Char('y') | KeyCode::Enter) => {
            Action::CloseProject { id, name }
        }
        _ => Action::None,
    }
}

fn targets(entries: &[Pick]) -> Vec<String> {
    let targets = entries.iter().filter_map(Pick::target);
    targets.map(str::to_string).collect()
}

/// Put entries in a project, or (`None`) take them out of the one that is
/// open. They lose their marks; the list follows the daemon's events.
pub async fn place(client: &mut Client, app: &mut App, into: Option<&str>, entries: &[Pick]) {
    let what = app.named_all(entries);
    match client.place_in_project(into, targets(entries)).await {
        Ok(_) => {
            app.marked.retain(|m| !entries.contains(m));
            let into = into.map(|id| app.named(&Pick::Project(id.into())));
            let done = match (into, app.opened()) {
                (Some(into), _) => format!("Put {what} in {into}"),
                (None, Some(from)) => format!("Took {what} out of '{}'", from.name),
                (None, None) => format!("Took {what} out"),
            };
            app.set_status(done, STATUS);
        }
        Err(e) => failed(app, "Not Moved", &e),
    }
}

/// Make a project, or rename one, as the dialog says: done, a new one is
/// open; refused, the dialog says why and stays.
pub async fn name(client: &mut Client, app: &mut App, what: &Naming, name: &str) {
    let done = match what {
        Naming::New {
            supervisor,
            entries,
        } => create(client, app, supervisor, entries, name).await,
        Naming::Rename { id, was } => {
            let change = ProjectChange::Name(name.into());
            let renamed = client.change_project(id, vec![change]).await;
            renamed.map(|project| {
                app.mode = Mode::Normal;
                app.upsert_project(project);
                app.set_status(format!("Renamed '{was}' to '{name}'"), STATUS);
            })
        }
    };
    if let (Err(e), Mode::NameProject(dialog)) = (done, &mut app.mode) {
        dialog.refused = Some(format!("{e:#}"));
    }
}

/// Make the project, with `entries` in it, and open it on the chat that
/// supervises it: a new chat has the keyboard, its agent starting. When that
/// agent cannot start, all is undone, and a notice says why. `Err`: nothing
/// was made.
async fn create(
    client: &mut Client,
    app: &mut App,
    supervisor: &Supervisor,
    entries: &[Pick],
    name: &str,
) -> Result<()> {
    let new = matches!(supervisor, Supervisor::New { .. });
    let supervisor = match supervisor {
        Supervisor::New { dir, .. } => Supervisor::New {
            dir: dir.clone(),
            provider: Some(crate::config::load_config()?.agent),
        },
        chat => chat.clone(),
    };
    let project = client.create_project(name, supervisor).await?;
    app.mode = Mode::Normal;
    let id = project.id.clone();
    let (chat, _) = match client.get_chat(&project.supervisor).await {
        Ok(chat) => chat,
        Err(e) => {
            failed(app, "Create Failed", &e);
            return Ok(());
        }
    };
    let from = app.project.clone();
    let placed = match entries {
        [] => Ok(()),
        _ => {
            let placed = client.place_in_project(Some(&id), targets(entries));
            placed.await.map(|_| ())
        }
    };
    if new {
        let current = SessionChoice::Current;
        let started = client.run_chat_agent(&chat, current, None, vec![]).await;
        if let Err(e) = started {
            let undone = async {
                client.close_project(&id).await?;
                client.close_chat(&chat.id).await?;
                if let (Some(from), false) = (&from, entries.is_empty()) {
                    let back = client.place_in_project(Some(from), targets(entries));
                    back.await?;
                }
                anyhow::Ok(())
            };
            let why = project::not_started(name, undone.await);
            failed(app, "Create Failed", &e.context(why));
            return Ok(());
        }
    }
    app.marked.retain(|m| !entries.contains(m));
    app.upsert_project(project);
    let agent = chat.id.clone();
    app.upsert_chat(chat);
    app.open_project(&id);
    app.reveal(&Pick::Chat(agent.clone()));
    app.select(&Pick::Chat(agent.clone()));
    let mut done = format!("Created project '{name}'");
    if new {
        app.mode = Mode::Terminal {
            agent: agent.clone(),
        };
        app.starting = Some(agent);
        done.push_str(": typing into the chat that supervises it");
    }
    app.set_status(done, STATUS);
    if let Err(e) = placed {
        let what = app.named_all(entries);
        let mut lines = vec![format!("The project is there, without {what}:")];
        lines.extend(format!("{e:#}").lines().map(str::to_string));
        app.notices.push(("Not Moved".into(), lines));
    }
    Ok(())
}

pub async fn close(client: &mut Client, app: &mut App, id: &str, name: &str) {
    match client.close_project(id).await {
        Ok(kept) => {
            app.remove_project(id);
            let mut done = format!("Closed project '{name}'");
            if let Some(kept) = kept {
                let kept = crate::shorten_home(&kept.display().to_string());
                done.push_str(&format!("; its file is kept: {kept}"));
            }
            app.set_status(done, STATUS);
        }
        Err(e) => failed(app, "Close Failed", &e),
    }
}

fn failed(app: &mut App, title: &str, e: &anyhow::Error) {
    app.mode = Mode::Notice {
        title: title.into(),
        lines: format!("{e:#}").lines().map(str::to_string).collect(),
    };
}

/// How many entries the name's dialog names, the others counted.
const NAMED: usize = 3;

pub fn render_name(frame: &mut Frame, app: &App, dialog: &NameProject) {
    let (title, lines, hint) = match &dialog.what {
        Naming::New {
            supervisor,
            entries,
        } => {
            let bold = |name: String| Span::raw(name).bold();
            let mut lines = vec![match supervisor {
                Supervisor::Chat(id) => Line::from(vec![
                    Span::raw("Supervised by the chat "),
                    bold(app.named(&Pick::Chat(id.clone()))),
                    Span::raw("."),
                ]),
                Supervisor::New { dir, .. } => Line::from(vec![
                    Span::raw("Supervised by a new chat on "),
                    bold(repo_name(dir)),
                    Span::raw("."),
                ]),
            }];
            if !entries.is_empty() {
                let names = entries.iter().take(NAMED).map(|e| app.named(e));
                let mut names: Vec<String> = names.collect();
                if entries.len() > NAMED {
                    names.push(format!("{} more", entries.len() - NAMED));
                }
                let last = names.pop().unwrap_or_default();
                let names = match names.is_empty() {
                    true => last,
                    false => format!("{} and {last}", names.join(", ")),
                };
                lines.push(Line::raw(format!("In it: {names}.")));
            }
            let hint = "It is one row in the list: enter opens it, esc comes back.";
            (" New Project ", lines, hint)
        }
        Naming::Rename { was, .. } => {
            let line = Line::from(vec![
                Span::raw("Another name for project "),
                Span::raw(was.clone()).bold(),
                Span::raw("."),
            ]);
            (" Rename Project ", vec![line], "What is in it stays.")
        }
    };
    let refused = dialog.refused.as_deref();
    moves::render_name_dialog(frame, title, lines, &dialog.name, refused, hint);
}

fn repo_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

pub fn render_close(frame: &mut Frame, app: &App, id: &str, name: &str) {
    let left = project::left(
        app.tasks_of(id).count(),
        app.chats_of(id).count(),
        app.shells_of(id).count(),
    );
    let lines = vec![
        Line::from(vec![
            Span::raw("Close project "),
            Span::raw(name.to_string()).bold(),
            Span::raw("?"),
        ]),
        Line::raw(left),
        Line::raw("No agent stops. The project's file is kept if it says anything."),
    ];
    ui::render_closing(frame, " Close Project ", lines);
}

/// What the pane shows on a project's row, in `rows` rows of `width`
/// columns: its branch, the chat that supervises it, its tasks, then its other
/// chats, each with its status; its shells are only counted.
pub fn pane(app: &App, project: &ProjectInfo, width: u16, rows: u16) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::get().muted);
    let id = project.id.as_str();
    let mut entries: Vec<(TaskStatus, String, String, bool)> = Vec::new();
    let chat = |chat: &Chat, what: &str| {
        let asleep = chat.info.snooze.is_some();
        let what = format!("{what} {}", chat.info.repo);
        (chat.status(), chat.info.label(), what, asleep)
    };
    let (supervisor, others): (Vec<&Chat>, Vec<&Chat>) = app
        .chats_of(id)
        .partition(|c| c.info.id == project.supervisor);
    let supervises = supervisor.into_iter().map(|c| chat(c, "supervises it, on"));
    entries.extend(supervises);
    entries.extend(app.tasks_of(id).map(|t| {
        let asleep = t.snooze.is_some();
        (t.status(), t.name.clone(), repo_group(t), asleep)
    }));
    entries.extend(others.into_iter().map(|c| chat(c, "chat on")));

    let enter = Line::styled("enter opens it, esc comes back here.", dim);
    let mut lines = vec![enter];
    if let Some(branch) = &project.branch {
        let merged = format!("Its tasks are merged into the branch {branch}.");
        lines.push(Line::styled(merged, dim));
    }
    lines.push(Line::raw(""));
    let names = entries
        .iter()
        .map(|(_, name, ..)| Span::raw(name).width())
        .max();
    let names = names.unwrap_or(0).min(usize::from(width) / 2);
    let shells = app.shells_of(id).count();
    let mut below = Vec::new();
    if shells > 0 {
        below.push(crate::shell::count(shells));
    }
    let room = usize::from(rows).saturating_sub(lines.len() + usize::from(shells > 0));
    let shown = match entries.len() <= room {
        true => entries.len(),
        false => room.saturating_sub(1),
    };
    if shown < entries.len() {
        below.insert(0, format!("{} more", entries.len() - shown));
    }
    for (status, name, what, asleep) in entries.drain(..shown) {
        let mut line = status_cell(status, app.spin);
        let pad = 11usize.saturating_sub(line.width());
        let style = line.style;
        for span in &mut line.spans {
            span.style = style.patch(span.style);
        }
        line.style = Style::new();
        line.spans.push(Span::raw(" ".repeat(pad)));
        let name = ellipsize(Line::raw(name), names as u16);
        let pad = names.saturating_sub(name.width()) + 2;
        line.spans.extend(name.spans);
        line.spans.push(Span::raw(" ".repeat(pad)));
        line.spans.push(Span::styled(what, dim));
        if asleep {
            line.spans.push(Span::styled(" · snoozed", dim));
        }
        lines.push(line);
    }
    if !below.is_empty() {
        lines.push(Line::styled(format!("and {}", below.join(", ")), dim));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::{apply_event, handle_key_event, handle_mouse};
    use super::*;
    use crate::config::{Config, CustomCommand};
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use serde_json::json;
    use tam_proto::{ChatInfo, Event, TaskInfo};

    fn project(id: &str, name: &str, supervisor: &str) -> ProjectInfo {
        let info = json!({"id": id, "name": name, "supervisor": supervisor, "created_at": 0,
            "file": format!("/d/projects/{id}/project.md"), "max_agents": 4});
        serde_json::from_value(info).unwrap()
    }

    /// Task `name` with a member in each of these repositories; a member's id
    /// is `m-<task>-<repository>`.
    fn task_info(name: &str, repos: &[&str], project: Option<&str>) -> TaskInfo {
        let members: Vec<serde_json::Value> = repos
            .iter()
            .map(|repo| {
                json!({"id": format!("m-{name}-{repo}"), "name": repo, "repo": repo,
                    "repo_root": format!("/src/{repo}"), "branch": name,
                    "dir": format!("/w/{repo}--{name}")})
            })
            .collect();
        let info = json!({"name": name, "members": members, "created_at": 0,
            "project": project});
        serde_json::from_value(info).unwrap()
    }

    fn chat_info(id: &str, repo: &str, project: Option<&str>) -> ChatInfo {
        let info = json!({"id": id, "repo": repo, "dir": format!("/src/{repo}"),
            "created_at": 0, "keep": false, "project": project});
        serde_json::from_value(info).unwrap()
    }

    fn shell_info(id: &str, member: Option<&str>, project: Option<&str>) -> ShellInfo {
        let info = json!({"id": id, "member": member, "dir": "/src/api", "repo": "api",
            "number": 1, "pid": 1, "opened_at": 0, "viewers": 0, "project": project});
        serde_json::from_value(info).unwrap()
    }

    fn agent(id: &str, state: &str, since: u64) -> tam_proto::AgentInfo {
        let agent = json!({"id": id, "provider": "claude", "dir": "/w", "state": state,
            "state_since": since, "pid": 1, "uptime_secs": 0});
        serde_json::from_value(agent).unwrap()
    }

    /// Two projects, and what is in none. `catalog` (`p-1`): the chat `c-1`
    /// supervises it; the tasks `feat` (api, web, a shell in api's worktree)
    /// and `page`, the chat `c-4`, the shell `sh-1`. `billing` (`p-2`): `c-3`
    /// supervises it; the task `bill`. In none: the chat `c-2`, the shell
    /// `sh-2` and the task `ops`.
    fn app() -> App {
        let (one, two) = (Some("p-1"), Some("p-2"));
        let mut app = App::new();
        app.set_projects(vec![
            project("p-1", "catalog", "c-1"),
            project("p-2", "billing", "c-3"),
        ]);
        let chats = [
            chat_info("c-1", "api", one),
            chat_info("c-2", "web", None),
            chat_info("c-3", "api", two),
            chat_info("c-4", "web", one),
        ];
        app.set_chats(chats.map(|info| Chat::new(info, &[])).into());
        app.set_shells(vec![
            shell_info("sh-1", None, one),
            shell_info("sh-2", None, None),
            shell_info("sh-3", Some("m-feat-api"), None),
        ]);
        let tasks = [
            task_info("feat", &["api", "web"], one),
            task_info("page", &["web"], one),
            task_info("bill", &["api"], two),
            task_info("ops", &["ops"], None),
        ];
        app.set_tasks(tasks.map(|info| Task::from_info(info, &[])).into());
        app.selected = 0;
        app.sync_focus();
        app
    }

    fn task(name: &str) -> Pick {
        Pick::Task(name.into())
    }

    fn chat(id: &str) -> Pick {
        Pick::Chat(id.into())
    }

    fn shell(id: &str) -> Pick {
        Pick::Shell(id.into())
    }

    fn row(id: &str) -> Pick {
        Pick::Project(id.into())
    }

    fn list(app: &App) -> Vec<Pick> {
        app.visible_entries().iter().map(Entry::pick).collect()
    }

    fn select(app: &mut App, pick: Pick) {
        app.select(&pick);
        app.sync_focus();
        assert_eq!(app.pick(), Some(pick));
    }

    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Action {
        let action = handle_key_event(KeyEvent::new(code, modifiers), app, &Config::default());
        app.sync_focus();
        action
    }

    fn press(app: &mut App, code: KeyCode) -> Action {
        key(app, code, KeyModifiers::NONE)
    }

    fn press_char(app: &mut App, c: char) -> Action {
        press(app, KeyCode::Char(c))
    }

    fn status(app: &mut App) -> String {
        assert!(matches!(app.mode, Mode::Normal));
        app.status_message().unwrap_or_default().to_string()
    }

    /// The items of the list `P` opened.
    fn offered(app: &App) -> Vec<&str> {
        match &app.mode {
            Mode::PickProject(dialog) => {
                let items = dialog.picker.items.iter();
                items.map(|i| i.display.as_str()).collect()
            }
            _ => panic!("no list of projects: {:?}", app.status),
        }
    }

    fn naming(app: &App) -> (&Naming, &str) {
        match &app.mode {
            Mode::NameProject(dialog) => (&dialog.what, dialog.name.value()),
            _ => panic!("no name asked: {:?}", app.status),
        }
    }

    #[test]
    fn enter_opens_a_project_and_esc_comes_back() {
        let mut app = app();
        let main = [
            row("p-1"),
            row("p-2"),
            chat("c-2"),
            shell("sh-2"),
            task("ops"),
        ];
        assert_eq!(list(&app), main);
        assert!(matches!(press(&mut app, KeyCode::Enter), Action::None));
        assert_eq!(app.opened().unwrap().name, "catalog");
        let inside = [
            chat("c-1"),
            task("feat"),
            shell("sh-3"),
            task("page"),
            chat("c-4"),
            shell("sh-1"),
        ];
        assert_eq!(list(&app), inside);
        assert_eq!(app.pick(), Some(chat("c-1")), "the chat that supervises it");
        assert_eq!(app.focused().unwrap().id(), "c-1", "the pane shows it");

        // Back on its row; opened again, where it was left.
        select(&mut app, task("page"));
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.pick(), list(&app)), (Some(row("p-1")), main.to_vec()));
        select(&mut app, row("p-2"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.pick(), Some(chat("c-3")), "another has its own place");
        assert_eq!(list(&app), [chat("c-3"), task("bill")]);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.pick(), Some(row("p-2")));
        select(&mut app, row("p-1"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.pick(), Some(task("page")));
        // Unless it is gone meanwhile.
        press(&mut app, KeyCode::Esc);
        app.remove_task("page");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.pick(), Some(chat("c-1")));

        // The leave key goes out of the pane, then of the project; in the main
        // view it has nothing to leave.
        app.update_agent(agent("c-1", "ready", 1));
        press(&mut app, KeyCode::Enter);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "c-1"));
        for open in [true, false, false] {
            key(&mut app, KeyCode::Char(']'), KeyModifiers::CONTROL);
            assert!(matches!(app.mode, Mode::Normal));
            assert_eq!(app.project.is_some(), open);
        }
        assert_eq!(app.pick(), Some(row("p-1")));
    }

    #[test]
    fn esc_takes_the_filter_then_the_marks_then_leaves() {
        let mut app = app();
        app.open_project("p-1");
        select(&mut app, task("page"));
        press_char(&mut app, ' ');
        app.filter = TextInput::from("page");
        press(&mut app, KeyCode::Esc);
        assert!(app.filter.is_empty());
        assert_eq!(app.pick(), Some(task("page")), "still on what it found");
        assert_eq!(app.marks(), [task("page")]);
        press(&mut app, KeyCode::Esc);
        assert!(app.marked.is_empty() && app.project.is_some());
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.project, None);

        // Marks belong to their view: those of another neither count nor go.
        select(&mut app, task("ops"));
        press_char(&mut app, ' ');
        app.open_project("p-1");
        assert!(app.marks().is_empty());
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            (app.project.as_ref(), app.marks()),
            (None, vec![task("ops")])
        );
        press(&mut app, KeyCode::Esc);
        assert!(app.marked.is_empty());
    }

    #[test]
    fn the_filter_stays_where_it_finds_something() {
        let mut app = app();
        // Something in it: the project's row, then what was looked for.
        app.filter = TextInput::from("page");
        assert_eq!(list(&app), [row("p-1")]);
        app.selected = 0;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.filter.value(), "page");
        assert_eq!(
            (list(&app), app.pick()),
            (vec![task("page")], Some(task("page")))
        );
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        // Its name: all of what is in it.
        app.filter = TextInput::from("catal");
        assert_eq!(list(&app), [row("p-1")]);
        app.selected = 0;
        press(&mut app, KeyCode::Enter);
        assert!(app.filter.is_empty());
        assert_eq!(list(&app).len(), 6);
    }

    #[test]
    fn what_the_daemon_tells_moves_entries_between_views() {
        let mut app = app();
        let updated = |app: &mut App, name: &str, repos: &[&str], project: Option<&str>| {
            let task = task_info(name, repos, project);
            apply_event(app, Event::TaskUpdated { task });
            app.sync_focus();
        };
        // The selected one goes into a project: the selection is on its row.
        select(&mut app, task("ops"));
        updated(&mut app, "ops", &["ops"], Some("p-2"));
        assert_eq!(app.pick(), Some(row("p-2")));
        assert!(!list(&app).contains(&task("ops")));
        // Another one comes out: the selection stays.
        updated(&mut app, "ops", &["ops"], None);
        assert_eq!(app.pick(), Some(row("p-2")));
        assert_eq!(list(&app).last(), Some(&task("ops")));

        // Taken out of the open project: the selection stays in it.
        app.open_project("p-1");
        select(&mut app, task("page"));
        updated(&mut app, "page", &["web"], None);
        assert_eq!(app.project.as_deref(), Some("p-1"));
        assert_eq!(app.pick(), Some(chat("c-4")), "now in its place");

        // Typed into, it is followed, and the keyboard with it.
        app.update_agent(agent("m-feat-web", "working", 1));
        select(&mut app, task("feat"));
        app.mode = Mode::Terminal {
            agent: "m-feat-web".into(),
        };
        let mut at = |project: Option<&str>| {
            updated(&mut app, "feat", &["api", "web"], project);
            app.check_typing();
            assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-feat-web"));
            assert_eq!(app.pick(), Some(task("feat")));
            assert_eq!(app.project.as_deref(), project);
        };
        at(None);
        at(Some("p-2"));
        app.mode = Mode::Normal;

        // A project made from the selected chat, elsewhere: its row.
        app.leave_project();
        select(&mut app, chat("c-2"));
        let made = project("p-3", "search", "c-2");
        apply_event(&mut app, Event::ProjectCreated { project: made });
        assert_eq!(app.pick(), Some(chat("c-2")), "told of the chat after");
        let chat = chat_info("c-2", "web", Some("p-3"));
        apply_event(&mut app, Event::ChatUpdated { chat });
        assert_eq!(app.pick(), Some(row("p-3")));
        // A project it has not heard of yet: in the main view meanwhile.
        updated(&mut app, "ops", &["ops"], Some("p-9"));
        assert!(list(&app).contains(&task("ops")));
        let renamed = project("p-3", "find", "c-2");
        apply_event(&mut app, Event::ProjectUpdated { project: renamed });
        assert_eq!(app.selected_project().unwrap().name, "find");
    }

    #[test]
    fn a_task_is_compared_with_the_branch_of_its_project() {
        let mut app = app();
        app.open_project("p-1");
        let compared = |app: &mut App| {
            let mut seen = Vec::new();
            while let Some((id, _, target)) = app.branch_due() {
                app.set_branch(id.clone(), Err("no".into()));
                seen.push((id, target));
            }
            seen.sort();
            seen
        };
        let with = |target: [Option<&str>; 3]| {
            let ids = ["m-feat-api", "m-feat-web", "m-page-web"];
            let each = ids.into_iter().zip(target);
            each.map(|(id, target)| (id.to_string(), target.map(str::to_string)))
                .collect::<Vec<_>>()
        };
        assert_eq!(compared(&mut app), with([None; 3]));
        // Its tasks are looked at again at once, but the one on that branch.
        let mut goal = project("p-1", "catalog", "c-1");
        goal.branch = Some("page".into());
        let event = Event::ProjectUpdated { project: goal };
        apply_event(&mut app, event.clone());
        let page = Some("page");
        assert_eq!(compared(&mut app)[..], with([page, page, None])[..2]);
        apply_event(&mut app, event);
        assert_eq!(compared(&mut app), []);
        // Taken out of the project, a task goes to the default branch again.
        let task = task_info("feat", &["api", "web"], None);
        apply_event(&mut app, Event::TaskUpdated { task });
        app.leave_project();
        let on_main = [
            ("m-feat-api".to_string(), None),
            ("m-feat-web".into(), None),
        ];
        assert_eq!(compared(&mut app)[..2], on_main);
    }

    #[test]
    fn closing_a_project_puts_its_entries_back() {
        // `d` on its row asks first.
        for (answer, closes) in [('y', true), ('n', false)] {
            let mut app = app();
            press_char(&mut app, 'd');
            assert!(matches!(&app.mode, Mode::ConfirmCloseProject { id, .. } if id == "p-1"));
            let action = press_char(&mut app, answer);
            assert_eq!(
                matches!(&action, Action::CloseProject { id, .. } if id == "p-1"),
                closes
            );
            assert!(matches!(app.mode, Mode::Normal));
        }

        // Closed elsewhere while it is open: what was in it is in the main
        // view, the same entry selected.
        let mut app = app();
        app.open_project("p-1");
        select(&mut app, task("page"));
        press_char(&mut app, ' ');
        let id = "p-1".to_string();
        apply_event(&mut app, Event::ProjectClosed { id });
        assert!(status(&mut app).contains("Project 'catalog' was closed"));
        assert_eq!(
            (app.project.as_ref(), app.pick()),
            (None, Some(task("page")))
        );
        assert_eq!(app.marks(), [task("page")]);
        for entry in [chat("c-1"), chat("c-4"), shell("sh-1"), task("feat")] {
            assert!(list(&app).contains(&entry), "{entry:?}");
        }
        // Not the one on screen: the selection stays.
        let id = "p-2".to_string();
        apply_event(&mut app, Event::ProjectClosed { id });
        assert_eq!(app.pick(), Some(task("page")));
        assert!(list(&app).contains(&task("bill")));
    }

    #[test]
    fn p_puts_what_is_marked_or_selected_in_a_project() {
        let mut app = app();
        // In the main view: a new one, or one of those there are.
        select(&mut app, task("ops"));
        press_char(&mut app, 'P');
        assert_eq!(offered(&app), ["+ new project", "catalog", "billing"]);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&action, Action::PlaceInProject { into: Some(into), entries }
            if into == "p-2" && *entries == [task("ops")])
        );
        assert!(matches!(app.mode, Mode::Normal));

        // Several marked, `P` pressed on a project's row: it is highlighted.
        for entry in [task("ops"), chat("c-2"), shell("sh-2")] {
            select(&mut app, entry);
            press_char(&mut app, ' ');
        }
        select(&mut app, row("p-2"));
        press_char(&mut app, 'P');
        let action = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&action, Action::PlaceInProject { into: Some(into), entries }
            if into == "p-2" && entries.len() == 3)
        );

        // Inside: another project, or none; not the one it is in.
        app.open_project("p-1");
        select(&mut app, chat("c-4"));
        press_char(&mut app, 'P');
        assert_eq!(
            offered(&app),
            ["+ new project", "billing", "take out of catalog"]
        );
        // Typing filters, esc closes.
        for c in "take".chars() {
            press_char(&mut app, c);
        }
        let action = press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&action, Action::PlaceInProject { into: None, entries }
            if *entries == [chat("c-4")])
        );
        press_char(&mut app, 'P');
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal) && app.project.is_some());

        // What cannot be moved says why.
        for (entry, why) in [
            (chat("c-1"), "It supervises 'catalog'"),
            (shell("sh-3"), "P on the task moves both"),
        ] {
            select(&mut app, entry);
            app.status = None;
            press_char(&mut app, 'P');
            assert!(status(&mut app).contains(why));
        }
    }

    #[test]
    fn a_new_project_has_a_chat_to_supervise_it() {
        let new = |app: &mut App| {
            press_char(app, 'P');
            press(app, KeyCode::Enter)
        };
        let by = |id: &str| Supervisor::Chat(id.into());

        // On a chat: that one, its name offered.
        let mut app = app();
        app.chats[1].info.name = Some("search".into());
        select(&mut app, chat("c-2"));
        new(&mut app);
        let what = Naming::New {
            supervisor: by("c-2"),
            entries: vec![],
        };
        assert_eq!(naming(&app), (&what, "search"));
        // Not without a name; what is typed or pasted is one.
        key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter);
        let refused = |app: &App| match &app.mode {
            Mode::NameProject(dialog) => dialog.refused.is_some(),
            _ => false,
        };
        assert!(refused(&app));
        super::super::paste_into_prompt("find \n", &mut app, &Config::default());
        assert!(!refused(&app));
        let action = press(&mut app, KeyCode::Enter);
        assert!(matches!(&action, Action::NameProject { what: w, name }
            if *w == what && name == "find"));
        assert!(matches!(app.mode, Mode::NameProject(_)), "until it is made");
        press(&mut app, KeyCode::Esc);

        // With other entries marked: they go in it.
        for entry in [task("ops"), chat("c-2")] {
            select(&mut app, entry);
            press_char(&mut app, ' ');
        }
        new(&mut app);
        let what = Naming::New {
            supervisor: by("c-2"),
            entries: vec![task("ops")],
        };
        assert_eq!(naming(&app).0, &what);
        app.mode = Mode::Normal;
        press(&mut app, KeyCode::Esc);

        // No chat among them, or nothing at all (a project's row): one is made,
        // on a repository to pick.
        select(&mut app, task("ops"));
        let action = new(&mut app);
        let picking = |action: &Action, with: &[Pick]| matches!(action, Action::PickRepo(Purpose::Project(entries)) if entries == with);
        assert!(picking(&action, &[task("ops")]));
        select(&mut app, row("p-1"));
        assert!(picking(&press_char(&mut app, 'P'), &[]));
        // The first item is the repository of what goes in it.
        let (on, label) = here(&app, &[task("bill")]).unwrap();
        assert!(matches!(on, ShellPlace::Checkout(dir) if dir == Path::new("/src/api")));
        assert_eq!(label, "api");
        picked(&mut app, "/src/api".into(), vec![task("bill")]);
        assert!(
            matches!(naming(&app).0, Naming::New { supervisor: Supervisor::New { dir, .. }, entries }
            if dir == Path::new("/src/api") && *entries == [task("bill")])
        );
        app.mode = Mode::Normal;

        // Of two chats marked, the selected one; neither selected: a new one.
        app.open_project("p-1");
        apply_event(
            &mut app,
            Event::ChatCreated {
                chat: chat_info("c-5", "api", Some("p-1")),
            },
        );
        app.marked = vec![chat("c-4"), chat("c-5")];
        select(&mut app, chat("c-5"));
        new(&mut app);
        let what = Naming::New {
            supervisor: by("c-5"),
            entries: vec![chat("c-4")],
        };
        assert_eq!(naming(&app).0, &what);
        app.mode = Mode::Normal;
        select(&mut app, task("page"));
        assert!(picking(&new(&mut app), &[chat("c-4"), chat("c-5")]));
    }

    #[test]
    fn a_project_s_row_has_its_own_keys() {
        let mut app = app();
        press_char(&mut app, 'N');
        let what = Naming::Rename {
            id: "p-1".into(),
            was: "catalog".into(),
        };
        assert_eq!(naming(&app), (&what, "catalog"));
        press_char(&mut app, 's');
        let action = press(&mut app, KeyCode::Enter);
        assert!(matches!(&action, Action::NameProject { what: w, name }
            if *w == what && name == "catalogs"));
        app.mode = Mode::Normal;

        // Snoozed and woken as a whole, by its id.
        assert!(matches!(press_char(&mut app, 'z'), Action::None));
        assert!(matches!(&app.mode, Mode::Snooze(dialog) if dialog.target == "p-1"));
        app.mode = Mode::Normal;
        let mut asleep = project("p-1", "catalog", "c-1");
        asleep.snooze = Some(Box::new(tam_proto::Snooze { at: 0, until: None }));
        apply_event(&mut app, Event::ProjectUpdated { project: asleep });
        app.fold_snoozed(true);
        select(&mut app, row("p-1"));
        assert!(
            matches!(press_char(&mut app, 'z'), Action::Wake { target, .. } if target == "p-1")
        );

        // What is for an agent, a task or a chat does nothing there.
        for c in ['f', 'x', 'v', 'h', 'l', 'p', ' ', 'S'] {
            assert!(matches!(press_char(&mut app, c), Action::None), "{c}");
            assert!(matches!(app.mode, Mode::Normal), "{c}");
        }
        assert!(app.marked.is_empty() && app.focused().is_none());
        app.sync_focus();
        assert_eq!(app.peek_agent(), None);
        let command = CustomCommand {
            name: "log".into(),
            key: "o".into(),
            command: "true".into(),
        };
        assert!(matches!(
            super::super::custom_command(&app, &command),
            Action::None
        ));
    }

    #[test]
    fn the_chat_that_supervises_stays_with_its_project() {
        let mut app = app();
        app.open_project("p-1");
        for (c, why) in [
            ('d', "It supervises 'catalog': esc, then d on the project"),
            ('p', "It supervises 'catalog': never closed by itself"),
            ('z', "It supervises 'catalog': esc, then z on the project"),
            (' ', "supervises 'catalog'"),
        ] {
            app.status = None;
            assert!(matches!(press_char(&mut app, c), Action::None));
            let said = status(&mut app);
            assert!(said.contains(why), "{c}: {said}");
        }
        assert!(app.marked.is_empty());
        // One marked loses its mark once it supervises.
        app.marked = vec![chat("c-2"), chat("c-4")];
        let mut catalog = app.find_project("p-1").unwrap().clone();
        catalog.supervisor = "c-4".into();
        app.upsert_project(catalog.clone());
        assert_eq!(app.marked, [chat("c-2")]);
        catalog.supervisor = "c-1".into();
        app.upsert_project(catalog);
        // `N` still renames the chat.
        press_char(&mut app, 'N');
        assert!(matches!(&app.mode, Mode::RenameChat { id, .. } if id == "c-1"));
    }

    #[test]
    fn a_goes_to_a_question_inside_a_project() {
        let mut app = app();
        app.update_agent(agent("m-bill-api", "question", 10));
        app.update_agent(agent("c-2", "blocked", 20));
        press_char(&mut app, 'a');
        assert_eq!(app.project.as_deref(), Some("p-2"));
        assert_eq!(app.pick(), Some(task("bill")));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-bill-api"));
        // The next one is in the main view.
        app.mode = Mode::Normal;
        app.sync_focus();
        app.peek = super::super::Peek::default();
        assert_eq!(app.requests().len(), 2);
        app.reveal(&chat("c-2"));
        assert_eq!(app.project, None);
        // A snoozed project's agents wait on nobody.
        app.projects[1].snooze = Some(Box::new(tam_proto::Snooze { at: 0, until: None }));
        let waiting: Vec<&str> = app.requests().iter().map(|a| a.id.as_str()).collect();
        assert_eq!(waiting, ["c-2"]);
    }

    #[test]
    fn a_click_selects_a_project_and_a_second_one_opens_it() {
        let mut app = app();
        let draw = |app: &mut App| {
            let backend = ratatui::backend::TestBackend::new(100, 30);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui::render(frame, app)).unwrap();
        };
        let click = |app: &mut App, entry: usize| {
            draw(app);
            let is = |row: &Option<(usize, Option<String>)>| {
                row.as_ref().is_some_and(|(index, _)| *index == entry)
            };
            let row = app.hits.rows.iter().position(is).expect("a row");
            let mouse = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: app.hits.list.x + 20,
                row: app.hits.list.y + row as u16,
                modifiers: KeyModifiers::NONE,
            };
            handle_mouse(mouse, app);
            app.sync_focus();
        };
        click(&mut app, 1);
        assert_eq!((app.pick(), app.project.as_ref()), (Some(row("p-2")), None));
        click(&mut app, 1);
        assert_eq!(app.project.as_deref(), Some("p-2"));
        // In the list `P` opens too.
        select(&mut app, task("bill"));
        press_char(&mut app, 'P');
        draw(&mut app);
        let (area, first) = app.hits.picker.expect("the list's items");
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 1,
            row: area.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(mouse, &mut app);
        assert!(matches!(&app.mode, Mode::PickProject(dialog)
            if dialog.picker.selected == first + 1));
    }
}
