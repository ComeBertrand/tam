//! What an agent leaves in the background when its turn ends (#114).
//!
//! Claude's `Stop` hook lists it: the commands, subagents, monitors… that
//! still run (`background_tasks`) and the prompts it scheduled
//! (`session_crons`: `ScheduleWakeup`, `CronCreate`, `/loop`). Each gives
//! the agent another turn, without the user, when it ends or comes: until
//! then the agent is `ready`, but not done.
//!
//! Such work holds the end of the turn ([`Background::busy`]): the agent
//! does not need the user yet. Not for ever, or a development server would
//! hold it for good: each task for a time ([`HOLD`]) from the first turn that
//! ended with it running, whatever turns come after; a prompt scheduled once
//! when it comes within that time of the turn's end. One that comes again and
//! again holds nothing: each of its turns is an end of its own.
//!
//! Work Claude forgets without a new turn (a command the user stopped) is
//! not told: it holds until its time is up.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;
use tam_proto::{Background, BackgroundWork};

use crate::provider::{one_line, str_field};

/// How long work in the background holds the end of a turn.
pub const HOLD: Duration = Duration::from_secs(10 * 60);

/// What went on when an agent's last turn ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AfterTurn {
    work: Vec<BackgroundWork>,
    /// When the turn ended (Unix timestamp in seconds, as the others).
    ended_at: u64,
    /// The tasks among `work`, by Claude's id: when a turn first ended with
    /// each running.
    since: HashMap<String, u64>,
    /// When the prompts scheduled once come.
    wakeups: Vec<u64>,
}

