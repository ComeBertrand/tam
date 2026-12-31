//! The chat that supervises a project (#116): what it is told of the
//! project's agents, whom they wait for, how many run at once, what it may
//! do, and what the agents that run are told of their project; the branch its
//! tasks start from, and what the user lets its agents do.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{a_look_later, git, Conn, World};
use serde_json::{json, Value};
use tam_proto::{
    AgentInfo, AgentState, AskAnswer, Event, MemberInfo, MessageInfo, ProjectChange, ProjectInfo,
    QuestionAnswer, ReportKind, Request, Response, SessionChoice, ShellPlace, Supervisor, TaskInfo,
};

/// How long after a turn ended these daemons tell of it.
const SETTLE: Duration = Duration::from_millis(400);

async fn world() -> World {
    World::with(|daemon| daemon.report_after(SETTLE)).await
}

/// A repository, and a project supervised by a chat on it whose agent runs.
async fn supervised(world: &World, conn: &mut Conn) -> (PathBuf, ProjectInfo) {
    let api = world.repo("api");
    let lead = world.chat(conn, &api, "lead").await.id;
    let create = Request::CreateProject {
        name: "checkout".into(),
        supervisor: Supervisor::Chat(lead.clone()),
        from: Some(lead),
    };
    let project = project(conn, &create).await;
    (api, project)
}

async fn project(conn: &mut Conn, request: &Request) -> ProjectInfo {
    match conn.request(request).await {
        Response::Project { project, .. } => *project,
        other => panic!("expected Project for {request:?}, got {other:?}"),
    }
}

/// Task `name` in the project, which the agent of `from` makes (`None`: the
/// user), as `tam new --project` does.
async fn new_task(
    world: &World,
    conn: &mut Conn,
    from: Option<&str>,
    repo: &Path,
    name: &str,
) -> MemberInfo {
    let mut create = world.create(from, repo, name, false);
    if let Request::CreateMembers { project, .. } = &mut create {
        *project = Some("checkout".into());
    }
    conn.task(&create).await.members[0].clone()
}

/// The next report sent to `to`, on a connection that gets the events.
async fn report(events: &mut Conn, to: &str) -> MessageInfo {
    let is_report = |e: &Event| match e {
        Event::MessageSent { message } if message.report.is_some() && message.to == to => {
            Some(message.clone())
        }
        _ => None,
    };
    events.event(is_report).await
}

/// The next reports sent to `a` and to `b`, whichever goes first.
async fn both_told(events: &mut Conn, a: &str, b: &str) -> (MessageInfo, MessageInfo) {
    let is_report = |e: &Event| match e {
        Event::MessageSent { message } if message.report.is_some() => Some(message.clone()),
        _ => None,
    };
    let first = events.event(is_report).await;
    let second = events.event(is_report).await;
    assert_ne!(first.to, second.to);
    for message in [&first, &second] {
        assert!(message.to == a || message.to == b, "{message:?}");
    }
    match first.to == a {
        true => (first, second),
        false => (second, first),
    }
}

/// The kinds of the reports `to` was sent, in order.
async fn reports(conn: &mut Conn, to: &str) -> Vec<ReportKind> {
    let messages = conn.messages().await.into_iter();
    messages
        .filter(|m| m.to == to)
        .filter_map(|m| m.report)
        .collect()
}

fn theirs(info: &AgentInfo) -> bool {
    info.detail.with_supervisor
}

/// What the agent of `id` is told of changes at its next tool call.
async fn told(conn: &mut Conn, id: &str) -> String {
    let read = json!({ "tool_name": "Read", "tool_input": {} });
    let note = conn.hook(id, "PostToolUse", read).await;
    note.unwrap_or_default()
}

/// A turn the user asks for, long enough for the daemon to see it: it notifies
/// of the changes it finds as it looks, every second.
async fn users_turn(conn: &mut Conn, id: &str, prompt: &str, response: &str) {
    conn.hook(id, "UserPromptSubmit", json!({ "prompt": prompt }))
        .await;
    a_look_later().await;
    conn.ends_turn(id, response).await;
}

/// The agent of `from` writes to that of `to`: the prompt that one gets.
async fn asks_for(world: &World, conn: &mut Conn, from: &str, to: &str) -> String {
    let mut hook = world.waits_for_messages(to).await;
    conn.sends(Some(from), to, "the next thing").await;
    hook.inbox().await
}

async fn stop(conn: &mut Conn, id: &str, from: Option<&str>) {
    conn.ok(&Request::Kill {
        id: id.into(),
        from: from.map(str::to_string),
    })
    .await;
}

async fn change(conn: &mut Conn, change: ProjectChange, from: Option<&str>) -> Response {
    conn.request(&Request::ChangeProject {
        project: "checkout".into(),
        changes: vec![change],
        from: from.map(str::to_string),
    })
    .await
}

async fn place(conn: &mut Conn, project: Option<&str>, entry: &str, from: Option<&str>) {
    let request = Request::PlaceInProject {
        project: project.map(str::to_string),
        entries: vec![entry.into()],
        from: from.map(str::to_string),
    };
    let moved = conn.request(&request).await;
    assert!(matches!(moved, Response::Placed { .. }), "{moved:?}");
}

