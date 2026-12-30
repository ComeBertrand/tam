//! Reports (#104, #114, #116): tam tells how an agent goes to those that are
//! to know, so that they can end their turn instead of polling: the agent
//! that started it, and the chat that supervises the project it is part of.
//! A turn that ended, with its last message; one that failed; a question its
//! user is asked; its end with work unfinished. A report is a message about
//! the agent (`MessageInfo::report` says what it tells): it is recorded,
//! wakes its recipient's agent as any message does, and counts in the
//! inbox's loop guard and rate limit (but to a supervisor: see
//! `daemon/supervisor.rs`).
//!
//! What is told, to each of them:
//! - Every turn, but for those the user prompts once it has a result: they go
//!   on with that agent themselves. It is owed another one as soon as it
//!   writes to the agent again.
//! - What the agent's hooks say, and the end of its process: never a guess
//!   (an agent silent for a while passes for `ready`).
//! - Not what it did or read itself: `Kill`, `DropTask`, `CloseChat` and
//!   `Seen` say who sends them.
//!
//! When: the end of a turn once it settled ([`SETTLE`]) and what it left in
//! the background had its time, so that of several turns in a row the last
//! one is told; a question once the user is not looking at it. A report that
//! may not go yet (loop guard, rate limit) stays due, tried again every
//! second, until a newer one takes its place.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tam_proto::{
    AgentError, AgentState, AskKind, Background, Event, MessageInfo, Pending, ReportKind,
};
use tracing::{error, info};

use super::snooze::Need;
use super::DaemonState;
use crate::agent::Agent;
use crate::{answer, inbox};

/// How long after a turn ended it is told: another one may start at once (a
/// message that waited, a hook of the user's that has the agent go on), and
/// who is told may read the result itself.
pub const SETTLE: Duration = Duration::from_secs(2);
/// How many times [`SETTLE`] a report is held back once a wait of its
/// recipient's (`tam wait`) found the turn over: it may read the result
/// itself next (`tam result`).
const WAITED: u32 = 30;
/// Most characters of what the agent wrote in a report.
const MAX_QUOTE: usize = 4000;
/// Most things named of those that still go on after a turn.
const MAX_NAMED: usize = 5;

/// What the daemon keeps in memory of every agent, by the id of its member or
/// chat. Also of one nobody is told of: [`DaemonState::prompted_by_user`] is
/// asked of a project's supervisor.
pub(super) struct Reports {
    about: HashMap<String, Followed>,
    /// [`SETTLE`], but in tests.
    settle: Duration,
}

impl Reports {
    pub(super) fn new(settle: Duration) -> Self {
        Self {
            about: HashMap::new(),
            settle,
        }
    }

    fn of(&mut self, id: &str) -> &mut Followed {
        self.about.entry(id.to_string()).or_default()
    }

    /// What `to` knows of `id`.
    fn between(&self, id: &str, to: &str) -> Option<&Recipient> {
        self.about.get(id)?.told.get(to)
    }

    fn between_mut(&mut self, id: &str, to: &str) -> &mut Recipient {
        self.of(id).told.entry(to.to_string()).or_default()
    }

    pub(super) fn forget(&mut self, id: &str) {
        self.about.remove(id);
    }
}

/// An agent, for those that are told of it.
#[derive(Default)]
struct Followed {
    /// The user prompted the turn it is in, or ended last.
    by_user: bool,
    /// It got a prompt since it started.
    prompted: bool,
    asked: Option<Asked>,
    /// By the id of who is told ([`DaemonState::told_of`] says who is now).
    told: BTreeMap<String, Recipient>,
}

/// What one of those told of an agent knows of it, and is yet to be told.
#[derive(Default)]
struct Recipient {
    /// The agent wrote to it in the turn it is in, or ended last.
    wrote: bool,
    /// The end of its last turn is told to it, or due.
    ended: bool,
    /// It had no result since it last asked the agent for something. `None`:
    /// what the ledger says (`Ledger::owes_result`).
    owed: Option<bool>,
    due: Option<Due>,
    question: Question,
    /// The member is dropped, or the chat closed: the ledger forgot who is told
    /// of it.
    dropped: bool,
    /// Why its report did not go when last tried (for the log: said once).
    held: Option<&'static str>,
}

/// Whether a recipient is told of the question the agent asks.
#[derive(Default)]
enum Question {
    #[default]
    No,
    Due,
    /// By this message.
    Told(String),
}

/// A report to send.
struct Due {
    kind: ReportKind,
    after: Instant,
    /// Its text, set once its agent is gone; `None`: written as it is sent.
    text: Option<String>,
}

/// A question the agent's user is asked.
struct Asked {
    pending: Pending,
    text: String,
    since: Instant,
}

