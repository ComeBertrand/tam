//! Answering what an agent asks (a permission, a plan, questions) from a
//! client (`tam ask`, the dashboard) instead of in the agent's terminal.
//!
//! A Claude agent's `PermissionRequest` hook (`tam hook-notify`) reports the
//! request (`HookEvent`), then waits for its answer (`WaitAnswer`), unless
//! tam gave one at once, for a file it lets the agent reach ([`granted`]). The
//! daemon keeps the hook's connection with the request ([`Asks`]) and shows
//! the request to clients as the agent's `AgentDetail::ask`. Claude shows
//! its own dialog meanwhile, and takes whichever answer comes first.
//!
//! A client's `Answer` names the request by its id: the daemon turns it
//! into the hook's output ([`decision`], built from the request as the hook
//! sent it, never from the client's copy) and writes it to that request's
//! connection only, so an answer never reaches another request.
//!
//! A request is over without an answer from tam, and its hook released
//! (it prints nothing: Claude keeps to its own dialog), when:
//! - the hook goes away: the user said no in the terminal (Claude kills the
//!   hook), or it timed out ([`timed_out`]: the dialog is still there);
//! - its tool ran (`PostToolUse`): the user said yes in the terminal, which
//!   leaves the hook running;
//! - a newer request comes, or a turn ends or starts;
//! - the agent exits (its hooks outlive it).
//!
//! A subagent's request is never held: Claude (seen with 2.1.358) shows the
//! dialog of a subagent in the background only once the hook is done, so one
//! that waited would keep the user from answering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tam_proto::{Ask, AskAnswer, AskKind, AskOption, AskQuestion, QuestionAnswer};
use tokio::sync::oneshot;

use crate::provider::{claude_below, TaskAccess, CLAUDE_PERMISSION_TIMEOUT};

/// Longest input or plan an `Ask` carries, in characters (every
/// `AgentInfo` of the agent carries it).
pub const MAX_ASK_TEXT: usize = 16_000;

pub(crate) const ASK_USER_QUESTION: &str = "AskUserQuestion";
const EXIT_PLAN_MODE: &str = "ExitPlanMode";

const GONE: &str = "the request was answered or changed meanwhile: nothing was sent";

/// Input fields shown first, in this order (the others follow, sorted).
const FIRST_FIELDS: &[&str] = &[
    "command",
    "file_path",
    "notebook_path",
    "url",
    "pattern",
    "query",
    "old_string",
    "new_string",
    "content",
];

/// An answer handed to the hook waiting for it: what it prints, and where
/// to say whether it got it.
pub struct Delivery {
    pub output: String,
    pub written: oneshot::Sender<bool>,
}

/// A request a hook waits on.
struct Waiting {
    ask: Ask,
    /// Tells this registration from a later one of the same agent.
    token: u64,
    /// The tool's input, as the hook sent it.
    input: Value,
    tx: oneshot::Sender<Delivery>,
    /// Since when it waits (for the activity log).
    opened: std::time::Instant,
}

/// The requests agents' hooks wait on, by agent id: one per agent (Claude
/// asks one at a time).
#[derive(Default)]
pub struct Asks {
    waiting: HashMap<String, Waiting>,
    next_token: u64,
}

impl Asks {
    /// Register the request of a `PermissionRequest` hook's `payload` for
    /// `agent`, releasing an older one. Returns the request as clients see
    /// it, the registration's token, and where its answer comes; `None` when
    /// it is not one a client can answer (a subagent's, no tool, unreadable
    /// questions).
    pub fn register(
        &mut self,
        agent: &str,
        payload: &Value,
    ) -> Option<(Ask, u64, oneshot::Receiver<Delivery>)> {
        if payload.get("agent_id").is_some_and(Value::is_string) {
            return None;
        }
        let tool = payload.get("tool_name")?.as_str()?.to_string();
        let input = payload.get("tool_input").cloned().unwrap_or(Value::Null);
        let kind = ask_kind(&tool, &input)?;
        let id = loop {
            let id = format!("ask-{:08x}", crate::ledger::random_u32());
            if !self.waiting.values().any(|w| w.ask.id == id) {
                break id;
            }
        };
        let ask = Ask { id, tool, kind };
        self.next_token += 1;
        let token = self.next_token;
        let (tx, rx) = oneshot::channel();
        // Dropping the older one's sender releases its hook.
        self.waiting.insert(
            agent.to_string(),
            Waiting {
                ask: ask.clone(),
                token,
                input,
                tx,
                opened: std::time::Instant::now(),
            },
        );
        Some((ask, token, rx))
    }

    /// The hook of `agent`'s request registered as `token` went away:
    /// forget the request. Returns its id and for how long it waited; `None`
    /// when it waits no more (answered, released, or a newer one came).
    pub fn unregister(&mut self, agent: &str, token: u64) -> Option<(String, Duration)> {
        self.waiting.get(agent).filter(|w| w.token == token)?;
        let waiting = self.waiting.remove(agent)?;
        Some((waiting.ask.id, waiting.opened.elapsed()))
    }

