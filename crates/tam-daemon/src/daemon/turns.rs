//! Which prompts start a turn that tam keeps (#114, see [`crate::turns`]):
//! one somebody gives the agent of a task member, the user or another agent,
//! while no turn of it runs. So a message it gets as it works belongs to the
//! turn that runs, and so does what its own work gives it afterwards (a
//! background task that ends, a wake-up it scheduled): nobody asked for more.
//! Not a chat's: others work in its checkout.
//!
//! The snapshot is taken beside everything else; only the reply to the
//! prompt's hook waits for it, for a time ([`turns::HOLD`]), so that the
//! agent changes nothing before.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tam_proto::Response;
use tam_worktree::git;
use tam_worktree::snapshot::Limits;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::warn;

use super::DaemonState;
use crate::activity;
use crate::agent::Agent;
use crate::ledger::now;
use crate::turns::{self, Started};

impl DaemonState {
    /// Somebody's prompt comes to the agent of `member`: the turn it starts,
    /// if it does and turns are kept. To be asked before the prompt changes
    /// the agent's state.
    pub(super) fn turn_started(&mut self, member: &str) -> Option<Started> {
        if !self.agents.get(member).is_some_and(Agent::is_at_prompt) {
            return None;
        }
        let dir = self.ledger.member(member)?.1.dir;
        self.turns.start(member, &dir, now())
    }
}

/// Take the snapshot of the turn that starts, and keep it. Git runs in `env`
/// (the agent's, which has its tools: a filter such as git-lfs), or in this
/// process's if empty.
pub(super) fn take(
    state: &Arc<Mutex<DaemonState>>,
    turn: Started,
    env: BTreeMap<String, String>,
) -> JoinHandle<()> {
    let state = state.clone();
    let env = Some(env).filter(|env| !env.is_empty());
    tokio::spawn(async move {
        let (member, number) = (turn.member.clone(), turn.number);
        let taking = || git::with_env(env, || turn.take(&Limits::default()));
        let taken = match tokio::task::spawn_blocking(taking).await {
            Ok(Ok(taken)) => taken,
            Ok(Err(e)) => return warn!(%member, "no turn kept for tam diff: {e:#}"),
            Err(e) => return warn!(%member, "no turn kept for tam diff: {e}"),
        };
        let guard = state.lock().await;
        if guard.ledger.member(&member).is_none() {
            drop(guard);
            return remove(vec![taken.discard()]).await;
        }
        guard.activity.record(
            "turn.snapshot",
            json!({
                "id": member,
                "turn": number,
                "ms": activity::ms(taken.took),
                "error": taken.problem.as_deref().map(|p| activity::cut(p, 500)),
            }),
        );
        let older = taken.keep();
        drop(guard);
        match older {
            Ok(older) => remove(older).await,
            Err(e) => warn!(%member, "no turn kept for tam diff: {e:#}"),
        }
    })
}

pub(super) async fn remove(dirs: Vec<PathBuf>) {
    if !dirs.is_empty() {
        let removing = move || dirs.iter().for_each(|dir| turns::remove(dir));
        let _ = tokio::task::spawn_blocking(removing).await;
    }
}

pub(super) async fn handle_list(state: &Arc<Mutex<DaemonState>>, member: &str) -> Response {
    let state = state.lock().await;
    if state.ledger.member(member).is_none() {
        return Response::Error {
            message: format!("no task member '{member}'"),
        };
    }
    Response::Turns {
        turns: state.turns.of(member),
        off: state.turns.off(),
    }
}
