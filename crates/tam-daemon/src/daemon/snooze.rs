//! Snoozes (#114): tasks, chats and projects the user put out of the list for
//! a time. The ledger keeps them (`Ledger::snooze`), clients see
//! `TaskInfo::snooze`, `ChatInfo::snooze` and `ProjectInfo::snooze`. Here: the
//! requests, and what ends a snooze. The agents of a project are those of its
//! tasks and chats. A snooze is over when
//! - its time is up (looked at every second, and at start before anything
//!   else looks at the tasks and chats);
//! - an agent of it needs the user for something new: a question or a
//!   permission it did not wait on yet, a turn that failed, a crash. Not what
//!   its project's supervisor sees to (`daemon/supervisor.rs`), nor a turn
//!   that ends: the result is there when it comes back;
//! - the user types a prompt, or an answer, to one of its agents (a `tam
//!   msg` is none, nor is looking at it);
//! - a worktree joins the task, or a task that is awake is merged into it
//!   (the ledger does both, in the append that adds the members). Not a
//!   project's: its own agents add to it while it sleeps.

use std::sync::Arc;

use serde_json::json;
use tam_proto::{AgentState, Pending, Response};
use tokio::sync::Mutex;
use tracing::{error, info};

use super::DaemonState;
use crate::agent::Agent;
use crate::ledger::{now, Entry, Owner};
use crate::provider::HookResult;

/// What an agent newly needs the user for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Need {
    Question,
    Permission,
    Failure,
}

impl Need {
    pub(super) fn of(state: AgentState) -> Option<Self> {
        match state {
            AgentState::Question => Some(Self::Question),
            AgentState::Blocked => Some(Self::Permission),
            AgentState::Error => Some(Self::Failure),
            _ => None,
        }
    }

    fn why(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Permission => "permission",
            Self::Failure => "failure",
        }
    }
}

/// What a hook newly made an agent need the user for: `result` is what the
/// hook led to, `was` and `before` the agent's state and what it waited on
/// just before it, `pending` what it waits on now. Told from the hook, not
/// from the states seen every second: a question answered and followed by
/// another one within a second is two. (Claude reports a question twice: the
/// second time, nothing changes.)
pub(super) fn newly_needs(
    result: HookResult,
    was: AgentState,
    before: Option<&Pending>,
    pending: Option<&Pending>,
) -> Option<Need> {
    let HookResult::Handled { state: Some(state) } = result else {
        return None;
    };
    let need = Need::of(state)?;
    (need == Need::Failure || was != state || before != pending).then_some(need)
}

impl DaemonState {
    /// The task or chat agent `id` runs for, then its project.
    fn agent_entries(&self, id: &str) -> Vec<Entry> {
        let owner = self.agents.get(id).and_then(Agent::owner);
        let Some(entry) = owner.and_then(|owner| self.ledger.entry_of(owner)) else {
            return Vec::new();
        };
        let project = self.ledger.entry_project(&entry);
        let project = project.map(|id| Entry::Project(id.to_string()));
        std::iter::once(entry).chain(project).collect()
    }

    /// Whether what agent `id` runs for is snoozed, by itself or with its
    /// project.
    pub(super) fn is_snoozed(&self, id: &str) -> bool {
        self.agent_entries(id)
            .iter()
            .any(|entry| self.ledger.snoozed(entry).is_some())
    }

    /// End the snooze of an entry, if it has one, telling clients. `why` is
    /// for the log.
    pub(super) fn wake(&mut self, entry: &Entry, why: &'static str) {
        match self.ledger.wake(entry) {
            Ok(Some(snooze)) => {
                info!(entry = ?entry, why, "snooze over");
                let (kind, name) = match entry {
                    Entry::Task(name) => ("task", name),
                    Entry::Chat(id) => ("chat", id),
                    Entry::Project(id) => ("project", id),
                };
                self.activity.record(
                    "snooze.end",
                    json!({
                        kind: name,
                        "why": why,
                        "slept_s": now().saturating_sub(snooze.at),
                    }),
                );
                self.entry_changed(entry);
            }
            Ok(None) => {}
            Err(e) => error!(entry = ?entry, "cannot record the end of a snooze: {e:#}"),
        }
    }

    /// [`DaemonState::wake`] what agent `id` runs for, and its project.
    pub(super) fn wake_agent(&mut self, id: &str, why: &'static str) {
        for entry in self.agent_entries(id) {
            self.wake(&entry, why);
        }
    }

    /// Agent `id` needs the user: what it runs for is back in the list.
    pub(super) fn wake_for(&mut self, id: &str, need: Need) {
        self.wake_agent(id, need.why());
    }

    /// End the snoozes whose time is up.
    pub(super) fn wake_due(&mut self) {
        for entry in self.ledger.snoozes_over(now()) {
            self.wake(&entry, "time");
        }
    }

