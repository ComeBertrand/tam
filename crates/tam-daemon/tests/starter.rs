//! Who started a task (#104): recorded from the agent that ran `tam new`,
//! and told to the agents on both sides when their sessions start.

mod common;

use common::World;
use serde_json::json;
use tam_proto::Request;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_are_told_who_started_whom() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let (api, web) = (world.repo("api"), world.repo("web"));
    let chat = world.chat(&mut conn, &api, "plan").await.id;

    let fix = world.new_task(&mut conn, Some(&chat), &api, "fix").await;
    assert_eq!(fix.by.as_deref(), Some(chat.as_str()));
    let join = world.create(Some(&fix.id), &web, "fix", true);
    let joined = conn.task(&join).await.members[1].clone();
    assert_eq!(joined.by.as_deref(), Some(fix.id.as_str()));
    // The user, and an agent tam no longer knows.
    let own = world.new_task(&mut conn, None, &api, "own").await;
    let gone = world.new_task(&mut conn, Some("m-00000000"), &api, "gone");
    assert_eq!((own.by, gone.await.by), (None, None));

    let mut note = async |id: &str| {
        let source = json!({ "source": "clear" });
        let note = conn.hook(id, "SessionStart", source).await;
        note.expect("a start note")
    };
    let mut other = world.conn().await;
    for id in [&fix.id, &joined.id, &own.id] {
        world.run(&mut other, id).await;
    }
    let by_chat = format!("You were started by the agent of chat {chat} (\"plan\")");
    let text = note(&fix.id).await;
    assert!(text.contains(&by_chat), "{text}");
    assert!(text.contains(&format!("tam msg {chat} ")), "{text}");
    // What it started itself, by the names it can use.
    let started = format!("\nStarted by you and still there:\n- web ({})", joined.id);
    assert!(text.contains(&started), "{text}");
    let text = note(&joined.id).await;
    let by_member = format!("started by the agent of api ({})", fix.id);
    assert!(text.contains(&by_member), "{text}");
    let text = note(&own.id).await;
    assert!(!text.contains("tarted by"), "{text}");
    let text = note(&chat).await;
    let started = format!(
        "\nStarted by you and still there:\n- fix/api ({}): ",
        fix.id
    );
    assert!(text.contains(&started), "{text}");
    assert!(!text.contains(&joined.id), "{text}");

    let close = Request::CloseChat {
        chat: chat.clone(),
        from: None,
    };
    other.chat(&close).await;
    let text = note(&fix.id).await;
    assert!(!text.contains("You were started"), "{text}");
    assert!(text.contains("Started by you"), "{text}");
}