/// How an agent ended.
#[derive(Debug, Clone, Copy)]
pub(super) enum Gone<'a> {
    /// By itself, with this exit code.
    Exited(i32),
    /// tam stopped it, asked by the agent of this member or chat (`None`:
    /// by the user).
    Stopped(Option<&'a str>),
    /// tam stopped it as the daemon shuts down: nobody is told.
    Shutdown,
}

impl Gone<'_> {
    /// The exit code recorded for the run: -1 when tam stopped it.
    pub(super) fn code(self) -> i32 {
        match self {
            Self::Exited(code) => code,
            Self::Stopped(_) | Self::Shutdown => -1,
        }
    }
}

/// What to tell one of those told of a member that is dropped, or of a chat
/// that is closed.
pub(super) struct Farewell {
    member: String,
    to: String,
    kind: ReportKind,
    text: String,
}

impl DaemonState {
    /// Who is told how the agent of `id` (a member or a chat) goes, by id:
    /// who started it, then the chat that supervises its project.
    pub(super) fn told_of(&self, id: &str) -> Vec<String> {
        let mut told: Vec<String> = Vec::new();
        told.extend(self.ledger.starter_id(id).map(str::to_string));
        let supervisor = self.supervisor_of(id);
        told.extend(supervisor.filter(|chat| !told.contains(chat)));
        told
    }

    pub(super) fn is_told_of(&self, reader: &str, id: &str) -> bool {
        self.told_of(id).iter().any(|to| to == reader)
    }

    /// An agent starts in `id` (a member or a chat). `prompted`: on a prompt,
    /// which the agent of `by` gave (`None`: the user).
    pub(super) fn agent_started(&mut self, id: &str, prompted: bool, by: Option<&str>) {
        if let Some(by) = by.filter(|_| prompted) {
            // As a message from `by`: one more hop of the exchange it is in,
            // unless it supervises the project (`reached`).
            let hop = self.inbox.next_hop(by);
            self.reached(Some(by), id, hop);
        }
        self.supervision.agent_started(id);
        if prompted {
            self.has_work(id);
        }
        self.reports.of(id).prompted = prompted;
        for to in self.told_of(id) {
            let recipient = self.reports.between_mut(id, &to);
            recipient.ended = false;
            if prompted && by == Some(&to) {
                recipient.owed = Some(true);
            }
            // The one that exited has a successor.
            if matches!(&recipient.due, Some(due) if due.kind == ReportKind::Exited) {
                recipient.due = None;
            }
        }
    }

    /// The agent of `id` gets a prompt. `by_user`: whether its user gave it;
    /// `None` when nobody did (its own work came back to it).
    pub(super) fn agent_prompted(&mut self, id: &str, by_user: Option<bool>) {
        self.has_work(id);
        let followed = self.reports.of(id);
        followed.by_user = by_user.unwrap_or(followed.by_user);
        followed.prompted = true;
        for recipient in followed.told.values_mut() {
            recipient.wrote = false;
            recipient.ended = false;
            if recipient.due.take().is_some() {
                // Its last turn was not told: this one is.
                recipient.owed = Some(true);
            }
        }
    }

    pub(super) fn agent_wrote(&mut self, from: &str, to: &str) {
        if self.is_told_of(to, from) {
            self.reports.between_mut(from, to).wrote = true;
        }
        if self.is_told_of(from, to) {
            self.reports.between_mut(to, from).owed = Some(true);
        }
    }

    /// Take note of what hook `event` of the agent of `id`, applied already,
    /// has to tell of it. `need`: what it newly needs its user for.
    pub(super) fn report_hook(
        &mut self,
        id: &str,
        event: &str,
        payload: Option<&Value>,
        need: Option<Need>,
    ) {
        let ended = match event {
            "Stop" => Some(ReportKind::Finished),
            "StopFailure" => Some(ReportKind::Failed),
            _ => None,
        };
        let asked = (need == Some(Need::Question)).then(|| {
            self.question_over(id);
            let pending = self.agents.get(id).and_then(Agent::pending).cloned()?;
            let text = question_text(event, payload, &pending)?;
            Some(Asked {
                pending,
                text,
                since: Instant::now(),
            })
        });
        let asks = matches!(asked, Some(Some(_)));
        if let Some(asked) = asked {
            self.reports.of(id).asked = asked;
        }
        let after = Instant::now() + self.reports.settle;
        for to in self.told_of(id) {
            let told = self.is_told(id, &to);
            let recipient = self.reports.between_mut(id, &to);
            if let Some(kind) = ended {
                recipient.held = None;
                recipient.ended = told;
                recipient.due = told.then_some(Due {
                    kind,
                    after,
                    text: None,
                });
            }
            if asks && told {
                recipient.question = Question::Due;
            }
        }
    }

