//! Projects (#116): the requests about them, and where what is created goes.
//! The ledger keeps the projects with their tasks and chats
//! (`ledger/projects.rs`); a shell's project is with the shell, in memory. A
//! shell in a member's worktree has none of its own: it is where its task is.
//!
//! What agents may do. The one that supervises a project gives it another name
//! or a branch, puts what is in no project in it, takes out what is in it, and
//! drops its tasks when nothing is lost with them. A chat's agent makes a
//! project of its own chat. The rest is the user's: who supervises, how many
//! agents run at once, what they do without asking, closing, and moving things
//! between projects, by a merge of tasks too. As for `tam ask`, who calls is
//! what `$TAM_AGENT_ID` says: a guard, an agent that unsets it passes for the
//! user.
//!
//! The agents that run are told of what changes for them (`Change`): that their
//! task or chat is in a project, or no longer, who supervises it, which branch
//! their work goes to; and the one that supervises, what others change, put,
//! drop or merge in it.

use std::path::PathBuf;
use std::sync::Arc;

use tam_proto::{AgentState, Event, Placed, ProjectChange, ProjectInfo, Response, TaskInfo};
use tokio::sync::Mutex;
use tracing::{info, warn};

use super::{main_checkout, run_git, Change, DaemonState};
use crate::ledger::{now, Entry, Owner, Supervisor};
use crate::provider::TaskAccess;
use crate::shell::{Place, Shell};
use crate::{peers, project};

fn error(message: impl Into<String>) -> Response {
    let message = message.into();
    Response::Error { message }
}

fn reply(project: ProjectInfo) -> Response {
    let project = Box::new(project);
    let kept = None;
    Response::Project { project, kept }
}

impl DaemonState {
    /// Who sent a request about projects: `None` is the user. An agent of no
    /// task nor chat (its own is gone) is refused: it is not the user.
    fn caller(&self, from: Option<&str>) -> Result<Option<Owner>, String> {
        let Some(id) = from else {
            return Ok(None);
        };
        let owner = self
            .sender_member(from)
            .and_then(|id| self.ledger.owner(&id));
        match owner {
            Some(owner) => Ok(Some(owner)),
            None => Err(format!("agent '{id}' is no task member's nor chat's")),
        }
    }

    /// The project (its id) that something new is part of: the one asked for
    /// (its id or name), else the one of the agent that creates it. An agent
    /// of a project creates nothing in another.
    pub(super) fn project_for(
        &self,
        asked: Option<&str>,
        from: Option<&str>,
    ) -> Result<Option<String>, String> {
        let caller = self.sender_member(from);
        let own = caller.and_then(|id| self.ledger.project_of(&id));
        let Some(asked) = asked else {
            return Ok(own.map(|p| p.id));
        };
        let asked = self.ledger.resolve_project(asked);
        let asked = asked.map_err(|e| format!("{e:#}"))?;
        match own.filter(|own| own.id != asked.id) {
            Some(own) => Err(format!(
                "you work in project '{}': only the user starts something in another one",
                own.name
            )),
            None => Ok(Some(asked.id)),
        }
    }

    /// The shells of project `id` that are not in a worktree.
    fn shells_of_project(&self, id: &str) -> Vec<String> {
        let mut shells: Vec<(&String, &Shell)> = self.shells.iter().collect();
        shells.retain(|(_, shell)| shell.project() == Some(id));
        shells.sort_by_key(|(_, shell)| shell.seq());
        shells.into_iter().map(|(id, _)| id.clone()).collect()
    }

    /// Id of the project a shell is part of: its own, or that of the task whose
    /// worktree it is in.
    pub(super) fn shell_project(&self, shell: &Shell) -> Option<String> {
        match shell.member() {
            Some(member) => self.ledger.project_of(member).map(|p| p.id),
            None => shell.project().map(str::to_string),
        }
    }

    fn place_shell(&mut self, id: &str, project: Option<&str>) {
        if let Some(shell) = self.shells.get_mut(id) {
            shell.set_project(project.map(str::to_string));
            let shell = shell.info(id);
            self.broadcast(Event::ShellUpdated { shell });
        }
    }

