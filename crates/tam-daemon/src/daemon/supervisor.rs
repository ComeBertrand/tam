//! What the daemon does for the chat that supervises a project (#116), and
//! for the project's other agents because of it. What it is told of them is in
//! `daemon/reports.rs`, the project's file and what they are told of the
//! project in `project.rs`.
//!
//! - It and they write to each other without the inbox's loop guard and rate
//!   limit, and its word starts their exchanges with others over, as the
//!   user's does. It is not the user's word for anything else: no snooze ends,
//!   no chat has a turn, and the agents are told so.
//! - What one of them waits for is with it rather than with the user
//!   ([`DaemonState::with_supervisor`]): clients show it apart, no
//!   notification goes out, no snooze ends. Only as long as it runs and is told
//!   of it: what it cannot do anything about stays with the user.
//! - It never has to poll: once nothing in the project runs any more, it is
//!   told so, once ([`QUIET`]).
//! - What an agent starts is bounded: so many of the project's agents at once
//!   (`ProjectInfo::max_agents`), its own apart. The user's starts count, but
//!   are never refused.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::json;
use tam_proto::{AgentInfo, AgentState, Event, ProjectInfo, ReportKind};
use tokio::sync::Mutex;
use tracing::info;

use super::reports::{at_work, Gone};
use super::snooze::Need;
use super::DaemonState;
use crate::agent::Agent;
use crate::notify::NotifyConfig;
use crate::project::{self, AgentLimit};

/// How long nothing runs in a project before the chat that supervises it is
/// told: a turn may still start by itself (a message that waited, a hook of
/// the user's that has an agent go on).
pub const QUIET: Duration = Duration::from_secs(60);

/// What the daemon keeps in memory of the projects' supervisors.
pub(super) struct Supervision {
    /// The agents whose wait clients were last told is with their supervisor,
    /// with that chat's id.
    waiting: HashMap<String, String>,
    /// The members and chats whose agent ended by itself, until another one
    /// starts there. What was with a supervisor among them is the user's
    /// again, who is told.
    lost: HashSet<String>,
    /// The agents whose question or failure is with their supervisor: it ended
    /// no snooze, and does once it is the user's.
    slept_through: HashSet<String>,
    /// By project id.
    projects: HashMap<String, Watched>,
    /// `[project] agents`.
    limit: AgentLimit,
    /// [`QUIET`], but in tests.
    quiet_after: Duration,
}

/// A project, for the wake-up of its supervisor.
#[derive(Default)]
struct Watched {
    /// One of its other agents had work since its supervisor was last told
    /// that nothing runs.
    had_work: bool,
    quiet_since: Option<Instant>,
}

impl Supervision {
    pub(super) fn new(limit: Option<u32>, quiet_after: Duration) -> Self {
        Self {
            waiting: HashMap::new(),
            lost: HashSet::new(),
            slept_through: HashSet::new(),
            projects: HashMap::new(),
            limit: AgentLimit::new(limit),
            quiet_after,
        }
    }

    pub(super) fn forget(&mut self, project: &str) {
        self.projects.remove(project);
    }

    /// The agent of `id` ended by itself.
    pub(super) fn agent_lost(&mut self, id: &str) {
        self.lost.insert(id.to_string());
    }

    pub(super) fn agent_started(&mut self, id: &str) {
        self.lost.remove(id);
    }
}

/// Read `[project] agents` again. Before the lock: it reads a file.
pub(super) async fn read_agent_limit(state: &Mutex<DaemonState>) {
    let configured = project::configured_agents();
    state.lock().await.set_agent_limit(configured);
}

impl DaemonState {
    /// The chat that supervises the project `id` (a member or a chat) is part
    /// of; `None` for that chat itself, and out of any project.
    pub(super) fn supervisor_of(&self, id: &str) -> Option<String> {
        let supervisor = self.ledger.project_of(id)?.supervisor;
        (supervisor != id).then_some(supervisor)
    }