    /// The agent of `id` is gone, taken out of the table: `agent`.
    pub(super) fn report_gone(&mut self, id: &str, agent: &Agent, gone: Gone) {
        self.question_over(id);
        if matches!(gone, Gone::Shutdown) {
            return;
        }
        let after = Instant::now() + self.reports.settle;
        for to in self.told_of(id) {
            let text = self.gone_text(id, &to, agent, gone);
            let recipient = self.reports.between_mut(id, &to);
            match (&mut recipient.due, text) {
                (Some(due), text) => due.text = text,
                (due @ None, Some(text)) => {
                    *due = Some(Due {
                        kind: ReportKind::Exited,
                        after,
                        text: Some(text),
                    });
                }
                (None, None) => {}
            }
        }
        self.reports.of(id).prompted = false;
    }

    /// What `to` is told once `agent`, that of `id`, is gone: how its last
    /// turn ended, if it is to be told that still, else that it is gone with
    /// its work unfinished, if it is.
    pub(super) fn gone_text(
        &self,
        id: &str,
        to: &str,
        agent: &Agent,
        gone: Gone,
    ) -> Option<String> {
        let followed = self.reports.about.get(id)?;
        let recipient = followed.told.get(to);
        match recipient.and_then(|r| r.due.as_ref()) {
            // That of an agent before this one, held since.
            Some(Due {
                text: Some(text), ..
            }) => return Some(text.clone()),
            Some(due) => {
                let wrote = recipient.is_some_and(|r| r.wrote);
                let text = self.end_text(id, agent, due.kind, wrote);
                return Some(format!("{text}\n\nIts agent has exited since."));
            }
            None => {}
        }
        let did_it = matches!(gone, Gone::Stopped(Some(by)) if by == to);
        let unfinished = !agent.turn_is_over() || agent.is_busy() || self.owes(id, to);
        if !followed.prompted || !self.is_told(id, to) || !unfinished || did_it {
            return None;
        }
        let label = self.label(id);
        let how = match gone {
            Gone::Exited(0) => format!("The agent of '{label}' exited"),
            Gone::Exited(code) => format!("The agent of '{label}' exited with code {code}"),
            Gone::Stopped(by) => format!("{} stopped the agent of '{label}'", self.who(by)),
            Gone::Shutdown => return None,
        };
        let there = match self.ledger.is_chat(id) {
            true => "",
            false => "Its worktree is still there: ",
        };
        Some(format!(
            "{how}, its work unfinished. {there}tam run {label} resumes its session."
        ))
    }

    /// `members` are about to be dropped, or a chat closed, for `by`: their
    /// agents are gone, the ledger still has them. What to tell those told of
    /// them once it is done ([`DaemonState::report_dropped`]).
    /// `who`: who does it, at the start of a sentence (tam's autoclean too).
    pub(super) fn farewells(
        &self,
        members: &[String],
        by: Option<&str>,
        who: &str,
    ) -> Vec<Farewell> {
        let mut farewells = Vec::new();
        for id in members {
            for to in self.told_of(id) {
                if by != Some(&to) && !members.contains(&to) {
                    farewells.extend(self.farewell(id, to, who));
                }
            }
        }
        farewells
    }

    fn farewell(&self, id: &str, to: String, who: &str) -> Option<Farewell> {
        let label = self.label(id);
        let (did, with) = match self.ledger.is_chat(id) {
            true => ("closed", ""),
            false => ("dropped", " with its worktree"),
        };
        let due = self.reports.between(id, &to).and_then(|r| r.due.as_ref());
        // One whose agent never ran owes a result too, but left no work.
        let unfinished = self.owes(id, &to) && !self.ledger.runs_of(id).is_empty();
        let (kind, text) = match due {
            Some(Due {
                kind: kind @ (ReportKind::Finished | ReportKind::Failed),
                text: Some(text),
                ..
            }) => {
                let with = match with {
                    "" => String::new(),
                    with => format!(",{with}"),
                };
                (*kind, format!("{text}\n\n{who} {did} it since{with}."))
            }
            None if !unfinished => return None,
            _ => (
                ReportKind::Exited,
                format!("{who} {did} '{label}'{with}, its work unfinished."),
            ),
        };
        Some(Farewell {
            member: id.to_string(),
            to,
            kind,
            text,
        })
    }