    /// Tell clients of the chats of project `id`, whose `closes_at` follows its
    /// snooze.
    pub(super) fn project_chats_changed(&self, id: &str) {
        for entry in self.ledger.project_entries(id) {
            if matches!(entry, Entry::Chat(_)) {
                self.entry_changed(&entry);
            }
        }
    }

    fn project_name(&self, id: &str) -> Option<String> {
        self.ledger.project(id).map(|p| p.name)
    }

    fn ensure_project(&self, project: &ProjectInfo) {
        if let Err(e) = project::ensure(project) {
            warn!(project = %project.id, "cannot make the project's file: {e:#}");
        }
    }

    /// Why the agent of `by` may not drop `task`; `None`: it may. Only one that
    /// supervises a project is held back: to that project's tasks, and never
    /// with `force`, as the work lost with a task is the user's.
    pub(super) fn may_not_drop(&self, by: &str, task: &str, force: bool) -> Option<String> {
        let own = self.ledger.supervised_by(by)?;
        let entry = Entry::Task(task.to_string());
        if self.ledger.entry_project(&entry) != Some(own.id.as_str()) {
            return Some(format!(
                "you supervise project '{}', and task '{task}' is not part of it: only the user \
                 drops it",
                own.name
            ));
        }
        force.then(|| {
            format!(
                "you supervise project '{}': only the user drops a task with --force, as the work \
                 that is lost with it is theirs",
                own.name
            )
        })
    }
}

impl DaemonState {
    /// What the agent of `id` (a member or a chat) is told when its session
    /// starts: what it is and who it works with.
    pub(super) fn session_note(&self, id: &str) -> Option<String> {
        // Those of its start: it has no others until the next one.
        let rules = self.agents.get(id).map(|agent| agent.rules().to_vec());
        let rules = rules.unwrap_or_default();
        let Some(project) = self.ledger.supervised_by(id) else {
            let access = TaskAccess {
                rules,
                ..self.access(id)
            };
            return peers::session_note(&self.ledger, id, &access);
        };
        let who = peers::chat_is(&self.ledger.chat(id)?);
        let instructions = project::Instructions::load();
        Some(project::supervisor_note(
            &project,
            &who,
            &rules,
            &self.inside(&project),
            instructions.as_ref(),
        ))
    }

    /// What is in the project, for the one that supervises it: a line for each
    /// agent, with what it does now.
    fn inside(&self, project: &ProjectInfo) -> Vec<String> {
        let mut lines = Vec::new();
        for entry in self.ledger.project_entries(&project.id) {
            match entry {
                Entry::Task(name) => {
                    let task = self.ledger.task(&name);
                    lines.extend(task.iter().flat_map(|t| self.member_lines(project, t)));
                }
                Entry::Chat(id) if id != project.supervisor => {
                    lines.extend(self.ledger.chat(&id).map(|chat| {
                        let (chat, repo) = (peers::chat_name(&chat), chat.repo);
                        let does = self.does(&id, &id);
                        format!("\n- {chat}: on the main checkout of {repo}; {does}")
                    }));
                }
                Entry::Chat(_) | Entry::Project(_) => {}
            }
        }
        lines
    }

    fn member_lines(&self, project: &ProjectInfo, task: &TaskInfo) -> Vec<String> {
        let line = |member| {
            let address = self.ledger.address(&project.supervisor, task, member);
            let line = peers::member_line(&address, member);
            format!("{line}; {}", self.does(&member.id, &address))
        };
        task.members.iter().map(line).collect()
    }

    /// What the agent of `id` does now; `name` is what `tam` takes for it.
    fn does(&self, id: &str, name: &str) -> String {
        let Some(agent) = self.agents.get(id) else {
            return match self.ledger.runs_of(id).is_empty() {
                true => format!("its agent never ran (tam run {name} -p \"<prompt>\" starts it)"),
                false => format!("its agent does not run (tam run {name} resumes its session)"),
            };
        };
        match agent.current_state() {
            AgentState::Working => "at work".into(),
            AgentState::Ready if agent.is_busy() => "at work".into(),
            AgentState::Ready | AgentState::Idle => "at its prompt".into(),
            AgentState::Question => format!("asks a question (tam ask read {name})"),
            AgentState::Blocked => "waits for the user to approve something".into(),
            AgentState::Error => "its last turn failed".into(),
        }
    }