    /// Whether one of these supervises the project the other is part of: they
    /// write to each other as much as they need.
    pub(super) fn unlimited(&self, a: &str, b: &str) -> bool {
        let over = |a: &str, b: &str| self.supervisor_of(b).as_deref() == Some(a);
        over(a, b) || over(b, a)
    }

    /// What `from` (`None`: the user) wrote, with this hop, reached the agent
    /// of `to`. The word of the user, or of its supervisor, starts its
    /// exchanges with other agents over.
    pub(super) fn reached(&mut self, from: Option<&str>, to: &str, hop: u32) {
        if from.is_none() || from == self.supervisor_of(to).as_deref() {
            self.reset_chains(to);
        } else {
            self.inbox.record_hop(to, hop);
        }
    }

    /// Whether what the agent of `id` waits for now is with the chat that
    /// supervises its project (`AgentDetail::with_supervisor`): that one's
    /// agent runs and gets messages, and is told of the end of this turn, or
    /// of a question it can answer.
    pub(super) fn with_supervisor(&self, id: &str) -> bool {
        self.waits_with(id).is_some()
    }

    fn waits_with(&self, id: &str) -> Option<String> {
        let supervisor = self.supervisor_of(id)?;
        let theirs = self.agents.get(&supervisor).is_some_and(Agent::inbox_hook)
            && self.is_supervisors(id, &supervisor);
        theirs.then_some(supervisor)
    }

    /// Whether the crash of agent `id` (just exited, not taken out yet) is for
    /// its supervisor to see to: that one will be told of it.
    pub(super) fn crash_is_supervisors(&self, id: &str, exit_code: i32) -> bool {
        let (Some(chat), Some(agent)) = (self.supervisor_of(id), self.agents.get(id)) else {
            return false;
        };
        let gone = Gone::Exited(exit_code);
        self.agents.get(&chat).is_some_and(Agent::inbox_hook)
            && !self.prompted_by_user(id)
            && self.gone_text(id, &chat, agent, gone).is_some()
    }

    /// Agent `id` newly needs somebody: the user, which ends its snooze, or its
    /// supervisor, as long as that one sees to it.
    pub(super) fn needs(&mut self, id: &str, need: Need) {
        if self.with_supervisor(id) {
            self.supervision.slept_through.insert(id.to_string());
        } else {
            self.wake_for(id, need);
        }
    }

    /// End the snoozes of the agents whose supervisor no longer sees to what
    /// they need. Called every second, before the notifications, which leave
    /// out what is snoozed.
    pub(super) fn wake_returned(&mut self) {
        for id in std::mem::take(&mut self.supervision.slept_through) {
            let state = self.agents.get(&id).map(Agent::current_state);
            if let Some(need) = state.and_then(Need::of) {
                self.needs(&id, need);
            }
        }
    }

    /// An agent of a project has work: once nothing runs any more, its
    /// supervisor is to know.
    pub(super) fn has_work(&mut self, id: &str) {
        let project = self.ledger.project_of(id);
        if let Some(project) = project.filter(|p| p.supervisor != id) {
            let watched = self.supervision.projects.entry(project.id).or_default();
            *watched = Watched {
                had_work: true,
                quiet_since: None,
            };
        }
    }

    /// Called every second.
    pub(super) fn watch_projects(&mut self, config: Option<&NotifyConfig>) {
        self.watch_waits(config);
        for project in self.ledger.projects() {
            self.watch_quiet(&project);
        }
    }