    /// `members` are gone, dropped or closed for `by`: forget them, and tell
    /// those told of them. Returns who is. `by` knew enough of them: what it
    /// did not read yet is taken back.
    pub(super) fn report_dropped(
        &mut self,
        members: &[String],
        by: Option<&str>,
        farewells: Vec<Farewell>,
    ) -> Vec<String> {
        for id in members {
            self.reports.forget(id);
            if let Some(by) = by {
                self.withdraw_reports(id, by, replaced_by(ReportKind::Finished), "dropped");
            }
        }
        let told = farewells.iter().map(|f| f.to.clone()).collect();
        for farewell in farewells {
            let recipient = self.reports.between_mut(&farewell.member, &farewell.to);
            recipient.dropped = true;
            recipient.due = Some(Due {
                kind: farewell.kind,
                after: Instant::now(),
                text: Some(farewell.text),
            });
            self.report_due(&farewell.member, &farewell.to);
        }
        told
    }

    /// A wait of the agent of `from` finds `id` where it wants it. If that
    /// agent is told of `id`, its report is held back for a while
    /// ([`WAITED`]): it may read the result itself. Called at each look, as
    /// the wait may go on for others.
    pub(super) fn report_waited(&mut self, id: &str, from: Option<&str>) {
        let Some(waiter) = self.sender_member(from) else {
            return;
        };
        if !self.is_told_of(&waiter, id) {
            return;
        }
        let after = Instant::now() + self.reports.settle * WAITED;
        if let Some(due) = &mut self.reports.between_mut(id, &waiter).due {
            due.after = due.after.max(after);
        }
    }

    /// `reader`, which is told of `id`, read its last result itself.
    pub(super) fn result_read(&mut self, id: &str, reader: &str) {
        let recipient = self.reports.between_mut(id, reader);
        recipient.owed = Some(false);
        if matches!(&recipient.due, Some(due) if due.kind == ReportKind::Finished) {
            recipient.due = None;
        }
        self.withdraw_reports(id, reader, &[ReportKind::Finished], "read");
    }

    /// The user prompted `id`: its exchanges with other agents start over,
    /// and those of what it started, and so on.
    pub(super) fn reset_chains(&mut self, id: &str) {
        self.inbox.reset_chain(id);
        for (_, member) in self.ledger.started(id) {
            self.reset_chains(&member.id);
        }
    }
}

impl DaemonState {
    /// Whether `to` is to know how the turn the agent of `id` is in, or ended
    /// last, goes.
    fn is_told(&self, id: &str, to: &str) -> bool {
        let by_user = self.reports.about.get(id).is_some_and(|f| f.by_user);
        !by_user || self.owes(id, to)
    }

    /// Whether the user prompted the turn the agent of `id` is in, or ended
    /// last.
    pub(super) fn prompted_by_user(&self, id: &str) -> bool {
        self.reports.about.get(id).is_some_and(|f| f.by_user)
    }

    /// Whether a report is still due to the agent of `to`, whoever it is about.
    pub(super) fn is_to_be_told(&self, to: &str) -> bool {
        let mut told = self.reports.about.values().filter_map(|f| f.told.get(to));
        told.any(|r| r.due.is_some() || matches!(r.question, Question::Due))
    }

    /// Whether what the agent of `id` waits for is what it told `supervisor`,
    /// or is about to: the end of a turn the user did not prompt, a question
    /// that one can answer. (`Reports` knows the ends the agent's hooks told,
    /// not the guessed ones: an interrupted turn is the user's.)
    pub(super) fn is_supervisors(&self, id: &str, supervisor: &str) -> bool {
        let (Some(agent), Some(followed)) = (self.agents.get(id), self.reports.about.get(id))
        else {
            return false;
        };
        let Some(told) = followed.told.get(supervisor).filter(|_| !followed.by_user) else {
            return false;
        };
        match agent.current_state() {
            AgentState::Ready | AgentState::Error => told.ended,
            AgentState::Question => {
                let answerable = match (agent.ask(), &followed.asked) {
                    (Some(ask), _) => matches!(ask.kind, AskKind::Questions { .. }),
                    // The hook that takes an answer is on its way.
                    (None, Some(asked)) => asked.since.elapsed() < self.reports.settle,
                    (None, None) => false,
                };
                answerable && !matches!(told.question, Question::No)
            }
            _ => false,
        }
    }

    /// A new member of a project owes its supervisor a first result, whoever
    /// prompts it, as it owes one to who started it.
    pub(super) fn owes_first_result(&mut self, id: &str) {
        if let Some(supervisor) = self.supervisor_of(id) {
            self.reports.between_mut(id, &supervisor).owed = Some(true);
        }
    }

    /// Whether `to` waits for a result of `id`.
    fn owes(&self, id: &str, to: &str) -> bool {
        let known = self.reports.between(id, to).and_then(|r| r.owed);
        known.unwrap_or_else(|| self.ledger.owes_result(id, to))
    }