    /// What an entry is, in a word, and the ids its agents run for (its
    /// members', or the chat's).
    fn agents_of(&self, entry: &Entry) -> (&'static str, Vec<String>) {
        match entry {
            Entry::Task(name) => ("task", self.ledger.member_ids(name)),
            Entry::Chat(id) => ("chat", vec![id.clone()]),
            Entry::Project(_) => ("project", Vec::new()),
        }
    }

    /// Tell the agents of an entry that something changed for it: `text`
    /// follows `This task`, or `This chat`.
    fn tell_entry(&mut self, entry: &Entry, text: &str, with_note: bool) {
        let (what, ids) = self.agents_of(entry);
        for id in ids {
            let text = format!("[tam] This {what} {text}");
            self.note_change(&id, Change { text, with_note });
        }
    }

    /// Tell the agent that supervises project `id` what the agent of `by`
    /// (`None`: the user) changed in it, unless that is itself.
    pub(super) fn tell_supervisor(&mut self, id: &str, by: Option<&str>, text: &str) {
        let supervisor = self.ledger.project(id).map(|p| p.supervisor);
        if let Some(chat) = supervisor.filter(|chat| by != Some(chat)) {
            let text = format!("[tam] {text}");
            let with_note = false;
            self.note_change(&chat, Change { text, with_note });
        }
    }

    /// Something of project `id` is gone, by the agent of `by` (`None`: not an
    /// agent's doing): the one that supervises it is told, unless a report
    /// tells it already (`told`: to whom one goes).
    pub(super) fn dropped_from(&mut self, id: &str, told: &[String], by: Option<&str>, text: &str) {
        let supervisor = self.ledger.project(id).map(|p| p.supervisor);
        if supervisor.is_some_and(|chat| !told.contains(&chat)) {
            self.tell_supervisor(id, by, text);
        }
    }

    /// `new` members (by id) of `task` were made: if it is in a project, the
    /// one that supervises it is told, and waits for their first result.
    pub(super) fn in_project_now(&mut self, task: &TaskInfo, new: &[String], by: Option<&str>) {
        let project = task
            .project
            .as_deref()
            .and_then(|id| self.ledger.project(id));
        let Some(project) = project else {
            return;
        };
        for id in new {
            self.owes_first_result(id);
        }
        let lines: Vec<String> = task
            .members
            .iter()
            .filter(|m| new.contains(&m.id))
            .map(|m| peers::member_line(&self.ledger.address(&project.supervisor, task, m), m))
            .collect();
        let who = self.who(by);
        let text = match new.len() == task.members.len() {
            true => format!(
                "{who} made task {} in the project:{}",
                task.name,
                lines.concat()
            ),
            false => format!("{who} added to task {}:{}", task.name, lines.concat()),
        };
        self.tell_supervisor(&project.id, by, &text);
    }

    /// [`Self::tell_supervisor`] for each of these projects (ids), once each.
    pub(super) fn tell_supervisors(
        &mut self,
        projects: Vec<Option<String>>,
        by: Option<&str>,
        text: &str,
    ) {
        let mut projects: Vec<String> = projects.into_iter().flatten().collect();
        projects.sort();
        projects.dedup();
        for id in projects {
            self.tell_supervisor(&id, by, text);
        }
    }
}

