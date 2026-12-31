//! Reports (#104, #114): what the agent that started a task is told of how
//! that one goes, when, and what it is spared.

mod common;

use std::time::Duration;

use common::{a_look_later, Conn, World};
use serde_json::{json, Value};
use tam_proto::{
    AskAnswer, Event, MemberInfo, MemberState, MessageInfo, ReportKind, Request, Response,
    SeenResponse,
};

/// How long after a turn ended these daemons tell of it: long enough for
/// what comes next, short enough for `a_look_later`.
const SETTLE: Duration = Duration::from_millis(400);

async fn world() -> World {
    World::with(|daemon| daemon.report_after(SETTLE)).await
}

/// A chat whose agent started the task `fix`, given a prompt; both run.
async fn started(world: &World, conn: &mut Conn) -> (String, MemberInfo) {
    let api = world.repo("api");
    let chat = world.chat(conn, &api, "plan").await.id;
    let fix = world.new_task(conn, Some(&chat), &api, "fix").await;
    world
        .run_on(conn, &fix.id, "fix the login", Some(&chat))
        .await;
    (chat, fix)
}

/// The reports recorded, as `(kind, text)`.
async fn reports(conn: &mut Conn) -> Vec<(ReportKind, String)> {
    let messages = conn.messages().await.into_iter();
    messages.filter_map(|m| Some((m.report?, m.text))).collect()
}

/// The next report sent, on a connection that gets the events.
async fn report(events: &mut Conn) -> MessageInfo {
    let is_report = |e: &Event| match e {
        Event::MessageSent { message } if message.report.is_some() => Some(message.clone()),
        _ => None,
    };
    events.event(is_report).await
}

/// The id of the next message taken back.
async fn withdrawn(events: &mut Conn) -> String {
    let taken_back = |e: &Event| match e {
        Event::MessageWithdrawn { id, .. } => Some(id.clone()),
        _ => None,
    };
    events.event(taken_back).await
}