impl AfterTurn {
    /// What the input of a `Stop` hook says goes on, `now`. `before`: what
    /// went on after the turn before.
    pub fn new(input: &Value, before: &Self, now: u64) -> Self {
        let list = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        };
        let mut after = Self {
            ended_at: now,
            ..Self::default()
        };
        for task in list("background_tasks") {
            let first = |keys: &[&str]| keys.iter().find_map(|key| str_field(task, key));
            let kind = first(&["type"]).unwrap_or("task");
            let summary = first(&["description", "command", "name", "tool", "agent_type"]);
            after.work.push(BackgroundWork {
                kind: kind.to_string(),
                summary: one_line(summary.unwrap_or(kind)),
                at: None,
            });
            if let Some(id) = str_field(task, "id") {
                let since = before.since.get(id).copied().unwrap_or(now);
                after.since.insert(id.to_string(), since);
            }
        }
        for prompt in list("session_crons") {
            let again = prompt.get("recurring").and_then(Value::as_bool) == Some(true);
            // Milliseconds; not in Claude's documentation, so maybe absent.
            let at = prompt.get("next_fire_at").and_then(Value::as_u64);
            let at = at.map(|ms| ms / 1000);
            after.work.push(BackgroundWork {
                kind: if again { "schedule" } else { "wakeup" }.to_string(),
                summary: one_line(str_field(prompt, "prompt").unwrap_or_default()),
                at,
            });
            after.wakeups.extend(at.filter(|_| !again));
        }
        after
    }

    /// Show nothing of what goes on until a turn ends: another one starts,
    /// this one failed, or the session changed. The tasks keep their time.
    pub fn untold(&mut self) {
        self.work.clear();
        self.wakeups.clear();
    }

    /// Whether the task of this id (a subagent's is its own) went on when
    /// the turn ended.
    pub fn runs(&self, id: &str) -> bool {
        self.since.contains_key(id)
    }

    /// What clients see of it `now`, the work holding the end of the turn
    /// for `hold`; `None` when nothing goes on.
    pub fn shown(&self, now: u64, hold: Duration) -> Option<Background> {
        (!self.work.is_empty()).then(|| Background {
            busy: self.held_until(hold).is_some_and(|until| now < until),
            work: self.work.clone(),
        })
    }

    /// Until when the end of the turn is held; `None` when nothing holds it.
    fn held_until(&self, hold: Duration) -> Option<u64> {
        let hold = hold.as_secs();
        let turn = self.ended_at + hold;
        let tasks = self.since.values().map(|since| since + hold);
        let wakeups = self.wakeups.iter().filter(|at| **at <= turn).map(|_| turn);
        tasks.chain(wakeups).max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MINUTE: u64 = 60;

    /// Tasks as Claude 2.1.358 lists them.
    fn task(id: &str, kind: &str, description: &str) -> Value {
        json!({ "id": id, "type": kind, "status": "running", "description": description })
    }

    fn cron(prompt: &str, recurring: bool, at: Option<u64>) -> Value {
        let mut cron = json!({ "id": "84a9db05", "schedule": "46 22 * * *",
            "recurring": recurring, "prompt": prompt });
        if let Some(at) = at {
            cron["next_fire_at"] = json!(at * 1000 + 250);
        }
        cron
    }

    fn stop(tasks: &[Value], crons: &[Value]) -> Value {
        json!({ "background_tasks": tasks, "session_crons": crons })
    }

    fn after(tasks: &[Value], crons: &[Value], before: &AfterTurn, now: u64) -> AfterTurn {
        AfterTurn::new(&stop(tasks, crons), before, now)
    }

    fn busy(after: &AfterTurn, now: u64) -> bool {
        after.shown(now, HOLD).is_some_and(|b| b.busy)
    }

    #[test]
    fn a_stop_says_what_goes_on() {
        let none = AfterTurn::default();
        assert_eq!(none.shown(0, HOLD), None);
        for input in [json!({}), stop(&[], &[]), json!({"background_tasks": null})] {
            assert_eq!(AfterTurn::new(&input, &none, 5).shown(5, HOLD), None);
        }

        let mut server = task("b1", "MCP task", "");
        server["server"] = json!("ci");
        server["tool"] = json!("run_pipeline");
        let mut nameless = task("b2", "shell", "");
        nameless["command"] = json!("npm test\nnpm run e2e");
        let shown = after(
            &[
                task("b0", "shell", "Run the whole test suite"),
                nameless,
                server,
                json!({}),
            ],
            &[
                cron("check the deploy", false, Some(90)),
                cron("say hi", true, None),
            ],
            &none,
            5,
        )
        .shown(5, HOLD)
        .unwrap();
        let work: Vec<_> = shown
            .work
            .iter()
            .map(|w| (w.kind.as_str(), w.summary.as_str(), w.at))
            .collect();
        assert_eq!(
            work,
            [
                ("shell", "Run the whole test suite", None),
                ("shell", "npm test …", None),
                ("MCP task", "run_pipeline", None),
                ("task", "task", None),
                ("wakeup", "check the deploy", Some(90)),
                ("schedule", "say hi", None),
            ]
        );
    }

    #[test]
    fn a_task_holds_from_the_first_turn_that_left_it() {
        let hold = HOLD.as_secs();
        let server = task("srv", "shell", "Start the server");
        let first = after(std::slice::from_ref(&server), &[], &AfterTurn::default(), 0);
        assert!(busy(&first, 0) && busy(&first, hold - 1));
        assert!(!busy(&first, hold));
        assert_eq!(first.shown(hold, HOLD).unwrap().work.len(), 1);

        // A later turn gives it no more time; a new task has its own.
        let later = after(std::slice::from_ref(&server), &[], &first, 8 * MINUTE);
        assert!(busy(&later, hold - 1) && !busy(&later, hold));
        let tests = task("t", "shell", "Run the tests");
        let both = after(&[server.clone(), tests], &[], &later, 9 * MINUTE);
        assert!(busy(&both, 18 * MINUTE) && !busy(&both, 19 * MINUTE));
        let after_an_hour = after(std::slice::from_ref(&server), &[], &both, 60 * MINUTE);
        assert!(!busy(&after_an_hour, 60 * MINUTE));
        // Nothing is told while a turn runs; the server keeps its time.
        let mut running = first.clone();
        running.untold();
        assert_eq!(running.shown(MINUTE, HOLD), None);
        let later = after(std::slice::from_ref(&server), &[], &running, 9 * MINUTE);
        assert!(busy(&later, hold - 1) && !busy(&later, hold));
        // Its id forgotten once a turn ends without it.
        let gone = after(&[], &[], &after_an_hour, 61 * MINUTE);
        assert!(busy(
            &after(&[server], &[], &gone, 62 * MINUTE),
            63 * MINUTE
        ));
    }

    #[test]
    fn a_wake_up_holds_when_it_comes_soon() {
        let none = AfterTurn::default();
        let left = |cron: Value| after(&[], &[cron], &none, 100);
        let limit = 100 + HOLD.as_secs();
        // Claude may fire it late: it holds until the limit.
        let soon = left(cron("check", false, Some(160)));
        assert!(busy(&soon, 100) && busy(&soon, limit - 1) && !busy(&soon, limit));
        assert!(busy(&left(cron("check", false, Some(limit))), 100));
        for holds_nothing in [
            cron("check", false, Some(limit + 1)),
            cron("check", false, None),
            cron("check", true, Some(160)),
        ] {
            let left = left(holds_nothing);
            assert!(!busy(&left, 100));
            assert_eq!(left.shown(100, HOLD).unwrap().work.len(), 1);
        }
    }
}