pub(super) async fn handle_create(
    state: &Arc<Mutex<DaemonState>>,
    name: &str,
    supervisor: tam_proto::Supervisor,
    from: Option<&str>,
) -> Response {
    enum Who {
        Chat(String),
        New(PathBuf, String),
    }
    let who = match supervisor {
        tam_proto::Supervisor::Chat(target) => Who::Chat(target),
        // Git runs before the lock.
        tam_proto::Supervisor::New { dir, provider } => {
            match run_git(move || main_checkout(&dir)).await {
                Ok(dir) => Who::New(dir, provider.unwrap_or_else(tam_proto::default_provider)),
                Err(e) => return error(format!("{e:#}")),
            }
        }
    };
    let mut state = state.lock().await;
    let who = match who {
        Who::Chat(target) => match state.ledger.resolve_chat(&target) {
            Ok(chat) => Who::Chat(chat.id),
            Err(e) => return error(format!("{e:#}")),
        },
        new => new,
    };
    match state.caller(from) {
        Ok(None) => {}
        Ok(Some(Owner::Chat(chat))) => {
            if !matches!(&who, Who::Chat(id) if *id == chat.id) {
                return error("a chat's agent makes a project of its own chat only");
            }
            if let Some(project) = state.ledger.project_of(&chat.id) {
                return error(format!(
                    "this chat is part of project '{}' already: only the user takes it out",
                    project.name
                ));
            }
        }
        Ok(Some(Owner::Member(..))) => {
            return error("a chat supervises a project, not a task's agent: the user makes one");
        }
        Err(why) => return error(why),
    }
    let supervisor = match &who {
        Who::Chat(id) => Supervisor::Chat(id),
        Who::New(dir, provider) => Supervisor::New { dir, provider },
    };
    let project = match state.ledger.create_project(name, supervisor) {
        Ok(project) => project,
        Err(e) => return error(format!("{e:#}")),
    };
    info!(project = %project.id, name = %project.name, supervisor = %project.supervisor, "project created");
    state.broadcast(Event::ProjectCreated {
        project: project.clone(),
    });
    match (who, state.ledger.chat(&project.supervisor)) {
        (Who::New(..), Some(chat)) => state.broadcast(Event::ChatCreated { chat }),
        (Who::Chat(_), Some(chat)) => state.broadcast(Event::ChatUpdated { chat }),
        (_, None) => {}
    }
    state.ensure_project(&project);
    let entry = Entry::Chat(project.supervisor.clone());
    let text = format!("supervises project {} from now on.", project.name);
    state.tell_entry(&entry, &text, true);
    reply(project)
}

pub(super) async fn handle_change(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    changes: &[ProjectChange],
    from: Option<&str>,
) -> Response {
    let mut state = state.lock().await;
    let before = match state.ledger.resolve_project(target) {
        Ok(project) => project,
        Err(e) => return error(format!("{e:#}")),
    };
    let caller = match state.caller(from) {
        Ok(caller) => caller.map(|owner| owner.id().to_string()),
        Err(why) => return error(why),
    };
    let by = caller.as_deref();
    let supervising = by.is_none_or(|by| by == before.supervisor);
    if by.is_some() && supervising {
        for change in changes {
            let what = match change {
                ProjectChange::Name(_) | ProjectChange::Branch(_) => continue,
                ProjectChange::Supervisor(_) => "who supervises a project",
                ProjectChange::Agents(_) => "how many of a project's agents run at once",
                ProjectChange::Rules { .. } => "what a project's agents do without asking",
            };
            return error(format!("only the user says {what}"));
        }
    }
    if !supervising {
        return error(format!(
            "only the user and the chat that supervises project '{}' change it",
            before.name
        ));
    }
    match state.ledger.change_project(&before.id, changes) {
        Ok(false) => reply(before),
        Ok(true) => {
            let project = state.ledger.project(&before.id).expect("it is still open");
            info!(project = %project.id, name = %project.name, supervisor = %project.supervisor, "project changed");
            state.broadcast(Event::ProjectUpdated {
                project: project.clone(),
            });
            if project.supervisor != before.supervisor {
                for chat in [&project.supervisor, &before.supervisor] {
                    state.entry_changed(&Entry::Chat(chat.clone()));
                }
            }
            state.ensure_project(&project);
            state.tell_change(&before, &project, by);
            reply(project)
        }
        Err(e) => error(format!("{e:#}")),
    }
}

