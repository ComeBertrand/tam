//! Reports (#104, #114): tam tells the agent that started a member how that
//! member's agent goes, so that it can end its turn instead of polling: a
//! turn that ended, with its last message; one that failed; a question its
//! user is asked; its end with work unfinished. A report is a message about
//! the member (`MessageInfo::report` says what it tells): it is recorded,
//! wakes the starter's agent as any message does, and counts in the inbox's
//! loop guard and rate limit.
//!
//! What is told:
//! - Every turn, but for those the user prompts once the starter has a
//!   result: they go on with that agent themselves. The starter is owed
//!   another one as soon as it writes to it again.
//! - What the agent's hooks say, and the end of its process: never a guess
//!   (an agent silent for a while passes for `ready`).
//! - Not what the starter did or read itself: `Kill`, `DropTask` and `Seen`
//!   say who sends them.
//!
//! When: the end of a turn once it settled ([`SETTLE`]) and what it left in
//! the background had its time, so that of several turns in a row the last
//! one is told; a question once the user is not looking at it. A report that
//! may not go yet (loop guard, rate limit) stays due, tried again every
//! second, until a newer one takes its place.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tam_proto::{
    AgentError, AgentState, AskKind, AskQuestion, Background, Event, MessageInfo, Pending,
    ReportKind, Response, SeenResponse,
};
use tokio::sync::Mutex;
use tracing::{error, info};

use super::snooze::Need;
use super::DaemonState;
use crate::agent::Agent;
use crate::{answer, inbox};

/// How long after a turn ended it is told: another one may start at once (a
/// message that waited, a hook of the user's that has the agent go on), and
/// the starter may read the result itself.
pub const SETTLE: Duration = Duration::from_secs(2);
/// How many times [`SETTLE`] a report is held back once a wait of the
/// starter's (`tam wait`) found the turn over: it may read the result itself
/// next (`tam result`).
const WAITED: u32 = 30;
/// Most characters of what the agent wrote in a report.
const MAX_QUOTE: usize = 4000;
/// Most things named of those that still go on after a turn.
const MAX_NAMED: usize = 5;

/// What the daemon keeps in memory of the members agents started, by id.
pub(super) struct Reports {
    members: HashMap<String, Started>,
    /// [`SETTLE`], but in tests.
    settle: Duration,
}

impl Reports {
    pub(super) fn new(settle: Duration) -> Self {
        Self {
            members: HashMap::new(),
            settle,
        }
    }

    fn of(&mut self, id: &str) -> &mut Started {
        self.members.entry(id.to_string()).or_default()
    }
}

#[derive(Default)]
struct Started {
    /// The user prompted the turn it is in, or ended last.
    by_user: bool,
    /// It wrote to its starter in that turn.
    wrote: bool,
    /// Its agent got a prompt since it started.
    prompted: bool,
    /// Its starter had no result since it last asked it for something.
    /// `None`: what the ledger says (`Ledger::owes_result`).
    owed: Option<bool>,
    due: Option<Due>,
    asked: Option<Asked>,
    /// Its starter, once the member is dropped and the ledger forgot it.
    dropped: Option<String>,
    /// Why its report did not go when last tried (for the log: said once).
    held: Option<&'static str>,
}

/// A report to send.
struct Due {
    kind: ReportKind,
    after: Instant,
    /// Its text, set once its agent is gone; `None`: written as it is sent.
    text: Option<String>,
}

