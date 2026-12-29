//! Questions an agent answers (#114): `tam ask answer`, run by the agent that
//! started the one that asks. It answers those only: a permission or a plan is
//! the user's to approve, and so is what they are looking at. The answer goes
//! as one a client gives (`answer.rs`), but it is no word of the user's: no
//! snooze ends, no chat has a turn, and the agent that asked is told whose it
//! is, by the hook its question ends with.
//!
//! An answer counts as a message in the inbox's loop guard and rate limit.
//!
//! As for an agent's other commands, who calls is what `$TAM_AGENT_ID` says:
//! an agent that unsets it passes for the user.

use serde_json::{Map, Value};
use tam_proto::{AskAnswer, AskKind};

use super::DaemonState;
use crate::agent::Agent;
use crate::{answer, inbox, peers};

/// An answer an agent gave.
pub(super) struct Answered {
    /// The member or chat it runs for.
    pub by: String,
    /// The answers, by question, as the asker's hook gets them.
    answers: Map<String, Value>,
}

impl DaemonState {
    /// Check that the agent of `from` may give `answer` to the request `ask`
    /// of agent `id`, and count it as a message it sends. Returns it as
    /// [`Self::answered_by`] takes it, else why not.
    pub(super) fn agent_answers(
        &mut self,
        from: &str,
        id: &str,
        ask: &str,
        answer: &AskAnswer,
    ) -> Result<Answered, String> {
        let label = self.ledger.message_label(id);
        let label = label.unwrap_or_else(|| id.to_string());
        let by = self
            .sender_member(Some(from))
            .filter(|by| self.ledger.starter_id(id) == Some(by))
            .ok_or_else(|| {
                format!("only the user, or the agent that started '{label}', answers its questions")
            })?;
        let asked = self.asks.current(id, ask)?;
        let (AskKind::Questions { questions }, AskAnswer::Answers { answers }) =
            (&asked.kind, answer)
        else {
            return Err(format!(
                "only the user approves what '{label}' asks to do: tam attach {label}"
            ));
        };
        let answers = answer::answer_map(questions, answers)?;
        if self.agents.get(id).is_some_and(|a| a.viewers() > 0) {
            return Err(format!(
                "the user is at the terminal of '{label}': the answer is theirs"
            ));
        }
        let hop = self.agent_sends(&by)?;
        self.inbox.record_hop(id, hop);
        Ok(Answered { by, answers })
    }

    /// Agent `id` got the answer of another one.
    pub(super) fn answered_by(&mut self, id: &str, answered: Answered) {
        self.agent_wrote(&answered.by, id);
        self.answered.insert(id.to_string(), answered);
    }

    /// What agent `id` is told at hook `event` of who answered its question,
    /// as that tool ends. Nothing when another answer got there first: the
    /// user's.
    pub(super) fn take_answer_note(
        &mut self,
        id: &str,
        event: &str,
        payload: Option<&Value>,
    ) -> Option<String> {
        let ended = match event {
            "PostToolUse" => payload.is_some_and(|p| {
                p.get("tool_name").and_then(Value::as_str) == Some(answer::ASK_USER_QUESTION)
            }),
            "UserPromptSubmit" | "Stop" | "StopFailure" | "SessionStart" => true,
            _ => false,
        };
        let answered = ended.then(|| self.answered.remove(id)).flatten()?;
        if event != "PostToolUse" {
            return None;
        }
        let taken = payload.and_then(|p| p.get("tool_input")?.get("answers")?.as_object());
        if taken.is_some_and(|taken| *taken != answered.answers) {
            return None;
        }
        let by = self.ledger.message_label(&answered.by)?;
        Some(peers::answered_by(&by))
    }

    /// Count a message (or an answer) the agent of `sender` gives another
    /// one now: its hop, or why it may not.
    pub(super) fn agent_sends(&mut self, sender: &str) -> Result<u32, String> {
        let hop = self.inbox.next_hop(sender);
        if hop > inbox::MAX_HOPS {
            let label = self.ledger.message_label(sender);
            let label = label.unwrap_or_else(|| sender.to_string());
            return Err(format!(
                "loop guard: this would be message {hop} of an exchange between agents (at most \
                 {}); it starts over once the user prompts '{label}'",
                inbox::MAX_HOPS
            ));
        }
        self.inbox.check_rate(sender)?;
        Ok(hop)
    }

    /// What the agent of `label` waits for its user to answer before it reads
    /// its messages.
    pub(super) fn waits_first(&self, agent: &Agent, label: &str) -> Option<String> {
        agent.pending()?;
        let what = match agent.current_state() {
            tam_proto::AgentState::Question => {
                format!("the answer to a question (tam ask read {label})")
            }
            _ => format!("its user to approve something (tam attach {label})"),
        };
        Some(format!(
            "the agent of '{label}' waits for {what}, and reads its messages after that"
        ))
    }
}