async fn stop(conn: &mut Conn, id: &str, from: Option<&str>) {
    conn.ok(&Request::Kill {
        id: id.into(),
        from: from.map(str::to_string),
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_starter_is_told_what_its_task_did() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    let mut hook = world.waits_for_messages(&chat).await;
    conn.ends_turn(&fix.id, "Fixed: a stale token.\nPushed.")
        .await;
    let told = report(&mut events).await;
    let text = hook.inbox().await;
    let said = "'fix' finished its turn. Its last message:\n\nFixed: a stale token.\nPushed.";
    assert_eq!(text, format!("Message {} from tam:\n{said}", told.id));
    assert_eq!(told.report, Some(ReportKind::Finished));
    assert_eq!(
        (told.from.as_deref(), told.to.as_str(), told.hop),
        (Some(fix.id.as_str()), chat.as_str(), 1)
    );
    conn.hook(&chat, "UserPromptSubmit", json!({ "prompt": text }))
        .await;
    let messages = conn.messages().await;
    assert!(messages[0].delivered_at.is_some(), "{messages:?}");

    // The chat has its result: the turns the user then asks for are not told,
    // nor those that the work they left in the background starts.
    conn.turn(&fix.id, "rename the test", "Renamed.").await;
    let own = "<task-notification>\n<task-id>b1</task-id>\n</task-notification>";
    conn.turn(&fix.id, own, "The build passed.").await;
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);

    // Asked again, it owes a result again, whoever prompts it meanwhile.
    conn.sends(Some(&chat), "fix", "also fix the logout").await;
    conn.turn(&fix.id, "not in the session code", "Logout fixed.")
        .await;
    let told = report(&mut events).await;
    assert!(told.text.ends_with("\n\nLogout fixed."), "{}", told.text);

    // What it wrote to its starter itself is not told twice.
    let mut hook = world.waits_for_messages(&fix.id).await;
    let asked = hook.inbox().await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": asked }))
        .await;
    conn.sends(Some(&fix.id), &chat, "PR 12 is open").await;
    conn.ends_turn(&fix.id, "I told the chat.").await;
    let told = report(&mut events).await;
    assert_eq!(
        told.text,
        "'fix' finished its turn, in which it wrote to you. Its last message: tam result fix"
    );
    // A turn another agent's message starts is told too, even while the task
    // is snoozed.
    let docs = world
        .new_task(&mut conn, None, &world.repo("docs"), "docs")
        .await;
    conn.sends(Some(&docs.id), "fix", "which endpoint?").await;
    conn.task(&Request::Snooze {
        target: "fix".into(),
        until: None,
    })
    .await;
    let mut hook = world.waits_for_messages(&fix.id).await;
    let asked = hook.inbox().await;
    conn.turn(&fix.id, &asked, "/login").await;
    let told = report(&mut events).await;
    assert!(told.text.ends_with("\n\n/login"), "{}", told.text);

    conn.chat(&Request::CloseChat { chat, from: None }).await;
    conn.sends(Some(&docs.id), "fix", "and the port?").await;
    conn.ends_turn(&fix.id, "443").await;
    a_look_later().await;
    assert!(reports(&mut conn).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_is_told_once_it_is_one() {
    let hold = Duration::from_secs(6);
    let world = World::with(|daemon| daemon.report_after(SETTLE).background_hold(hold)).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    // What it left in the background still runs: this end is not told yet, nor
    // ever if that work starts another turn.
    let left = |task: &str| {
        json!({
            "last_assistant_message": "Tests run in the background.",
            "background_tasks": [{ "id": task, "type": "shell", "status": "running",
                                   "description": format!("task {task}") }],
            "session_crons": [],
        })
    };
    conn.hook(&fix.id, "Stop", left("one")).await;
    a_look_later().await;
    assert!(reports(&mut conn).await.is_empty());
    let own = "<task-notification>\n<task-id>one</task-id>\n</task-notification>";
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": own }))
        .await;
    // A server that stays up: the end is told once the hold is over, with what
    // still runs.
    conn.hook(&fix.id, "Stop", left("two")).await;
    let first = report(&mut events).await;
    let left = "Tests run in the background.\n\nStill there in the background: task two.";
    assert!(first.text.ends_with(left), "{}", first.text);

    // A hook of the user's had it go on: the end that counts is the last.
    conn.sends(Some(&chat), "fix", "go on").await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": "x" }))
        .await;
    conn.ends_turn(&fix.id, "Done?").await;
    let went_on = json!({ "tool_name": "Bash", "tool_input": { "command": "make" } });
    conn.hook(&fix.id, "PostToolUse", went_on).await;
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);
    conn.ends_turn(&fix.id, "Done.").await;
    // The first one waited for the chat's agent still: this one takes its
    // place.
    assert_eq!(withdrawn(&mut events).await, first.id);
    let told = report(&mut events).await;
    assert!(told.text.ends_with("\n\nDone."), "{}", told.text);
    let kept = reports(&mut conn).await;
    assert_eq!(kept, [(ReportKind::Finished, told.text)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_and_an_end_before_the_work_is_done_are_told() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    let error = json!({ "error": "rate_limit", "error_details": "resets at 3pm" });
    conn.hook(&fix.id, "StopFailure", error).await;
    let told = report(&mut events).await;
    assert_eq!(told.report, Some(ReportKind::Failed));
    let why = "The turn of 'fix' failed (rate_limit: resets at 3pm).";
    assert!(told.text.starts_with(why), "{}", told.text);

    // Still without a result: that its agent is stopped is told too, but
    // not when another one takes over at once, nor to the one that did it.
    stop(&mut conn, &fix.id, None).await;
    let told = report(&mut events).await;
    assert_eq!(told.report, Some(ReportKind::Exited));
    let stopped = "The user stopped the agent of 'fix', its work unfinished.";
    assert!(told.text.starts_with(stopped), "{}", told.text);
    let before = reports(&mut conn).await;
    for from in [None, Some(chat.as_str())] {
        world.run_on(&mut conn, &fix.id, "go on", Some(&chat)).await;
        stop(&mut conn, &fix.id, from).await;
        if from.is_none() {
            world.run(&mut conn, &fix.id).await;
            stop(&mut conn, &fix.id, None).await;
        }
        a_look_later().await;
        assert_eq!(reports(&mut conn).await, before, "{from:?}");
    }

    // An agent that exits just after its turn ended: one report, the result,
    // which says that it exited.
    world.run_on(&mut conn, &fix.id, "go on", Some(&chat)).await;
    conn.ends_turn(&fix.id, "All done.").await;
    let pid = conn.agent(&fix.id).await.pid.unwrap();
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    let told = report(&mut events).await;
    assert_eq!(told.report, Some(ReportKind::Finished));
    let ended = "All done.\n\nIts agent has exited since.";
    assert!(told.text.ends_with(ended), "{}", told.text);
    // The chat has its result: an agent started without a prompt, then
    // stopped, has nothing to tell.
    world.run(&mut conn, &fix.id).await;
    stop(&mut conn, &fix.id, None).await;
    a_look_later().await;
    let kinds: Vec<ReportKind> = reports(&mut conn).await.iter().map(|r| r.0).collect();
    assert_eq!(kinds, [ReportKind::Finished]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drop_by_someone_else_is_told() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;
    let drop = |name: &str, from: Option<&str>| Request::DropTask {
        name: name.into(),
        force: false,
        delete_branch: false,
        from: from.map(str::to_string),
    };
    let dropped = |resp: Response| assert!(matches!(resp, Response::Dropped { .. }), "{resp:?}");

    // Told: a drop by the user in the middle of a turn, though there was a
    // result before, and that of one of two members by another agent. Not
    // told: a drop that is refused, and one by the starter.
    conn.ends_turn(&fix.id, "One.").await;
    report(&mut events).await;
    let docs = world
        .new_task(&mut conn, None, &world.repo("docs"), "docs")
        .await;
    conn.sends(Some(&docs.id), "fix", "which endpoint?").await;
    let mut hook = world.waits_for_messages(&fix.id).await;
    let asked = hook.inbox().await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": asked }))
        .await;
    std::fs::write(fix.dir.join("new.rs"), "x").unwrap();
    let refused = conn.request(&drop("fix", None)).await;
    assert!(
        matches!(refused, Response::DropRefused { .. }),
        "{refused:?}"
    );
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);
    std::fs::remove_file(fix.dir.join("new.rs")).unwrap();
    dropped(conn.request(&drop("fix", None)).await);
    let told = report(&mut events).await;
    let by_user = "The user dropped 'fix' with its worktree, its work unfinished.";
    assert_eq!(told.text, by_user);
    assert_eq!(told.report, Some(ReportKind::Exited));

    let (api, web) = (world.root.join("src/api"), world.repo("web"));
    let two = world.new_task(&mut conn, Some(&chat), &api, "two").await;
    let join = world.create(Some(&chat), &web, "two", true);
    let second = conn.task(&join).await.members[1].clone();
    for member in [&two, &second] {
        world.run_on(&mut conn, &member.id, "go", Some(&chat)).await;
    }
    dropped(conn.request(&drop("two/web", Some(&two.id))).await);
    let told = report(&mut events).await;
    let by_agent = "The agent of 'two' dropped 'two/web' with its worktree, its work unfinished.";
    // Named as the task was before: with both its members.
    let by_agent = by_agent.replace("'two' dropped", "'two/api' dropped");
    assert_eq!(told.text, by_agent);
    dropped(conn.request(&drop("two", Some(&chat))).await);

    // A result not told yet is still sent once the task is dropped.
    let last = world.new_task(&mut conn, Some(&chat), &api, "last").await;
    world.run_on(&mut conn, &last.id, "go", Some(&chat)).await;
    conn.ends_turn(&last.id, "Merged.").await;
    dropped(conn.request(&drop("last", None)).await);
    let told = report(&mut events).await;
    let ended = "Merged.\n\nIts agent has exited since.\n\nThe user dropped it since, with its \
                 worktree.";
    assert!(told.text.ends_with(ended), "{}", told.text);
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 4);
    let text = world.waits_for_messages(&chat).await.inbox().await;
    assert_eq!(text.matches(" from tam:\n").count(), 4, "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_starter_drops_it_need_not_read() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;
    let api = world.root.join("src/api");
    let other = world.new_task(&mut conn, Some(&chat), &api, "other").await;
    world.run_on(&mut conn, &other.id, "go", Some(&chat)).await;
    for (member, last) in [(&fix, "Rebased."), (&other, "Done.")] {
        conn.ends_turn(&member.id, last).await;
        report(&mut events).await;
    }
    // Written by the agent itself: it stays.
    conn.sends(Some(&fix.id), &chat, "look at the last commit")
        .await;

    let drop = Request::DropTask {
        name: "fix".into(),
        force: false,
        delete_branch: false,
        from: Some(chat.clone()),
    };
    let dropped = conn.request(&drop).await;
    assert!(matches!(dropped, Response::Dropped { .. }), "{dropped:?}");
    assert_eq!(world.logged("message.withdrawn")[0]["why"], "dropped");
    a_look_later().await;
    let text = world.waits_for_messages(&chat).await.inbox().await;
    assert!(!text.contains("Rebased."), "{text}");
    for kept in ["Done.", "look at the last commit"] {
        assert!(text.contains(kept), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_is_told_while_it_is_one() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;

    // Two within a second: each is told, with its options, though the
    // second one comes before the daemon looks at its agents.
    let mut hook = world.waits_for_messages(&chat).await;
    conn.asks(&fix.id, "Which database?").await;
    let text = hook.inbox().await;
    let question =
        "'fix' asks its user, and waits for the answer:\n\nWhich database?\n1. yes\n2. no\n";
    assert!(text.contains(question), "{text}");
    let first = report(&mut events).await;
    assert_eq!(first.report, Some(ReportKind::Question));
    conn.answered(&fix.id).await;
    conn.asks(&fix.id, "Which port?").await;
    let second = report(&mut events).await;
    assert!(second.text.contains("\n\nWhich port?\n"), "{}", second.text);

    // The first one is with the chat's agent; the second is answered before
    // it gets there: taken back.
    conn.answered(&fix.id).await;
    assert_eq!(withdrawn(&mut events).await, second.id);
    let ids: Vec<String> = conn.messages().await.into_iter().map(|m| m.id).collect();
    assert_eq!(ids, [first.id]);

    // While the user looks at the question, it is theirs; then it is told.
    let mut viewer = world.conn().await;
    let watch = |id: Option<&str>| Request::WatchScreen {
        id: id.map(str::to_string),
        viewing: id.is_some(),
    };
    viewer.ok(&watch(Some(&fix.id))).await;
    conn.asks(&fix.id, "Which region?").await;
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);
    viewer.ok(&watch(None)).await;
    let told = report(&mut events).await;
    assert!(told.text.contains("Which region?"), "{}", told.text);
    conn.answered(&fix.id).await;
    withdrawn(&mut events).await;
    // Refused in the terminal, of which only the end of its hook tells: over
    // as well.
    let input = json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
        { "question": "Which zone?", "options": [{ "label": "a" }, { "label": "b" }] } ] } });
    let asking = world.permission(&fix.id, input.clone()).await;
    let told = report(&mut events).await;
    conn.ask(&fix.id).await;
    std::mem::drop(asking);
    assert_eq!(withdrawn(&mut events).await, told.id);
    let mut asking = world.permission(&fix.id, input).await;
    let told = report(&mut events).await;
    let ask = conn.ask(&fix.id).await;
    conn.ok(&Request::Answer {
        agent: fix.id.clone(),
        ask: ask.id,
        answer: AskAnswer::Deny { reason: None },
        from: None,
    })
    .await;
    assert_eq!(withdrawn(&mut events).await, told.id);
    asking.response().await;
    // A permission is never told.
    let bash = json!({ "tool_name": "Bash", "tool_input": { "command": "rm x" } });
    conn.hook(&fix.id, "PermissionRequest", bash).await;
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);

    // Once the chat has its result, a question in a turn the user asked for is
    // not told.
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": "go on" }))
        .await;
    conn.ends_turn(&fix.id, "Done.").await;
    report(&mut events).await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": "more" }))
        .await;
    conn.asks(&fix.id, "Which color?").await;
    a_look_later().await;
    let texts = reports(&mut conn).await;
    assert!(
        !texts.iter().any(|r| r.1.contains("Which color?")),
        "{texts:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_its_starter_reads_is_not_told() {
    // Short: the report of a turn its starter waited for is held 30 times as
    // long.
    let settle = Duration::from_millis(150);
    let world = World::with(|daemon| daemon.report_after(settle)).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;
    let wait = |from: &str| Request::WaitAgents {
        members: vec!["fix".into()],
        until: Vec::new(),
        timeout_secs: Some(60),
        from: Some(from.into()),
    };
    let seen = |at: Option<u64>, from: Option<&str>| Request::Seen {
        responses: vec![SeenResponse {
            id: fix.id.clone(),
            at,
        }],
        from: from.map(str::to_string),
    };

    // It waited for that end: it has the time to read the result, and does.
    let mut waiter = world.conn().await;
    waiter.write(&wait(&chat)).await;
    conn.ends_turn(&fix.id, "One.").await;
    let resp = waiter.response().await;
    let Response::Outcomes { members, .. } = resp else {
        panic!("{resp:?}");
    };
    let at = members[0].response.as_ref().map(|r| r.at);
    assert!(at.is_some());
    a_look_later().await;
    assert!(reports(&mut conn).await.is_empty());
    // Someone else's reading, or that of another turn's response, counts
    // for nothing.
    conn.ok(&seen(at, None)).await;
    conn.ok(&seen(Some(1), Some(&chat))).await;
    conn.ok(&seen(at, Some(&chat))).await;
    tokio::time::sleep(settle * 30).await;
    a_look_later().await;
    assert!(reports(&mut conn).await.is_empty());
    // It has its result: the user goes on alone.
    conn.turn(&fix.id, "one more thing", "Two.").await;
    a_look_later().await;
    assert!(reports(&mut conn).await.is_empty());

    // It waited, and does not read: told after all.
    conn.sends(Some(&chat), "fix", "again").await;
    let mut waiter = world.conn().await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": "x" }))
        .await;
    waiter.write(&wait(&chat)).await;
    a_look_later().await;
    conn.ends_turn(&fix.id, "Three.").await;
    waiter.response().await;
    let told = report(&mut events).await;
    assert!(told.text.ends_with("Three."), "{}", told.text);
    // Read before its agent gets the report: taken back.
    conn.ok(&seen(None, Some(&chat))).await;
    assert_eq!(withdrawn(&mut events).await, told.id);
    assert!(conn.messages().await.iter().all(|m| m.report.is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_waits_with_a_starter_that_waits_for_others_too() {
    let settle = Duration::from_millis(150);
    let world = World::with(|daemon| daemon.report_after(settle)).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (chat, fix) = started(&world, &mut conn).await;
    let api = world.repo("api");
    let docs = world.new_task(&mut conn, Some(&chat), &api, "docs").await;
    world
        .run_on(&mut conn, &docs.id, "write it down", Some(&chat))
        .await;
    let held_for = settle * 30;
    let past_that = async || {
        tokio::time::sleep(held_for).await;
        a_look_later().await;
    };

    let mut waiter = world.conn().await;
    let wait = |until: Vec<MemberState>| Request::WaitAgents {
        members: vec!["fix".into(), "docs".into()],
        until,
        timeout_secs: None,
        from: Some(chat.clone()),
    };
    waiter.write(&wait(Vec::new())).await;
    conn.ends_turn(&fix.id, "Fixed.").await;
    past_that().await;
    assert!(reports(&mut conn).await.is_empty());
    // A wait that was stopped reads nothing.
    drop(waiter);
    let told = report(&mut events).await;
    assert!(told.text.ends_with("Fixed."), "{}", told.text);
    let waits = |line: &Value| line["req"] == "wait_agents";
    let logged = world.logged("request").into_iter().find(waits);
    assert_eq!(logged.expect("logged")["error"], "the client hung up");

    // Nor does one for something else than the end of a turn.
    let mut waiter = world.conn().await;
    waiter.write(&wait(vec![MemberState::Exit])).await;
    conn.ends_turn(&docs.id, "Written.").await;
    let told = tokio::time::timeout(held_for / 2, report(&mut events));
    let told = told.await.expect("told while it waits");
    assert!(told.text.ends_with("Written."), "{}", told.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chain_of_agents_waits_for_the_user() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let api = world.repo("api");
    let chat = world.chat(&mut conn, &api, "plan").await.id;

    // Each starts the next one: a hop each, as messages are.
    let mut ids = vec![chat.clone()];
    for n in 1..=7 {
        let from = ids.last().unwrap().clone();
        let name = format!("t{n}");
        let member = world.new_task(&mut conn, Some(&from), &api, &name).await;
        let held = world.run_on(&mut conn, &member.id, "go", Some(&from)).await;
        assert_eq!(held, n == 7, "{name}");
        ids.push(member.id);
    }
    conn.ends_turn(&ids[6], "Six.").await;
    let told = report(&mut events).await;
    assert_eq!(told.hop, 6);
    // Past the limit it is held, until the user prompts whoever is at the
    // start of it all.
    conn.ends_turn(&ids[7], "Seven.").await;
    a_look_later().await;
    assert_eq!(reports(&mut conn).await.len(), 1);
    let log = world.logged("report.held");
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(
        (&log[0]["why"], &log[0]["from"]),
        (&json!("hops"), &json!(ids[7]))
    );
    // (Its agent may end meanwhile, and another one come and go.)
    stop(&mut conn, &ids[7], None).await;
    world.run(&mut conn, &ids[7]).await;
    stop(&mut conn, &ids[7], None).await;
    conn.hook(&chat, "UserPromptSubmit", json!({ "prompt": "go on" }))
        .await;
    let told = report(&mut events).await;
    assert_eq!((told.hop, told.to), (1, ids[6].clone()));
    let ended = "\n\nSeven.\n\nIts agent has exited since.";
    assert!(told.text.ends_with(ended), "{}", told.text);

    conn.hook(&ids[1], "UserPromptSubmit", json!({ "prompt": "x" }))
        .await;
    conn.ends_turn(&ids[1], "t2 is on it.").await;
    let told = report(&mut events).await;
    let working = "What it started still works, and wakes it when it is done: 't2'.";
    assert!(told.text.ends_with(working), "{}", told.text);

    // Past the rate limit (20 messages in 10 minutes), a report is held too.
    let more = Request::SendMessage {
        to: chat.clone(),
        text: "more".into(),
        from: Some(ids[1].clone()),
    };
    while !matches!(conn.request(&more).await, Response::Error { .. }) {}
    conn.sends(Some(&chat), "t1", "quiet, please").await;
    conn.ends_turn(&ids[1], "Sorry.").await;
    a_look_later().await;
    let log = world.logged("report.held");
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(
        (&log[1]["why"], &log[1]["from"]),
        (&json!("rate"), &json!(ids[1]))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_an_agent_gives_is_not_the_user_s() {
    let world = world().await;
    let mut conn = world.conn().await;
    let api = world.repo("api");
    let chat = world.chat(&mut conn, &api, "plan").await.id;
    let fix = world.new_task(&mut conn, Some(&chat), &api, "fix").await;
    let snoozed = async |conn: &mut Conn| conn.get_task("fix").await.snooze.is_some();
    conn.task(&Request::Snooze {
        target: "fix".into(),
        until: None,
    })
    .await;

    // A snooze goes on, and a chat has no turn: neither is the user's.
    world.run_on(&mut conn, &fix.id, "go", Some(&chat)).await;
    assert!(snoozed(&mut conn).await);
    let other = world.chat_without_agent(&mut conn, &api, "other").await;
    world.run_on(&mut conn, &other.id, "go", Some(&chat)).await;
    assert_eq!(conn.get_chat(&other.id).await.last_turn_at, None);
    for id in [&fix.id, &other.id] {
        conn.hook(id, "UserPromptSubmit", json!({ "prompt": "hello" }))
            .await;
    }
    assert!(!snoozed(&mut conn).await);
    assert!(conn.get_chat(&other.id).await.last_turn_at.is_some());

    // Nor when a message that waited for the agent is taken before it.
    let third = world.chat_without_agent(&mut conn, &api, "third").await.id;
    conn.sends(Some(&chat), &third, "one thing first").await;
    world.start_on(&mut conn, &third, "go", Some(&chat)).await;
    let first = world.waits_for_messages(&third).await.inbox().await;
    for (prompt, users) in [(&*first, false), ("go", false), ("and this", true)] {
        conn.hook(&third, "UserPromptSubmit", json!({ "prompt": prompt }))
            .await;
        let turn = conn.get_chat(&third).await.last_turn_at;
        assert_eq!(turn.is_some(), users, "{prompt}");
    }
}