/// A question the member's user is asked.
struct Asked {
    pending: Pending,
    text: String,
    /// The id of its report, once sent.
    message: Option<String>,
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

/// What to tell the starter of a member that a drop takes away.
pub(super) struct Farewell {
    member: String,
    starter: String,
    kind: ReportKind,
    text: String,
}

impl DaemonState {
    /// An agent starts in `id` (a member or a chat). `prompted`: on a prompt,
    /// which the agent of `by` gave (`None`: the user).
    pub(super) fn agent_started(&mut self, id: &str, prompted: bool, by: Option<&str>) {
        if let Some(by) = by.filter(|_| prompted) {
            // One more hop of the exchange `by` is in, as a message is: what
            // an agent starts does not start its chain over.
            let hop = self.inbox.next_hop(by);
            self.inbox.record_hop(id, hop);
        }
        let Some(starter) = self.ledger.starter_id(id).map(str::to_string) else {
            return;
        };
        let started = self.reports.of(id);
        started.prompted = prompted;
        if prompted && by == Some(&starter) {
            started.owed = Some(true);
        }
        // The one that exited has a successor.
        if matches!(&started.due, Some(due) if due.kind == ReportKind::Exited) {
            started.due = None;
        }
    }

    /// The agent of `id` gets a prompt. `by_user`: whether its user gave it;
    /// `None` when nobody did (its own work came back to it).
    pub(super) fn agent_prompted(&mut self, id: &str, by_user: Option<bool>) {
        if self.ledger.starter_id(id).is_none() {
            return;
        }
        let started = self.reports.of(id);
        started.by_user = by_user.unwrap_or(started.by_user);
        started.wrote = false;
        started.prompted = true;
        if started.due.take().is_some() {
            // Its last turn was not told: this one is.
            started.owed = Some(true);
        }
    }

    pub(super) fn agent_wrote(&mut self, from: &str, to: &str) {
        if self.ledger.starter_id(from) == Some(to) {
            self.reports.of(from).wrote = true;
        }
        if self.ledger.starter_id(to) == Some(from) {
            self.reports.of(to).owed = Some(true);
        }
    }

    /// What hook `event` of the agent of `id`, applied already, has to tell
    /// its starter. `need`: what it newly needs its user for.
    pub(super) fn report_hook(
        &mut self,
        id: &str,
        event: &str,
        payload: Option<&Value>,
        need: Option<Need>,
    ) {
        if self.ledger.starter_id(id).is_none() {
            return;
        }
        let told = self.is_told(id);
        let ended = match event {
            "Stop" => Some(ReportKind::Finished),
            "StopFailure" => Some(ReportKind::Failed),
            _ => None,
        };
        if let Some(kind) = ended {
            let after = Instant::now() + self.reports.settle;
            let started = self.reports.of(id);
            started.held = None;
            started.due = told.then_some(Due {
                kind,
                after,
                text: None,
            });
        }
        if need == Some(Need::Question) && told {
            self.question_over(id);
            let pending = self.agents.get(id).and_then(Agent::pending).cloned();
            let asked = pending.and_then(|pending| {
                let text = question_text(event, payload, &pending)?;
                Some(Asked {
                    pending,
                    text,
                    message: None,
                })
            });
            self.reports.of(id).asked = asked;
        }
        self.look_at_question(id);
    }