    /// Tell clients of an entry's change.
    pub(super) fn entry_changed(&self, entry: &Entry) {
        if let Some(event) = self.ledger.entry_updated(entry) {
            self.broadcast(event);
        }
        if let Entry::Project(id) = entry {
            self.project_chats_changed(id);
        }
    }

    /// The task, project or chat a user named. A member names its task when it
    /// is the only one; one of several is refused.
    pub(super) fn entry_named(&self, target: &str) -> Result<Entry, String> {
        if self.ledger.task(target).is_some() {
            return Ok(Entry::Task(target.to_string()));
        }
        if let Ok(project) = self.ledger.resolve_project(target) {
            return Ok(Entry::Project(project.id));
        }
        match self.ledger.resolve_recipient(None, target) {
            Ok(Owner::Chat(chat)) => Ok(Entry::Chat(chat.id)),
            Ok(Owner::Member(task, _)) if task.members.len() == 1 => Ok(Entry::Task(task.name)),
            Ok(Owner::Member(task, member)) => Err(format!(
                "'{}' is one member of task '{}': name the whole task",
                task.member_label(&member),
                task.name
            )),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    fn to_snooze(&self, target: &str) -> Result<Entry, String> {
        if self.shells.contains_key(target) {
            return Err(format!(
                "'{target}' is a shell: a snooze is for a task, a chat or a project"
            ));
        }
        let entry = self.entry_named(target)?;
        if let Entry::Chat(id) = &entry {
            if let Some(project) = self.ledger.supervised_by(id) {
                return Err(format!(
                    "this chat supervises project '{}': it sleeps with it",
                    project.name
                ));
            }
        }
        Ok(entry)
    }

    fn entry_response(&self, entry: &Entry) -> Response {
        let gone = || Response::Error {
            message: "it is gone".into(),
        };
        match entry {
            Entry::Task(name) => self.ledger.task(name).map_or_else(gone, |task| {
                let runs = self.ledger.runs(name);
                Response::Task {
                    task: Box::new(task),
                    runs,
                    notes: Vec::new(),
                }
            }),
            Entry::Chat(id) => self.ledger.chat(id).map_or_else(gone, |chat| {
                let (chat, runs) = (Box::new(chat), self.ledger.runs_of(id));
                Response::Chat { chat, runs }
            }),
            Entry::Project(id) => self.ledger.project(id).map_or_else(gone, |project| {
                let (project, kept) = (Box::new(project), None);
                Response::Project { project, kept }
            }),
        }
    }
}

pub(super) async fn handle_snooze(
    state: &Arc<Mutex<DaemonState>>,
    target: &str,
    until: Option<u64>,
) -> Response {
    let mut state = state.lock().await;
    let entry = match state.to_snooze(target) {
        Ok(entry) => entry,
        Err(message) => return Response::Error { message },
    };
    if let Entry::Task(name) = &entry {
        if state.dropping.contains(name) {
            return Response::Error {
                message: format!("task '{name}' is being dropped"),
            };
        }
    }
    if until.is_some_and(|at| at <= now()) {
        return Response::Error {
            message: "a snooze ends later than now".into(),
        };
    }
    if let Err(e) = state.ledger.snooze(&entry, until) {
        return Response::Error {
            message: format!("{e:#}"),
        };
    }
    info!(entry = ?entry, until = ?until, "snoozed");
    state.entry_changed(&entry);
    state.entry_response(&entry)
}

pub(super) async fn handle_wake(state: &Arc<Mutex<DaemonState>>, target: &str) -> Response {
    let mut state = state.lock().await;
    match state.to_snooze(target) {
        Ok(entry) => {
            state.wake(&entry, "by_hand");
            state.entry_response(&entry)
        }
        Err(message) => Response::Error { message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_need_is_told_from_one_already_there() {
        let pending = |summary: &str| Pending {
            tool: Some("AskUserQuestion".into()),
            summary: summary.into(),
        };
        let (one, two) = (pending("which db?"), pending("which port?"));
        let led_to = |state| HookResult::Handled { state };
        let needs = |state, was, before, now| newly_needs(led_to(Some(state)), was, before, now);
        use AgentState::*;

        let asked = needs(Question, Working, None, Some(&one));
        assert_eq!(asked, Some(Need::Question));
        // The same question reported again (`PermissionRequest` after
        // `PreToolUse`), then another one with no other state in between.
        assert_eq!(needs(Question, Question, Some(&one), Some(&one)), None);
        let next = needs(Question, Question, Some(&one), Some(&two));
        assert_eq!(next, Some(Need::Question));
        let permission = needs(Blocked, Question, Some(&one), Some(&one));
        assert_eq!(permission, Some(Need::Permission));
        // Every failed turn is a new one.
        assert_eq!(needs(Error, Error, None, None), Some(Need::Failure));
        assert_eq!(needs(Ready, Working, None, None), None);
        assert_eq!(needs(Working, Question, Some(&one), None), None);
        let unchanged = newly_needs(led_to(None), Question, Some(&one), Some(&two));
        assert_eq!(unchanged, None);
    }
}
