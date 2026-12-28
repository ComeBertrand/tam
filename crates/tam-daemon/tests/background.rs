//! What an agent leaves in the background once its turn is over (#114),
//! through a daemon: its subagents' hooks come after the end of the turn.
//! See `common`.

mod common;

use common::World;
use serde_json::{json, Value};
use tam_proto::{AgentState, AskAnswer, Request, Response};

/// A subagent's tool call: Claude gives its hooks the subagent's id.
fn by_a_subagent(command: &str) -> Value {
    json!({
        "tool_name": "Bash", "tool_input": { "command": command },
        "agent_id": "af7dbc6b9d05749ba", "agent_type": "general-purpose",
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_goes_on_and_asks_after_the_turn() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let task = world.task(&mut conn, "fix", &["api"]).await;
    let id = task.members[0].id.as_str();

    conn.turn(id, "go", "Started it.").await;
    events
        .event(|e| {
            matches!(e, tam_proto::Event::StateChange { new, .. } if *new == AgentState::Ready)
                .then_some(())
        })
        .await;
    conn.hook(id, "PostToolUse", by_a_subagent("ls")).await;
    assert_eq!(conn.agent(id).await.state, AgentState::Ready);

    // A permission it needs shows as the agent's.
    let mut hook = world.permission(id, by_a_subagent("make")).await;
    let ask = events
        .agent_updated(id, |a| a.detail.ask.is_some())
        .await
        .detail
        .ask
        .unwrap()
        .id;
    let agent = conn.agent(id).await;
    assert_eq!(agent.state, AgentState::Blocked);
    assert_eq!(agent.detail.pending.unwrap().summary, "make");

    // Allowed from a client: the agent is at its prompt, as it was.
    let allow = Request::Answer {
        agent: id.into(),
        ask,
        answer: AskAnswer::Allow,
    };
    conn.ok(&allow).await;
    let told = hook.response().await;
    assert!(matches!(told, Response::HookOutput { .. }), "{told:?}");
    let agent = conn.agent(id).await;
    assert_eq!(agent.state, AgentState::Ready);
    assert_eq!(agent.detail.pending, None);
    conn.hook(id, "PostToolUse", by_a_subagent("make")).await;
    assert_eq!(conn.agent(id).await.state, AgentState::Ready);

    // Asked during the turn: still there once it is over, and answerable.
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "again" }))
        .await;
    let mut hook = world.permission(id, by_a_subagent("make install")).await;
    events.agent_updated(id, |a| a.detail.ask.is_some()).await;
    conn.hook(id, "Stop", json!({ "last_assistant_message": "It asks." }))
        .await;
    let agent = conn.agent(id).await;
    assert_eq!(agent.state, AgentState::Blocked);
    let deny = Request::Answer {
        agent: id.into(),
        ask: agent.detail.ask.expect("still answerable").id,
        answer: AskAnswer::Deny { reason: None },
    };
    conn.ok(&deny).await;
    let told = hook.response().await;
    assert!(matches!(told, Response::HookOutput { .. }), "{told:?}");
    assert_eq!(conn.agent(id).await.state, AgentState::Ready);
}
