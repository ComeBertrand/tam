//! What an agent leaves in the background once its turn is over (#114),
//! through a daemon: it holds the end of the turn for a time (what clients
//! see, waits, notifications, autoclean), and its subagents' hooks come after
//! the end of the turn. See `common`.

mod common;

use std::time::Duration;

use common::{a_look_later, World};
use serde_json::{json, Value};
use tam_proto::{AgentState, AskAnswer, Background, Event, MemberOutcome, Request, Response};

/// The turn ends while commands go on: `(id, what it is)` each.
fn stop(said: &str, tasks: &[(&str, &str)]) -> Value {
    let task = |(id, description): &(&str, &str)| {
        json!({ "id": id, "type": "shell", "status": "running",
                "description": description, "command": "make" })
    };
    json!({
        "last_assistant_message": said, "session_crons": [],
        "background_tasks": tasks.iter().map(task).collect::<Vec<_>>(),
    })
}

fn wait_for(member: &str) -> Request {
    Request::WaitAgents {
        members: vec![member.into()],
        until: Vec::new(),
        timeout_secs: None,
        from: None,
    }
}

fn settled(response: Response) -> MemberOutcome {
    match response {
        Response::Outcomes {
            mut members,
            timed_out: false,
        } => members.remove(0),
        other => panic!("expected Outcomes, got {other:?}"),
    }
}

fn summaries(background: &Option<Background>) -> Vec<&str> {
    let work = background.iter().flat_map(|b| &b.work);
    work.map(|w| w.summary.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_is_not_done_while_its_work_goes_on() {
    let world = World::with(|daemon| daemon.background_hold(Duration::from_secs(6))).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let task = world.task(&mut conn, "fix", &["api"]).await;
    let id = task.members[0].id.as_str();

    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    let mut waiting = world.conn().await;
    waiting.write(&wait_for(id)).await;
    conn.hook(id, "Stop", stop("Testing.", &[("b1", "Run the tests")]))
        .await;
    let agent = events.agent_updated(id, |a| a.detail.is_busy()).await;
    assert_eq!(agent.state, AgentState::Ready);
    assert!(agent.is_busy());
    assert_eq!(summaries(&agent.detail.background), ["Run the tests"]);
    a_look_later().await;
    let early = tokio::time::timeout(Duration::from_millis(50), waiting.read()).await;
    assert!(early.is_err(), "{early:?}");
    assert!(world.notified(id).is_empty(), "{:?}", world.notified(id));

    // The tests end: Claude gives the agent another turn, which leaves
    // nothing in the background, so its end counts.
    let ended = json!({ "prompt": "<task-notification>b1: exit 0</task-notification>" });
    conn.hook(id, "UserPromptSubmit", ended).await;
    assert_eq!(conn.agent(id).await.detail.background, None);
    conn.hook(id, "Stop", stop("They pass.", &[])).await;
    let done = settled(waiting.response().await);
    assert_eq!(done.response.unwrap().text, "They pass.");
    assert_eq!(done.background, None);
    assert_eq!(world.notifications(id, 1).await, ["done"]);

    // A server that never ends: the turn counts as done after the hold (6 s
    // here), and is notified once.
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "serve it" }))
        .await;
    conn.hook(id, "Stop", stop("It runs.", &[("b2", "Start the server")]))
        .await;
    assert!(conn.agent(id).await.is_busy());
    waiting.write(&wait_for(id)).await;
    let agent = events
        .agent_updated(id, |a| {
            a.detail.background.as_ref().is_some_and(|b| !b.busy)
        })
        .await;
    assert_eq!(agent.state, AgentState::Ready);
    let done = settled(waiting.response().await);
    assert!(!done.is_busy());
    assert_eq!(summaries(&done.background), ["Start the server"]);
    assert_eq!(world.notifications(id, 2).await, ["done", "done"]);
    a_look_later().await;
    assert_eq!(world.notified(id).len(), 2);

    // The same server holds no later turn, but new work in the background
    // does. A question ends a wait even then.
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "again" }))
        .await;
    let server = ("b2", "Start the server");
    conn.hook(id, "Stop", stop("Done.", &[server])).await;
    assert!(!conn.agent(id).await.is_busy());
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "test it" }))
        .await;
    conn.hook(id, "Stop", stop("Testing.", &[server, ("b3", "Test it")]))
        .await;
    let agent = conn.agent(id).await;
    assert!(agent.is_busy());
    assert_eq!(
        summaries(&agent.detail.background),
        ["Start the server", "Test it"]
    );
    conn.asks(id, "which port?").await;
    let asked = settled(conn.request(&wait_for(id)).await);
    assert_eq!(asked.state, tam_proto::MemberState::Question);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_at_work_in_the_background_is_not_closed() {
    let world = World::with(|daemon| {
        daemon
            .background_hold(Duration::from_secs(600))
            .close_chats_after(Some(Duration::from_secs(3)))
            .autoclean_every(Duration::from_millis(100))
    })
    .await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let repo = world.repo("api");
    let chat = world.chat(&mut conn, &repo, "deploys").await;
    conn.hook(&chat.id, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    conn.hook(&chat.id, "Stop", stop("On it.", &[("b1", "Deploy")]))
        .await;
    // Past its time, but not done: not closed (`get_chat` would panic).
    let due = conn.get_chat(&chat.id).await.closes_at.unwrap();
    while common::now() < due {
        a_look_later().await;
    }
    a_look_later().await;
    conn.get_chat(&chat.id).await;
    let ended = "<task-notification>b1: exit 0</task-notification>";
    conn.turn(&chat.id, ended, "Deployed.").await;
    events
        .event(|e| matches!(e, Event::ChatClosed { id } if *id == chat.id).then_some(()))
        .await;
}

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
            matches!(e, Event::StateChange { new, .. } if *new == AgentState::Ready).then_some(())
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
        from: None,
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
        from: None,
    };
    conn.ok(&deny).await;
    let told = hook.response().await;
    assert!(matches!(told, Response::HookOutput { .. }), "{told:?}");
    assert_eq!(conn.agent(id).await.state, AgentState::Ready);
}