    /// The id of the request `agent` waits on, and for how long.
    pub fn waiting(&self, agent: &str) -> Option<(&str, std::time::Duration)> {
        let waiting = self.waiting.get(agent)?;
        Some((&waiting.ask.id, waiting.opened.elapsed()))
    }

    /// Release the hook of `agent`'s request, if any (it prints nothing).
    /// Returns whether there was one.
    pub fn release(&mut self, agent: &str) -> bool {
        self.waiting.remove(agent).is_some()
    }

    /// Whether hook `event` (with its `payload`) of `agent` tells that the
    /// request it waits on is over: its tool ran, another request came, a
    /// turn ended or started.
    pub fn ended_by(&self, agent: &str, event: &str, payload: Option<&Value>) -> bool {
        let Some(waiting) = self.waiting.get(agent) else {
            return false;
        };
        match event {
            "PostToolUse" | "PostToolUseFailure" => payload.is_some_and(|p| {
                p.get("tool_name").and_then(Value::as_str) == Some(waiting.ask.tool.as_str())
                    && p.get("tool_input")
                        .is_some_and(|input| same_input(input, &waiting.input))
            }),
            "PermissionRequest" | "UserPromptSubmit" | "Stop" | "StopFailure" | "SessionStart"
            | "SessionEnd" => true,
            _ => false,
        }
    }

    fn waiting_on(&self, agent: &str, id: &str) -> Option<&Waiting> {
        let waiting = self.waiting.get(agent);
        waiting.filter(|w| w.ask.id == id && !w.tx.is_closed())
    }

    /// `agent`'s request `id`, if its hook still waits for the answer; else
    /// the error of answering it.
    pub fn current(&self, agent: &str, id: &str) -> Result<&Ask, String> {
        let waiting = self.waiting_on(agent, id);
        waiting.map(|w| &w.ask).ok_or_else(|| GONE.to_string())
    }

    /// Answer `agent`'s request `id`: hand its hook the decision. Returns
    /// where the hook's connection tells whether it got it; an error when
    /// `id` is not the request the agent waits on (answered or changed
    /// meanwhile: nothing is sent) or the answer does not fit it.
    pub fn answer(
        &mut self,
        agent: &str,
        id: &str,
        answer: &AskAnswer,
    ) -> Result<oneshot::Receiver<bool>, String> {
        let gone = || GONE.to_string();
        let waiting = self.waiting_on(agent, id).ok_or_else(gone)?;
        let output = decision(&waiting.ask, &waiting.input, answer)?;
        let waiting = self.waiting.remove(agent).expect("just found");
        let (written, rx) = oneshot::channel();
        waiting
            .tx
            .send(Delivery { output, written })
            .map_err(|_| gone())?;
        Ok(rx)
    }
}

/// Whether a hook that went away after it `waited` that long ran out of time,
/// rather than was killed as the user said no.
pub fn timed_out(waited: Duration) -> bool {
    // It started a little before its wait.
    waited + Duration::from_secs(60) >= Duration::from_secs(CLAUDE_PERMISSION_TIMEOUT)
}

/// What a request asks for, from its tool and input: `None` for questions
/// that cannot be read.
pub(crate) fn ask_kind(tool: &str, input: &Value) -> Option<AskKind> {
    Some(match tool {
        ASK_USER_QUESTION => AskKind::Questions {
            questions: questions(input)?,
        },
        EXIT_PLAN_MODE => {
            let plan = match input.get("plan").and_then(Value::as_str) {
                Some(plan) => plan.to_string(),
                None => input_text(input),
            };
            let (plan, cut) = cap(plan);
            AskKind::Plan { plan, cut }
        }
        _ => {
            let (input, cut) = cap(input_text(input));
            AskKind::Permission { input, cut }
        }
    })
}

