//! Projects (#116): making one, what becomes part of it, who may change it,
//! its snooze, closing it, and that it all holds after a restart.

mod common;

use std::path::Path;

use common::{a_look_later, git, now, Conn, World};
use tam_proto::{
    ChatInfo, Event, Placed, ProjectChange, ProjectInfo, Request, Response, ShellInfo, ShellPlace,
    Supervisor, TaskInfo,
};

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

fn create(name: &str, supervisor: Supervisor, from: Option<&str>) -> Request {
    Request::CreateProject {
        name: name.into(),
        supervisor,
        from: from.map(str::to_string),
    }
}

fn new_chat(repo: &Path) -> Supervisor {
    Supervisor::New {
        dir: repo.into(),
        provider: None,
    }
}

fn place(project: Option<&str>, entries: &[&str], from: Option<&str>) -> Request {
    Request::PlaceInProject {
        project: project.map(str::to_string),
        entries: entries.iter().map(|e| e.to_string()).collect(),
        from: from.map(str::to_string),
    }
}

fn change(project: &str, change: ProjectChange, from: Option<&str>) -> Request {
    Request::ChangeProject {
        project: project.into(),
        changes: vec![change],
        from: from.map(str::to_string),
    }
}

fn close(project: &str, from: Option<&str>) -> Request {
    Request::CloseProject {
        project: project.into(),
        from: from.map(str::to_string),
    }
}

async fn project(conn: &mut Conn, request: &Request) -> ProjectInfo {
    match conn.request(request).await {
        Response::Project { project, .. } => *project,
        other => panic!("expected Project for {request:?}, got {other:?}"),
    }
}

async fn placed(conn: &mut Conn, request: &Request) -> Vec<Placed> {
    match conn.request(request).await {
        Response::Placed { moved, .. } => moved,
        other => panic!("expected Placed for {request:?}, got {other:?}"),
    }
}

async fn projects(conn: &mut Conn) -> Vec<ProjectInfo> {
    match conn.request(&Request::ListProjects).await {
        Response::Projects { projects } => projects,
        other => panic!("expected Projects, got {other:?}"),
    }
}

/// Every task, chat and shell: its name or label, and its project's id. An
/// unnamed chat is `lead`.
async fn listed(conn: &mut Conn) -> Vec<(String, Option<String>)> {
    let mut all: Vec<(String, Option<String>)> = Vec::new();
    if let Response::Tasks { tasks } = conn.request(&Request::ListTasks).await {
        all.extend(tasks.into_iter().map(|t: TaskInfo| (t.name, t.project)));
    }
    if let Response::Chats { chats } = conn.request(&Request::ListChats).await {
        all.extend(
            chats
                .into_iter()
                .map(|c: ChatInfo| (c.name.unwrap_or("lead".into()), c.project)),
        );
    }
    for shell in shells(conn).await {
        all.push((shell.label(), shell.project));
    }
    all
}

async fn shells(conn: &mut Conn) -> Vec<ShellInfo> {
    match conn.request(&Request::ListShells).await {
        Response::Shells { shells } => shells,
        other => panic!("expected Shells, got {other:?}"),
    }
}

async fn shell(
    conn: &mut Conn,
    world: &World,
    on: ShellPlace,
    project: Option<&str>,
    from: Option<&str>,
) -> ShellInfo {
    let request = Request::OpenShell {
        on,
        env: world.env.clone(),
        wrapper: vec![],
        project: project.map(str::to_string),
        from: from.map(str::to_string),
    };
    match conn.request(&request).await {
        Response::Shell { shell } => *shell,
        other => panic!("expected Shell, got {other:?}"),
    }
}

