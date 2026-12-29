//! `tam project` and `--project` (#116): what they print and refuse, for the
//! user and for the agents that call them, and how `tam ps` shows a project
//! and what is in it. See `common`; the rules are the daemon's
//! `tests/projects.rs`.

mod common;

use common::{document, output, stderr, stdout, words, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_from_the_command_line() {
    let env = Env::start("").await;
    let api = env.repo("api");
    env.repo("web");
    assert_eq!(env.ok(&["project"]).await, "No projects.\n");

    // From the user: a chat is made with it, its agent started.
    let new = ["project", "new", "checkout", "-r", "api", "-p", "go", "-d"];
    let said = env.ok(&new).await;
    let (_, doc) = env.json(&["project", "show", "checkout", "--json"]).await;
    let (id, lead) = (
        doc["id"].as_str().unwrap().to_string(),
        doc["supervisor"].as_str().unwrap().to_string(),
    );
    assert_eq!(
        said,
        format!(
            "Created project 'checkout' ({id}), supervised by chat {lead} on ~/src/api. Attach \
             with: tam attach {lead}\n"
        )
    );
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(
        (&doc["open"], &doc["chats"]),
        (&json!(true), &json!([lead]))
    );
    assert_eq!(env.chat(&lead).await["project"], "checkout");
    assert_ne!(env.chat(&lead).await["agent"], Value::Null);
    // Refused before anything is made; undone when its agent cannot start.
    let (code, doc) = env
        .json(&["project", "new", "checkout", "-r", "web", "--json"])
        .await;
    assert_eq!(code, Some(1), "{doc}");
    env.config("[spawn]\nwrapper = [\"no-such-wrapper\"]\n");
    let out = env
        .run(&["project", "new", "search", "-r", "web", "-d"])
        .await;
    env.config("");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("No project was made"),
        "{}",
        stderr(&out)
    );
    let (_, doc) = env.json(&["ps", "--json"]).await;
    assert_eq!(doc["chats"].as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(doc["projects"].as_array().unwrap().len(), 1, "{doc}");

    // What its agents start joins it; so does what --project says.
    let mut by_lead = env.as_agent(&lead, &["new", "form", "-r", "api", "--no-start"]);
    by_lead.current_dir(&api);
    let out = output(by_lead).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let page = ["new", "page", "-r", "web", "--no-start", "--project"];
    env.ok(&[&page[..], &["checkout"]].concat()).await;
    let (_, notes) = env
        .json(&[
            "chat",
            "web",
            "-n",
            "notes",
            "--project",
            &id,
            "-d",
            "--json",
        ])
        .await;
    let notes = notes["chat"].as_str().unwrap().to_string();
    // A shell on a chat's checkout is where the chat is; one in a worktree,
    // where the task is.
    let mut shells = Vec::new();
    for target in ["notes", "form"] {
        let (code, doc) = env.json(&["shell", target, "-d", "--json"]).await;
        assert_eq!(code, Some(0), "{doc}");
        shells.push(doc["shell"].as_str().unwrap().to_string());
    }
    env.ok(&["new", "alone", "-r", "api", "--no-start"]).await;
    let out = env
        .run(&["shell", "alone", "--project", "checkout", "-d"])
        .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("is where that task is"),
        "{}",
        stderr(&out)
    );
    let nowhere = [
        "new",
        "lost",
        "-r",
        "api",
        "--no-start",
        "--project",
        "nope",
    ];
    let (code, doc) = env.json(&[&nowhere[..], &["--json"]].concat()).await;
    assert_eq!(code, Some(3), "{doc}");
    assert_eq!(doc["error"]["message"], "project 'nope' not found");

    // One row in `tam ps`, its content on demand, all of it in the JSON.
    let ps = env.ok(&["ps"]).await;
    let row = words(ps.lines().nth(1).unwrap());
    assert!(ps.starts_with("STATUS"), "{ps}");
    assert!(row.contains("checkout 2") && row.ends_with(&lead), "{ps}");
    assert!(ps.contains("alone"), "{ps}");
    for inside in ["form", "page", "notes", &shells[0]] {
        assert!(!ps.contains(inside), "{ps}");
    }
    let ps = env.ok(&["ps", "checkout"]).await;
    assert!(
        ps.starts_with(&format!(
            "Project 'checkout', supervised by chat {lead}\n\n"
        )),
        "{ps}"
    );
    for inside in ["form", "page", "notes", &shells[0], &shells[1]] {
        assert!(ps.contains(inside), "{ps}");
    }
    assert!(!ps.contains("alone"), "{ps}");
    let (_, all) = env.json(&["ps", "--json"]).await;
    let of = |doc: &Value, list: &str| -> Vec<Value> {
        let list = doc[list].as_array().unwrap().iter();
        list.map(|e| e["project"].clone()).collect()
    };
    assert_eq!(all["tasks"].as_array().unwrap().len(), 3);
    assert_eq!(env.task("alone").await["project"], Value::Null);
    assert_eq!(env.task("page").await["project"], "checkout");
    assert_eq!(of(&all, "shells"), ["checkout", "checkout"]);
    let project = &all["projects"][0];
    assert_eq!(project["tasks"], json!(["form", "page"]));
    assert_eq!(project["chats"], json!([lead, notes]));
    assert_eq!(project["shells"], json!([shells[0]]));
    let (_, only) = env.json(&["ps", "checkout", "--json"]).await;
    assert_eq!(of(&only, "tasks"), ["checkout", "checkout"]);
    assert_eq!(only["projects"], all["projects"]);

    let said = env
        .ok(&["project", "add", "checkout", "alone", "form"])
        .await;
    assert_eq!(said, "Added to project 'checkout': alone\n");
    let (_, doc) = env.json(&["project", "remove", "alone", "--json"]).await;
    let moved = json!([{ "label": "alone", "from": "checkout" }]);
    assert_eq!((&doc["project"], &doc["moved"]), (&Value::Null, &moved));
    for (args, code, why) in [
        (["add", "nope", "alone"], 3, "project 'nope' not found"),
        (
            ["add", "form", "alone"],
            3,
            "'form' is a task, not a project",
        ),
        (["add", "checkout", "nope"], 3, "not found"),
        (["add", "checkout", "checkout"], 3, "part of no other"),
        (
            ["add", "checkout", &shells[1]],
            1,
            "in the worktree of task 'form'",
        ),
        (
            ["remove", "form", &lead],
            1,
            "supervises project 'checkout'",
        ),
    ] {
        let args = [&["project"], &args[..], &["--json"]].concat();
        let (status, doc) = env.json(&args).await;
        let message = doc["error"]["message"].as_str().unwrap();
        assert_eq!(status, Some(code), "{args:?}: {message}");
        assert!(message.contains(why), "{args:?}: {message}");
    }

    // `tam msg` takes its name for the chat that supervises it. The commands
    // on tasks or on chats alone refuse it: they say that it is a project.
    let said = env.ok(&["msg", "checkout", "hello"]).await;
    assert!(said.contains(&lead), "{said}");
    for (args, why) in [
        (&["drop", "checkout"][..], "is a project, not a task"),
        (&["merge", "form", "checkout"], "is a project, not a task"),
        (&["close", "checkout", "-y"], "is a project, not a chat"),
        (&["rename", "checkout", "x"], "is a project, not a chat"),
    ] {
        let out = env.run(args).await;
        assert_eq!(out.status.code(), Some(3), "{args:?}: {}", stderr(&out));
        assert!(stderr(&out).contains(why), "{args:?}: {}", stderr(&out));
    }
    let out = env.run(&["close", &lead, "-y"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("supervises project"),
        "{}",
        stderr(&out)
    );

    let said = env.ok(&["snooze", "checkout"]).await;
    assert_eq!(
        said,
        "Snoozed project 'checkout' until something new happens (tam wake checkout).\n"
    );
    let ps = env.ok(&["ps"]).await;
    assert!(words(&ps).contains("checkout (project) no end"), "{ps}");
    let (_, doc) = env.json(&["wake", "checkout", "--json"]).await;
    assert_eq!(
        (&doc["project"], &doc["snooze"]),
        (&json!("checkout"), &Value::Null)
    );

    // `show` without a name is the agent's own project. An agent makes no
    // project while its chat is in one, and closes none.
    let shown = output(env.as_agent(&lead, &["project", "show"])).await;
    assert!(stdout(&shown).starts_with(&format!("checkout ({id}): ")));
    let out = output(env.as_agent(&notes, &["project", "new", "more"])).await;
    assert!(stderr(&out).contains("part of project 'checkout' already"));
    let out = output(env.as_agent(&lead, &["project", "close", "checkout"])).await;
    assert_eq!(out.status.code(), Some(1));
    // A chat's agent makes one of its own chat.
    env.ok(&["project", "remove", "notes"]).await;
    let out = output(env.as_agent(&notes, &["project", "new", "docs"])).await;
    assert!(
        stdout(&out).contains("supervised by this chat"),
        "{}",
        stderr(&out)
    );

    let (_, doc) = env
        .json(&["project", "set", "docs", "--name", "guide", "--json"])
        .await;
    assert_eq!(
        (&doc["name"], &doc["supervisor"]),
        (&json!("guide"), &json!(notes))
    );
    let said = env
        .ok(&["project", "set", "checkout", "--name", "shop"])
        .await;
    assert_eq!(said, "Project 'checkout' is now 'shop'.\n");
    let said = env.ok(&["project", "close", "shop"]).await;
    assert_eq!(
        said,
        "Closed project 'shop'. What was in it stays, on its own: 2 tasks, 1 chat, 1 shell.\n"
    );
    let listed = document(output(env.tam(&env.root, &["project", "--json"])).await).1;
    let names: Vec<&Value> = listed["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["name"])
        .collect();
    assert_eq!(names, ["guide"]);
    let ps = env.ok(&["ps"]).await;
    assert!(
        ps.contains("form") && ps.contains("page") && ps.contains(&lead),
        "{ps}"
    );
}