impl DaemonState {
    fn tell_change(&mut self, before: &ProjectInfo, project: &ProjectInfo, by: Option<&str>) {
        let new_branch = project.branch != before.branch;
        if project.supervisor != before.supervisor {
            // Its note says the rest.
            self.tell_new_supervisor(before, project);
        } else {
            self.tell_own_changes(before, project, by);
            if new_branch {
                // Also when it is its own doing: it is told how to merge there.
                self.tell_supervisor(&project.id, None, &project::branch_note(project));
            }
        }
        if new_branch {
            self.tell_target(project);
        }
    }

    /// Tell the chat that supervises `project`, the one that did `before`, and
    /// those it supervises.
    fn tell_new_supervisor(&mut self, before: &ProjectInfo, project: &ProjectInfo) {
        let ProjectInfo {
            id,
            name,
            supervisor,
            ..
        } = project;
        let new = Entry::Chat(supervisor.clone());
        let text = format!("supervises project {name} from now on.");
        self.tell_entry(&new, &text, true);
        let old = Entry::Chat(before.supervisor.clone());
        let text = format!(
            "no longer supervises project {name}: chat {supervisor} does, and keeps its file."
        );
        self.tell_entry(&old, &text, true);
        let text = format!(
            "has another supervisor from now on: chat {supervisor} supervises project {name}."
        );
        for entry in self.ledger.project_entries(id) {
            if entry != new && entry != old {
                self.tell_entry(&entry, &text, false);
            }
        }
    }

    /// Tell the chat that supervises the project of the changes to it that it
    /// did not make itself, but for the branch's.
    fn tell_own_changes(&mut self, before: &ProjectInfo, project: &ProjectInfo, by: Option<&str>) {
        let ProjectInfo {
            id,
            name,
            max_agents,
            ..
        } = project;
        if *name != before.name {
            self.tell_supervisor(id, by, &format!("The project is named {name} from now on."));
        }
        if *max_agents != before.max_agents {
            let text = format!("At most {max_agents} of the project's agents run at once now.");
            self.tell_supervisor(id, by, &text);
        }
        if project.rules != before.rules {
            self.tell_supervisor(id, by, &project::rules_changed(project));
        }
    }

    /// Tell the agents of the project's tasks where their work goes now.
    fn tell_target(&mut self, project: &ProjectInfo) {
        for entry in self.ledger.project_entries(&project.id) {
            let Entry::Task(name) = entry else {
                continue;
            };
            let members = self.ledger.task(&name).map(|task| task.members);
            for member in members.into_iter().flatten() {
                let text = match &project.branch {
                    Some(_) => project::target_note(project, &member.branch),
                    None => Some(
                        "The project has no branch of its own any more: this task's work goes to \
                         the default branch."
                            .into(),
                    ),
                };
                if let Some(text) = text {
                    let (text, with_note) = (format!("[tam] {text}"), false);
                    self.note_change(&member.id, Change { text, with_note });
                }
            }
        }
    }

    /// Tell the agents of what was put in project `into` (`None`: taken out),
    /// from the project it was in, and those that supervise either.
    fn tell_placed(
        &mut self,
        into: Option<&ProjectInfo>,
        moved: &[(Entry, Option<ProjectInfo>)],
        by: Option<&str>,
    ) {
        let who = self.who(by);
        let mut left: Vec<(ProjectInfo, Vec<String>)> = Vec::new();
        let mut joined = Vec::new();
        for (entry, was) in moved {
            let label = self.item_label(&Item::Entry(entry.clone()));
            let text = match (into, was) {
                (Some(into), None) => format!("is part of project {} from now on.", into.name),
                (Some(into), Some(was)) => format!(
                    "is part of project {} from now on, and no longer of {}.",
                    into.name, was.name
                ),
                (None, was) => format!(
                    "is no longer part of project {}: nobody supervises it.",
                    was.as_ref().map(|p| p.name.as_str()).unwrap_or_default()
                ),
            };
            self.tell_entry(entry, &text, into.is_some());
            if let Some(was) = was {
                match left.iter_mut().find(|(p, _)| p.id == was.id) {
                    Some((_, labels)) => labels.push(label.clone()),
                    None => left.push((was.clone(), vec![label.clone()])),
                }
            }
            joined.push(label);
        }
        for (project, labels) in left {
            let text = format!("{who} took out of the project: {}.", labels.join(", "));
            self.tell_supervisor(&project.id, by, &text);
        }
        if let Some(into) = into.filter(|_| !joined.is_empty()) {
            let text = format!("{who} put in the project: {}.", joined.join(", "));
            self.tell_supervisor(&into.id, by, &text);
        }
    }
}

