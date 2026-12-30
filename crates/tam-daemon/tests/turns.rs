//! The turns kept for `tam diff --turn` (#114), through a daemon: which
//! prompts start one, what each compares with, how long they stay. See
//! `common`; the snapshots themselves are tested in `tam_worktree::snapshot`.

mod common;

use std::path::Path;

use common::{git, Conn, World};
use serde_json::json;
use tam_proto::{MemberInfo, Request, Response, Turn};
use tam_worktree::snapshot::{self, Limits, Snapshot};

async fn turns(conn: &mut Conn, member: &str) -> Vec<Turn> {
    turns_and_off(conn, member).await.0
}

async fn turns_and_off(conn: &mut Conn, member: &str) -> (Vec<Turn>, Option<String>) {
    let request = Request::ListTurns {
        member: member.into(),
    };
    match conn.request(&request).await {
        Response::Turns { turns, off } => (turns, off),
        other => panic!("expected Turns, got {other:?}"),
    }
}

fn snapshot(turn: &Turn) -> Snapshot {
    Snapshot {
        tree: turn
            .tree
            .clone()
            .unwrap_or_else(|| panic!("no snapshot: {turn:?}")),
        store: turn.store.clone(),
    }
}

/// The files changed from one snapshot to another, as `git diff
/// --name-status` says.
fn changed(dir: &Path, from: &Snapshot, to: &Snapshot) -> Vec<String> {
    let out = snapshot::diff(dir, from, to)
        .arg("--name-status")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    out.lines().map(|l| l.replace('\t', " ")).collect()
}

/// The files changed from a turn's snapshot to now.
fn changed_since(member: &MemberInfo, turn: &Turn) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let now = snapshot::take(&member.dir, tmp.path(), &Limits::default()).unwrap();
    changed(&member.dir, &snapshot(turn), &now)
}

fn write(member: &MemberInfo, file: &str, text: &str) {
    std::fs::write(member.dir.join(file), text).unwrap();
}

fn drop_task(name: &str, force: bool, delete_branch: bool) -> Request {
    Request::DropTask {
        name: name.into(),
        force,
        delete_branch,
        from: None,
    }
}

/// How many turns' directories there are for each member.
fn on_disk(world: &World) -> Vec<(String, usize)> {
    let Ok(members) = std::fs::read_dir(world.root.join("turns")) else {
        return Vec::new();
    };
    let count = |dir: &Path| std::fs::read_dir(dir).unwrap().count();
    let mut found: Vec<_> = members
        .map(|m| m.unwrap())
        .map(|m| (m.file_name().into_string().unwrap(), count(&m.path())))
        .collect();
    found.sort();
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_goes_from_a_prompt_to_the_next_one() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let repo = world.repo("api");
    let fix = world.new_task(&mut conn, None, &repo, "fix").await;
    assert_eq!(turns(&mut conn, &fix.id).await, []);

    // What was there before its first prompt is not the agent's.
    write(&fix, "mine", "mine\n");
    world.run_on(&mut conn, &fix.id, "go", None).await;
    write(&fix, "first", "1\n");
    // What the user adds as it works belongs to the turn that runs.
    conn.hook(
        &fix.id,
        "UserPromptSubmit",
        json!({ "prompt": "tests too" }),
    )
    .await;
    write(&fix, "tests", "1\n");
    let kept = turns(&mut conn, &fix.id).await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!((kept[0].number, &kept[0].note), (1, &None));
    assert!(common::now() - kept[0].at < 60, "{kept:?}");
    assert_eq!(changed_since(&fix, &kept[0]), ["A first", "A tests"]);

    // Its own work coming back to it is no new turn either: a background task
    // that ended, then a wake-up it scheduled.
    let cron =
        json!({ "id": "c1", "schedule": "* * * * *", "recurring": true, "prompt": "look again" });
    let stop = json!({ "last_assistant_message": "Started.", "background_tasks": [], "session_crons": [cron] });
    conn.hook(&fix.id, "Stop", stop.clone()).await;
    for prompt in ["<task-notification>\nit ended", "look again"] {
        conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": prompt }))
            .await;
        write(&fix, "later", prompt);
        conn.hook(&fix.id, "Stop", stop.clone()).await;
    }
    assert_eq!(turns(&mut conn, &fix.id).await.len(), 1);

    // Another prompt is another turn; committed or not, a change is one.
    git(&fix.dir, &["add", "first"]);
    git(&fix.dir, &["commit", "-q", "-m", "first"]);
    conn.hook(
        &fix.id,
        "UserPromptSubmit",
        json!({ "prompt": "now fix it" }),
    )
    .await;
    write(&fix, "first", "2\n");
    write(&fix, "mine", "yours\n");
    git(&fix.dir, &["commit", "-q", "-a", "-m", "fixed"]);
    let kept = turns(&mut conn, &fix.id).await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    let first = changed(&fix.dir, &snapshot(&kept[0]), &snapshot(&kept[1]));
    assert_eq!(first, ["A first", "A later", "A tests"]);
    assert_eq!(changed_since(&fix, &kept[1]), ["M first", "M mine"]);

    // A turn that failed is over too; a message starts one as a prompt does.
    conn.hook(&fix.id, "StopFailure", json!({ "error": "overloaded" }))
        .await;
    let mut inbox = world.waits_for_messages(&fix.id).await;
    conn.sends(None, "fix", "go on").await;
    let prompt = inbox.inbox().await;
    conn.hook(&fix.id, "UserPromptSubmit", json!({ "prompt": prompt }))
        .await;
    let kept = turns(&mut conn, &fix.id).await;
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert_eq!(changed_since(&fix, &kept[2]), Vec::<String>::new());

    let logged = world.logged("turn.snapshot");
    assert_eq!(logged.len(), 3, "{logged:?}");
    assert_eq!(
        (&logged[2]["turn"], &logged[2]["id"]),
        (&json!(3), &json!(fix.id))
    );
}

