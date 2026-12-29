//! Results the user has seen (#114). An agent at the end of its turn has
//! something for the user until they saw how it ended: it is still at its
//! prompt then, with nothing new (`AgentDetail::seen`, which clients show
//! apart). They saw it when
//! - they view the agent as the turn ends, or later: attached to it, typing
//!   into its pane or scrolling it;
//! - a client says it showed it to them ([`handle_seen`], from no agent):
//!   the dashboard once its pane has shown the agent for a few seconds, `tam
//!   result`, `tam msg --wait`.
//!
//! How the next turn ends is to be seen anew. Kept with the agent
//! (`Agent::see`), not in the ledger: no agent outlives the daemon.

use std::sync::Arc;

use serde_json::json;
use tam_proto::{Event, Response, SeenResponse};
use tokio::sync::Mutex;

use super::DaemonState;
use crate::activity;
use crate::agent::Agent;

impl DaemonState {
    /// The user sees how the last turn of agent `id` ended, `how` they do:
    /// clients are told if that is new.
    pub(super) fn seen_by_user(&mut self, id: &str, how: &str) {
        let Some(waited) = self.agents.get_mut(id).and_then(Agent::see) else {
            return;
        };
        let Some(info) = self.agent_info(id) else {
            return;
        };
        self.activity.record(
            "agent.seen",
            json!({
                "id": id,
                "task": info.task,
                "how": how,
                "waited_ms": activity::ms(waited),
            }),
        );
        self.broadcast(Event::AgentUpdated {
            id: id.to_string(),
            info,
        });
    }

    /// The agents viewed now are seen: looked at every second, for a turn
    /// that ended without a hook to say so.
    pub(super) fn see_viewed(&mut self) {
        let viewed = self.agents.iter().filter(|(_, agent)| agent.viewers() > 0);
        let viewed: Vec<String> = viewed.map(|(id, _)| id.clone()).collect();
        for id in viewed {
            self.seen_by_user(&id, "viewer");
        }
    }
}

/// `Request::Seen`: the user, or an agent, was shown these responses.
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
        if from.is_none() {
            state.seen_by_user(id, "shown");
        }
        // Busy in the background, it has another turn to come: the agent that
        // started it still waits for the result of that one.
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