    /// The agent of `id` is gone, taken out of the table: `agent`.
    pub(super) fn report_gone(&mut self, id: &str, agent: &Agent, gone: Gone) {
        let Some(starter) = self.ledger.starter_id(id).map(str::to_string) else {
            return;
        };
        self.question_over(id);
        if matches!(gone, Gone::Shutdown) {
            return;
        }
        let (told, owed) = (self.is_told(id), self.owes(id));
        let label = self.label(id);
        let Some(started) = self.reports.members.get(id) else {
            return;
        };
        let text = match &started.due {
            // That of an agent before this one, held since.
            Some(Due {
                text: Some(text), ..
            }) => Some(text.clone()),
            Some(due) => {
                let text = self.end_text(id, agent, due.kind, started.wrote);
                Some(format!("{text}\n\nIts agent has exited since."))
            }
            None => {
                let by_starter = matches!(gone, Gone::Stopped(Some(by)) if by == starter);
                let unfinished = !agent.turn_is_over() || agent.is_busy() || owed;
                (started.prompted && told && unfinished && !by_starter).then(|| {
                    let how = match gone {
                        Gone::Exited(0) => format!("The agent of '{label}' exited"),
                        Gone::Exited(code) => {
                            format!("The agent of '{label}' exited with code {code}")
                        }
                        Gone::Stopped(by) => {
                            format!("{} stopped the agent of '{label}'", self.who(by))
                        }
                        Gone::Shutdown => unreachable!("nobody is told"),
                    };
                    format!(
                        "{how}, its work unfinished. Its worktree is still there: tam run {label} \
                         resumes its session."
                    )
                })
            }
        };
        let after = Instant::now() + self.reports.settle;
        let started = self.reports.of(id);
        started.prompted = false;
        match (&mut started.due, text) {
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

    /// `members` are about to be dropped, for `by`: their agents are gone,
    /// the ledger still has them. What to tell those that started them once
    /// it is done ([`DaemonState::report_dropped`]).
    pub(super) fn farewells(&self, members: &[String], by: Option<&str>) -> Vec<Farewell> {
        let farewell = |id: &String| {
            let starter = self.ledger.starter_id(id)?;
            if by == Some(starter) || members.iter().any(|m| m == starter) {
                return None;
            }
            let (who, label) = (self.who(by), self.label(id));
            let due = self.reports.members.get(id).and_then(|s| s.due.as_ref());
            // One whose agent never ran owes a result too, but left no work.
            let unfinished = self.owes(id) && !self.ledger.runs_of(id).is_empty();
            let (kind, text) = match due {
                Some(Due {
                    kind: kind @ (ReportKind::Finished | ReportKind::Failed),
                    text: Some(text),
                    ..
                }) => (
                    *kind,
                    format!("{text}\n\n{who} dropped it since, with its worktree."),
                ),
                None if !unfinished => return None,
                _ => (
                    ReportKind::Exited,
                    format!("{who} dropped '{label}' with its worktree, its work unfinished."),
                ),
            };
            Some(Farewell {
                member: id.clone(),
                starter: starter.to_string(),
                kind,
                text,
            })
        };
        members.iter().filter_map(farewell).collect()
    }

    /// `members` are dropped: forget them, and tell those that started them.
    pub(super) fn report_dropped(&mut self, members: &[String], farewells: Vec<Farewell>) {
        for id in members {
            self.reports.members.remove(id);
        }
        for farewell in farewells {
            let started = self.reports.of(&farewell.member);
            started.dropped = Some(farewell.starter);
            started.due = Some(Due {
                kind: farewell.kind,
                after: Instant::now(),
                text: Some(farewell.text),
            });
            self.report_due(&farewell.member);
        }
    }

    /// A wait of the agent of `from` finds `id` where it wants it. If that
    /// agent started `id`, its report is held back for a while ([`WAITED`]):
    /// the agent may read the result itself. Called at each look, as the wait
    /// may go on for others.
    pub(super) fn report_waited(&mut self, id: &str, from: Option<&str>) {
        let waiter = self.sender_member(from);
        if waiter.is_none() || self.ledger.starter_id(id) != waiter.as_deref() {
            return;
        }
        let after = Instant::now() + self.reports.settle * WAITED;
        let started = self.reports.members.get_mut(id);
        if let Some(due) = started.and_then(|s| s.due.as_mut()) {
            due.after = due.after.max(after);
        }
    }

    /// The starter of `id` read its last result itself.
    fn result_read(&mut self, id: &str, starter: &str) {
        let started = self.reports.of(id);
        started.owed = Some(false);
        if matches!(&started.due, Some(due) if due.kind == ReportKind::Finished) {
            started.due = None;
        }
        for message in self.reports_waiting(id, starter, &[ReportKind::Finished]) {
            self.withdraw(&message, "read");
        }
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
    /// Whether the starter of `id` is to know how the turn its agent is in,
    /// or ended last, goes.
    fn is_told(&self, id: &str) -> bool {
        let by_user = self.reports.members.get(id).is_some_and(|s| s.by_user);
        !by_user || self.owes(id)
    }

    /// Whether the starter of `id` waits for a result of it.
    fn owes(&self, id: &str) -> bool {
        let known = self.reports.members.get(id).and_then(|s| s.owed);
        known.unwrap_or_else(|| {
            let starter = self.ledger.starter_id(id);
            starter.is_some_and(|starter| self.ledger.owes_result(id, starter))
        })
    }

    /// Whether the loop guard keeps what the agent of `id` does now from its
    /// starter.
    pub(super) fn holds_reports(&self, id: &str) -> bool {
        self.ledger.starter_id(id).is_some() && self.inbox.report_hop(id) > inbox::MAX_HOPS
    }

    /// Send what is due. Called every second.
    pub(super) fn send_reports(&mut self) {
        let waiting: Vec<String> = self
            .reports
            .members
            .iter()
            .filter(|(_, s)| s.due.is_some() || s.asked.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in waiting {
            self.look_at_question(&id);
            self.report_due(&id);
        }
    }

    /// Send the report `id` has due (the end of a turn, of its agent or of the
    /// member itself), if it is time to.
    fn report_due(&mut self, id: &str) {
        // Its drop may still not go through.
        let task = self.ledger.member_task(id);
        if task.is_some_and(|task| self.dropping.contains(task)) {
            return;
        }
        let Some(started) = self.reports.members.get(id) else {
            return;
        };
        let Some(due) = started.due.as_ref().filter(|d| d.after <= Instant::now()) else {
            return;
        };
        let kind = due.kind;
        let text = match (&due.text, self.agents.get(id)) {
            (Some(text), _) => text.clone(),
            (None, Some(agent)) if agent.is_done() => self.end_text(id, agent, kind, started.wrote),
            // The turn went on after all, or what it left in the background
            // may still give it another one.
            (None, _) => return,
        };
        let dropped = started.dropped.clone();
        let starter = dropped
            .clone()
            .or_else(|| self.ledger.starter_id(id).map(str::to_string))
            .filter(|starter| self.ledger.knows(starter));
        if starter.is_some_and(|starter| self.send_report(id, &starter, kind, &text).is_none()) {
            return;
        }
        if dropped.is_some() {
            self.reports.members.remove(id);
            return;
        }
        let started = self.reports.of(id);
        started.due = None;
        if kind == ReportKind::Finished {
            started.owed = Some(false);
        }
    }

    /// Tell the starter of `id` what its user is asked, once they do not
    /// look at it; take that back once it is over.
    fn look_at_question(&mut self, id: &str) {
        let asked = self.reports.members.get(id).and_then(|s| s.asked.as_ref());
        let Some(asked) = asked else {
            return;
        };
        let agent = self.agents.get(id);
        let Some(agent) = agent.filter(|a| a.pending() == Some(&asked.pending)) else {
            self.question_over(id);
            return;
        };
        if asked.message.is_some() || agent.pty().viewers().load(Ordering::Relaxed) > 0 {
            return;
        }
        let text = format!(
            "'{}' asks its user, and waits for the answer:\n\n{}\n\nThe answer is theirs to give, \
             in its terminal (tam attach {0}): tell your user if they wait for you.",
            self.label(id),
            asked.text,
        );
        let Some(starter) = self.ledger.starter_id(id).map(str::to_string) else {
            return;
        };
        if let Some(sent) = self.send_report(id, &starter, ReportKind::Question, &text) {
            if let Some(asked) = self.reports.of(id).asked.as_mut() {
                asked.message = Some(sent.id);
            }
        }
    }

    /// The question of the agent of `id` was answered, or is no longer
    /// asked: a report of it nobody read says nothing true any more.
    pub(super) fn question_over(&mut self, id: &str) {
        let started = self.reports.members.get_mut(id);
        let asked = started.and_then(|s| s.asked.take());
        if let Some(message) = asked.and_then(|asked| asked.message) {
            self.withdraw(&message, "over");
        }
    }

    /// Record a report about `from` for the agent of `to`, and hand it over.
    /// `None` when it may not go now: it is to be tried again.
    fn send_report(
        &mut self,
        from: &str,
        to: &str,
        kind: ReportKind,
        text: &str,
    ) -> Option<MessageInfo> {
        let hop = self.inbox.report_hop(from);
        let held = if hop > inbox::MAX_HOPS {
            Some("hops")
        } else {
            self.inbox.check_rate(from).err().map(|_| "rate")
        };
        if let Some(why) = held {
            self.report_held(from, to, kind, why);
            return None;
        }
        for message in self.reports_waiting(from, to, replaced_by(kind)) {
            self.withdraw(&message, "newer");
        }
        let message = match self.ledger.send_report(from, to, text, hop, kind) {
            Ok(message) => message,
            Err(e) => {
                error!(from = %from, to = %to, "failed to record a report: {e:#}");
                self.report_held(from, to, kind, "ledger");
                return None;
            }
        };
        self.reports.of(from).held = None;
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
        if self.reports.of(from).held.replace(why) != Some(why) {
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
    /// How the agent that started `id` names it (and `tam` takes it).
    fn label(&self, id: &str) -> String {
        let label = self.ledger.message_label(id);
        label.unwrap_or_else(|| id.to_string())
    }

    /// Who did something, at the start of a sentence.
    fn who(&self, by: Option<&str>) -> String {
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

/// `Request::Seen`.
pub(super) async fn handle_seen(
    state: &Arc<Mutex<DaemonState>>,
    responses: &[SeenResponse],
    from: Option<&str>,
) -> Response {
    let mut state = state.lock().await;
    let reader = state.sender_member(from);
    for seen in responses {
        let id = &seen.id;
        let last = match state.agents.get(id) {
            Some(agent) => agent.response().map(|r| r.at),
            None => state.ledger.last_response(id).map(|r| r.at),
        };
        // Another turn ended meanwhile: that one was not seen.
        if seen.at.is_some() && seen.at != last {
            continue;
        }
        // Its last word so far, while it is to come back to it.
        if state.agents.get(id).is_some_and(Agent::is_busy) {
            continue;
        }
        if let Some(reader) = &reader {
            if state.ledger.starter_id(id) == Some(reader) {
                state.result_read(id, reader);
            }
        }
    }
    Response::Ok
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
    }
}

/// Whether an agent has not come to the end of what it does.
fn at_work(agent: &Agent) -> bool {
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
                AskKind::Questions { questions } => Some(questions_text(&questions)),
                _ => None,
            }
        });
    let text = asked.unwrap_or_else(|| pending.summary.clone());
    Some(match text.char_indices().nth(MAX_QUOTE) {
        None => text,
        Some((cut, _)) => format!("{}…", &text[..cut]),
    })
}

/// Questions with their options, numbered when there are several.
fn questions_text(questions: &[AskQuestion]) -> String {
    let one = |(i, q): (usize, &AskQuestion)| {
        let mut text = match questions.len() {
            1 => q.question.clone(),
            _ => format!("{}. {}", i + 1, q.question),
        };
        if q.multi_select {
            text.push_str(" (one or more)");
        }
        for option in &q.options {
            text.push_str(&format!("\n- {}", option.label));
            if let Some(description) = &option.description {
                text.push_str(&format!(": {description}"));
            }
        }
        text
    };
    let texts: Vec<String> = questions.iter().enumerate().map(one).collect();
    texts.join("\n\n")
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
            "1. Which database?\n- Postgres: what prod has\n- SQLite\n\n2. Which checks? (one or \
             more)\n- lint\n- test"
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
