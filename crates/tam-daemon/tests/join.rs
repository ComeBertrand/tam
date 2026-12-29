//! A member that joins a task is announced to the agents already in it
//! (#122): at their next prompt or tool call, as a merge is.

mod common;

use common::{git, World};
use serde_json::json;
use tam_proto::{Request, Response};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_of_a_task_are_told_who_joined() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let (api, web) = (world.repo("api"), world.repo("web"));
    let first = world.new_task(&mut conn, None, &api, "feat").await;
    world.run(&mut conn, &first.id).await;
    let read = json!({ "tool_name": "Read", "tool_input": {} });

    let task = conn.task(&world.create(None, &web, "feat", true)).await;
    let joined = task.members[1].clone();
    // A subagent's tool call is not its session's; the next one is.
    let subagent = json!({ "agent_id": "sub-1", "tool_name": "Read", "tool_input": {} });
    assert_eq!(conn.hook(&first.id, "PostToolUse", subagent).await, None);
    let note = conn.hook(&first.id, "PostToolUse", read.clone()).await;
    let note = note.expect("told at its next tool call");
    let change = format!(
        "[tam] New in this task (feat):\n- web ({}): repo web, branch feat, worktree {}\nTo \
         message it: tam msg web \"<text>\". You can read its worktree once your agent is started \
         again, not before.\n[tam] This session is the agent of api",
        joined.id,
        joined.dir.display()
    );
    assert!(note.starts_with(&change), "{note}");
    assert!(!note.contains("\nYou can read the"), "{note}");
    // Once.
    let again = conn.hook(&first.id, "PostToolUse", read.clone()).await;
    assert_eq!(again, None);

    // The one that joined is told all of it as its session starts, and it was
    // given what it may read by then.
    world.run(&mut conn, &joined.id).await;
    let prompt = json!({ "prompt": "go" });
    let told = conn.hook(&joined.id, "UserPromptSubmit", prompt.clone());
    assert_eq!(told.await, None);

    // A worktree made by hand joins: at a prompt, for each agent there.
    let docs = world.repo("docs");
    let dir = world.root.join("w").join("by-hand");
    let path = dir.to_str().unwrap();
    git(&docs, &["worktree", "add", "-q", "-b", "manual", path]);
    let adopt = |name: &str| Request::AdoptWorktree {
        dir: world.root.join("w").join(name),
        name: None,
        join: Some("feat".into()),
        from: None,
    };
    let task = conn.task(&adopt("by-hand")).await;
    for id in [&first.id, &joined.id] {
        let note = conn.hook(id, "UserPromptSubmit", prompt.clone()).await;
        let note = note.expect("told at its next prompt");
        let change = format!(
            "[tam] New in this task (feat):\n- docs ({}): repo docs, branch manual",
            task.members[2].id
        );
        assert!(note.starts_with(&change), "{note}");
    }
    let note = conn.hook(&joined.id, "SessionStart", json!({ "source": "compact" }));
    let note = note.await.expect("the start note");
    assert!(
        note.contains("You can read the worktrees of api, not"),
        "{note}"
    );

    // A session that starts meanwhile has the whole note: nothing is left.
    let dir = world.root.join("w").join("late");
    let path = dir.to_str().unwrap();
    git(&docs, &["worktree", "add", "-q", "-b", "late", path]);
    conn.task(&adopt("late")).await;
    let start = conn.hook(&first.id, "SessionStart", json!({ "source": "clear" }));
    let start = start.await.expect("the start note");
    assert!(start.contains("branch late"), "{start}");
    assert!(!start.contains("New in this task"), "{start}");
    assert_eq!(conn.hook(&first.id, "PostToolUse", read).await, None);

    // Refused, nobody joined: nothing to tell.
    let refused = conn.request(&world.create(None, &web, "feat", true)).await;
    assert!(matches!(refused, Response::Error { .. }), "{refused:?}");
    let told = conn.hook(&first.id, "UserPromptSubmit", prompt).await;
    assert_eq!(told, None);
}