    /// Tell clients of the agents whose wait went to their supervisor, or came
    /// back to the user, without a hook of theirs to say so. The user is told
    /// too of one that came back, unless it is by their own doing: they
    /// stopped the supervisor, or it no longer supervises that agent.
    fn watch_waits(&mut self, config: Option<&NotifyConfig>) {
        let ids = self.agents.keys();
        let now: HashMap<String, String> = ids
            .filter_map(|id| Some((id.clone(), self.waits_with(id)?)))
            .collect();
        let before = std::mem::replace(&mut self.supervision.waiting, now);
        let now = &self.supervision.waiting;
        let moved: Vec<(String, Option<String>)> = now
            .keys()
            .filter(|id| !before.contains_key(*id))
            .map(|id| (id.clone(), None))
            .chain(
                before
                    .iter()
                    .filter(|(id, _)| !now.contains_key(*id))
                    .map(|(id, chat)| (id.clone(), Some(chat.clone()))),
            )
            .collect();
        for (id, was_with) in moved {
            let Some(info) = self.agent_info(&id) else {
                continue;
            };
            if let Some(need) = Need::of(info.state).filter(|_| was_with.is_none()) {
                self.needs(&id, need);
            }
            if let Some(chat) = was_with.filter(|_| waits(&info)) {
                let runs = self.agents.contains_key(&chat);
                let theirs = self.supervisor_of(&id).as_ref() == Some(&chat);
                if theirs && (runs || self.supervision.lost.contains(&chat)) {
                    info!(id = %id, "back with the user");
                    self.notify(config, AgentState::Working, info.state, &info);
                }
            }
            self.broadcast(Event::AgentUpdated { id, info });
        }
    }

    /// Tell the supervisor of `project` once nothing in it runs any more; take
    /// that back when it did not get it before something runs again.
    fn watch_quiet(&mut self, project: &ProjectInfo) {
        let (id, supervisor) = (&project.id, &project.supervisor);
        if !self.is_quiet(project) {
            if let Some(watched) = self.supervision.projects.get_mut(id) {
                watched.quiet_since = None;
            }
            self.withdraw_reports(id, supervisor, &[ReportKind::Quiet], "over");
            return;
        }
        let after = self.supervision.quiet_after;
        let Some(watched) = self.supervision.projects.get_mut(id) else {
            return;
        };
        let since = *watched.quiet_since.get_or_insert_with(Instant::now);
        if !watched.had_work || since.elapsed() < after {
            return;
        }
        watched.had_work = false;
        let text = project::quiet_text(project);
        self.send_report(id, supervisor, ReportKind::Quiet, &text);
    }

    /// Whether nothing runs in the project, nor is about to, and its
    /// supervisor's agent is at its prompt without the user having anything to
    /// say first: nobody looks at it, and its last turn was not theirs.
    fn is_quiet(&self, project: &ProjectInfo) -> bool {
        let supervisor = project.supervisor.as_str();
        let Some(agent) = self.agents.get(supervisor) else {
            return false;
        };
        let waits_for_word = agent.is_done()
            && agent.viewers() == 0
            && self.inbox.has_waiter(supervisor)
            && !self.prompted_by_user(supervisor)
            && !self.is_to_be_told(supervisor)
            && !self.gets_messages(supervisor);
        waits_for_word
            && !self
                .running_in(project)
                .any(|(id, agent)| at_work(agent) || self.gets_messages(id))
    }

    /// Whether messages wait for the agent of `id`, which takes them. Not a
    /// `Quiet` report: it would end the quiet it tells of, and be taken back
    /// ([`Self::watch_quiet`]).
    fn gets_messages(&self, id: &str) -> bool {
        let takes = self.agents.get(id).is_some_and(Agent::inbox_hook);
        let news = |kind: Option<ReportKind>| kind != Some(ReportKind::Quiet);
        let mut pending = self.ledger.pending_messages(id).into_iter();
        takes && pending.any(|m| news(m.report))
    }