    /// Whether the loop guard keeps what the agent of `id` does now from its
    /// starter.
    pub(super) fn holds_reports(&self, id: &str) -> bool {
        let starter = self.ledger.starter_id(id);
        starter.is_some_and(|starter| !self.unlimited(starter, id))
            && self.inbox.report_hop(id) > inbox::MAX_HOPS
    }

    /// Send what is due. Called every second.
    pub(super) fn send_reports(&mut self) {
        let mut due = Vec::new();
        let mut asked = Vec::new();
        for (id, followed) in &self.reports.about {
            if followed.asked.is_some() {
                asked.push(id.clone());
            }
            let has_due = followed.told.iter().filter(|(_, r)| r.due.is_some());
            due.extend(has_due.map(|(to, _)| (id.clone(), to.clone())));
        }
        for id in asked {
            self.look_at_question(&id);
        }
        for (id, to) in due {
            self.report_due(&id, &to);
        }
    }

    /// Send `to` the report about `id` it has due (the end of a turn, of its
    /// agent or of the member itself), if it is time to.
    fn report_due(&mut self, id: &str, to: &str) {
        // Its drop may still not go through.
        let task = self.ledger.member_task(id);
        if task.is_some_and(|task| self.dropping.contains(task)) {
            return;
        }
        let Some(recipient) = self.reports.between(id, to) else {
            return;
        };
        let Some(due) = recipient.due.as_ref().filter(|d| d.after <= Instant::now()) else {
            return;
        };
        let kind = due.kind;
        let text = match (&due.text, self.agents.get(id)) {
            (Some(text), _) => text.clone(),
            (None, Some(agent)) if agent.is_done() => {
                self.end_text(id, agent, kind, recipient.wrote)
            }
            // The turn went on after all, or what it left in the background
            // may still give it another one.
            (None, _) => return,
        };
        let dropped = recipient.dropped;
        let still_told = match dropped {
            true => self.ledger.knows(to),
            false => self.is_told_of(to, id),
        };
        let text = match self.told_too(id, to) {
            Some(too) => format!("{text}\n\n{too}"),
            None => text,
        };
        if still_told && self.send_report(id, to, kind, &text).is_none() {
            return;
        }
        if dropped {
            let followed = self.reports.of(id);
            followed.told.remove(to);
            if followed.told.is_empty() {
                self.reports.forget(id);
            }
            return;
        }
        let recipient = self.reports.between_mut(id, to);
        recipient.due = None;
        if kind == ReportKind::Finished {
            recipient.owed = Some(false);
        }
    }

    /// A sentence for `to`: who else is told the same of `id`, and may act on
    /// it too.
    fn told_too(&self, id: &str, to: &str) -> Option<String> {
        let mut others = self.told_of(id).into_iter();
        let other = others.find(|other| other != to && self.is_told(id, other))?;
        let label = self.label(&other);
        Some(match self.supervisor_of(id) == Some(other) {
            true => format!("The agent of {label}, which supervises its project, is told too."),
            false => format!("The agent of '{label}', which started it, is told too."),
        })
    }

    /// Tell those told of `id` what its user is asked, once they do not look
    /// at it; take that back once it is over.
    pub(super) fn look_at_question(&mut self, id: &str) {
        let asked = self.reports.about.get(id).and_then(|f| f.asked.as_ref());
        let Some(asked) = asked else {
            return;
        };
        let agent = self.agents.get(id);
        let Some(agent) = agent.filter(|a| a.pending() == Some(&asked.pending)) else {
            self.question_over(id);
            return;
        };
        if agent.viewers() > 0 {
            return;
        }
        let command = agent.ask().and_then(|ask| match &ask.kind {
            AskKind::Questions { questions } => Some(answer::command(&ask.id, questions)),
            _ => None,
        });
        // The hook that takes an answer comes just after the one that tells
        // of the question.
        if command.is_none() && asked.since.elapsed() < self.reports.settle {
            return;
        }
        let label = self.label(id);
        let supervisor = self.supervisor_of(id);
        let asked = asked.text.clone();
        for to in self.told_of(id) {
            let recipient = self.reports.between(id, &to);
            if !recipient.is_some_and(|r| matches!(r.question, Question::Due)) {
                continue;
            }
            let how = match supervisor.as_ref() == Some(&to) {
                true => supervisor_answers(&label, command.as_deref()),
                false => starter_answers(&label, command.as_deref()),
            };
            let too = match self.told_too(id, &to) {
                Some(too) => format!(" {too} The first answer counts."),
                None => String::new(),
            };
            let text = format!(
                "'{label}' asks its user, and waits for the answer:\n\n{asked}\n\n{how}{too}"
            );
            if let Some(sent) = self.send_report(id, &to, ReportKind::Question, &text) {
                self.reports.between_mut(id, &to).question = Question::Told(sent.id);
            }
        }
    }

