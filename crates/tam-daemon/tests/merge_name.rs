//! A merge that gives the task another name (#122): what clients are told,
//! what follows the name (brief, directory, snooze, shells, sessions), what
//! the agents are told, and that it all holds after a restart.

mod common;

use common::World;
use serde_json::json;
use tam_proto::{Event, Request, Response, ShellPlace, TaskInfo};

fn merge(into: &str, from: &[&str], name: Option<&str>) -> Request {
    Request::MergeTasks {
        into: into.into(),
        from: from.iter().map(|t| t.to_string()).collect(),
        name: name.map(str::to_string),
        by: None,
    }
}

fn snooze(target: &str) -> Request {
    Request::Snooze {
        target: target.into(),
        until: None,
    }
}

async fn tasks(conn: &mut common::Conn) -> Vec<TaskInfo> {
    match conn.request(&Request::ListTasks).await {
        Response::Tasks { tasks } => tasks,
        other => panic!("expected Tasks, got {other:?}"),
    }
}

async fn brief(conn: &mut common::Conn, task: &str) -> tam_proto::TaskBrief {
    let request = Request::GetBrief { task: task.into() };
    match conn.request(&request).await {
        Response::Brief { brief, .. } => brief,
        other => panic!("expected Brief, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merged_task_takes_another_name() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    // On a real repository: a shell opens in its worktree.
    let api = world.repo("api");
    let api = world.new_task(&mut conn, None, &api, "back").await.id;
    world.run(&mut conn, &api).await;
    let back = tasks(&mut conn).await.remove(0);
    let front = world.task(&mut conn, "front", &["web"]).await;
    world.task(&mut conn, "other", &["docs"]).await;
    let web = front.members[0].id.clone();
    let dirs = world.root.join("tasks");
    let write = |path: &str, text: &str| std::fs::write(dirs.join(path), text).unwrap();
    let read = |path: &str| std::fs::read_to_string(dirs.join(path)).unwrap();
    write("back/scratch/notes", "from back");
    write("front/brief.md", "GET /items\n");
    conn.request(&Request::SetBrief {
        task: "back".into(),
        brief: Some("CS-1".into()),
    })
    .await;
    let shell = Request::OpenShell {
        on: ShellPlace::Member(api.clone()),
        env: world.env.clone(),
        wrapper: vec![],
        project: None,
        from: None,
    };
    let shell = match conn.request(&shell).await {
        Response::Shell { shell } => shell.id,
        other => panic!("expected Shell, got {other:?}"),
    };
    let mut events = world.events().await;

    // Another task's name: refused, nothing changed.
    let before = tasks(&mut conn).await;
    match conn
        .request(&merge("back", &["front"], Some("other")))
        .await
    {
        Response::Error { message } => assert_eq!(
            message,
            "cannot merge into 'back': task 'other' already exists"
        ),
        other => panic!("expected Error, got {other:?}"),
    }
    assert_eq!(tasks(&mut conn).await, before);
    assert_eq!(read("back/scratch/notes"), "from back");

    for task in ["back", "front"] {
        conn.request(&snooze(task)).await;
    }
    let reply = conn
        .request(&merge("back", &["front"], Some("items")))
        .await;
    let Response::Moved {
        tasks: now,
        moved,
        previous,
        notified,
    } = reply
    else {
        panic!("expected Moved, got {reply:?}");
    };
    assert_eq!((now.len(), now[0].name.as_str()), (1, "items"));
    assert_eq!(now[0].created_at, back.created_at);
    assert!(now[0].snooze.is_some());
    assert_eq!(moved, std::slice::from_ref(&web));
    assert_eq!((&*previous[&api], &*previous[&web]), ("back", "front"));
    assert_eq!(notified, [api.clone(), web.clone()]);

    // Clients: the task, then both agents in it, then both names gone.
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let told = events.event(|e| match e {
            Event::TaskDropped { name } => Some(format!("-{name}")),
            Event::TaskCreated { task } => Some(format!("+{}", task.name)),
            Event::AgentUpdated { id, info } if info.task.as_deref() == Some("items") => {
                Some(id.clone())
            }
            _ => None,
        });
        seen.push(told.await);
    }
    seen[1..3].sort();
    let mut agents = [api.clone(), web.clone()];
    agents.sort();
    assert_eq!(seen[0], "+items");
    assert_eq!(seen[1..3], agents);
    assert_eq!(seen[3..], ["-back", "-front"]);

    // The brief and the directories.
    assert_eq!(
        brief(&mut conn, "items").await.reference.as_deref(),
        Some("CS-1")
    );
    assert_eq!(read("items/scratch/notes"), "from back");
    assert_eq!(read("items/scratch/from-front/brief.md"), "GET /items\n");
    assert!(!dirs.join("back").exists() && !dirs.join("front").exists());

    // What the agents are told.
    let tool = json!({"tool_name": "Read"});
    let note = conn.hook(&api, "PostToolUse", tool.clone()).await.unwrap();
    assert!(
        note.starts_with(
            "[tam] Task front was merged into this task, which is now named items (back until \
             now): this member, back until now, is now items/api."
        ),
        "{note}"
    );
    let scratch = dirs.join("items/scratch");
    assert!(note.contains(&scratch.display().to_string()), "{note}");
    let note = conn.hook(&web, "PostToolUse", tool).await.unwrap();
    assert!(
        note.starts_with("[tam] Tasks front and back were merged into one, items: this member"),
        "{note}"
    );
    let kept = scratch.join("from-front").display().to_string();
    assert!(note.contains(&kept), "{note}");

    // The old names lead nowhere; the member's shell is still its own.
    for name in ["back", "front", "back/api"] {
        let request = Request::ResolveMember {
            target: Some(name.into()),
            dir: None,
            from: None,
        };
        let resp = conn.request(&request).await;
        assert!(matches!(resp, Response::Error { .. }), "{name}: {resp:?}");
    }
    match conn.request(&Request::ListShells).await {
        Response::Shells { shells } => {
            assert_eq!(
                (shells[0].id.clone(), shells[0].member.clone()),
                (shell, Some(api))
            )
        }
        other => panic!("expected Shells, got {other:?}"),
    }

    // The same after a restart: the ledger names it as it is.
    let before = tasks(&mut conn).await;
    drop((conn, events));
    world.stop().await;
    world.start(|daemon| daemon).await;
    let mut conn = world.conn().await;
    let after = tasks(&mut conn).await;
    let names = |tasks: &[TaskInfo]| -> Vec<(String, Vec<String>, bool)> {
        let of = |t: &TaskInfo| {
            let members = t.members.iter().map(|m| m.id.clone()).collect();
            (t.name.clone(), members, t.snooze.is_some())
        };
        tasks.iter().map(of).collect()
    };
    assert_eq!(names(&after), names(&before));
    assert_eq!(names(&after)[0].0, "items");
    assert!(world.lines("task_renamed").is_empty());
    assert_eq!(
        brief(&mut conn, "items").await.reference.as_deref(),
        Some("CS-1")
    );
    assert_eq!(read("items/scratch/notes"), "from back");

    // The name of the task merged into it; a task made under a name that is
    // free again has nothing of the old one.
    let resp = conn
        .request(&merge("items", &["other"], Some("other")))
        .await;
    assert!(matches!(resp, Response::Moved { .. }), "{resp:?}");
    assert_eq!(names(&tasks(&mut conn).await)[0].0, "other");
    assert_eq!(read("other/scratch/from-front/brief.md"), "GET /items\n");
    assert!(!dirs.join("other/scratch/from-other").exists());
    world.task(&mut conn, "back", &["again"]).await;
    let new = brief(&mut conn, "back").await;
    assert!(!new.scratch().join("notes").exists());
    assert!(!dirs.join(".dropped").exists());
}