/// Something that can be put in a project.
#[derive(PartialEq)]
enum Item {
    Entry(Entry),
    /// A shell's id.
    Shell(String),
}

impl DaemonState {
    fn item_named(&self, target: &str) -> Result<Item, String> {
        let Some(shell) = self.shells.get(target) else {
            return match self.entry_named(target)? {
                Entry::Project(_) => Err(format!(
                    "'{target}' is a project: a project is part of no other"
                )),
                entry => Ok(Item::Entry(entry)),
            };
        };
        match shell.place() {
            Place::Member(member) => {
                let task = self.ledger.member_task(member).unwrap_or_default();
                Err(format!(
                    "shell {target} is in the worktree of task '{task}': it is where its task is"
                ))
            }
            Place::Checkout(_) | Place::Dir(_) => Ok(Item::Shell(target.to_string())),
        }
    }

    /// Id of the project it is part of.
    fn item_project(&self, item: &Item) -> Option<&str> {
        match item {
            Item::Entry(entry) => self.ledger.entry_project(entry),
            Item::Shell(id) => self.shells.get(id)?.project(),
        }
    }

    fn item_label(&self, item: &Item) -> String {
        match item {
            Item::Entry(Entry::Task(name)) => name.clone(),
            Item::Entry(Entry::Chat(id)) => match self.ledger.chat(id) {
                Some(chat) => chat.label(),
                None => id.clone(),
            },
            Item::Entry(Entry::Project(id)) => id.clone(),
            Item::Shell(id) => match self.shells.get(id) {
                Some(shell) => shell.info(id).label(),
                None => id.clone(),
            },
        }
    }

    /// Why the agent of `caller` may not put `items` in project `into` (its
    /// id), or take them out of any (`None`): it does so for the project it
    /// supervises, with what is in no other.
    fn may_not_place(&self, caller: &Owner, into: Option<&str>, items: &[Item]) -> Option<String> {
        let Some(own) = self.ledger.supervised_by(caller.id()) else {
            return Some(
                "only the user, and the chat that supervises a project, say what is part of it"
                    .into(),
            );
        };
        if into.is_some_and(|id| id != own.id) {
            return Some(format!(
                "you supervise project '{}', not this one",
                own.name
            ));
        }
        items.iter().find_map(|item| {
            let label = self.item_label(item);
            match self.item_project(item) {
                Some(id) if id == own.id => None,
                Some(other) => Some(format!(
                    "'{label}' is part of project '{}': only the user takes it out",
                    self.project_name(other).unwrap_or_default()
                )),
                None if into.is_some() => None,
                None => Some(format!("'{label}' is not part of project '{}'", own.name)),
            }
        })
    }
}

impl DaemonState {
    /// Why the agent of `by` (`None`: the user) may not merge tasks `from` into
    /// `into`: those that are not in the same project change project with it.
    pub(super) fn may_not_merge(
        &self,
        by: Option<&str>,
        into: &str,
        from: &[String],
    ) -> Option<String> {
        let entry = |task: &str| Entry::Task(task.to_string());
        let target = self.ledger.entry_project(&entry(into));
        let moving = from.iter().map(|task| Item::Entry(entry(task)));
        let moving: Vec<Item> = moving
            .filter(|task| self.item_project(task) != target)
            .collect();
        if moving.is_empty() {
            return None;
        }
        match self.caller(by) {
            Ok(caller) => self.may_not_place(&caller?, target, &moving),
            Err(why) => Some(why),
        }
    }
}