    /// The agents of the project that run, but its supervisor's: with their
    /// ids.
    fn running_in<'a>(
        &'a self,
        project: &'a ProjectInfo,
    ) -> impl Iterator<Item = (&'a str, &'a Agent)> {
        let part_of = |id: &str| {
            self.ledger
                .project_of(id)
                .is_some_and(|p| p.id == project.id)
        };
        self.agents
            .iter()
            .filter(move |(id, _)| **id != project.supervisor && part_of(id))
            .map(|(id, agent)| (id.as_str(), agent))
    }

    /// Take what the config says now of `[project] agents`: clients are told of
    /// the projects that follow it when it changed.
    fn set_agent_limit(&mut self, configured: Result<u32, String>) {
        let agents = self.supervision.limit.by(configured);
        let before = self.ledger.projects();
        if !self.ledger.set_project_agents(agents) {
            return;
        }
        for project in self.ledger.projects() {
            if !before.contains(&project) {
                self.broadcast(Event::ProjectUpdated { project });
            }
        }
    }

    /// Why an agent may not start `more` agents in project `id` now: how many
    /// may run at once is the user's to say. `None`: there is room.
    pub(super) fn no_room(&self, id: &str, more: usize) -> Option<String> {
        let project = self.ledger.project(id)?;
        let (mut busy, mut at_prompt) = (Vec::new(), Vec::new());
        for (id, agent) in self.running_in(&project) {
            match at_work(agent) {
                true => busy.push(self.label(id)),
                false => at_prompt.push(self.label(id)),
            }
        }
        if busy.len() + at_prompt.len() + more <= project.max_agents as usize {
            return None;
        }
        self.activity.record(
            "project.full",
            json!({
                "project": project.id,
                "max": project.max_agents,
                "at_work": busy.len(),
                "at_prompt": at_prompt.len(),
                "more": more,
            }),
        );
        busy.sort();
        at_prompt.sort();
        Some(full(&project, more, &at_prompt, &busy))
    }
}

/// Whether the agent waits for something a supervisor may see to. Not
/// `Blocked`: a permission is always the user's.
fn waits(info: &AgentInfo) -> bool {
    use AgentState::*;
    match info.state {
        Ready => !info.is_busy() && !info.detail.seen,
        Question | Error => true,
        _ => false,
    }
}

/// Why no more agents start in a project: how many may, which run, and what
/// makes room.
fn full(project: &ProjectInfo, more: usize, at_prompt: &[String], busy: &[String]) -> String {
    let ProjectInfo {
        name, max_agents, ..
    } = project;
    let mut out = format!(
        "project '{name}' has no room for {}: at most {max_agents} of its agents run at once, the \
         one that supervises it apart, and {} run now",
        match more {
            1 => "another agent".to_string(),
            more => format!("{more} more agents"),
        },
        at_prompt.len() + busy.len()
    );
    if !at_prompt.is_empty() {
        out.push_str(&format!(
            ". Stop one that is done (tam stop <name>: its session is kept); at their prompt: {}",
            at_prompt.join(", ")
        ));
    }
    if !busy.is_empty() {
        out.push_str(&format!(". At work: {}", busy.join(", ")));
    }
    out.push_str(". Only the user raises the number (tam project set --agents)");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_project_says_what_makes_room() {
        let project = ProjectInfo {
            id: "p-1".into(),
            name: "checkout".into(),
            supervisor: "c-1".into(),
            created_at: 0,
            snooze: None,
            file: "/d/projects/p-1/project.md".into(),
            max_agents: 2,
            branch: None,
            rules: Default::default(),
        };
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        assert_eq!(
            full(&project, 1, &names(&["form"]), &names(&["login/api"])),
            "project 'checkout' has no room for another agent: at most 2 of its agents run at \
             once, the one that supervises it apart, and 2 run now. Stop one that is done (tam \
             stop <name>: its session is kept); at their prompt: form. At work: login/api. Only \
             the user raises the number (tam project set --agents)"
        );
        let none_done = full(&project, 2, &[], &names(&["form"]));
        assert!(
            none_done.contains("no room for 2 more agents: "),
            "{none_done}"
        );
        assert!(!none_done.contains("tam stop"), "{none_done}");
    }
}