fn drop_task(name: &str, force: bool, from: Option<&str>) -> Request {
    Request::DropTask {
        name: name.into(),
        force,
        delete_branch: false,
        from: from.map(str::to_string),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_is_told_of_every_agent_of_the_project() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.clone();
    told(&mut conn, &lead).await;

    // One the user started: it owes the supervisor a first result, though the
    // user prompts it, who is notified of it as of any turn of theirs.
    let form = new_task(&world, &mut conn, None, &api, "form").await;
    let made = told(&mut conn, &lead).await;
    let line = format!(
        "[tam] The user made task form in the project:\n- form ({}): repo api, branch form, \
         worktree {}",
        form.id,
        form.dir.display()
    );
    assert_eq!(made, line);
    world.run_on(&mut conn, &form.id, "the form", None).await;
    let mut hook = world.waits_for_messages(&lead).await;
    conn.ends_turn(&form.id, "The form is there.").await;
    let text = hook.inbox().await;
    let end = "'form' finished its turn. Its last message:\n\nThe form is there.";
    assert!(text.ends_with(end), "{text}");
    assert!(!theirs(&conn.agent(&form.id).await));
    assert_eq!(world.notifications(&form.id, 1).await, ["done"]);
    conn.hook(&lead, "UserPromptSubmit", json!({ "prompt": text }))
        .await;

    // The next ones are between the user and the agent.
    users_turn(&mut conn, &form.id, "a bit wider", "Wider.").await;
    assert_eq!(world.notifications(&form.id, 2).await[1], "done");
    a_look_later().await;
    assert_eq!(reports(&mut conn, &lead).await, [ReportKind::Finished]);

    // Not what the supervisor asks for: it is told, the user is not. It stays
    // so once it is told.
    let asked = asks_for(&world, &mut conn, &lead, &form.id).await;
    conn.hook(&form.id, "UserPromptSubmit", json!({ "prompt": asked }))
        .await;
    a_look_later().await;
    conn.ends_turn(&form.id, "Errors shown.").await;
    let said = |a: &AgentInfo| a.detail.last_message.as_deref() == Some("Errors shown.");
    let ended = events.agent_updated(&form.id, said).await;
    assert!(theirs(&ended), "at once");
    let told = report(&mut events, &lead).await;
    assert!(told.text.ends_with("\n\nErrors shown."), "{}", told.text);
    a_look_later().await;
    assert!(theirs(&conn.agent(&form.id).await));

    // Nor a turn that fails, or an agent that exits with its work unfinished.
    let asked = asks_for(&world, &mut conn, &lead, &form.id).await;
    conn.hook(&form.id, "UserPromptSubmit", json!({ "prompt": asked }))
        .await;
    a_look_later().await;
    let error = json!({ "error": "rate_limit" });
    conn.hook(&form.id, "StopFailure", error).await;
    let failed = report(&mut events, &lead).await;
    assert_eq!(failed.report, Some(ReportKind::Failed));
    let info = conn.agent(&form.id).await;
    assert_eq!((info.state, theirs(&info)), (AgentState::Error, true));
    let asked = asks_for(&world, &mut conn, &lead, &form.id).await;
    conn.hook(&form.id, "UserPromptSubmit", json!({ "prompt": asked }))
        .await;
    unsafe { libc::kill(info.pid.unwrap() as i32, libc::SIGKILL) };
    let exited = report(&mut events, &lead).await;
    assert_eq!(exited.report, Some(ReportKind::Exited));
    assert_eq!(world.notified(&form.id).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_an_agent_started_is_told_to_both() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;
    // What an agent of the project starts is part of it, without a word.
    let page = world
        .new_task(&mut conn, Some(&form.id), &api, "page")
        .await;
    let task = conn.get_task("page").await;
    assert_eq!(task.project.as_ref(), Some(&project.id));
    world
        .run_on(&mut conn, &page.id, "go", Some(&form.id))
        .await;

    conn.ends_turn(&page.id, "The page is there.").await;
    let (to_starter, to_supervisor) = both_told(&mut events, &form.id, lead).await;
    let quoted = "'page' finished its turn. Its last message:\n\nThe page is there.\n\n";
    assert_eq!(
        to_starter.text,
        format!("{quoted}The agent of {lead}, which supervises its project, is told too.")
    );
    assert_eq!(
        to_supervisor.text,
        format!("{quoted}The agent of 'form', which started it, is told too.")
    );

    let asked = asks_for(&world, &mut conn, &form.id, &page.id).await;
    let mut dialog = {
        conn.hook(&page.id, "UserPromptSubmit", json!({ "prompt": asked }))
            .await;
        let input = json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
            { "question": "Which size?", "header": "Size", "multiSelect": false,
              "options": [{ "label": "small" }, { "label": "large" }] } ] } });
        conn.hook(&page.id, "PreToolUse", input.clone()).await;
        world.permission(&page.id, input).await
    };
    let asked = conn.ask(&page.id).await;
    let (to_starter, to_supervisor) = both_told(&mut events, &form.id, lead).await;
    for told in [&to_starter, &to_supervisor] {
        assert_eq!(told.report, Some(ReportKind::Question));
        let end = "is told too. The first answer counts.";
        assert!(told.text.ends_with(end), "{}", told.text);
    }
    assert!(
        to_supervisor
            .text
            .contains("If the answer is yours to decide, do: tam ask answer"),
        "{}",
        to_supervisor.text
    );
    let info = conn.agent(&page.id).await;
    assert_eq!((info.state, theirs(&info)), (AgentState::Question, true));
    assert_eq!(world.notified(&page.id), Vec::<String>::new());
    let answer = |from: &str| Request::Answer {
        agent: page.id.clone(),
        ask: asked.id.clone(),
        answer: AskAnswer::Answers {
            answers: vec![QuestionAnswer {
                chosen: vec!["large".into()],
                other: None,
            }],
        },
        from: Some(from.into()),
    };
    let other = new_task(&world, &mut conn, Some(lead), &api, "other").await;
    world.run_on(&mut conn, &other.id, "go", Some(lead)).await;
    let refused = conn.refused(&answer(&other.id)).await;
    let who = format!(
        "only the user, the agent that started 'page' and that of chat {lead}, which supervises \
         its project, answer its questions"
    );
    assert_eq!(refused, who);
    conn.ok(&answer(lead)).await;
    assert!(matches!(
        dialog.response().await,
        Response::HookOutput { .. }
    ));
    let late = conn.refused(&answer(&form.id)).await;
    assert!(late.contains("was answered or changed meanwhile"), "{late}");
    let given = json!({ "tool_name": "AskUserQuestion",
        "tool_input": { "answers": { "Which size?": "large" } } });
    let note = conn.hook(&page.id, "PostToolUse", given).await.unwrap();
    assert!(note.contains("which supervises project checkout"), "{note}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_and_the_projects_agents_write_without_limits() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    let page = new_task(&world, &mut conn, Some(lead), &api, "page").await;
    for id in [&form.id, &page.id] {
        world.run_on(&mut conn, id, "go", Some(lead)).await;
    }
    let mut say = async |from: &str, to: &str| {
        let mut hook = world.waits_for_messages(to).await;
        let sent = conn
            .request(&Request::SendMessage {
                to: to.into(),
                text: "and then?".into(),
                from: Some(from.into()),
            })
            .await;
        match sent {
            Response::Sent { message, .. } => {
                let text = hook.inbox().await;
                conn.hook(to, "UserPromptSubmit", json!({ "prompt": text }))
                    .await;
                Ok(message.hop)
            }
            Response::Error { message } => Err(message),
            other => panic!("{other:?}"),
        }
    };
    // Past both limits: 6 hops in a chain, 20 messages of one agent within 10
    // minutes.
    for _ in 0..21 {
        assert_eq!(say(lead, &form.id).await, Ok(1));
        assert_eq!(say(&form.id, lead).await, Ok(1));
    }
    // Two of the project's others keep the limits: the word of the one that
    // supervises starts them over, as the user's does.
    let mut hops = 0;
    let refused = loop {
        let (from, to) = match hops % 2 {
            0 => (&form.id, &page.id),
            _ => (&page.id, &form.id),
        };
        match say(from, to).await {
            Ok(_) => hops += 1,
            Err(why) => break why,
        }
    };
    assert!(refused.starts_with("loop guard: "), "{refused}");
    assert_eq!(hops, 6);
    assert_eq!(say(lead, &form.id).await, Ok(1));
    assert_eq!(say(&form.id, &page.id).await, Ok(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_is_woken_once_nothing_runs_any_more() {
    let world = World::with(|daemon| {
        let daemon = daemon.report_after(SETTLE);
        daemon.quiet_after(Duration::from_millis(1200))
    })
    .await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;
    let mut hook = world.waits_for_messages(lead).await;
    conn.ends_turn(&form.id, "Done.").await;
    let result = hook.inbox().await;
    let finished = report(&mut events, lead).await;
    assert_eq!(finished.report, Some(ReportKind::Finished));
    conn.hook(lead, "UserPromptSubmit", json!({ "prompt": result }))
        .await;

    // It works, then it is at its prompt: told once, by the project.
    let mut hook = world.waits_for_messages(lead).await;
    a_look_later().await;
    a_look_later().await;
    assert_eq!(reports(&mut conn, lead).await, [ReportKind::Finished]);
    conn.ends_turn(lead, "I look at it.").await;
    let quiet = report(&mut events, lead).await;
    assert_eq!(quiet.report, Some(ReportKind::Quiet));
    assert_eq!(quiet.from.as_ref(), Some(&project.id));
    assert_eq!(quiet.from_label, "checkout");
    let text = hook.inbox().await;
    let start = format!(
        "Message {} from tam:\nNothing runs any more in project checkout,",
        quiet.id
    );
    assert!(text.starts_with(&start), "{text}");
    assert!(text.contains(&project.file.display().to_string()), "{text}");
    conn.turn(lead, &text, "We are waiting for the user.").await;
    let _hook = world.waits_for_messages(lead).await;
    a_look_later().await;
    a_look_later().await;
    let kinds = [ReportKind::Finished, ReportKind::Quiet];
    assert_eq!(reports(&mut conn, lead).await, kinds);

    // One of them had a turn since; but the last turn of the one that
    // supervises is the user's: it is not told.
    conn.turn(&form.id, "wider", "Wider.").await;
    conn.turn(lead, "wait for me", "Waiting.").await;
    let _hook = world.waits_for_messages(lead).await;
    a_look_later().await;
    a_look_later().await;
    assert_eq!(reports(&mut conn, lead).await, kinds);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn so_many_agents_run_at_once() {
    let world = World::with(|daemon| daemon.report_after(SETTLE).project_agents(2)).await;
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    assert_eq!(project.max_agents, 2);
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;
    let page = new_task(&world, &mut conn, Some(&form.id), &api, "page").await;
    world.run_on(&mut conn, &page.id, "go", Some(lead)).await;
    conn.ends_turn(&page.id, "Done.").await;

    // Refused to an agent before anything is made, by whichever of the two
    // requests; and it is told what makes room.
    let starts = |name: &str, from: Option<&str>| {
        let mut create = world.create(from, &api, name, false);
        if let Request::CreateMembers {
            starts, project, ..
        } = &mut create
        {
            *starts = true;
            *project = Some("checkout".into());
        }
        create
    };
    let full = conn.refused(&starts("third", Some(&form.id))).await;
    assert_eq!(
        full,
        "cannot create task 'third': project 'checkout' has no room for another agent: at most 2 \
         of its agents run at once, the one that supervises it apart, and 2 run now. Stop one \
         that is done (tam stop <name>: its session is kept); at their prompt: page. At work: \
         form. Only the user raises the number (tam project set --agents). Nothing was created."
    );
    assert!(!world.root.join("w/api--third").exists());
    let third = new_task(&world, &mut conn, Some(lead), &api, "third").await;
    let run = |from: Option<&str>| Request::RunAgent {
        member: third.id.clone(),
        provider: Some("claude".into()),
        session: SessionChoice::New,
        args: vec![],
        prompt: Some("go".into()),
        env: world.env.clone(),
        wrapper: vec![],
        from: from.map(str::to_string),
    };
    let full = conn.refused(&run(Some(lead))).await;
    assert!(full.starts_with("project 'checkout' has no room"), "{full}");
    assert_eq!(world.logged("project.full").len(), 2);

    // The user starts what they want; what runs counts for the agents.
    let by_user = conn.request(&run(None)).await;
    assert!(matches!(by_user, Response::Running { .. }), "{by_user:?}");
    stop(&mut conn, &page.id, Some(lead)).await;
    let full = conn.refused(&starts("fourth", Some(lead))).await;
    assert!(full.contains("2 run now"), "{full}");
    stop(&mut conn, &third.id, None).await;
    conn.task(&starts("fourth", Some(lead))).await;

    let refused = match change(&mut conn, ProjectChange::Agents(9), Some(lead)).await {
        Response::Error { message } => message,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        refused,
        "only the user says how many of a project's agents run at once"
    );
    let none = change(&mut conn, ProjectChange::Agents(0), None).await;
    assert!(matches!(none, Response::Error { .. }), "{none:?}");
    told(&mut conn, lead).await;
    match change(&mut conn, ProjectChange::Agents(3), None).await {
        Response::Project { project, .. } => assert_eq!(project.max_agents, 3),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        told(&mut conn, lead).await,
        "[tam] At most 3 of the project's agents run at once now."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_waits_for_it_is_the_users_again_without_it() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;

    // A permission is the user's, whoever supervises.
    let bash = json!({ "tool_name": "Bash", "tool_input": { "command": "git push" } });
    conn.hook(&form.id, "PermissionRequest", bash.clone()).await;
    let info = conn.agent(&form.id).await;
    assert_eq!((info.state, theirs(&info)), (AgentState::Blocked, false));
    assert_eq!(world.notifications(&form.id, 1).await, ["permission"]);
    conn.hook(&form.id, "PostToolUse", bash).await;
    conn.ends_turn(&form.id, "Pushed.").await;
    assert!(theirs(&conn.agent(&form.id).await));
    report(&mut events, lead).await;

    // Its agent crashes: the user is told what waited for it.
    let pid = conn.agent(lead).await.pid.unwrap();
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    let back = events.agent_updated(&form.id, |a| !theirs(a)).await;
    assert_eq!(back.state, AgentState::Ready);
    assert_eq!(world.notifications(&form.id, 2).await[1], "done");

    // Started again, it is with it as before. The user stops it: they know.
    world.run(&mut conn, lead).await;
    events.agent_updated(&form.id, theirs).await;
    stop(&mut conn, lead, None).await;
    events.agent_updated(&form.id, |a| !theirs(a)).await;
    a_look_later().await;
    assert_eq!(world.notified(&form.id).len(), 2);

    // Without it, a turn's end is the user's as any other.
    conn.sends(Some(lead), "form", "more").await;
    users_turn(&mut conn, &form.id, "more", "Done.").await;
    assert_eq!(world.notifications(&form.id, 3).await[2], "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snoozed_task_sleeps_through_what_is_the_supervisors() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;
    let snooze = Request::Snooze {
        target: "form".into(),
        until: None,
    };
    let kill = async |conn: &mut Conn, id: &str| {
        let pid = conn.agent(id).await.pid.unwrap();
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    };
    let awake = |task: &TaskInfo| task.snooze.is_none();
    let told_of = |kind: ReportKind| {
        move |e: &Event| match e {
            Event::MessageSent { message } => (message.report == Some(kind)).then_some(()),
            _ => None,
        }
    };

    // A question it can answer.
    conn.task(&snooze).await;
    let question = json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
        { "question": "Which size?", "options": [{ "label": "S" }, { "label": "M" }] } ] } });
    let _hook = world.permission(&form.id, question).await;
    a_look_later().await;
    assert!(theirs(&conn.agent(&form.id).await));
    assert!(!awake(&conn.get_task("form").await));

    // Its agent crashes: the question is the user's, who is told.
    events.task_updated("form", |t| !awake(t)).await;
    kill(&mut conn, lead).await;
    events.task_updated("form", awake).await;
    assert_eq!(world.notifications(&form.id, 1).await, ["question"]);

    world.run(&mut conn, lead).await;
    events.agent_updated(&form.id, theirs).await;
    conn.task(&snooze).await;
    events.task_updated("form", |t| !awake(t)).await;
    stop(&mut conn, lead, None).await;
    events.task_updated("form", awake).await;
    conn.answered(&form.id).await;
    world.run(&mut conn, lead).await;
    a_look_later().await;

    // One that nothing answers but its terminal (no hook waits for it), and
    // a permission.
    conn.task(&snooze).await;
    events.task_updated("form", |t| !awake(t)).await;
    conn.asks(&form.id, "Which form?").await;
    events.task_updated("form", awake).await;
    assert_eq!(world.notifications(&form.id, 2).await[1], "question");
    conn.answered(&form.id).await;
    conn.task(&snooze).await;
    let bash = json!({ "tool_name": "Bash", "tool_input": { "command": "git push" } });
    conn.hook(&form.id, "PermissionRequest", bash.clone()).await;
    assert!(awake(&conn.get_task("form").await));
    conn.hook(&form.id, "PostToolUse", bash).await;

    // A crash it is told of: in the middle of its work, not once it told all
    // it had to.
    conn.task(&snooze).await;
    kill(&mut conn, &form.id).await;
    events.event(told_of(ReportKind::Exited)).await;
    assert!(!awake(&conn.get_task("form").await));
    world.run_on(&mut conn, &form.id, "go on", Some(lead)).await;
    conn.ends_turn(&form.id, "Done.").await;
    events.event(told_of(ReportKind::Finished)).await;
    kill(&mut conn, &form.id).await;
    a_look_later().await;
    assert!(awake(&conn.get_task("form").await));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_drops_what_is_merged_and_nothing_else() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    let page = new_task(&world, &mut conn, Some(lead), &api, "page").await;
    let outside = world.new_task(&mut conn, None, &api, "outside").await;
    std::fs::write(form.dir.join("new.rs"), "x").unwrap();
    told(&mut conn, lead).await;

    let refused = conn.request(&drop_task("form", false, Some(lead))).await;
    assert!(
        matches!(refused, Response::DropRefused { .. }),
        "{refused:?}"
    );
    let forced = conn.refused(&drop_task("form", true, Some(lead))).await;
    assert!(forced.contains("only the user drops a task with --force"));
    let forced = conn.refused(&drop_task(&form.id, true, Some(lead))).await;
    assert!(forced.contains("only the user drops a task with --force"));
    for force in [false, true] {
        let refused = conn.refused(&drop_task("outside", force, Some(lead))).await;
        assert!(refused.contains("is not part of it: only the user"));
    }
    assert!(form.dir.exists() && outside.dir.exists());

    // Its own drop is no news to it; the user's is, with or without a report.
    let gone = conn.request(&drop_task("page", false, Some(lead))).await;
    assert!(matches!(gone, Response::Dropped { .. }), "{gone:?}");
    assert!(!page.dir.exists());
    assert_eq!(told(&mut conn, lead).await, "");
    let gone = conn.request(&drop_task("form", true, None)).await;
    assert!(matches!(gone, Response::Dropped { .. }), "{gone:?}");
    let news = told(&mut conn, lead).await;
    assert_eq!(news, "[tam] The user dropped task form.");
    let late = new_task(&world, &mut conn, Some(lead), &api, "late").await;
    world.run_on(&mut conn, &late.id, "go", Some(lead)).await;
    conn.request(&drop_task("late", true, None)).await;
    let farewell = report(&mut events, lead).await;
    assert_eq!(
        farewell.text,
        "The user dropped 'late' with its worktree, its work unfinished."
    );
    assert_eq!(told(&mut conn, lead).await, "", "told once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_changes_is_told_to_the_agents_that_run() {
    let world = world().await;
    let mut conn = world.conn().await;
    let api = world.repo("api");
    let lead = world.chat(&mut conn, &api, "lead").await.id;
    let notes = world.chat(&mut conn, &api, "notes").await.id;
    let form = world.new_task(&mut conn, None, &api, "form").await;
    world.run(&mut conn, &form.id).await;
    for id in [&form.id, &notes] {
        conn.turn(id, "look around", "I looked.").await;
    }
    let create = Request::CreateProject {
        name: "checkout".into(),
        supervisor: Supervisor::Chat(lead.clone()),
        from: Some(lead.clone()),
    };

    // The chat that makes one learns its role from its own command.
    let checkout = project(&mut conn, &create).await;
    let role = told(&mut conn, &lead).await;
    let file = checkout.file.display().to_string();
    let start = format!(
        "[tam] This chat supervises project checkout from now on.\n[tam] This session is the \
         agent of chat {lead} (\"lead\"), on the main checkout of repository api. It supervises \
         project checkout: "
    );
    assert!(role.starts_with(&start), "{role}");
    assert!(role.contains(&format!("is your memory: {file}.")), "{role}");
    assert!(role.contains("Nothing else is in it yet."), "{role}");
    assert!(checkout.file.is_file());

    // Put in the project: its agent knows who supervises, who put it there
    // is not told.
    place(&mut conn, Some("checkout"), "form", Some(&lead)).await;
    let note = told(&mut conn, &form.id).await;
    let start = "[tam] This task is part of project checkout from now on.\n[tam] This session is";
    assert!(note.starts_with(start), "{note}");
    let who = format!("project checkout, which the agent of chat {lead} supervises.");
    assert!(note.contains(&who) && note.contains(&file), "{note}");
    assert_eq!(told(&mut conn, &lead).await, "");
    place(&mut conn, Some("checkout"), &notes, None).await;
    let news = told(&mut conn, &lead).await;
    assert_eq!(news, "[tam] The user put in the project: notes.");

    let compacted = conn.hook(&lead, "SessionStart", json!({ "source": "compact" }));
    let compacted = compacted.await.unwrap();
    for line in [
        format!(
            "\n- form ({}): repo api, branch form, worktree {}; at work",
            form.id,
            form.dir.display()
        ),
        format!("\n- chat {notes} (\"notes\"): on the main checkout of api; at its prompt"),
    ] {
        assert!(compacted.contains(&line), "{line} in {compacted}");
    }

    let hand_over = Request::ChangeProject {
        project: "checkout".into(),
        changes: vec![
            ProjectChange::Supervisor(notes.clone()),
            ProjectChange::Branch(Some("goal".into())),
        ],
        from: None,
    };
    let handed = project(&mut conn, &hand_over).await;
    assert_eq!(handed.supervisor, notes);
    let role = told(&mut conn, &notes).await;
    // One change after the other: it was put in the project before.
    assert!(role.contains("[tam] This chat supervises project checkout from now on.\n"));
    assert!(role.contains("is your memory"), "{role}");
    assert_eq!(role.matches("The project's branch is goal").count(), 1);
    let old = told(&mut conn, &lead).await;
    let end = format!("chat {notes} does, and keeps its file.\n");
    assert!(
        old.contains(&end) && !old.contains("is your memory"),
        "{old}"
    );
    let news = told(&mut conn, &form.id).await;
    let start = format!(
        "[tam] This task has another supervisor from now on: chat {notes} supervises project \
         checkout.\n[tam] The project's branch is goal: this task's work goes there"
    );
    assert!(news.starts_with(&start), "{news}");

    std::fs::write(&checkout.file, "The goal: two clicks.\n").unwrap();
    let close = Request::CloseProject {
        project: "checkout".into(),
        from: None,
    };
    let kept = match conn.request(&close).await {
        Response::Project { kept, .. } => kept.unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        std::fs::read_to_string(&kept).unwrap(),
        "The goal: two clicks.\n"
    );
    assert!(!checkout.file.exists());
    let closed = "This task is no longer part of project checkout, which the user closed";
    assert!(told(&mut conn, &form.id).await.contains(closed));
    let closed = told(&mut conn, &notes).await;
    assert!(closed.contains("no longer supervises project checkout"));
    assert!(closed.contains(&kept.display().to_string()), "{closed}");
    let note = conn.hook(&form.id, "SessionStart", json!({ "source": "compact" }));
    assert!(!note.await.unwrap().contains("project"));
}

/// Have the fake `claude` write down the settings it is given.
fn writes_its_settings(world: &World) {
    let script = format!(
        "#!/bin/sh\nmkdir -p {dir}\nwhile [ $# -gt 0 ]; do [ \"$1\" = --settings ] && printf %s \
         \"$2\" > {dir}/$TAM_AGENT_ID; shift; done\nwhile :; do printf .; sleep 1; done\n",
        dir = world.root.join("settings").display()
    );
    std::fs::write(world.root.join("bin/claude"), script).unwrap();
}

/// The permissions in an agent's `--settings`, as its fake `claude` wrote
/// them.
async fn settings(world: &World, id: &str) -> Value {
    let file = world.root.join("settings").join(id);
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Ok(settings) = serde_json::from_str::<Value>(&text) {
                return settings["permissions"].clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no settings of {id}");
}

/// Claude's request for a file outside the directories of its session.
fn asks(tool: &str, path: PathBuf) -> Value {
    json!({ "tool_name": tool, "tool_input": { "file_path": path }, "permission_suggestions":
        [{ "type": "addDirectories", "directories": ["/d"], "destination": "session" }] })
}

/// The hook of a permission request of agent `id`.
fn asked_by(id: &str, mut payload: Value) -> Request {
    payload["hook_event_name"] = "PermissionRequest".into();
    Request::HookEvent {
        agent_id: id.into(),
        event: "PermissionRequest".into(),
        payload: Some(payload),
        env: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_reads_all_of_the_project_and_writes_its_file() {
    let world = world().await;
    writes_its_settings(&world);
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let web = world.repo("web");
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    world.run_on(&mut conn, &form.id, "go", Some(lead)).await;
    let own = project.file.parent().unwrap().display().to_string();
    let edit = |dir: &str| json!([format!("Edit(/{dir}/**)")]);

    // An agent of the project reads its file.
    let given = settings(&world, &form.id).await;
    let tasks = world.root.join("tasks/form").display().to_string();
    assert_eq!(given["additionalDirectories"], json!([tasks, own]));
    assert_eq!(given["deny"], edit(&own));

    // Another chat of the project too; nothing keeps it from writing there,
    // as it may come to supervise.
    let notes = world.chat_without_agent(&mut conn, &api, "notes").await.id;
    place(&mut conn, Some("checkout"), &notes, None).await;
    world.run(&mut conn, &notes).await;
    let given = settings(&world, &notes).await;
    assert_eq!(given["additionalDirectories"], json!([own]));
    assert_eq!(
        (&given["allow"], &given["deny"]),
        (&Value::Null, &Value::Null)
    );

    // The one that supervises was started before: what it asks for is given
    // as it asks, with the rest. Nobody is told that it waits.
    let request = |payload: Value| asked_by(lead, payload);
    conn.hook(lead, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    let output = match conn
        .request(&request(asks("Read", form.dir.join("a.rs"))))
        .await
    {
        Response::HookOutput { output } => output,
        other => panic!("{other:?}"),
    };
    let output: Value = serde_json::from_str(&output).unwrap();
    let decision = &output["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "allow");
    let dirs = &decision["updatedPermissions"][0]["directories"];
    let form_dir = form.dir.display().to_string();
    assert_eq!(dirs, &json!([own, tasks, form_dir]));
    assert_eq!(conn.agent(lead).await.state, AgentState::Working);
    assert_eq!(world.logged("access.given").len(), 1);

    // Its own file it writes; a worktree it does not, nor runs commands: that
    // is the user's to allow.
    let written = conn
        .request(&request(asks("Edit", project.file.clone())))
        .await;
    assert!(
        matches!(written, Response::HookOutput { .. }),
        "{written:?}"
    );
    let edits = asks("Edit", form.dir.join("a.rs"));
    let asked = conn.request(&request(edits)).await;
    assert!(matches!(asked, Response::Ok), "{asked:?}");
    assert_eq!(conn.agent(lead).await.state, AgentState::Blocked);
    let bash = json!({ "tool_name": "Bash", "tool_input": { "command": "ls" } });
    assert!(matches!(conn.request(&request(bash)).await, Response::Ok));

    // Started again, it has it all from the start; what it asks for there is
    // because of a rule of the user's.
    stop(&mut conn, lead, None).await;
    std::fs::remove_file(world.root.join("settings").join(lead)).unwrap();
    let page = new_task(&world, &mut conn, Some(&form.id), &web, "page").await;
    world.run(&mut conn, lead).await;
    let given = settings(&world, lead).await;
    let page_dir = page.dir.display().to_string();
    assert_eq!(given["allow"], edit(&own));
    let deny = [&form_dir, &page_dir].map(|dir| format!("Edit(/{dir}/**)"));
    assert_eq!(given["deny"], json!(deny));
    let dirs = given["additionalDirectories"].as_array().unwrap();
    for dir in [&own, &tasks, &form_dir, &page_dir] {
        assert!(dirs.contains(&json!(dir)), "{dir} in {dirs:?}");
    }
    let mut reads = asks("Read", form.dir.join("a.rs"));
    reads
        .as_object_mut()
        .unwrap()
        .remove("permission_suggestions");
    let asked = conn.request(&request(reads)).await;
    assert!(matches!(asked, Response::Ok), "{asked:?}");

    // The other chat comes to supervise as it runs: its session has the
    // directory, not yet the right to write there.
    let mut edits = asks("Edit", project.file.clone());
    edits["permission_suggestions"] =
        json!([{ "type": "setMode", "mode": "acceptEdits", "destination": "session" }]);
    let edits = asked_by(&notes, edits);
    let asked = conn.request(&edits).await;
    assert!(matches!(asked, Response::Ok), "{asked:?}");
    change(&mut conn, ProjectChange::Supervisor(notes.clone()), None).await;
    let written = conn.request(&edits).await;
    assert!(
        matches!(written, Response::HookOutput { .. }),
        "{written:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_others_do_in_the_project_is_told_once() {
    let world = world().await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "form").await;
    let web = world.repo("web");
    new_task(&world, &mut conn, Some(lead), &web, "page").await;
    told(&mut conn, lead).await;

    let merge = |by: Option<&str>| Request::MergeTasks {
        into: "form".into(),
        from: vec!["page".into()],
        name: None,
        by: by.map(str::to_string),
    };
    let split = |by: Option<&str>| Request::SplitMember {
        member: "form/web".into(),
        name: None,
        by: by.map(str::to_string),
    };
    for (request, news) in [
        (merge(None), "[tam] The user merged into task form: page."),
        (
            split(None),
            "[tam] The user split form/web out of its task, into one of its own: page.",
        ),
        (merge(Some(lead)), ""),
        (split(Some(lead)), ""),
    ] {
        let moved = conn.request(&request).await;
        assert!(matches!(moved, Response::Moved { .. }), "{moved:?}");
        assert_eq!(told(&mut conn, lead).await, news, "{request:?}");
    }

    // A chat opened in the project, then closed: with a report when it owed a
    // result, else in a word.
    let open = Request::CreateChat {
        dir: api.clone(),
        name: Some("notes".into()),
        session: None,
        provider: None,
        project: Some("checkout".into()),
        from: None,
    };
    let close = |chat: &str| Request::CloseChat {
        chat: chat.into(),
        from: None,
    };
    let notes = conn.chat(&open).await.id;
    let news = told(&mut conn, lead).await;
    let opened = format!(
        "[tam] The user opened chat {notes} (\"notes\") in the project, on the main checkout of api."
    );
    assert_eq!(news, opened);
    conn.chat(&close(&notes)).await;
    let news = told(&mut conn, lead).await;
    assert_eq!(
        news,
        format!("[tam] The user closed chat {notes} (\"notes\").")
    );
    let notes = conn.chat(&open).await.id;
    told(&mut conn, lead).await;
    world.run_on(&mut conn, &notes, "look", Some(lead)).await;
    conn.chat(&close(&notes)).await;
    let farewell = report(&mut events, lead).await;
    let text = format!("The user closed '{notes}', its work unfinished.");
    assert_eq!(farewell.text, text);
    assert_eq!(told(&mut conn, lead).await, "");

    // It reads the shells of the project, not the others; an agent of the
    // project, those of its own task alone.
    let mut open = async |on: ShellPlace, project: Option<&str>| {
        let request = Request::OpenShell {
            on,
            env: world.env.clone(),
            wrapper: vec![],
            project: project.map(str::to_string),
            from: None,
        };
        match conn.request(&request).await {
            Response::Shell { shell } => shell.id,
            other => panic!("{other:?}"),
        }
    };
    let elsewhere = world.root.join("home");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let shells = [
        open(ShellPlace::Member("form".into()), None).await,
        open(ShellPlace::Member("page".into()), None).await,
        open(ShellPlace::Dir(elsewhere.clone()), Some("checkout")).await,
        open(ShellPlace::Dir(elsewhere), None).await,
    ];
    for (reader, may) in [
        (lead, [true, true, true, false]),
        (form.id.as_str(), [true, false, false, false]),
    ] {
        for (id, may) in shells.iter().zip(may) {
            let read = Request::Scrollback {
                id: id.clone(),
                formatted: false,
                from: Some(reader.into()),
            };
            let read = conn.request(&read).await;
            let ok = matches!(read, Response::Scrollback { .. });
            assert_eq!(ok, may, "{reader} reads {id}: {read:?}");
        }
    }
}

/// `branch` of `repo`, made again from `main` with one commit that says
/// `what` (two alike would be the same one); the checkout is on `main` after.
fn commit_on(repo: &Path, branch: &str, what: &str) -> String {
    git(repo, &["checkout", "-q", "-B", branch, "main"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", what]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["rev-parse", branch])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_tasks_start_from_its_branch() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let web = world.repo("web");
    let form = new_task(&world, &mut conn, None, &api, "form").await;
    world.run(&mut conn, &form.id).await;
    let (main, goal) = (
        git(&api, &["rev-parse", "main"]),
        commit_on(&api, "goal", "one"),
    );
    assert_ne!(main, goal);
    let head = |dir: &Path| git(dir, &["rev-parse", "HEAD"]);
    told(&mut conn, lead).await;
    told(&mut conn, &form.id).await;

    // The one that supervises gives it one, and learns how to merge there; the
    // agents that run, where their work goes.
    let bad = change(&mut conn, ProjectChange::Branch(Some("a b".into())), None).await;
    assert!(matches!(bad, Response::Error { .. }), "{bad:?}");
    let set = ProjectChange::Branch(Some("goal".into()));
    match change(&mut conn, set, Some(lead)).await {
        Response::Project { project, .. } => assert_eq!(project.branch.as_deref(), Some("goal")),
        other => panic!("{other:?}"),
    }
    let news = told(&mut conn, lead).await;
    assert!(
        news.starts_with("[tam] The project's branch is goal"),
        "{news}"
    );
    assert!(news.contains("CI passed on its last commit"), "{news}");
    let news = told(&mut conn, &form.id).await;
    let start = "[tam] The project's branch is goal: this task's work goes there";
    assert!(news.starts_with(start), "{news}");

    // Whoever makes the task, and however it is in the project.
    let page = new_task(&world, &mut conn, None, &api, "page").await;
    assert_eq!(head(&page.dir), goal);
    let list = world.new_task(&mut conn, Some(lead), &api, "list").await;
    assert_eq!(head(&list.dir), goal);
    let deep = world
        .new_task(&mut conn, Some(&form.id), &api, "deep")
        .await;
    assert_eq!(head(&deep.dir), goal);
    let alone = world.new_task(&mut conn, None, &api, "alone").await;
    assert_eq!(head(&alone.dir), main);

    // Not where the repository has no such branch: said before anything is
    // made, also when the other repository of the task has it.
    let mut both = world.create(Some(lead), &api, "both", false);
    let of_web = world.create(None, &web, "both", false);
    if let (Request::CreateMembers { members, .. }, Request::CreateMembers { members: more, .. }) =
        (&mut both, of_web)
    {
        members.extend(more);
    }
    let join = world.create(None, &web, "page", true);
    for request in [&both, &join] {
        let why = conn.refused(request).await;
        let how = format!(
            "it has no branch 'goal', from which the tasks of project 'checkout' start. Make it \
             there (git -C {} branch --no-track goal main), or say where to start (-s REF)\n\
             Nothing was created.",
            web.display()
        );
        assert!(why.ends_with(&how), "{why}");
    }
    assert_eq!(git(&web, &["branch", "--list", "page", "both"]), "");
    assert_eq!(git(&api, &["branch", "--list", "both"]), "");
    assert_eq!(conn.get_task("page").await.members.len(), 1);

    // Unless told where to start, or on a branch that is there.
    let mut from_main = world.create(None, &web, "page", true);
    if let Request::CreateMembers { source, .. } = &mut from_main {
        *source = Some("main".into());
    }
    let page = conn.task(&from_main).await;
    assert_eq!(
        head(&page.members[1].dir),
        git(&web, &["rev-parse", "main"])
    );
    let old = commit_on(&web, "old", "old");
    let on_old = world.new_task(&mut conn, Some(lead), &web, "old").await;
    assert_eq!(head(&on_old.dir), old);

    // Its own branch starts from the default one, with a worktree to merge in,
    // whose agent has nowhere else to bring its work.
    let trunk = world.new_task(&mut conn, Some(lead), &web, "goal").await;
    assert_eq!(head(&trunk.dir), git(&web, &["rev-parse", "main"]));
    world.run(&mut conn, &trunk.id).await;
    let start = json!({ "source": "compact" });
    let note = conn.hook(&trunk.id, "SessionStart", start.clone()).await;
    assert!(!note.unwrap().contains("The project's branch"));
    let note = conn.hook(&form.id, "SessionStart", start).await.unwrap();
    assert!(note.contains("The project's branch is goal:"), "{note}");
    git(
        &trunk.dir,
        &["commit", "-q", "--allow-empty", "-m", "merged"],
    );
    let next = world.new_task(&mut conn, Some(lead), &web, "next").await;
    assert_eq!(head(&next.dir), head(&trunk.dir));

    change(&mut conn, ProjectChange::Branch(None), None).await;
    let news = told(&mut conn, lead).await;
    let end = "[tam] Each task ends with a pull request of its own";
    assert!(news.contains(end), "{news}");
    let news = told(&mut conn, &form.id).await;
    assert!(news.contains("goes to the default branch"), "{news}");
    assert_eq!(told(&mut conn, &trunk.id).await, news);
    let last = world.new_task(&mut conn, Some(lead), &api, "last").await;
    assert_eq!(head(&last.dir), main);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_branch_is_the_one_of_the_remote_when_that_is_ahead() {
    let world = world().await;
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let origin = world.root.join("origin.git");
    git(&world.root, &["init", "-q", "--bare", "origin.git"]);
    git(&api, &["remote", "add", "origin", origin.to_str().unwrap()]);
    let goal = commit_on(&api, "goal", "merged there");
    git(&api, &["push", "-q", "origin", "main", "goal"]);
    change(&mut conn, ProjectChange::Branch(Some("goal".into())), None).await;
    let mut start = async |name: &str| match conn
        .request(&world.create(Some(lead), &api, name, false))
        .await
    {
        Response::Task { task, notes, .. } => {
            let dir = &task.members[0].dir;
            (git(dir, &["rev-parse", "HEAD"]), notes)
        }
        other => panic!("{other:?}"),
    };

    // Merged through the forge: the local branch is behind, or not there.
    git(&api, &["branch", "-q", "-f", "goal", "main"]);
    assert_eq!(start("one").await, (goal.clone(), vec![]));
    git(&api, &["branch", "-q", "-D", "goal"]);
    assert_eq!(start("two").await, (goal, vec![]));

    // Both have commits of their own: the local one, which is said.
    let local = commit_on(&api, "goal", "merged here");
    let said = "api: 'three' starts from the local 'goal' (1 commit not on origin/goal), without \
                1 commit of origin/goal";
    assert_eq!(start("three").await, (local, vec![said.to_string()]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_agents_do_what_the_user_lets_them() {
    let world = world().await;
    writes_its_settings(&world);
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let form = new_task(&world, &mut conn, Some(lead), &api, "fix/form").await;
    world.run(&mut conn, &form.id).await;
    let rules = |rules: &[&str], supervisor: bool, off: bool| ProjectChange::Rules {
        rules: rules.iter().map(|r| r.to_string()).collect(),
        supervisor,
        off,
    };
    let start = json!({ "source": "compact" });
    let note = conn.hook(lead, "SessionStart", start.clone()).await;
    assert!(note.unwrap().contains("only the user allows"));

    assert_eq!(settings(&world, &form.id).await.get("allow"), None);
    let push = "Bash(git push origin {branch})";
    for from in [lead, &form.id] {
        let refused = change(&mut conn, rules(&[push], false, false), Some(from)).await;
        let Response::Error { message } = &refused else {
            panic!("{refused:?}");
        };
        assert!(message.contains("only the user"), "{message}");
    }
    for (bad, why) in [
        (
            rules(&["git push"], false, false),
            "is not a permission rule",
        ),
        (rules(&[push], true, false), "has no branch of its own"),
        (rules(&[push], false, true), "is not one of its rules"),
    ] {
        let refused = change(&mut conn, bad, None).await;
        let Response::Error { message } = &refused else {
            panic!("{refused:?}");
        };
        assert!(message.contains(why), "{message}");
    }
    match conn.request(&Request::ListProjects).await {
        Response::Projects { projects } => assert!(projects[0].rules.is_empty()),
        other => panic!("{other:?}"),
    }

    // The user does: both lists, each agent's from its next start.
    told(&mut conn, lead).await;
    change(&mut conn, rules(&[push, "WebSearch"], false, false), None).await;
    change(
        &mut conn,
        rules(&["Bash(gh pr merge *)"], true, false),
        None,
    )
    .await;
    let news = told(&mut conn, lead).await;
    let now = "Those of its tasks: Bash(git push origin {branch}), WebSearch. You: Bash(gh pr \
               merge *). An agent gets it when it starts";
    assert!(news.contains(now), "{news}");
    // Neither has them yet: its note does not say so.
    let note = conn.hook(&form.id, "SessionStart", start.clone()).await;
    assert!(!note.unwrap().contains("without asking them"));
    let note = conn
        .hook(lead, "SessionStart", start.clone())
        .await
        .unwrap();
    assert!(note.contains("without asking: Bash(git push origin {branch}), WebSearch."));
    assert!(!note.contains("Bash(gh pr merge *)"), "{note}");

    let again = async |conn: &mut Conn, id: &str| {
        if world.root.join("settings").join(id).exists() {
            stop(conn, id, None).await;
            std::fs::remove_file(world.root.join("settings").join(id)).unwrap();
        }
        world.run(conn, id).await;
        settings(&world, id).await["allow"].clone()
    };
    let allowed = again(&mut conn, &form.id).await;
    assert_eq!(
        allowed,
        json!(["Bash(git push origin fix/form)", "WebSearch"])
    );
    let note = conn.hook(&form.id, "SessionStart", start.clone()).await;
    let says = "typed as it is here: Bash(git push origin fix/form), WebSearch.";
    assert!(note.unwrap().contains(says));
    let file = format!("Edit(/{}/**)", project.file.parent().unwrap().display());
    let allowed = again(&mut conn, lead).await;
    assert_eq!(allowed, json!([file, "Bash(gh pr merge *)"]));
    let note = conn.hook(lead, "SessionStart", start).await.unwrap();
    assert!(note.contains("And you: Bash(gh pr merge *)."), "{note}");

    // Those of the project's tasks alone, however they came in it.
    let notes = world.chat_without_agent(&mut conn, &api, "notes").await.id;
    let page = world.new_task(&mut conn, None, &api, "page").await;
    assert_eq!(again(&mut conn, &page.id).await, Value::Null);
    place(&mut conn, Some("checkout"), &notes, None).await;
    place(&mut conn, Some("checkout"), "page", None).await;
    assert_eq!(again(&mut conn, &notes).await, Value::Null);
    let allowed = again(&mut conn, &page.id).await;
    assert_eq!(allowed, json!(["Bash(git push origin page)", "WebSearch"]));

    change(&mut conn, rules(&["WebSearch"], false, true), None).await;
    let allowed = again(&mut conn, &page.id).await;
    assert_eq!(allowed, json!(["Bash(git push origin page)"]));

    // Not to push the default branch by another name.
    git(&api, &["checkout", "-q", "-b", "elsewhere"]);
    for trunk in ["main", "+main", "heads/main"] {
        let trunk = world.new_task(&mut conn, Some(lead), &api, trunk).await;
        assert_eq!(again(&mut conn, &trunk.id).await, Value::Null);
    }
}

/// What the agent of `id`, started now, may do without asking.
async fn allowed(world: &World, conn: &mut Conn, id: &str) -> Value {
    world.run(conn, id).await;
    settings(world, id).await["allow"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn its_agents_push_only_the_branches_tam_made_for_them() {
    let world = world().await;
    writes_its_settings(&world);
    let mut conn = world.conn().await;
    let (api, project) = supervised(&world, &mut conn).await;
    let lead = project.supervisor.as_str();
    let push = "Bash(git push origin {branch})";
    let rules = ProjectChange::Rules {
        rules: vec![push.into(), "WebSearch".into()],
        supervisor: false,
        off: false,
    };
    change(&mut conn, rules, None).await;
    let on = |branch: &str| json!([push.replace("{branch}", branch), "WebSearch"]);
    let without = json!(["WebSearch"]);

    // One made again on the branch the first left.
    for given in [on("form"), without.clone()] {
        let form = world.new_task(&mut conn, Some(lead), &api, "form").await;
        assert_eq!(allowed(&world, &mut conn, &form.id).await, given);
        let dropped = conn.request(&drop_task("form", false, None)).await;
        assert!(matches!(dropped, Response::Dropped { .. }), "{dropped:?}");
    }

    // Branches that were there: on origin alone, though tam makes the local
    // one, then here.
    let origin = world.root.join("origin.git");
    git(&world.root, &["init", "-q", "--bare", "origin.git"]);
    git(&api, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&api, &["push", "-q", "origin", "main", "main:v1"]);
    git(&api, &["branch", "v2"]);
    assert_eq!(git(&api, &["branch", "--list", "v1"]), "");
    for branch in ["v1", "v2"] {
        let task = world.new_task(&mut conn, Some(lead), &api, branch).await;
        let rules = allowed(&world, &mut conn, &task.id).await;
        assert_eq!(rules, without, "{branch}");
        let start = json!({ "source": "compact" });
        let note = conn.hook(&task.id, "SessionStart", start).await.unwrap();
        assert!(note.contains("typed as it is here: WebSearch."), "{note}");
    }

    // An agent goes to the other worktrees of its task, where the command it is
    // allowed would push the branch of that repository.
    let web = world.repo("web");
    let both = world.new_task(&mut conn, Some(lead), &api, "both").await;
    for (name, given) in [("v2", &without), ("both", &on("both"))] {
        let joins = world.create(Some(lead), &web, name, true);
        let joined = conn.task(&joins).await.members[1].id.clone();
        let rules = allowed(&world, &mut conn, &joined).await;
        assert_eq!(&rules, given, "{name}");
    }
    assert_eq!(allowed(&world, &mut conn, &both.id).await, on("both"));

    // A worktree tam did not make.
    let adopted = |repo: &Path, branch: &str, join: Option<&str>| {
        let dir = world.root.join("w").join(branch);
        let add = ["worktree", "add", "-q", "-b", branch, dir.to_str().unwrap()];
        git(repo, &add);
        Request::AdoptWorktree {
            dir,
            name: None,
            join: join.map(String::from),
            from: Some(lead.into()),
        }
    };
    let mine = conn.task(&adopted(&api, "mine", None)).await;
    let mine = mine.members[0].id.clone();
    assert_eq!(allowed(&world, &mut conn, &mine).await, without);

    // The other worktree may be on another branch: what counts is whether its
    // repository, if it is another one, has one of that name, here or on a
    // remote.
    let linked = world.root.join("linked");
    std::os::unix::fs::symlink(&api, &linked).unwrap();
    git(&web, &["branch", "in-web"]);
    let there = "refs/remotes/origin/on-origin";
    git(&web, &["update-ref", there, "HEAD"]);
    for (repo, name, given) in [
        (&web, "in-web", &without),
        (&web, "on-origin", &without),
        (&api, "in-api", &on("in-api")),
    ] {
        let task = world.new_task(&mut conn, Some(lead), &linked, name).await;
        let beside = format!("beside-{name}");
        conn.task(&adopted(repo, &beside, Some(name))).await;
        let rules = allowed(&world, &mut conn, &task.id).await;
        assert_eq!(&rules, given, "{name}");
    }

    // One that joins while an agent with the rule runs: tam lets it read there
    // unless the rule would hold for a branch that was there.
    git(&web, &["branch", "late"]);
    for (name, reads) in [("late", false), ("later", true)] {
        let runs = world.new_task(&mut conn, Some(lead), &api, name).await;
        assert_eq!(allowed(&world, &mut conn, &runs.id).await, on(name));
        let joins = world.create(Some(lead), &web, name, true);
        let there = conn.task(&joins).await.members[1].dir.join("a.rs");
        let asked = conn.request(&asked_by(&runs.id, asks("Read", there))).await;
        let given = matches!(asked, Response::HookOutput { .. });
        assert_eq!(given, reads, "{name}: {asked:?}");
    }

    // One tam made that is the default branch by now.
    git(&web, &["branch", "-m", "main", "master"]);
    let trunk = world.new_task(&mut conn, Some(lead), &web, "main").await;
    assert_eq!(allowed(&world, &mut conn, &trunk.id).await, without);
}
