//! Questions an agent answers (#114): only the one that started the agent
//! that asks may answer, and nothing but questions; who is told of it. What
//! an answer becomes for Claude is `tests/answer.rs`'s.

mod common;

use std::time::Duration;

use common::{Conn, World};
use serde_json::{json, Value};
use tam_proto::{
    AgentState, AskAnswer, Event, MemberInfo, MessageInfo, QuestionAnswer, Request, Response,
};

/// A daemon whose reports wait for the hook that takes the answer.
async fn world() -> World {
    World::with(|daemon| daemon.report_after(Duration::from_secs(10))).await
}

/// A chat whose agent started the task `fix`, given a prompt; both run.
async fn started(world: &World, conn: &mut Conn) -> (String, MemberInfo) {
    let api = world.repo("api");
    let chat = world.chat(conn, &api, "plan").await.id;
    let fix = world.new_task(conn, Some(&chat), &api, "fix").await;
    let prompt = "add a database";
    world.run_on(conn, &fix.id, prompt, Some(&chat)).await;
    (chat, fix)
}

/// `AskUserQuestion`, as hooks tell of it.
fn questions() -> Value {
    json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
        { "question": "Which database?", "header": "DB", "multiSelect": false, "options": [
            { "label": "Postgres", "description": "what prod has" }, { "label": "SQLite" } ] },
        { "question": "Which checks?", "multiSelect": true, "options": [
            { "label": "lint" }, { "label": "test" } ] },
    ] } })
}

/// The same tool, over: `database` was the answer to its first question.
fn answered(database: &str) -> Value {
    let mut over = questions();
    over["tool_input"]["answers"] =
        json!({ "Which database?": database, "Which checks?": "lint, test, and docs" });
    over
}

fn answers(database: &str) -> AskAnswer {
    AskAnswer::Answers {
        answers: vec![
            QuestionAnswer {
                chosen: vec![database.into()],
                other: None,
            },
            QuestionAnswer {
                chosen: vec!["lint".into(), "test".into()],
                other: Some("and docs".into()),
            },
        ],
    }
}

fn answer(agent: &str, ask: &str, answer: AskAnswer, from: Option<&str>) -> Request {
    Request::Answer {
        agent: agent.into(),
        ask: ask.into(),
        answer,
        from: from.map(str::to_string),
    }
}

/// The decision a hook that waited is told to print.
async fn decision(hook: &mut Conn) -> Value {
    match hook.response().await {
        Response::HookOutput { output } => {
            let output: Value = serde_json::from_str(&output).unwrap();
            output["hookSpecificOutput"]["decision"].clone()
        }
        other => panic!("expected HookOutput, got {other:?}"),
    }
}

/// The next report sent, on a connection that gets the events.
async fn report(events: &mut Conn) -> MessageInfo {
    let is_report = |e: &Event| match e {
        Event::MessageSent { message } if message.report.is_some() => Some(message.clone()),
        _ => None,
    };
    events.event(is_report).await
}