/// The questions of an `AskUserQuestion` input, each with its options.
fn questions(input: &Value) -> Option<Vec<AskQuestion>> {
    let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
    let questions = input
        .get("questions")?
        .as_array()?
        .iter()
        .map(|q| {
            let options = q
                .get("options")?
                .as_array()?
                .iter()
                .map(|o| {
                    Some(AskOption {
                        label: str_of(o, "label")?,
                        description: str_of(o, "description").filter(|d| !d.is_empty()),
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(AskQuestion {
                question: str_of(q, "question")?,
                header: str_of(q, "header").filter(|h| !h.is_empty()),
                options,
                multi_select: q.get("multiSelect").and_then(Value::as_bool) == Some(true),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (!questions.is_empty()).then_some(questions)
}

/// Whether the options of `question` go by number: not when one starts with a
/// digit (`3` of `3, 5 or 10`: the third, or the label?).
pub fn numbered(question: &AskQuestion) -> bool {
    let digit = |o: &AskOption| o.label.starts_with(|c: char| c.is_ascii_digit());
    !question.options.iter().any(digit)
}

pub fn questions_text(questions: &[AskQuestion]) -> String {
    let one = |(i, q): (usize, &AskQuestion)| {
        let mut text = match questions.len() {
            1 => q.question.clone(),
            _ => format!("Question {}: {}", i + 1, q.question),
        };
        if q.multi_select {
            text.push_str(" (one or more)");
        }
        for (i, option) in q.options.iter().enumerate() {
            let mark = match numbered(q) {
                true => format!("{}.", i + 1),
                false => "-".into(),
            };
            text.push_str(&format!("\n{mark} {}", option.label));
            if let Some(description) = &option.description {
                text.push_str(&format!(": {description}"));
            }
        }
        text
    };
    let texts: Vec<String> = questions.iter().enumerate().map(one).collect();
    texts.join("\n\n")
}

/// The command that answers the questions `ask` asks, and what it takes.
pub fn command(ask: &str, questions: &[AskQuestion]) -> String {
    let answers: Vec<String> = match questions.len() {
        1 => vec!["\"<answer>\"".into()],
        n => (1..=n).map(|i| format!("\"<answer {i}>\"")).collect(),
    };
    let number = match questions.iter().any(numbered) {
        true => "number or ",
        false => "",
    };
    let several = match questions.iter().any(|q| q.multi_select) {
        true => ", several separated by commas",
        false => "",
    };
    format!(
        "tam ask answer {ask} {} (an option's {number}text{several}, or your own words)",
        answers.join(" ")
    )
}

/// A tool's input as text: a line per field (`command: ls`), the most
/// telling first; a text of several lines below its name, indented.
fn input_text(input: &Value) -> String {
    let Some(fields) = input.as_object() else {
        return serde_json::to_string_pretty(input).unwrap_or_default();
    };
    let mut keys: Vec<&String> = fields.keys().collect();
    let rank = |k: &str| {
        FIRST_FIELDS
            .iter()
            .position(|f| *f == k)
            .unwrap_or(usize::MAX)
    };
    keys.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
    let mut lines = Vec::new();
    for key in keys {
        match &fields[key] {
            Value::String(s) if s.contains('\n') => {
                lines.push(format!("{key}:"));
                lines.extend(s.lines().map(|l| format!("  {l}")));
            }
            Value::String(s) => lines.push(format!("{key}: {s}")),
            other => lines.push(format!("{key}: {other}")),
        }
    }
    lines.join("\n")
}

/// `text` cut to [`MAX_ASK_TEXT`] characters, and whether it was.
fn cap(text: String) -> (String, bool) {
    match text.char_indices().nth(MAX_ASK_TEXT) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text, false),
    }
}

/// Whether a tool's input at `PostToolUse` (`ran`) is the request's
/// (`asked`): the fields both have are the same. Claude adds some after
/// the request (a question's answers and annotations) and leaves some out
/// (a plan's text, which only the request carries). Two calls of a tool
/// at once differ in a field both have (a command, a path).
fn same_input(ran: &Value, asked: &Value) -> bool {
    match (ran.as_object(), asked.as_object()) {
        (Some(ran), Some(asked)) => asked.iter().all(|(k, v)| ran.get(k).is_none_or(|r| r == v)),
        _ => ran == asked,
    }
}

/// What the `PermissionRequest` hook prints for `answer` to `ask`, whose
/// tool's input is `input`: Claude's decision. Plan approval leaves plan
/// mode for the default mode, where edits ask again (Claude would restore
/// the mode from before plan mode, maybe accepting edits). No permission
/// rule is ever added.
pub fn decision(ask: &Ask, input: &Value, answer: &AskAnswer) -> Result<String, String> {
    let decision = match (&ask.kind, answer) {
        (AskKind::Questions { questions }, AskAnswer::Answers { answers }) => {
            let answers = answer_map(questions, answers)?;
            let mut updated = input.clone();
            let Some(fields) = updated.as_object_mut() else {
                return Err("the question's input is not an object".into());
            };
            fields.insert("answers".into(), Value::Object(answers));
            json!({ "behavior": "allow", "updatedInput": updated })
        }
        (AskKind::Questions { .. }, AskAnswer::Allow) => {
            return Err("these are questions: answer them".into());
        }
        (_, AskAnswer::Answers { .. }) => {
            return Err(format!("{} asks no questions", ask.tool));
        }
        // What was not shown is not allowed.
        (
            AskKind::Permission { cut: true, .. } | AskKind::Plan { cut: true, .. },
            AskAnswer::Allow,
        ) => {
            return Err(
                "the request is too long to show in full: allow it in the agent's terminal".into(),
            );
        }
        (AskKind::Plan { .. }, AskAnswer::Allow) => json!({
            "behavior": "allow",
            "updatedInput": input,
            "updatedPermissions": [
                { "type": "setMode", "mode": "default", "destination": "session" }
            ],
        }),
        (AskKind::Permission { .. }, AskAnswer::Allow) => json!({ "behavior": "allow" }),
        (kind, AskAnswer::Deny { reason }) => {
            let reason = reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
            let what = match kind {
                AskKind::Plan { .. } => "rejected this plan",
                AskKind::Questions { .. } => "declined to answer",
                AskKind::Permission { .. } => "denied this",
            };
            // Never `interrupt`: an answer that comes after the user said
            // yes in the terminal (the hook still runs until the tool ends)
            // would stop the turn they let go on. Claude ignores a late
            // deny without it.
            let message = match reason {
                Some(reason) => {
                    format!("The user {what} from the tam dashboard, with this reason: {reason}")
                }
                None => format!(
                    "The user {what} from the tam dashboard, without a reason. \
                     Stop here and wait for their instructions."
                ),
            };
            json!({ "behavior": "deny", "message": message })
        }
    };
    Ok(hook_output(decision))
}

fn hook_output(decision: Value) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PermissionRequest",
            "decision": decision,
        }
    })
    .to_string()
}

/// What the `PermissionRequest` hook prints for a request (`payload`) for a
/// file tam lets the agent reach (`access`), when its session does not know it
/// yet: yes, and all of `access` but its `rules`, for the rest of the session,
/// so that it asks for none of it again. `None`: the request is the user's to
/// answer. So is a command: what one does, beside the files it names, is not
/// for tam to say.
pub fn granted(payload: &Value, access: &TaskAccess) -> Option<String> {
    let (path, writes) = file_asked_for(payload).filter(|_| lacks_permission(payload))?;
    let within = |dir: &PathBuf| leads_to(dir).is_some_and(|dir| path.starts_with(dir));
    let covered = match writes {
        true => access.writable.iter().any(within),
        false => access.readable().any(within),
    };
    if !covered {
        return None;
    }
    let dirs: Vec<String> = access.readable().map(|d| d.display().to_string()).collect();
    let mut updates = vec![json!({
        "type": "addDirectories",
        "directories": dirs,
        "destination": "session",
    })];
    for (behavior, dirs) in [("allow", &access.writable), ("deny", &access.read_only)] {
        let rule = |dir: &PathBuf| json!({ "toolName": "Edit", "ruleContent": claude_below(dir) });
        if !dirs.is_empty() {
            updates.push(json!({
                "type": "addRules",
                "rules": dirs.iter().map(rule).collect::<Vec<_>>(),
                "behavior": behavior,
                "destination": "session",
            }));
        }
    }
    Some(hook_output(json!({
        "behavior": "allow",
        "updatedPermissions": updates,
    })))
}

/// Whether Claude asks for want of a permission: it then offers to give it for
/// the session (to read in the directory, to write there, to accept edits). A
/// request that a rule of the user's raises (`ask`), for a file in a directory
/// of the session, comes without an offer (Claude 2.1.358).
fn lacks_permission(payload: &Value) -> bool {
    let list = |value: &Value, key: &str| value.get(key).and_then(Value::as_array).cloned();
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(String::from);
    let offers = list(payload, "permission_suggestions").unwrap_or_default();
    offers
        .iter()
        .any(|offer| match text(offer, "type").as_deref() {
            Some("addDirectories" | "setMode") => true,
            Some("addRules") => list(offer, "rules")
                .unwrap_or_default()
                .iter()
                .any(|rule| text(rule, "toolName").as_deref() == Some("Read")),
            _ => false,
        })
}

/// The file, or the directory to look in, that one of Claude's file tools asks
/// for, where it leads, and whether to write there.
fn file_asked_for(payload: &Value) -> Option<(PathBuf, bool)> {
    let input = payload.get("tool_input")?;
    let field = |name: &str| input.get(name).and_then(Value::as_str);
    let (path, writes) = match payload.get("tool_name")?.as_str()? {
        "Read" => (field("file_path")?, false),
        "Grep" => (field("path")?, false),
        // Its pattern may lead elsewhere.
        "Glob" if !field("pattern")?.contains("..") && !field("pattern")?.starts_with('/') => {
            (field("path")?, false)
        }
        "Edit" | "Write" => (field("file_path")?, true),
        _ => return None,
    };
    Some((leads_to(Path::new(path))?, writes))
}

/// Where `path` leads, links followed. What does not exist yet is taken as it
/// is written, below the nearest directory that does. `None` when that cannot
/// be told, or for a path that is not absolute.
fn leads_to(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        match at.symlink_metadata() {
            Ok(_) => {
                let there = at.canonicalize().ok()?;
                return Some(
                    missing
                        .into_iter()
                        .rev()
                        .fold(there, |p, name| p.join(name)),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(at.file_name()?);
                at = at.parent()?;
            }
            Err(_) => return None,
        }
    }
}

/// Claude's `answers`: each question's text to its answer, as Claude's own
/// dialog gives it (the options chosen, then the typed answer, joined by
/// `, `).
pub(crate) fn answer_map(
    questions: &[AskQuestion],
    answers: &[QuestionAnswer],
) -> Result<serde_json::Map<String, Value>, String> {
    if answers.len() != questions.len() {
        return Err(format!(
            "{} answers to {} questions",
            answers.len(),
            questions.len()
        ));
    }
    let mut map = serde_json::Map::new();
    for (q, a) in questions.iter().zip(answers) {
        if let Some(label) = a
            .chosen
            .iter()
            .find(|l| !q.options.iter().any(|o| &o.label == *l))
        {
            return Err(format!("'{label}' is not an option of '{}'", q.question));
        }
        let other = a.other.as_deref().map(str::trim).filter(|o| !o.is_empty());
        let parts: Vec<&str> = a.chosen.iter().map(String::as_str).chain(other).collect();
        match parts.len() {
            0 => return Err(format!("'{}' has no answer", q.question)),
            n if n > 1 && !q.multi_select => {
                return Err(format!("'{}' takes one answer", q.question));
            }
            _ => {}
        }
        map.insert(q.question.clone(), parts.join(", ").into());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tool: &str, input: Value) -> Value {
        json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "s",
            "tool_name": tool,
            "tool_input": input,
            "permission_suggestions": [{ "type": "addRules", "rules": [] }],
        })
    }

    fn questions_input() -> Value {
        json!({ "questions": [
            {
                "question": "Which colors?",
                "header": "Colors",
                "multiSelect": true,
                "options": [
                    { "label": "Red", "description": "Red" },
                    { "label": "Blue", "description": "" },
                ],
            },
            {
                "question": "Which size?",
                "header": "Size",
                "multiSelect": false,
                "options": [{ "label": "Small" }, { "label": "Large" }],
            },
        ]})
    }

    fn decision_of(output: &str) -> Value {
        let out: Value = serde_json::from_str(output).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        out["hookSpecificOutput"]["decision"].clone()
    }

    fn answered(chosen: &[&str], other: Option<&str>) -> QuestionAnswer {
        QuestionAnswer {
            chosen: chosen.iter().map(|c| c.to_string()).collect(),
            other: other.map(str::to_string),
        }
    }

    #[test]
    fn a_permission_shows_the_whole_input_most_telling_field_first() {
        let input = json!({
            "replace_all": false,
            "old_string": "a\nb",
            "new_string": "c",
            "file_path": "/w/src/main.rs",
        });
        let kind = ask_kind("Edit", &input).unwrap();
        assert_eq!(
            kind,
            AskKind::Permission {
                input: "file_path: /w/src/main.rs\nold_string:\n  a\n  b\nnew_string: c\nreplace_all: false"
                    .into(),
                cut: false,
            }
        );
        let AskKind::Permission { input, .. } =
            ask_kind("Bash", &json!({"description": "List", "command": "ls -la"})).unwrap()
        else {
            panic!()
        };
        assert_eq!(input, "command: ls -la\ndescription: List");
    }

    #[test]
    fn questions_as_text_and_the_command_that_answers_them() {
        let mut asked = questions(&questions_input()).unwrap();
        assert_eq!(
            questions_text(&asked),
            "Question 1: Which colors? (one or more)\n1. Red: Red\n2. Blue\n\n\
             Question 2: Which size?\n1. Small\n2. Large"
        );
        assert_eq!(
            command("ask-1", &asked),
            "tam ask answer ask-1 \"<answer 1>\" \"<answer 2>\" (an option's number or text, \
             several separated by commas, or your own words)"
        );
        asked.remove(0);
        asked[0].options[1].label = "42 cm".into();
        assert!(!numbered(&asked[0]));
        assert_eq!(questions_text(&asked), "Which size?\n- Small\n- 42 cm");
        assert_eq!(
            command("ask-1", &asked),
            "tam ask answer ask-1 \"<answer>\" (an option's text, or your own words)"
        );
    }

    #[test]
    fn a_request_is_the_current_one_while_its_hook_waits() {
        let mut asks = Asks::default();
        let input = request(ASK_USER_QUESTION, questions_input());
        let (ask, _, rx) = asks.register("m-1", &input).unwrap();
        assert_eq!(asks.current("m-1", &ask.id), Ok(&ask));
        assert_eq!(asks.current("m-1", "ask-00000000"), Err(GONE.into()));
        assert_eq!(asks.current("m-2", &ask.id), Err(GONE.into()));
        drop(rx);
        assert_eq!(asks.current("m-1", &ask.id), Err(GONE.into()));
    }

    #[test]
    fn long_inputs_and_plans_are_cut() {
        let big = "x".repeat(MAX_ASK_TEXT + 10);
        let write = json!({ "content": big });
        let Some(AskKind::Permission { input, cut }) = ask_kind("Write", &write) else {
            panic!()
        };
        assert!(cut);
        assert_eq!(input.chars().count(), MAX_ASK_TEXT);
        // What was not shown is not allowed; a no is fine.
        let ask = Ask {
            id: "ask-1".into(),
            tool: "Write".into(),
            kind: ask_kind("Write", &write).unwrap(),
        };
        let refused = decision(&ask, &write, &AskAnswer::Allow).unwrap_err();
        assert!(refused.contains("too long"), "{refused}");
        assert!(decision(&ask, &write, &AskAnswer::Deny { reason: None }).is_ok());
        let Some(AskKind::Plan { plan, cut }) =
            ask_kind("ExitPlanMode", &json!({ "plan": "# Plan\n- do it" }))
        else {
            panic!()
        };
        assert_eq!((plan.as_str(), cut), ("# Plan\n- do it", false));
    }

    #[test]
    fn questions_keep_their_options() {
        let Some(AskKind::Questions { questions }) =
            ask_kind(ASK_USER_QUESTION, &questions_input())
        else {
            panic!()
        };
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].question, "Which colors?");
        assert_eq!(questions[0].header.as_deref(), Some("Colors"));
        assert!(questions[0].multi_select && !questions[1].multi_select);
        assert_eq!(questions[0].options[0].description.as_deref(), Some("Red"));
        assert_eq!(questions[0].options[1].description, None);
        assert_eq!(questions[1].options[1].label, "Large");
        // Questions that cannot be read are left to the terminal.
        assert!(ask_kind(ASK_USER_QUESTION, &json!({})).is_none());
        assert!(ask_kind(
            ASK_USER_QUESTION,
            &json!({"questions": [{"question": "?"}]})
        )
        .is_none());
    }

    #[test]
    fn allow_once_adds_no_rule() {
        let input = json!({"command": "ls"});
        let ask = Ask {
            id: "ask-1".into(),
            tool: "Bash".into(),
            kind: ask_kind("Bash", &input).unwrap(),
        };
        let d = decision_of(&decision(&ask, &input, &AskAnswer::Allow).unwrap());
        assert_eq!(d, json!({ "behavior": "allow" }));
    }

    #[test]
    fn plan_approval_passes_the_plan_back_and_keeps_edits_asking() {
        let input = json!({"plan": "# P", "planFilePath": "/p.md"});
        let ask = Ask {
            id: "ask-1".into(),
            tool: EXIT_PLAN_MODE.into(),
            kind: ask_kind(EXIT_PLAN_MODE, &input).unwrap(),
        };
        let d = decision_of(&decision(&ask, &input, &AskAnswer::Allow).unwrap());
        assert_eq!(d["behavior"], "allow");
        assert_eq!(d["updatedInput"], input);
        assert_eq!(
            d["updatedPermissions"],
            json!([{ "type": "setMode", "mode": "default", "destination": "session" }])
        );
    }

    #[test]
    fn deny_tells_the_agent_who_and_why() {
        let input = json!({"command": "rm -rf build"});
        let ask = Ask {
            id: "ask-1".into(),
            tool: "Bash".into(),
            kind: ask_kind("Bash", &input).unwrap(),
        };
        let deny = |reason: Option<&str>| {
            let answer = AskAnswer::Deny {
                reason: reason.map(str::to_string),
            };
            decision_of(&decision(&ask, &input, &answer).unwrap())
        };
        assert_eq!(
            deny(Some(" use make clean ")),
            json!({
                "behavior": "deny",
                "message": "The user denied this from the tam dashboard, with this reason: use make clean",
            })
        );
        // No reason: the agent is asked to stop (never `interrupt`, which
        // Claude applies even to a request already answered).
        for reason in [None, Some("  ")] {
            assert_eq!(
                deny(reason),
                json!({
                    "behavior": "deny",
                    "message": "The user denied this from the tam dashboard, without a reason. \
                                Stop here and wait for their instructions.",
                })
            );
        }
    }

    #[test]
    fn answers_are_given_as_claude_gives_them() {
        let input = questions_input();
        let ask = Ask {
            id: "ask-1".into(),
            tool: ASK_USER_QUESTION.into(),
            kind: ask_kind(ASK_USER_QUESTION, &input).unwrap(),
        };
        let answer = AskAnswer::Answers {
            answers: vec![
                answered(&["Red", "Blue"], Some("Teal")),
                answered(&[], Some(" Medium ")),
            ],
        };
        let d = decision_of(&decision(&ask, &input, &answer).unwrap());
        assert_eq!(d["behavior"], "allow");
        assert_eq!(d["updatedInput"]["questions"], input["questions"]);
        assert_eq!(
            d["updatedInput"]["answers"],
            json!({ "Which colors?": "Red, Blue, Teal", "Which size?": "Medium" })
        );

        let refused = |answers: Vec<QuestionAnswer>| {
            decision(&ask, &input, &AskAnswer::Answers { answers }).unwrap_err()
        };
        assert_eq!(
            refused(vec![answered(&["Red"], None)]),
            "1 answers to 2 questions"
        );
        assert_eq!(
            refused(vec![
                answered(&["Red"], None),
                answered(&["Small", "Large"], None)
            ]),
            "'Which size?' takes one answer"
        );
        assert_eq!(
            refused(vec![answered(&["Red"], None), answered(&["Huge"], None)]),
            "'Huge' is not an option of 'Which size?'"
        );
        assert_eq!(
            refused(vec![answered(&[], Some(" ")), answered(&["Small"], None)]),
            "'Which colors?' has no answer"
        );
        assert!(decision(&ask, &input, &AskAnswer::Allow).is_err());
        let bash = Ask {
            id: "ask-2".into(),
            tool: "Bash".into(),
            kind: ask_kind("Bash", &json!({})).unwrap(),
        };
        assert!(decision(&bash, &json!({}), &answer).is_err());
    }

    #[test]
    fn an_answer_reaches_the_request_it_names_only() {
        let mut asks = Asks::default();
        let (first, _, mut first_rx) = asks
            .register("m-1", &request("Bash", json!({"command": "ls"})))
            .unwrap();
        // A newer request releases the older one's hook.
        let (second, token, mut second_rx) = asks
            .register("m-1", &request("Bash", json!({"command": "rm x"})))
            .unwrap();
        assert_ne!(first.id, second.id);
        assert!(matches!(
            first_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let stale = asks
            .answer("m-1", &first.id, &AskAnswer::Allow)
            .unwrap_err();
        assert!(stale.contains("answered or changed meanwhile"), "{stale}");
        assert!(asks.answer("m-2", &second.id, &AskAnswer::Allow).is_err());
        // An answer that does not fit leaves the request waiting.
        let wrong = AskAnswer::Answers { answers: vec![] };
        assert!(asks.answer("m-1", &second.id, &wrong).is_err());

        let _written = asks.answer("m-1", &second.id, &AskAnswer::Allow).unwrap();
        let delivery = second_rx.try_recv().unwrap();
        assert_eq!(
            decision_of(&delivery.output),
            json!({ "behavior": "allow" })
        );
        // Answered: there is nothing left to answer.
        assert!(asks.answer("m-1", &second.id, &AskAnswer::Allow).is_err());
        assert!(asks.unregister("m-1", token).is_none());
    }

    #[test]
    fn a_hook_gone_forgets_its_request_not_a_newer_one() {
        let mut asks = Asks::default();
        let (_, old, _old_rx) = asks.register("m-1", &request("Bash", json!({}))).unwrap();
        let (ask, new, _rx) = asks.register("m-1", &request("Bash", json!({}))).unwrap();
        assert!(asks.unregister("m-1", old).is_none());
        assert!(asks.ended_by("m-1", "Stop", None));
        assert_eq!(asks.unregister("m-1", new).unwrap().0, ask.id);
        let gone = asks.answer("m-1", &ask.id, &AskAnswer::Allow).unwrap_err();
        assert!(gone.contains("nothing was sent"), "{gone}");
        assert!(!asks.release("m-1"));
    }

    #[test]
    fn the_request_ends_when_its_tool_runs_or_the_turn_moves_on() {
        let mut asks = Asks::default();
        let input = questions_input();
        asks.register("m-1", &request(ASK_USER_QUESTION, input.clone()))
            .unwrap();
        let post = |tool: &str, input: Value| json!({ "tool_name": tool, "tool_input": input });
        // Another tool, or the same tool with another input: still waiting.
        assert!(!asks.ended_by("m-1", "PostToolUse", Some(&post("Read", input.clone()))));
        assert!(!asks.ended_by(
            "m-1",
            "PostToolUse",
            Some(&post(ASK_USER_QUESTION, json!({"questions": []})))
        ));
        assert!(!asks.ended_by("m-1", "Notification", None));
        assert!(!asks.ended_by("m-2", "Stop", None));
        // Answered in the terminal: the tool ran, with the answers (and
        // whatever else) added.
        let mut ran = input.clone();
        ran["answers"] = json!({ "Which colors?": "Red" });
        ran["annotations"] = json!({});
        assert!(asks.ended_by("m-1", "PostToolUse", Some(&post(ASK_USER_QUESTION, ran))));
        assert!(asks.ended_by(
            "m-1",
            "PostToolUseFailure",
            Some(&post(ASK_USER_QUESTION, input))
        ));
        // A plan approved in the terminal: its PostToolUse input has no
        // plan.
        let plan = json!({"plan": "# P", "planFilePath": "/p.md"});
        asks.register("m-1", &request(EXIT_PLAN_MODE, plan))
            .unwrap();
        assert!(asks.ended_by("m-1", "PostToolUse", Some(&post(EXIT_PLAN_MODE, json!({})))));
        // Another command of the same tool (a parallel call) is not it.
        asks.register(
            "m-1",
            &request("Bash", json!({"command": "make", "description": "Build"})),
        )
        .unwrap();
        let other = post("Bash", json!({"command": "ls", "description": "Build"}));
        assert!(!asks.ended_by("m-1", "PostToolUse", Some(&other)));
        let ran = post(
            "Bash",
            json!({"command": "make", "description": "Build", "timeout": 1}),
        );
        assert!(asks.ended_by("m-1", "PostToolUse", Some(&ran)));
        for event in [
            "PermissionRequest",
            "UserPromptSubmit",
            "Stop",
            "SessionEnd",
        ] {
            assert!(asks.ended_by("m-1", event, None), "{event}");
        }
        assert!(asks.release("m-1"));
        assert!(!asks.ended_by("m-1", "Stop", None));

        let mut asked = request("Bash", json!({"command": "make"}));
        asked["agent_id"] = json!("a1");
        assert!(asks.register("m-1", &asked).is_none());
    }

    #[test]
    fn a_hook_that_goes_before_its_time_was_told_no() {
        let day = Duration::from_secs(CLAUDE_PERMISSION_TIMEOUT);
        assert!(!timed_out(Duration::from_secs(3)));
        assert!(!timed_out(day / 2));
        assert!(timed_out(day - Duration::from_secs(1)));
    }

    #[test]
    fn tam_answers_for_the_files_it_gives_and_no_others() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (project, peer, other) = (dir("project"), dir("peer"), dir("other"));
        std::fs::write(other.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(&other, peer.join("out")).unwrap();
        std::os::unix::fs::symlink(&peer, tmp.path().join("link")).unwrap();
        let access = TaskAccess {
            dirs: vec![project.clone()],
            writable: vec![project.clone()],
            read_only: vec![peer.clone()],
            rules: vec!["Bash(git push)".into()],
        };
        // As Claude 2.1.358 offers to open the directory of a file.
        let to_read = json!([{
            "type": "addRules", "rules": [{ "toolName": "Read", "ruleContent": "//d/**" }],
            "behavior": "allow", "destination": "session",
        }]);
        let edits = json!({ "type": "setMode", "mode": "acceptEdits", "destination": "session" });
        let to_write = json!([
            edits, { "type": "addDirectories", "directories": ["/d"], "destination": "session" },
        ]);
        let asks = |tool: &str, input: Value| {
            let offers = match tool {
                "Edit" | "Write" => &to_write,
                _ => &to_read,
            };
            let payload = json!({
                "tool_name": tool, "tool_input": input, "permission_suggestions": offers,
            });
            granted(&payload, &access)
        };
        let file = |tool: &str, path: PathBuf| asks(tool, json!({ "file_path": path }));

        let answer = file("Read", peer.join("src/not-there-yet.rs")).unwrap();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        let rule =
            |dir: &PathBuf| json!([{ "toolName": "Edit", "ruleContent": claude_below(dir) }]);
        assert_eq!(
            answer["hookSpecificOutput"],
            json!({
                "hookEventName": "PermissionRequest",
                "decision": {
                    "behavior": "allow",
                    "updatedPermissions": [
                        { "type": "addDirectories", "directories": [project, peer], "destination": "session" },
                        { "type": "addRules", "rules": rule(&project), "behavior": "allow", "destination": "session" },
                        { "type": "addRules", "rules": rule(&peer), "behavior": "deny", "destination": "session" },
                    ],
                },
            })
        );
        assert!(file("Write", project.join("project.md")).is_some());
        assert!(file("Edit", project.join("project.md")).is_some());
        assert!(file("Read", tmp.path().join("link/src/lib.rs")).is_some());
        assert!(asks("Grep", json!({ "pattern": "/x", "path": peer })).is_some());
        assert!(asks("Glob", json!({ "pattern": "**/*.rs", "path": peer })).is_some());

        // Not to write in what is read only, nor outside, however it is said;
        // nor a command: the project's rules are Claude's to follow.
        for (tool, input) in [
            ("Bash", json!({ "command": "git push" })),
            ("Edit", json!({ "file_path": peer.join("src/lib.rs") })),
            ("Write", json!({ "file_path": tmp.path().join("link/new") })),
            ("Read", json!({ "file_path": other.join("secret") })),
            ("Read", json!({ "file_path": peer.join("out/secret") })),
            ("Read", json!({ "file_path": peer.join("../other/secret") })),
            (
                "Read",
                json!({ "file_path": peer.join("nowhere/../../other/secret") }),
            ),
            ("Read", json!({ "file_path": "src/lib.rs" })),
            ("Read", json!({})),
            ("Glob", json!({ "pattern": "../other/*", "path": peer })),
            ("Glob", json!({ "pattern": "/etc/*", "path": peer })),
            ("Glob", json!({ "pattern": "*.rs" })),
            (
                "Bash",
                json!({ "command": format!("cat {}", peer.join("a").display()) }),
            ),
            ("WebFetch", json!({ "url": "https://example.com" })),
        ] {
            let answer = asks(tool, input.clone());
            assert_eq!(answer, None, "{tool} {input}");
        }

        // In a directory of its session, Claude offers nothing when a rule of
        // the user's has it ask, else to accept edits.
        for (path, settled) in [(peer.join("a"), false), (project.join("a"), true)] {
            let edit = json!({ "file_path": path });
            let mut payload = json!({ "tool_name": "Edit", "tool_input": edit });
            assert_eq!(granted(&payload, &access), None);
            payload["permission_suggestions"] = json!([edits]);
            assert_eq!(granted(&payload, &access).is_some(), settled);
        }
    }
}