    /// The question of the agent of `id` was answered, or is no longer
    /// asked: a report of it nobody read says nothing true any more.
    pub(super) fn question_over(&mut self, id: &str) {
        let Some(followed) = self.reports.about.get_mut(id) else {
            return;
        };
        followed.asked = None;
        let told: Vec<Question> = followed
            .told
            .values_mut()
            .map(|r| std::mem::take(&mut r.question))
            .collect();
        for question in told {
            if let Question::Told(message) = question {
                self.withdraw(&message, "over");
            }
        }
    }

    /// Record a report about `from` for the agent of `to`, and hand it over.
    /// `None` when it may not go now: it is to be tried again.
    pub(super) fn send_report(
        &mut self,
        from: &str,
        to: &str,
        kind: ReportKind,
        text: &str,
    ) -> Option<MessageInfo> {
        // `Quiet` is from the project itself, which `unlimited` does not take
        // (members and chats only).
        let unlimited = kind == ReportKind::Quiet || self.unlimited(from, to);
        let hop = match unlimited {
            true => 1,
            false => self.inbox.report_hop(from),
        };
        let held = if unlimited {
            None
        } else if hop > inbox::MAX_HOPS {
            Some("hops")
        } else {
            self.inbox.check_rate(from).err().map(|_| "rate")
        };
        if let Some(why) = held {
            self.report_held(from, to, kind, why);
            return None;
        }
        self.withdraw_reports(from, to, replaced_by(kind), "newer");
        let message = match self.ledger.send_report(from, to, text, hop, kind) {
            Ok(message) => message,
            Err(e) => {
                error!(from = %from, to = %to, "failed to record a report: {e:#}");
                self.report_held(from, to, kind, "ledger");
                return None;
            }
        };
        self.reports.between_mut(from, to).held = None;
        info!(id = %message.id, from = %from, to = %message.to_label, kind = ?kind, "report sent");
        self.activity.record(
            "message.sent",
            json!({
                "message": message.id,
                "from": message.from,
                "to": message.to,
                "report": kind,
                "hop": hop,
                "len": text.chars().count(),
            }),
        );
        self.broadcast(Event::MessageSent {
            message: message.clone(),
        });
        self.hand_over_messages(to);
        Some(message)
    }

    fn report_held(&mut self, from: &str, to: &str, kind: ReportKind, why: &'static str) {
        if self.reports.between_mut(from, to).held.replace(why) != Some(why) {
            self.activity.record(
                "report.held",
                json!({ "from": from, "to": to, "report": kind, "why": why }),
            );
        }
    }

    /// The reports about `from` that wait for the agent of `to`, of these
    /// kinds.
    fn reports_waiting(&self, from: &str, to: &str, kinds: &[ReportKind]) -> Vec<String> {
        self.queued_messages(to)
            .into_iter()
            .filter(|m| m.from.as_deref() == Some(from))
            .filter(|m| m.report.is_some_and(|kind| kinds.contains(&kind)))
            .map(|m| m.id)
            .collect()
    }

    /// Take back the reports about `from`, of these kinds, that the agent of
    /// `to` did not get.
    pub(super) fn withdraw_reports(
        &mut self,
        from: &str,
        to: &str,
        kinds: &[ReportKind],
        why: &'static str,
    ) {
        for message in self.reports_waiting(from, to, kinds) {
            self.withdraw(&message, why);
        }
    }

    /// Take back a report its recipient's agent did not get. (Once handed to
    /// it, there is no way back.)
    fn withdraw(&mut self, id: &str, why: &'static str) {
        let Some(message) = self.ledger.message(id) else {
            return;
        };
        if self.inbox.in_flight(&message.to).iter().any(|i| i == id) {
            return;
        }
        match self.ledger.withdraw_message(id) {
            Ok(true) => {
                info!(id = %id, to = %message.to, why, "report withdrawn");
                self.activity.record(
                    "message.withdrawn",
                    json!({ "message": id, "to": message.to, "why": why }),
                );
                self.broadcast(Event::MessageWithdrawn {
                    id: id.to_string(),
                    to: message.to,
                });
            }
            Ok(false) => {}
            Err(e) => error!(id = %id, "failed to withdraw a report: {e:#}"),
        }
    }
}

impl DaemonState {
    /// How those told of `id` name it (and `tam` takes it).
    pub(super) fn label(&self, id: &str) -> String {
        let label = self.ledger.message_label(id);
        label.unwrap_or_else(|| id.to_string())
    }

    /// Who did something, at the start of a sentence.
    pub(super) fn who(&self, by: Option<&str>) -> String {
        match by {
            None => "The user".into(),
            Some(id) => format!("The agent of '{}'", self.label(id)),
        }
    }