/// The snapshots leave nothing in the repository: a drop still refuses to
/// lose the commits only the branch holds. A drop of the member, or of its
/// task, removes the snapshots.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn they_hold_nothing_back_and_go_with_the_member() {
    let world = World::new().await;
    let mut conn = world.conn().await;
    let (api, web) = (world.repo("api"), world.repo("web"));
    let fix = world.new_task(&mut conn, None, &api, "fix").await;
    let task = conn.task(&world.create(None, &web, "fix", true)).await;
    let (id, other) = (fix.id.as_str(), task.members[1].id.as_str());
    write(&fix, "work", "1\n");
    git(&fix.dir, &["add", "work"]);
    git(&fix.dir, &["commit", "-q", "-m", "only here"]);

    let in_repo = || {
        let objects = git(&api, &["count-objects", "-v"]);
        (git(&api, &["for-each-ref"]), objects)
    };
    let before = in_repo();
    for member in [id, other] {
        world.run_on(&mut conn, member, "go", None).await;
        conn.ends_turn(member, "Done.").await;
    }
    assert!(turns(&mut conn, id).await[0].tree.is_some());
    assert_eq!(in_repo(), before);
    let mut both = vec![(id.to_string(), 1), (other.to_string(), 1)];
    both.sort();
    assert_eq!(on_disk(&world), both);

    match conn.request(&drop_task("fix", false, true)).await {
        Response::DropRefused { worktrees } => {
            assert_eq!(worktrees.len(), 1, "{worktrees:?}");
            assert!(worktrees[0].unmerged[0].ends_with("only here"));
        }
        other => panic!("expected DropRefused, got {other:?}"),
    }
    assert_eq!(on_disk(&world), both);
    let resp = conn.request(&drop_task(other, false, true)).await;
    assert!(matches!(resp, Response::Dropped { .. }), "{resp:?}");
    assert_eq!(on_disk(&world), [(id.to_string(), 1)]);
    let refused = conn
        .refused(&Request::ListTurns {
            member: other.into(),
        })
        .await;
    assert_eq!(refused, format!("no task member '{other}'"));

    // Whatever task it is in: they are the member's.
    let another = world.new_task(&mut conn, None, &web, "more").await;
    let merge = Request::MergeTasks {
        into: "more".into(),
        from: vec!["fix".into()],
        name: None,
        by: None,
    };
    let resp = conn.request(&merge).await;
    assert!(matches!(resp, Response::Moved { .. }), "{resp:?}");
    assert_eq!(turns(&mut conn, id).await.len(), 1);
    assert_eq!(turns(&mut conn, &another.id).await, []);
    let resp = conn.request(&drop_task("more", true, true)).await;
    assert!(matches!(resp, Response::Dropped { .. }), "{resp:?}");
    assert_eq!(on_disk(&world), []);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_ones_are_kept_across_daemons() {
    let world = World::with(|daemon| daemon.keep_turns(2)).await;
    let mut conn = world.conn().await;
    let repo = world.repo("api");
    let fix = world.new_task(&mut conn, None, &repo, "fix").await;
    let numbers = |turns: Vec<Turn>| turns.iter().map(|t| t.number).collect::<Vec<_>>();
    world.run(&mut conn, &fix.id).await;
    for n in ["1", "2", "3"] {
        conn.turn(&fix.id, "go", "Done.").await;
        write(&fix, n, n);
    }
    assert_eq!(numbers(turns(&mut conn, &fix.id).await), [2, 3]);
    // A turn in a directory that is no worktree has no snapshot, and says why.
    let plain = world.task(&mut conn, "plain", &["web"]).await.members;
    conn.turn(&plain[0].id, "go", "Done.").await;
    let kept = turns(&mut conn, &plain[0].id).await;
    assert_eq!((kept.len(), &kept[0].tree), (1, &None));
    let note = kept[0].note.clone().unwrap();
    assert!(note.contains("not a git repository"), "{note}");
    // A chat has none: its checkout is not its own.
    let chat = world.chat(&mut conn, &repo, "ask").await;
    conn.turn(&chat.id, "go", "Done.").await;
    let refused = conn.refused(&Request::ListTurns { member: chat.id }).await;
    assert!(refused.starts_with("no task member"), "{refused}");
    assert_eq!(on_disk(&world).len(), 2);

    drop(conn);
    world.stop().await;
    std::fs::create_dir(world.root.join("turns").join("m-00000000")).unwrap();
    world.start(|daemon| daemon.keep_turns(2)).await;
    let mut conn = world.conn().await;
    assert_eq!(on_disk(&world).len(), 2);
    world.run_on(&mut conn, &fix.id, "go on", None).await;
    let kept = turns(&mut conn, &fix.id).await;
    let since = changed(&fix.dir, &snapshot(&kept[0]), &snapshot(&kept[1]));
    assert_eq!(since, ["A 3"]);
    assert_eq!(numbers(kept), [3, 4]);

    // None any more: those there are stay until the member is dropped.
    drop(conn);
    world.stop().await;
    world.start(|daemon| daemon.keep_turns(0)).await;
    let mut conn = world.conn().await;
    world.run_on(&mut conn, &fix.id, "go on", None).await;
    let (kept, off) = turns_and_off(&mut conn, &fix.id).await;
    assert_eq!(numbers(kept), [3, 4]);
    assert_eq!(off.unwrap(), "[turns] keep is off in the config");
}