pub(super) async fn handle_place(
    state: &Arc<Mutex<DaemonState>>,
    project: Option<&str>,
    targets: &[String],
    from: Option<&str>,
) -> Response {
    let mut state = state.lock().await;
    let project = match project.map(|p| state.ledger.resolve_project(p)).transpose() {
        Ok(project) => project,
        Err(e) => return error(format!("{e:#}")),
    };
    let into = project.as_ref().map(|p| p.id.as_str());
    let mut items: Vec<Item> = Vec::with_capacity(targets.len());
    for target in targets {
        match state.item_named(target) {
            Ok(item) if items.contains(&item) => {}
            Ok(item) => items.push(item),
            Err(why) => return error(why),
        }
    }
    let caller = match state.caller(from) {
        Ok(caller) => caller,
        Err(why) => return error(why),
    };
    let refused = caller
        .as_ref()
        .and_then(|caller| state.may_not_place(caller, into, &items));
    if let Some(why) = refused {
        return error(why);
    }
    items.retain(|item| state.item_project(item) != into);
    let moved: Vec<Placed> = items
        .iter()
        .map(|item| Placed {
            label: state.item_label(item),
            was: state
                .item_project(item)
                .and_then(|id| state.project_name(id)),
        })
        .collect();
    let entries: Vec<Entry> = items
        .iter()
        .filter_map(|item| match item {
            Item::Entry(entry) => Some(entry.clone()),
            Item::Shell(_) => None,
        })
        .collect();
    let were: Vec<(Entry, Option<ProjectInfo>)> = entries
        .iter()
        .map(|entry| {
            let was = state.ledger.entry_project(entry);
            (entry.clone(), was.and_then(|id| state.ledger.project(id)))
        })
        .collect();
    if let Err(e) = state.ledger.place_in_project(into, &entries) {
        return error(format!("{e:#}"));
    }
    let by = caller.as_ref().map(Owner::id);
    state.tell_placed(project.as_ref(), &were, by);
    for item in &items {
        match item {
            Item::Entry(entry) => state.entry_changed(entry),
            Item::Shell(id) => state.place_shell(id, into),
        }
    }
    info!(project = ?into, moved = ?targets, "placed in a project");
    Response::Placed {
        project: project.map(Box::new),
        moved,
    }
}

pub(super) async fn handle_close(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    from: Option<&str>,
) -> Response {
    let mut state = state.lock().await;
    let project = match state.ledger.resolve_project(target) {
        Ok(project) => project,
        Err(e) => return error(format!("{e:#}")),
    };
    match state.caller(from) {
        Ok(None) => {}
        Ok(Some(_)) => return error("only the user closes a project"),
        Err(why) => return error(why),
    }
    let entries = state.ledger.project_entries(&project.id);
    let shells = state.shells_of_project(&project.id);
    if let Err(e) = state.ledger.close_project(&project.id) {
        return error(format!("{e:#}"));
    }
    state.supervision.forget(&project.id);
    let root = project::root(state.ledger.path());
    let kept = project::retire(&root, &project, now()).unwrap_or_else(|e| {
        warn!(project = %project.id, "cannot keep the project's file: {e:#}");
        None
    });
    info!(project = %project.id, name = %project.name, "project closed");
    state.broadcast(Event::ProjectClosed {
        id: project.id.clone(),
    });
    for entry in &entries {
        state.entry_changed(entry);
    }
    for shell in &shells {
        state.place_shell(shell, None);
    }
    let supervisor = Entry::Chat(project.supervisor.clone());
    for entry in entries.iter().filter(|entry| **entry != supervisor) {
        let text = format!(
            "is no longer part of project {}, which the user closed: nobody supervises it.",
            project.name
        );
        state.tell_entry(entry, &text, false);
    }
    let mut text = format!(
        "no longer supervises project {}, which the user closed: what was in it is on its own.",
        project.name
    );
    if let Some(kept) = &kept {
        text.push_str(&format!(" Its file is kept: {}", kept.display()));
    }
    state.tell_entry(&supervisor, &text, false);
    let project = Box::new(project);
    Response::Project { project, kept }
}