    /// The report of a turn that ended: `agent` is that of `id`.
    fn end_text(&self, id: &str, agent: &Agent, kind: ReportKind, wrote: bool) -> String {
        let label = self.label(id);
        let detail = agent.info(id).detail;
        let mut text = match kind {
            ReportKind::Failed => failed_text(&label, detail.error.as_ref()),
            _ => {
                let response = agent.response().map(|r| r.text.as_str());
                finished_text(&label, response, wrote)
            }
        };
        if let Some(left) = detail.background.as_ref().and_then(left_text) {
            text.push_str(&format!("\n\n{left}"));
        }
        let working: Vec<String> = self
            .ledger
            .started(id)
            .into_iter()
            .filter(|(_, member)| self.agents.get(&member.id).is_some_and(at_work))
            .map(|(task, member)| format!("'{}'", task.member_label(&member)))
            .collect();
        if !working.is_empty() {
            text.push_str(&format!(
                "\n\nWhat it started still works, and wakes it when it is done: {}.",
                named(&working)
            ));
        }
        text
    }
}

/// The reports nobody read yet that one of `kind` takes the place of: what
/// they told is over, or told again. A result stays, but for a newer one.
fn replaced_by(kind: ReportKind) -> &'static [ReportKind] {
    use ReportKind::*;
    match kind {
        Finished => &[Finished, Failed, Exited, Question],
        Failed => &[Failed, Exited, Question],
        Exited => &[Exited, Question],
        Question => &[Question],
        Quiet => &[Quiet],
    }
}

/// What the agent that started `label` can do about its question. `command`:
/// what answers it, if anything but its terminal does.
fn starter_answers(label: &str, command: Option<&str>) -> String {
    match command {
        Some(command) => format!(
            "If your user told you enough to answer, do: {command}. Else the answer is theirs to \
             give, that way or in its terminal (tam attach {label}): tell them if they wait for \
             you."
        ),
        None => format!(
            "The answer is theirs to give, in its terminal (tam attach {label}): tell your user \
             if they wait for you."
        ),
    }
}

/// The same for the agent that supervises its project: the user hears of the
/// question from that one alone, when tam has a way to answer it.
fn supervisor_answers(label: &str, command: Option<&str>) -> String {
    match command {
        Some(command) => format!(
            "If the answer is yours to decide, do: {command}. Else it is the user's, that way or \
             in its terminal (tam attach {label}): tam did not tell them, so ask them."
        ),
        None => format!(
            "Only the user can answer it, in its terminal (tam attach {label}): tam told them."
        ),
    }
}

/// Whether an agent has not come to the end of what it does.
pub(super) fn at_work(agent: &Agent) -> bool {
    use AgentState::*;
    matches!(agent.current_state(), Working | Blocked | Question) || agent.is_busy()
}

fn finished_text(label: &str, response: Option<&str>, wrote: bool) -> String {
    let done = format!("'{label}' finished its turn");
    let Some(response) = response.map(str::trim).filter(|r| !r.is_empty()) else {
        return format!("{done}, with no last message.");
    };
    if wrote {
        // Its result is most often what it wrote.
        return format!("{done}, in which it wrote to you. Its last message: tam result {label}");
    }
    match response.char_indices().nth(MAX_QUOTE) {
        None => format!("{done}. Its last message:\n\n{response}"),
        Some((cut, _)) => format!(
            "{done}. The start of its last message (all of it: tam result {label}):\n\n{}…",
            response[..cut].trim_end()
        ),
    }
}

fn failed_text(label: &str, error: Option<&AgentError>) -> String {
    let why = match error {
        Some(AgentError {
            kind,
            message: Some(message),
        }) => format!("{kind}: {message}"),
        Some(error) => error.kind.clone(),
        None => "unknown error".into(),
    };
    format!(
        "The turn of '{label}' failed ({why}). It goes on when it gets a message: tam msg {label} \
         \"<text>\""
    )
}

/// What an agent that is done left running, or comes back to.
fn left_text(background: &Background) -> Option<String> {
    let work: Vec<String> = background
        .work
        .iter()
        .map(|work| match work.kind.as_str() {
            "wakeup" | "schedule" => format!("a prompt it scheduled ({})", work.summary),
            _ => work.summary.clone(),
        })
        .collect();
    (!work.is_empty()).then(|| format!("Still there in the background: {}.", named(&work)))
}

/// The first of `things`, and how many more.
fn named(things: &[String]) -> String {
    let shown = things.len().min(MAX_NAMED);
    let mut text = things[..shown].join(", ");
    if things.len() > shown {
        text.push_str(&format!(" and {} more", things.len() - shown));
    }
    text
}

