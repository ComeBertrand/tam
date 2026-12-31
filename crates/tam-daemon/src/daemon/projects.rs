//! Projects (#116): the requests about them, and where what is created goes.
//! The ledger keeps the projects with their tasks and chats
//! (`ledger/projects.rs`); a shell's project is with the shell, in memory. A
//! shell in a member's worktree has none of its own: it is where its task is.
//!
//! What agents may do. The one that supervises a project gives it another
//! name, puts what is in no project in it, and takes out what is in it. A
//! chat's agent makes a project of its own chat. The rest is the user's: who
//! supervises, closing, and moving things between projects. As for `tam ask`,
//! who calls is what `$TAM_AGENT_ID` says: a guard, an agent that unsets it
//! passes for the user.

use std::path::PathBuf;
use std::sync::Arc;

use tam_proto::{Event, Placed, ProjectChange, ProjectInfo, Response};
use tokio::sync::Mutex;
use tracing::info;

use super::{main_checkout, run_git, DaemonState};
use crate::ledger::{Entry, Owner, Supervisor};
use crate::shell::{Place, Shell};

fn error(message: impl Into<String>) -> Response {
    let message = message.into();
    Response::Error { message }
}

fn reply(project: ProjectInfo) -> Response {
    let project = Box::new(project);
    Response::Project { project }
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
    let supervising = match state.caller(from) {
        Ok(None) => true,
        Ok(Some(caller)) => {
            let its_own = |change: &ProjectChange| match change {
                ProjectChange::Name(_) => true,
                ProjectChange::Supervisor(_) => false,
            };
            if caller.id() == before.supervisor && !changes.iter().all(its_own) {
                return error("only the user says who supervises a project");
            }
            caller.id() == before.supervisor
        }
        Err(why) => return error(why),
    };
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
            reply(project)
        }
        Err(e) => error(format!("{e:#}")),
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
    let refused = match state.caller(from) {
        Ok(None) => None,
        Ok(Some(caller)) => state.may_not_place(&caller, into, &items),
        Err(why) => Some(why),
    };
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
    if let Err(e) = state.ledger.place_in_project(into, &entries) {
        return error(format!("{e:#}"));
    }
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
    reply(project)
}
