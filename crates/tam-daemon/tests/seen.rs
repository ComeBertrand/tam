//! Results the user has seen (#114), through a daemon: what counts, what
//! does not, and what it changes. See `common`.

mod common;

use std::time::Duration;

use common::{a_look_later, Conn, World};
use serde_json::json;
use tam_proto::{AgentResponse, AgentState, Request, Response, SeenResponse};

/// A client says that the response of `id` that came at `at` was shown to
/// `from` (`None`: the user).
fn seen(id: &str, at: Option<u64>, from: Option<&str>) -> Request {
    Request::Seen {
        responses: vec![SeenResponse { id: id.into(), at }],
        from: from.map(str::to_string),
    }
}

/// The dashboard's pane shows agent `id`; `viewing`: typed into.
fn watch(id: &str, viewing: bool) -> Request {
    Request::WatchScreen {
        id: Some(id.into()),
        viewing,
    }
}

async fn last_response(conn: &mut Conn, id: &str) -> AgentResponse {
    let request = Request::GetOutcomes {
        members: vec![id.into()],
    };
    match conn.request(&request).await {
        Response::Outcomes { members, .. } => members[0].response.clone().unwrap(),
        other => panic!("expected Outcomes, got {other:?}"),
    }
}

async fn is_seen(conn: &mut Conn, id: &str) -> bool {
    conn.agent(id).await.detail.seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_is_new_until_the_user_is_shown_it() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let task = world.task(&mut conn, "fix", &["api", "web"]).await;
    let (id, other) = (task.members[0].id.as_str(), task.members[1].id.as_str());

    conn.turn(id, "go", "Done.").await;
    let agent = events.agent_updated(id, |a| a.state == AgentState::Ready);
    assert!(!agent.await.detail.seen);

    // Not when an agent reads it, nor in a pane nobody types into, nor when
    // another response was shown.
    let at = last_response(&mut conn, id).await.at;
    conn.ok(&seen(id, Some(at), Some(other))).await;
    conn.ok(&seen(id, Some(at - 60), None)).await;
    let mut pane = world.conn().await;
    pane.ok(&watch(id, false)).await;
    a_look_later().await;
    assert!(!is_seen(&mut conn, id).await);

    // `tam result`, run by the user. Everyone is told, once.
    conn.ok(&seen(id, Some(at), None)).await;
    let agent = events.agent_updated(id, |a| a.detail.seen).await;
    assert_eq!(agent.state, AgentState::Ready);
    conn.ok(&seen(id, None, None)).await;
    assert_eq!(world.logged("agent.seen").len(), 1);
    assert_eq!(world.logged("agent.seen")[0]["how"], "shown");

    // The next one is new. A turn that runs has nothing to see.
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "more" }))
        .await;
    conn.ok(&seen(id, None, None)).await;
    assert!(!is_seen(&mut conn, id).await);
    conn.ends_turn(id, "Done again.").await;
    assert!(!is_seen(&mut conn, id).await);

    // Neither does an agent that never had a turn.
    conn.ok(&seen(other, None, None)).await;
    assert!(!is_seen(&mut conn, other).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_views_an_agent_sees_its_result() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let task = world.task(&mut conn, "fix", &["api"]).await;
    let id = task.members[0].id.as_str();

    // The result came before: attaching, however briefly, shows it.
    conn.turn(id, "go", "Done.").await;
    let mut attached = world.conn().await;
    let attach = Request::Attach {
        id: id.into(),
        cols: 80,
        rows: 24,
    };
    assert!(matches!(
        attached.request(&attach).await,
        Response::Attached
    ));
    drop(attached);
    assert!(is_seen(&mut conn, id).await);

    // The user types into the pane as the turn ends: no client ever gets the
    // result as a new one.
    let mut pane = world.conn().await;
    pane.ok(&watch(id, true)).await;
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "more" }))
        .await;
    let mut events = world.events().await;
    conn.ends_turn(id, "Done again.").await;
    let agent = events.agent_updated(id, |a| a.state == AgentState::Ready);
    assert!(agent.await.detail.seen);

    // Its idle notice, a minute later, says nothing new.
    pane.ok(&watch(id, false)).await;
    let idle = json!({ "notification_type": "idle_prompt" });
    conn.hook(id, "Notification", idle).await;
    assert!(is_seen(&mut conn, id).await);

    // A failure needs the user, seen or not.
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": "again" }))
        .await;
    pane.ok(&watch(id, true)).await;
    conn.hook(id, "StopFailure", json!({ "error": "rate_limit" }))
        .await;
    a_look_later().await;
    let agent = conn.agent(id).await;
    assert_eq!(agent.state, AgentState::Error);
    assert!(!agent.detail.seen);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_seen_before_its_background_work_is_over_is_not_notified() {
    let world = World::with(|daemon| daemon.background_hold(Duration::from_secs(5))).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let task = world.task(&mut conn, "fix", &["api", "web"]).await;
    let stop = json!({
        "last_assistant_message": "It runs.", "session_crons": [],
        "background_tasks": [{ "id": "b1", "type": "shell", "status": "running",
                               "description": "Start the server", "command": "make" }],
    });
    for member in &task.members {
        conn.hook(&member.id, "UserPromptSubmit", json!({ "prompt": "go" }))
            .await;
        conn.hook(&member.id, "Stop", stop.clone()).await;
    }
    let (read, unread) = (task.members[0].id.as_str(), task.members[1].id.as_str());
    conn.ok(&seen(read, None, None)).await;
    let agent = conn.agent(read).await;
    assert!(agent.is_busy() && agent.detail.seen);

    // Done: the one the user read has nothing new for them.
    assert_eq!(world.notifications(unread, 1).await, ["done"]);
    let over = |a: &tam_proto::AgentInfo| a.detail.background.as_ref().is_some_and(|b| !b.busy);
    assert!(events.agent_updated(read, over).await.detail.seen);
    a_look_later().await;
    assert!(
        world.notified(read).is_empty(),
        "{:?}",
        world.notified(read)
    );
}