/// The question an agent asks its user at hook `event`, as text. `None` for
/// one that is not the agent's: pi's own, whether to trust the project.
fn question_text(event: &str, payload: Option<&Value>, pending: &Pending) -> Option<String> {
    if event == "PiTrust" {
        return None;
    }
    let asked =
        pending.tool.as_deref().zip(payload).and_then(|(tool, p)| {
            match answer::ask_kind(tool, p.get("tool_input")?)? {
                AskKind::Questions { questions } => Some(answer::questions_text(&questions)),
                _ => None,
            }
        });
    let text = asked.unwrap_or_else(|| pending.summary.clone());
    Some(match text.char_indices().nth(MAX_QUOTE) {
        None => text,
        Some((cut, _)) => format!("{}…", &text[..cut]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tam_proto::BackgroundWork;

    #[test]
    fn a_finished_turn_is_told_with_its_last_message() {
        assert_eq!(
            finished_text("fix-login", Some("Fixed.\nTests pass.\n"), false),
            "'fix-login' finished its turn. Its last message:\n\nFixed.\nTests pass."
        );
        assert_eq!(
            finished_text("fix-login", Some("Fixed."), true),
            "'fix-login' finished its turn, in which it wrote to you. Its last message: tam \
             result fix-login"
        );
        for none in [None, Some(" \n")] {
            assert_eq!(
                finished_text("fix-login", none, true),
                "'fix-login' finished its turn, with no last message."
            );
        }
        let long = "é".repeat(MAX_QUOTE + 1);
        let text = finished_text("fix-login", Some(&long), false);
        assert!(text.contains("(all of it: tam result fix-login)"), "{text}");
        assert!(text.ends_with("é…"), "{text}");
        assert_eq!(text.matches('é').count(), MAX_QUOTE);
        assert!(text.chars().count() < inbox::MAX_TEXT);
    }

    #[test]
    fn a_failed_turn_is_told_with_its_error() {
        let error = |message: Option<&str>| AgentError {
            kind: "rate_limit".into(),
            message: message.map(str::to_string),
        };
        let text = failed_text("fix", Some(&error(Some("resets at 3pm"))));
        let failed = "The turn of 'fix' failed (rate_limit: resets at 3pm). It goes on";
        assert!(text.starts_with(failed), "{text}");
        let text = failed_text("fix", Some(&error(None)));
        assert!(text.contains("failed (rate_limit). It goes on"), "{text}");
        assert!(failed_text("fix", None).contains("(unknown error)"));
    }

    #[test]
    fn what_goes_on_is_named() {
        let work = |kind: &str, summary: &str| BackgroundWork {
            kind: kind.into(),
            summary: summary.into(),
            at: None,
        };
        let left = |work: Vec<BackgroundWork>| left_text(&Background { busy: false, work });
        assert_eq!(left(Vec::new()), None);
        assert_eq!(
            left(vec![
                work("shell", "npm run dev"),
                work("schedule", "check CI")
            ])
            .unwrap(),
            "Still there in the background: npm run dev, a prompt it scheduled (check CI)."
        );
        let many: Vec<String> = (1..=7).map(|n| format!("'t{n}'")).collect();
        assert_eq!(named(&many), "'t1', 't2', 't3', 't4', 't5' and 2 more");
    }

    #[test]
    fn a_question_is_told_with_its_options() {
        let pending = |tool: Option<&str>, summary: &str| Pending {
            tool: tool.map(str::to_string),
            summary: summary.into(),
        };
        let ask = pending(Some("AskUserQuestion"), "Which database? (+1 more)");
        let input = json!({ "tool_input": { "questions": [
            { "question": "Which database?", "header": "DB", "multiSelect": false, "options": [
                { "label": "Postgres", "description": "what prod has" }, { "label": "SQLite" } ] },
            { "question": "Which checks?", "multiSelect": true, "options": [
                { "label": "lint" }, { "label": "test" } ] },
        ] } });
        assert_eq!(
            question_text("PreToolUse", Some(&input), &ask).unwrap(),
            "Question 1: Which database?\n1. Postgres: what prod has\n2. SQLite\n\nQuestion 2: \
             Which checks? (one or more)\n1. lint\n2. test"
        );
        let dialog = pending(None, "Name of the release?");
        let text = question_text("PiDialogStart", Some(&json!({})), &dialog);
        assert_eq!(text.as_deref(), Some("Name of the release?"));
        let unread = question_text("PreToolUse", Some(&json!({ "tool_input": {} })), &ask);
        assert_eq!(unread.as_deref(), Some("Which database? (+1 more)"));
        let trust = pending(None, "trust this project?");
        assert_eq!(question_text("PiTrust", Some(&json!({})), &trust), None);
    }
}