fn snooze(target: &str) -> Request {
    Request::Snooze {
        target: target.into(),
        until: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_is_made_filled_and_closed() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let (api, web) = (world.repo("api"), world.repo("web"));
    let mut events = world.events().await;
    let made = project(&mut conn, &create("checkout", new_chat(&api), None)).await;
    let id = made.id.clone();
    let lead = made.supervisor.clone();
    // The project comes first: its chat is never seen out of it.
    let first = events.event(|e| match e {
        Event::ProjectCreated { project } => Some(project.id.clone()),
        Event::ChatCreated { .. } => Some("the chat".into()),
        _ => None,
    });
    assert_eq!(first.await, id);
    let created = events.event(|e| match e {
        Event::ChatCreated { chat } => Some(chat.clone()),
        _ => None,
    });
    let created = created.await;
    assert_eq!((&created.id, &created.project), (&lead, &some(&id)));
    // Nothing is left of one that cannot be made.
    let twice = create("checkout", new_chat(&web), None);
    let refused = conn.refused(&twice).await;
    assert_eq!(refused, "project 'checkout' already exists");
    let nowhere = create("more", new_chat(&world.root), None);
    assert!(conn
        .refused(&nowhere)
        .await
        .contains("not a git repository"));
    assert_eq!(listed(&mut conn).await, [("lead".into(), some(&id))]);

    // What its agents start is part of it: the supervisor's, and those of the
    // tasks it started. So is what the user makes in it.
    world.run(&mut conn, &lead).await;
    let form = world
        .new_task(&mut conn, Some(&lead), &api, "form")
        .await
        .id;
    world.run(&mut conn, &form).await;
    world.new_task(&mut conn, Some(&form), &web, "page").await;
    let mut asked = world.create(None, &web, "copy", false);
    if let Request::CreateMembers { project, .. } = &mut asked {
        *project = some("checkout");
    }
    conn.task(&asked).await;
    let mut joined = world.create(None, &api, "copy", true);
    if let Request::CreateMembers { project, .. } = &mut joined {
        *project = some("checkout");
    }
    let refused = conn.refused(&joined).await;
    assert!(refused.contains("is in its project already"), "{refused}");
    let notes = Request::CreateChat {
        dir: api.clone(),
        name: some("notes"),
        session: None,
        provider: None,
        project: None,
        from: some(&lead),
    };
    conn.chat(&notes).await;
    let checkout = || ShellPlace::Checkout(api.clone());
    let logs = shell(&mut conn, &world, checkout(), None, Some(&lead)).await;
    assert_eq!(logs.project.as_deref(), Some(&*id));
    // One in a worktree is where its task is: no project of its own.
    let on = ShellPlace::Member(form.clone());
    let inner = shell(&mut conn, &world, on, Some(&id), None).await;
    assert_eq!(inner.project, None);

    // Not in it: what the user makes elsewhere, until it is put in.
    world.new_task(&mut conn, None, &web, "alone").await;
    let free = shell(&mut conn, &world, checkout(), None, None).await;
    let unknown = place(Some("checkout"), &["alone", "nope"], None);
    assert!(conn.refused(&unknown).await.contains("'nope' not found"));
    assert_eq!(conn.get_task("alone").await.project, None);
    let in_worktree = conn
        .refused(&place(Some("checkout"), &[&inner.id], None))
        .await;
    assert!(
        in_worktree.contains("in the worktree of task 'form'"),
        "{in_worktree}"
    );
    let nested = conn
        .refused(&place(Some("checkout"), &["checkout"], None))
        .await;
    assert!(nested.contains("part of no other"), "{nested}");
    let entries = ["alone", "form", &free.id, "alone"];
    let moved = placed(&mut conn, &place(Some("checkout"), &entries, None)).await;
    let of = |label: &str, was: Option<&str>| Placed {
        label: label.into(),
        was: was.map(str::to_string),
    };
    assert_eq!(moved, [of("alone", None), of(&free.label(), None)]);
    events
        .task_updated("alone", |t| t.project.as_deref() == Some(&id))
        .await;
    let moved = placed(&mut conn, &place(None, &["alone"], None)).await;
    assert_eq!(moved, [of("alone", Some("checkout"))]);
    let inside = |label: &str| (label.to_string(), some(&id));
    let mut all = vec![
        ("alone".into(), None),
        inside("copy"),
        inside("form"),
        inside("page"),
        inside("lead"),
        inside("notes"),
        inside(&logs.label()),
        (inner.label(), None),
        inside(&free.label()),
    ];
    assert_eq!(listed(&mut conn).await, all);

    // Another name, then a restart (the shells do not outlive the daemon).
    let name = ProjectChange::Name("shop".into());
    let renamed = project(&mut conn, &change("checkout", name, None)).await;
    assert_eq!((&renamed.id, &*renamed.name), (&id, "shop"));
    drop((conn, events));
    world.stop().await;
    world.start(|d| d).await;
    let mut conn = world.conn().await;
    let mut events = world.events().await;
    assert_eq!(projects(&mut conn).await, std::slice::from_ref(&renamed));
    all.truncate(6);
    assert_eq!(listed(&mut conn).await, all);

    // Closed: what was in it stays, on its own, its agents running.
    world.run(&mut conn, &form).await;
    let free = shell(&mut conn, &world, checkout(), Some(&id), None).await;
    assert_eq!(project(&mut conn, &close("shop", None)).await, renamed);
    let gone = events.event(|e| match e {
        Event::ProjectClosed { id } => Some(id.clone()),
        _ => None,
    });
    assert_eq!(gone.await, id);
    events.chat_updated(&lead, |c| c.project.is_none()).await;
    events.task_updated("form", |t| t.project.is_none()).await;
    let left = events.event(|e| match e {
        Event::ShellUpdated { shell } if shell.id == free.id => Some(shell.project.clone()),
        _ => None,
    });
    assert_eq!(left.await, None);
    assert_eq!(projects(&mut conn).await, []);
    let of_none = listed(&mut conn).await;
    assert_eq!(of_none.len(), 7);
    assert!(of_none.iter().all(|(_, project)| project.is_none()));
    conn.agent(&form).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_changes_only_the_project_it_supervises() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let api = world.repo("api");
    let lead = world.chat(&mut conn, &api, "lead").await.id;
    let other = world.chat(&mut conn, &api, "other").await.id;
    let task = world.new_task(&mut conn, None, &api, "form").await.id;
    world.run(&mut conn, &task).await;
    let by_lead = Some(lead.as_str());
    let chat = |id: &str| Supervisor::Chat(id.into());

    // A chat's agent makes a project of its own chat.
    for (supervisor, from, why) in [
        (chat(&other), by_lead, "of its own chat only"),
        (new_chat(&api), by_lead, "of its own chat only"),
        (chat(&task), Some(&*task), "not found"),
        (chat(&other), Some(&*task), "not a task's agent"),
        (chat(&other), Some("m-gone"), "no task member's nor chat's"),
    ] {
        let refused = conn.refused(&create("checkout", supervisor, from)).await;
        assert!(refused.contains(why), "{from:?}: {refused}");
    }
    let made = project(&mut conn, &create("checkout", chat("lead"), by_lead)).await;
    assert_eq!(made.supervisor, lead);

    // It puts what is in no project in its own, gives it another name.
    let entries = ["form", "other"];
    let moved = placed(&mut conn, &place(Some("checkout"), &entries, by_lead)).await;
    assert_eq!(moved.len(), 2);
    let name = |name: &str| ProjectChange::Name(name.into());
    let renamed = project(&mut conn, &change("checkout", name("shop"), by_lead)).await;
    assert_eq!(renamed.name, "shop");
    placed(&mut conn, &place(None, &["form"], by_lead)).await;
    let again = conn.refused(&place(None, &["form"], by_lead)).await;
    assert_eq!(again, "'form' is not part of project 'shop'");

    // The rest is the user's, and nothing is for the other agents. A merge
    // moves tasks too.
    let second = project(&mut conn, &create("search", new_chat(&api), None)).await;
    placed(&mut conn, &place(Some("search"), &["form"], None)).await;
    world.new_task(&mut conn, by_lead, &api, "mine").await;
    world.new_task(&mut conn, None, &api, "loose").await;
    let merge = |into: &str, from: &str, by: Option<&str>| Request::MergeTasks {
        into: into.into(),
        from: vec![from.into()],
        name: None,
        by: by.map(str::to_string),
    };
    let by_task = Some(task.as_str());
    let supervisor = || ProjectChange::Supervisor(other.clone());
    for (request, why) in [
        (close("shop", by_lead), "only the user closes a project"),
        (
            change("shop", supervisor(), by_lead),
            "only the user says who",
        ),
        (
            change("search", name("x"), by_lead),
            "only the user and the chat",
        ),
        (
            change("shop", name("x"), by_task),
            "only the user and the chat",
        ),
        (
            place(Some("shop"), &["form"], by_lead),
            "part of project 'search'",
        ),
        (
            place(Some("search"), &["other"], by_lead),
            "you supervise project 'shop'",
        ),
        (
            place(Some("search"), &["form"], by_task),
            "only the user, and the chat",
        ),
        (
            merge("form", "mine", by_lead),
            "you supervise project 'shop'",
        ),
        (
            merge("mine", "form", by_lead),
            "'form' is part of project 'search': only the user",
        ),
        (
            merge("loose", "form", by_task),
            "only the user, and the chat",
        ),
        (close("shop", Some("m-gone")), "no task member's nor chat's"),
        (
            create("more", chat(&other), Some(&other)),
            "part of project 'shop' already",
        ),
    ] {
        let refused = conn.refused(&request).await;
        assert!(refused.contains(why), "{request:?}: {refused}");
    }
    let merged = conn.request(&merge("mine", "loose", by_lead)).await;
    assert!(matches!(merged, Response::Moved { .. }), "{merged:?}");
    let mine = conn.get_task("mine").await;
    assert_eq!((mine.members.len(), mine.project), (2, some(&made.id)));
    // Nor does an agent start something in another project than its own, or a
    // worktree in a task there.
    let mut elsewhere = world.create(by_lead, &api, "page", false);
    if let Request::CreateMembers { project, .. } = &mut elsewhere {
        *project = some(&second.id);
    }
    let web = world.repo("web");
    let by_hand = world.root.join("w").join("by-hand");
    let path = by_hand.to_str().unwrap();
    git(&web, &["worktree", "add", "-q", "-b", "manual", path]);
    let adopt = Request::AdoptWorktree {
        dir: by_hand,
        name: None,
        join: Some("form".into()),
        from: by_lead.map(str::to_string),
    };
    for request in [elsewhere, world.create(by_lead, &web, "form", true), adopt] {
        let refused = conn.refused(&request).await;
        let why = "only the user starts something in another one";
        assert!(refused.contains(why), "{request:?}: {refused}");
    }
    assert!(!world.root.join("w/api--page").exists());
    assert_eq!(conn.get_task("form").await.members.len(), 1);

    // The user hands over to a chat of the project, but not to one that
    // supervises another.
    let handed = project(&mut conn, &change("shop", supervisor(), None)).await;
    assert_eq!(handed.supervisor, other);
    assert_eq!(conn.get_chat(&lead).await.project, Some(handed.id.clone()));
    let refused = conn
        .refused(&change(
            "shop",
            ProjectChange::Supervisor(second.supervisor),
            None,
        ))
        .await;
    assert!(refused.contains("supervises project 'search' already"));
    let refused = conn.refused(&place(None, &[&other], None)).await;
    assert!(refused.contains("supervises project 'shop'"), "{refused}");

    // A chat that supervises stays open, its agent running.
    let shut = Request::CloseChat {
        chat: other.clone(),
        from: None,
    };
    let refused = conn.refused(&shut).await;
    assert!(refused.contains("supervises project 'shop'"), "{refused}");
    conn.agent(&other).await;
    project(&mut conn, &close("shop", None)).await;
    conn.chat(&shut).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_is_snoozed_as_a_whole() {
    let world =
        World::with(|d| d.close_chats_after(Some(std::time::Duration::from_secs(86400)))).await;
    let mut conn = world.conn().await;
    let api = world.repo("api");
    let made = project(&mut conn, &create("checkout", new_chat(&api), None)).await;
    let lead = made.supervisor.clone();
    let task = world
        .new_task(&mut conn, Some(&lead), &api, "form")
        .await
        .id;
    world.run(&mut conn, &task).await;
    let notes = world.chat_without_agent(&mut conn, &api, "notes").await.id;
    placed(&mut conn, &place(Some("checkout"), &[&notes], None)).await;
    let mut events = world.events().await;
    let woken = |e: &Event| match e {
        Event::ProjectUpdated { project } if project.snooze.is_none() => Some(()),
        _ => None,
    };

    // By its name, never by the chat that supervises it.
    let refused = conn.refused(&snooze(&lead)).await;
    assert!(refused.contains("it sleeps with it"), "{refused}");
    let prompt = serde_json::json!({ "prompt": "go" });
    conn.hook(&task, "UserPromptSubmit", prompt).await;
    let asleep = project(&mut conn, &snooze("checkout")).await;
    assert!(asleep.snooze.is_some());
    events.chat_updated(&notes, |c| c.closes_at.is_none()).await;
    // A turn that ends notifies of nothing, and it sleeps on; so it does when
    // one of its agents adds a task to it, or a worktree to a task.
    conn.ends_turn(&task, "done").await;
    let web = world.repo("web");
    world.new_task(&mut conn, Some(&lead), &api, "page").await;
    let join = world.create(Some(&lead), &web, "form", true);
    assert_eq!(conn.task(&join).await.members.len(), 2);
    a_look_later().await;
    assert_eq!(world.notified(&task), Vec::<String>::new());
    assert!(projects(&mut conn).await[0].snooze.is_some());

    // One of its agents asks: it is back, its chats with their whole time.
    conn.asks(&task, "which one?").await;
    events.event(woken).await;
    let closes = events.chat_updated(&notes, |c| c.closes_at.is_some()).await;
    assert!(closes.closes_at.unwrap() >= now() + 86000);
    assert_eq!(world.notifications(&task, 1).await, ["question"]);

    // A prompt the user types wakes it too, and so does `Wake`.
    for by_hand in [false, true] {
        project(&mut conn, &snooze(&made.id)).await;
        if by_hand {
            let wake = Request::Wake {
                target: "checkout".into(),
            };
            assert_eq!(project(&mut conn, &wake).await.snooze, None);
        } else {
            conn.turn(&task, "go on", "done").await;
        }
        events.event(woken).await;
    }
    // One of its tasks sleeps by itself: the project does not.
    conn.task(&snooze("form")).await;
    assert_eq!(projects(&mut conn).await[0].snooze, None);
}
