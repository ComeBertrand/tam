//! Snoozes (#114) through a daemon: what a client sees of one, what ends it
//! (its time, a new question, a failed turn, a crash, a prompt the user
//! types) and what does not (a turn that ends, a question already there, a
//! message), and the notifications meanwhile. See `common`.

mod common;

use std::time::Duration;

use common::{a_look_later, now, World};
use serde_json::json;
use tam_proto::{Event, Request, Response, Snooze};

fn snooze(target: &str, until: Option<u64>) -> Request {
    Request::Snooze {
        target: target.into(),
        until,
    }
}

fn wake(target: &str) -> Request {
    Request::Wake {
        target: target.into(),
    }
}

const FAR: u64 = 7 * 86_400;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snoozed_task_comes_back_for_what_is_new_only() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let task = world.task(&mut conn, "fix", &["api", "web"]).await;
    let (api, web) = (task.members[0].id.as_str(), task.members[1].id.as_str());

    conn.hook(api, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    conn.asks(api, "which database?").await;
    assert_eq!(world.notifications(api, 1).await, ["question"]);
    let until = now() + FAR;
    let snoozed = conn.task(&snooze("fix", Some(until))).await;
    let Snooze { at, until: ends } = *snoozed.snooze.expect("snoozed");
    assert_eq!(ends, Some(until));
    assert!(now() - at < 5, "{at}");
    events.task_updated("fix", |t| t.snooze.is_some()).await;

    // That question reported again, a turn that ends, a message: none brings
    // it back, nor notifies.
    conn.hook(
        api,
        "PermissionRequest",
        json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
            { "question": "which database?", "options": [] } ] } }),
    )
    .await;
    conn.hook(
        web,
        "UserPromptSubmit",
        json!({ "prompt": "<task-notification>built</task-notification>" }),
    )
    .await;
    conn.hook(web, "Stop", json!({ "last_assistant_message": "done" }))
        .await;
    let sent = conn
        .request(&Request::SendMessage {
            to: "fix/web".into(),
            text: "take your time".into(),
            from: None,
        })
        .await;
    assert!(matches!(sent, Response::Sent { .. }), "{sent:?}");
    a_look_later().await;
    assert!(conn.get_task("fix").await.snooze.is_some());
    assert_eq!(world.notified(api), ["question"]);
    assert!(world.notified(web).is_empty(), "{:?}", world.notified(web));

    // A new question: back at once, and notified.
    conn.task(&snooze("fix", None)).await;
    conn.hook(
        web,
        "UserPromptSubmit",
        json!({ "prompt": "<task-notification>" }),
    )
    .await;
    conn.asks(web, "which port?").await;
    assert_eq!(conn.get_task("fix").await.snooze, None);
    events.task_updated("fix", |t| t.snooze.is_none()).await;
    assert_eq!(world.notifications(web, 1).await, ["question"]);

    // The next question, within a second of an answer, is a new one too.
    conn.task(&snooze("fix", None)).await;
    conn.answered(web).await;
    // The answer is the user's own: it brings the task back.
    assert_eq!(conn.get_task("fix").await.snooze, None);
    conn.task(&snooze("fix", None)).await;
    conn.asks(web, "which host?").await;
    assert_eq!(conn.get_task("fix").await.snooze, None);

    conn.task(&snooze("fix", None)).await;
    conn.hook(web, "StopFailure", json!({ "error": "rate_limit" }))
        .await;
    assert_eq!(conn.get_task("fix").await.snooze, None);

    conn.task(&snooze("fix", None)).await;
    conn.hook(web, "UserPromptSubmit", json!({ "prompt": "carry on" }))
        .await;
    assert_eq!(conn.get_task("fix").await.snooze, None);

    // By hand; waking what is awake already is no error.
    conn.task(&snooze("fix", None)).await;
    assert_eq!(conn.task(&wake("fix")).await.snooze, None);
    assert_eq!(conn.task(&wake("fix")).await.snooze, None);

    // An agent the user stops leaves it snoozed; one that dies by itself
    // brings it back.
    conn.task(&snooze("fix", None)).await;
    let resp = conn
        .request(&Request::Kill {
            id: api.into(),
            from: None,
        })
        .await;
    assert!(matches!(resp, Response::Ok), "{resp:?}");
    a_look_later().await;
    assert!(conn.get_task("fix").await.snooze.is_some());
    let pid = conn.agent(web).await.pid.unwrap();
    // SAFETY: the pid of the fake `claude` this test started.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    events.task_updated("fix", |t| t.snooze.is_none()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snooze_ends_when_its_time_is_up() {
    let world = World::with(|daemon| {
        daemon
            .close_chats_after(Some(Duration::from_secs(3600)))
            .autoclean_every(Duration::from_millis(200))
    })
    .await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    world.task(&mut conn, "fix", &["api"]).await;
    let chat = world.chat(&mut conn, &world.repo("api"), "deploy").await;
    assert!(chat.closes_at.is_some());

    conn.task(&snooze("fix", Some(now() + 3))).await;
    // A chat by its name; autoclean leaves it alone meanwhile.
    let asleep = conn.chat(&snooze("deploy", Some(now() + 3))).await;
    assert_eq!(asleep.closes_at, None);
    events.task_updated("fix", |t| t.snooze.is_some()).await;
    events.task_updated("fix", |t| t.snooze.is_none()).await;
    let awake = events.chat_updated(&chat.id, |c| c.closes_at.is_some());
    let awake = awake.await;
    assert_eq!(awake.snooze, None);
    // Autoclean's time starts over as it wakes.
    assert!(awake.closes_at.unwrap() + 5 >= now() + 3600, "{awake:?}");

    // Told of nothing: the time was up, nothing happened.
    assert!(world.notified(&chat.id).is_empty());

    // Kept by the ledger, and over at start when its time passed meanwhile.
    conn.chat(&snooze(&chat.id, None)).await;
    conn.task(&snooze("fix", Some(now() + 3))).await;
    drop((conn, events));
    world.stop().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    world.start(|daemon| daemon).await;
    let mut conn = world.conn().await;
    assert_eq!(conn.get_task("fix").await.snooze, None);
    let chat = conn.get_chat(&chat.id).await;
    assert_eq!(chat.snooze.map(|s| s.until), Some(None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_snooze_is_for() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let one = world.task(&mut conn, "one", &["api"]).await;
    let two = world.task(&mut conn, "two", &["api", "web"]).await;

    // The member of a task of one is its task; one of several is refused.
    let by_member = conn.task(&snooze(&one.members[0].id, None)).await;
    assert_eq!(by_member.name, "one");
    assert!(by_member.snooze.is_some());
    let refused = conn.refused(&snooze("two/web", None)).await;
    assert!(refused.contains("the whole task"), "{refused}");
    assert!(conn.get_task("two").await.snooze.is_none());
    for target in ["nope", "c-00000000"] {
        let refused = conn.refused(&snooze(target, None)).await;
        assert!(refused.contains("not found"), "{refused}");
        conn.refused(&wake(target)).await;
    }
    let refused = conn.refused(&snooze("one", Some(now() - 5))).await;
    assert!(refused.contains("later than now"), "{refused}");
    let shell = conn
        .request(&Request::OpenShell {
            on: tam_proto::ShellPlace::Dir(world.root.clone()),
            env: world.env.clone(),
            wrapper: Vec::new(),
            project: None,
            from: None,
        })
        .await;
    let Response::Shell { shell } = shell else {
        panic!("{shell:?}");
    };
    let refused = conn.refused(&snooze(&shell.id, None)).await;
    assert!(refused.contains("is a shell"), "{refused}");

    // A task that is awake wakes the snoozed one it is merged into.
    let merged = conn
        .request(&Request::MergeTasks {
            into: "one".into(),
            from: vec!["two".into()],
            name: None,
            by: None,
        })
        .await;
    let Response::Moved { tasks, .. } = merged else {
        panic!("{merged:?}");
    };
    assert_eq!(tasks[0].snooze, None);
    conn.task(&snooze("one", None)).await;
    let split = conn
        .request(&Request::SplitMember {
            member: two.members[1].id.clone(),
            name: Some("web".into()),
            by: None,
        })
        .await;
    assert!(matches!(split, Response::Moved { .. }), "{split:?}");
    assert!(conn.get_task("one").await.snooze.is_some());
    assert_eq!(conn.get_task("web").await.snooze, None);
    let gone = events.event(|e| match e {
        Event::TaskCreated { task } if task.name == "web" => Some(task.snooze.clone()),
        _ => None,
    });
    assert_eq!(gone.await, None);
}