fn snooze_fix() -> Request {
    Request::Snooze {
        target: "fix".into(),
        until: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_starter_answers() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    let mut hook = world.permission(&fix.id, questions()).await;
    let told = report(&mut events).await;
    let ask = conn.ask(&fix.id).await.id;
    let asked = "Question 1: Which database?\n1. Postgres: what prod has\n2. SQLite\n\n\
                 Question 2: Which checks? (one or more)\n1. lint\n2. test\n\n";
    let command = format!("tam ask answer {ask} \"<answer 1>\" \"<answer 2>\" (an option's");
    assert!(told.text.contains(asked), "{}", told.text);
    assert!(told.text.contains(&command), "{}", told.text);

    // An agent's answer takes the report of the question back, but it is not
    // the user's word: what they snoozed stays so.
    conn.task(&snooze_fix()).await;
    conn.ok(&answer(&fix.id, &ask, answers("Postgres"), Some(&chat)))
        .await;
    let decision = decision(&mut hook).await;
    assert_eq!(decision["behavior"], "allow");
    assert_eq!(
        decision["updatedInput"]["answers"],
        answered("Postgres")["tool_input"]["answers"]
    );
    let agent = conn.agent(&fix.id).await;
    assert_eq!(agent.state, AgentState::Working);
    assert_eq!(agent.detail.ask, None);
    let withdrawn = |e: &Event| match e {
        Event::MessageWithdrawn { id, .. } => Some(id.clone()),
        _ => None,
    };
    assert_eq!(events.event(withdrawn).await, told.id);
    assert!(conn.get_task("fix").await.snooze.is_some());
    let ended = world.logged("ask.end");
    assert_eq!(ended.last().unwrap()["by"], json!(chat), "{ended:?}");

    // The agent that asked is told whose answer it got as the tool ends,
    // once, ahead of what else waits to be told (a merge, here).
    world.task(&mut conn, "docs", &["docs"]).await;
    let merge = Request::MergeTasks {
        into: "fix".into(),
        from: vec!["docs".into()],
        name: None,
        by: None,
    };
    let merged = conn.request(&merge).await;
    assert!(matches!(merged, Response::Moved { .. }), "{merged:?}");
    let note = conn.hook(&fix.id, "PostToolUse", answered("Postgres"));
    let note = note.await.expect("a note");
    let whose = format!(
        "[tam] This answer is from the agent of {chat}, which started you, not from the user.\n\n\
         [tam] Task docs was merged into this task"
    );
    assert!(note.starts_with(&whose), "{note}");
    let again = conn.hook(&fix.id, "PostToolUse", answered("Postgres"));
    assert_eq!(again.await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_other_agent_answers_nor_approves_anything() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (chat, fix) = started(&world, &mut conn).await;
    let docs = world.task(&mut conn, "docs", &["docs"]).await.members[0]
        .id
        .clone();

    // An agent that did not start it, one tam does not know, itself.
    let mut hook = world.permission(&fix.id, questions()).await;
    let ask = conn.ask(&fix.id).await.id;
    for from in [docs.as_str(), "m-ffffffff", &fix.id] {
        let given = answer(&fix.id, &ask, answers("Postgres"), Some(from));
        let refused = conn.refused(&given).await;
        let why = "only the user, or the agent that started 'fix', answers its questions";
        assert_eq!(refused, why, "{from}");
    }
    // Its starter is refused too: an answer that is no option, one to another
    // question, a denial, and any while the user is at that terminal.
    let mut by_starter = async |ask: &str, given: AskAnswer| {
        let given = answer(&fix.id, ask, given, Some(&chat));
        conn.refused(&given).await
    };
    let refused = by_starter(&ask, answers("MySQL")).await;
    assert_eq!(refused, "'MySQL' is not an option of 'Which database?'");
    let refused = by_starter("ask-00000000", answers("Postgres")).await;
    assert!(refused.contains("nothing was sent"), "{refused}");
    let no = AskAnswer::Deny { reason: None };
    let refused = by_starter(&ask, no.clone()).await;
    assert!(refused.starts_with("only the user approves"), "{refused}");
    let mut viewer = world.conn().await;
    let watch = |id: Option<&str>| Request::WatchScreen {
        id: id.map(str::to_string),
        viewing: id.is_some(),
    };
    viewer.ok(&watch(Some(&fix.id))).await;
    let refused = by_starter(&ask, answers("Postgres")).await;
    assert_eq!(
        refused,
        "the user is at the terminal of 'fix': the answer is theirs"
    );
    viewer.ok(&watch(None)).await;
    // None of it reached the question.
    conn.ok(&answer(&fix.id, &ask, answers("SQLite"), None))
        .await;
    let given = decision(&mut hook).await;
    assert_eq!(
        given["updatedInput"]["answers"]["Which database?"],
        "SQLite"
    );
    conn.hook(&fix.id, "PostToolUse", answered("SQLite")).await;

    let make = json!({ "tool_name": "Bash", "tool_input": { "command": "make" } });
    let plan = json!({ "tool_name": "ExitPlanMode", "tool_input": { "plan": "1. rm" } });
    for request in [make, plan] {
        let mut hook = world.permission(&fix.id, request).await;
        let ask = conn.ask(&fix.id).await.id;
        for given in [AskAnswer::Allow, no.clone(), answers("Postgres")] {
            let given = answer(&fix.id, &ask, given, Some(&chat));
            let refused = conn.refused(&given).await;
            let why = "only the user approves what 'fix' asks to do: tam attach fix";
            assert_eq!(refused, why);
        }
        conn.ok(&answer(&fix.id, &ask, AskAnswer::Allow, None))
            .await;
        assert_eq!(decision(&mut hook).await["behavior"], "allow");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_answer_stays_theirs() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (chat, fix) = started(&world, &mut conn).await;

    let mut hook = world.permission(&fix.id, questions()).await;
    let ask = conn.ask(&fix.id).await.id;
    conn.task(&snooze_fix()).await;
    conn.ok(&answer(&fix.id, &ask, answers("Postgres"), None))
        .await;
    decision(&mut hook).await;
    assert_eq!(conn.get_task("fix").await.snooze, None);
    let note = conn.hook(&fix.id, "PostToolUse", answered("Postgres"));
    assert_eq!(note.await, None);
    let ended = world.logged("ask.end");
    assert_eq!(ended.last().unwrap().get("by"), None, "{ended:?}");

    // The user answers in the terminal just before the agent's answer gets
    // there: Claude takes the user's, and there is nothing to tell.
    let _hook = world.permission(&fix.id, questions()).await;
    let ask = conn.ask(&fix.id).await.id;
    conn.ok(&answer(&fix.id, &ask, answers("Postgres"), Some(&chat)))
        .await;
    let note = conn.hook(&fix.id, "PostToolUse", answered("SQLite"));
    assert_eq!(note.await, None);
    let later = conn.hook(&fix.id, "PostToolUse", answered("Postgres"));
    assert_eq!(later.await, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_counts_as_a_message() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    // A question and its answer are one more hop each time. The answer to the
    // sixth question would be hop 7, past the loop guard: refused until the
    // user prompts the starter.
    for hop in 1..=6 {
        let mut hook = world.permission(&fix.id, questions()).await;
        let told = report(&mut events).await;
        assert_eq!(told.hop, hop);
        let mut inbox = world.waits_for_messages(&chat).await;
        let text = inbox.inbox().await;
        conn.hook(&chat, "UserPromptSubmit", json!({ "prompt": text }))
            .await;
        let ask = conn.ask(&fix.id).await.id;
        let given = answer(&fix.id, &ask, answers("Postgres"), Some(&chat));
        if hop == 6 {
            let refused = conn.refused(&given).await;
            let why = format!("it starts over once the user prompts '{chat}'");
            assert!(refused.starts_with("loop guard: "), "{refused}");
            assert!(refused.ends_with(&why), "{refused}");
            let go_on = json!({ "prompt": "answer it" });
            conn.hook(&chat, "UserPromptSubmit", go_on).await;
        }
        conn.ok(&given).await;
        decision(&mut hook).await;
        conn.hook(&fix.id, "PostToolUse", answered("Postgres"))
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_answers_is_told_how_the_turn_goes() {
    let world = World::with(|daemon| daemon.report_after(Duration::from_millis(100))).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;
    conn.ends_turn(&fix.id, "Added.").await;
    report(&mut events).await;

    // Once the chat has the result it asked for, it is told nothing of a turn
    // the user asks for, except the end of one in which it answered a question.
    for answers_it in [false, true] {
        conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": "more" }))
            .await;
        let mut hook = world.permission(&fix.id, questions()).await;
        let ask = conn.ask(&fix.id).await.id;
        let from = answers_it.then_some(chat.as_str());
        conn.ok(&answer(&fix.id, &ask, answers("Postgres"), from))
            .await;
        decision(&mut hook).await;
        conn.hook(&fix.id, "PostToolUse", answered("Postgres"))
            .await;
        let said = format!("Done, answered by it: {answers_it}.");
        conn.ends_turn(&fix.id, &said).await;
    }
    let told = report(&mut events).await;
    assert!(
        told.text.ends_with("answered by it: true."),
        "{}",
        told.text
    );
    let messages = conn.messages().await;
    assert!(
        !messages.iter().any(|m| m.text.contains("Which database?")),
        "{messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_says_what_its_agent_waits_for() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (_, fix) = started(&world, &mut conn).await;
    let pending = async |conn: &mut Conn| {
        let message = Request::SendMessage {
            to: "fix".into(),
            text: "use the new API".into(),
            from: None,
        };
        match conn.request(&message).await {
            Response::Sent { pending, .. } => pending.expect("not delivered"),
            other => panic!("expected Sent, got {other:?}"),
        }
    };

    let hook = world.permission(&fix.id, questions()).await;
    conn.ask(&fix.id).await;
    assert_eq!(
        pending(&mut conn).await,
        "the agent of 'fix' waits for the answer to a question (tam ask read fix), and reads its \
         messages after that"
    );
    drop(hook);
    conn.hook(&fix.id, "PostToolUse", answered("Postgres"))
        .await;
    let make = json!({ "tool_name": "Bash", "tool_input": { "command": "make" } });
    conn.hook(&fix.id, "PermissionRequest", make.clone()).await;
    assert_eq!(
        pending(&mut conn).await,
        "the agent of 'fix' waits for its user to approve something (tam attach fix), and reads \
         its messages after that"
    );
    conn.hook(&fix.id, "PostToolUse", make).await;
    let waits = pending(&mut conn).await;
    assert!(waits.starts_with("waiting for the inbox hook"), "{waits}");
}
