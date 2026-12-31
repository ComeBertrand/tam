//! Results the user has seen (#114). The pane shows the selected agent: once
//! it has shown how its turn ended for [`LOOKED_AT`], the dashboard having
//! the focus and nothing over it, the user saw it, and the daemon is told
//! (`Request::Seen`). Typing into the pane, scrolling it and attaching are
//! the daemon's to see.
//!
//! What was seen no longer needs the user, so its row goes down the list:
//! not from under the eyes that read it, only once the selection leaves it
//! ([`App::hold_place`]).

use std::time::{Duration, Instant};

use tam_proto::AgentState;

use super::app::{App, Entry, Mode, Pick};
use crate::task::TaskStatus;

/// How long the pane shows a result before it counts as seen: longer than
/// it takes to go past it.
const LOOKED_AT: Duration = Duration::from_secs(3);

/// What the user looks at.
#[derive(Debug, Default)]
pub struct Looking {
    /// The agent whose result the pane shows and they have not seen, and
    /// since when.
    at: Option<(String, Instant)>,
    /// The terminal said that it lost the focus. One that does not report it
    /// is taken to have it.
    elsewhere: bool,
    /// The selected entry, if it had a result to see since it was selected:
    /// it keeps its place ([`App::hold_place`]).
    held: Option<Pick>,
}

impl Looking {
    /// Where `status` puts the entry `pick` in the list, the most urgent
    /// first. The one held keeps the place of `ready` once seen.
    pub fn place(&self, pick: &Pick, status: TaskStatus) -> u8 {
        match status {
            TaskStatus::Seen if self.held.as_ref() == Some(pick) => {
                TaskStatus::Ready.sort_priority()
            }
            status => status.sort_priority(),
        }
    }
}

impl App {
    /// The terminal has the focus, or lost it to another window.
    pub fn focus_changed(&mut self, here: bool) {
        self.looking.elsewhere = !here;
        self.looking.at = None;
    }

    /// The dashboard shows again, after an attach (no focus reports then):
    /// taken to have the focus, as a key most often ended it.
    pub fn back_from_attach(&mut self) {
        self.focus_changed(true);
    }

    /// The agent whose result the user has now seen, told once: the daemon
    /// is to know. To be asked at each turn of the event loop.
    pub fn result_shown(&mut self, now: Instant) -> Option<String> {
        let Some(id) = self.unseen_result().map(str::to_string) else {
            self.looking.at = None;
            return None;
        };
        match &self.looking.at {
            Some((agent, since)) if *agent == id => {
                if now.duration_since(*since) < LOOKED_AT {
                    return None;
                }
            }
            _ => {
                self.looking.at = Some((id, now));
                return None;
            }
        }
        self.looking.at = None;
        if let Some(Some(agent)) = self.agent_slot(&id) {
            agent.detail.seen = true;
        }
        Some(id)
    }

    /// The agent in the pane, at the end of a turn whose result the user has
    /// not seen, while they can see it.
    fn unseen_result(&self) -> Option<&str> {
        let looking = !self.looking.elsewhere
            && matches!(self.mode, Mode::Normal)
            && !self.filter_active
            && self.peek.screen.is_some();
        let id = self.peek.agent.as_deref().filter(|_| looking)?;
        let agent = self.find_agent(id)?;
        (agent.state == AgentState::Ready && !agent.detail.seen).then_some(id)
    }

    /// The selected entry keeps its place in the list when its result is
    /// seen; once the selection leaves it (its shells are part of it), it
    /// goes where its status puts it.
    pub(super) fn hold_place(&mut self) {
        let head = self.selected_head();
        if self.looking.held.is_some() && self.looking.held != head {
            let selected = self.pick();
            self.looking.held = None;
            self.sort_tasks();
            self.reselect(selected);
        }
        if self.looking.held.is_none() {
            let status = head.as_ref().and_then(|pick| self.status_of(pick));
            self.looking.held = head.filter(|_| status == Some(TaskStatus::Ready));
        }
    }

    /// The selected entry; for a shell in a task's worktree, the task (for
    /// any other shell, none).
    fn selected_head(&self) -> Option<Pick> {
        match self.selected_entry()? {
            Entry::Shell(shell) => {
                let (task, _) = self.find_member(shell.member.as_deref()?)?;
                Some(Pick::Task(task.name.clone()))
            }
            entry => Some(entry.pick()),
        }
    }

    fn status_of(&self, pick: &Pick) -> Option<TaskStatus> {
        match pick {
            Pick::Project(id) => Some(self.project_status(id)),
            Pick::Chat(id) => self.find_chat(id).map(|chat| chat.status()),
            Pick::Task(name) => {
                let task = self.tasks.iter().find(|t| t.name == *name);
                task.map(|task| task.status())
            }
            Pick::Shell(_) | Pick::Snoozed => None,
        }
    }
}
