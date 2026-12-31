//! The chat that supervises a project (#116) and the project's agents, as they
//! run the real `tam`: how many agents may run, what `tam peers`, `tam ask`,
//! `tam ps` and `tam project` say of whom an agent waits for, a file it may
//! read allowed by its own hook, and the project's file once it is closed. See
//! `common`; the rules are the daemon's `tests/supervisor.rs`.

mod common;

use common::{document, output, stderr, stdout, until, words, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_supervisor_and_its_agents() {
    let env = Env::start("[project]\nagents = 2\n").await;
    let api = env.repo("api");
    let new = ["project", "new", "checkout", "-r", "api", "-p", "go"];
    let (_, doc) = env.json(&[&new[..], &["--json"]].concat()).await;
    let lead = doc["supervisor"].as_str().unwrap().to_string();
    let file = doc["file"].as_str().unwrap().to_string();
    assert_eq!(doc["max_agents"], 2, "{doc}");
    assert!(file.ends_with("/project.md"), "{file}");
    env.hook(&lead, "SessionStart", json!({ "source": "startup" }))
        .await;

    let as_lead = async |args: &[&str]| {
        let mut cmd = env.as_agent(&lead, args);
        cmd.current_dir(&api);
        output(cmd).await
    };
    let out = as_lead(&["new", "form", "-p", "go"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    // The config is read again each time an agent starts one.
    env.config("[project]\nagents = 1\n");
    let page = ["new", "page", "-p", "go", "--json"];
    let (code, doc) = document(as_lead(&page).await);
    let why = doc["error"]["message"].as_str().unwrap();
    assert_eq!(code, Some(1), "{doc}");
    assert!(why.contains("at most 1 of its agents run at once"), "{why}");
    assert!(why.ends_with("Nothing was created."), "{why}");
    assert!(!env.root.join("wt/api--page").exists());
    env.config("[project]\nagents = 2\n");
    for args in [
        &["new", "page", "--no-start"][..],
        &["run", "page"],
        &["drop", "page"],
    ] {
        let out = as_lead(args).await;
        assert!(out.status.success(), "{}", stderr(&out));
    }
    let more = ["project", "set", "checkout", "--agents", "2"];
    let out = as_lead(&more).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("only the user says how many"),
        "{}",
        stderr(&out)
    );
    let said = env.ok(&more).await;
    assert_eq!(
        said,
        "Project 'checkout': at most 2 of its agents run at once now, the one that supervises it \
         apart.\n"
    );
    let shown = env.ok(&["project", "show", "checkout"]).await;
    assert!(
        words(&shown).contains("agents 1 running, at most 2 at once"),
        "{shown}"
    );
    assert!(
        words(&shown).contains(&format!("file {}", file.replace(&home(&env), "~"))),
        "{shown}"
    );

    let form = env.task("form").await["members"][0]["id"].clone();
    let form = form.as_str().unwrap();
    let text = stdout(&output(env.as_agent(form, &["peers"])).await);
    let line = format!(
        "In project checkout, which chat {lead} supervises: tam msg {lead} \"<text>\" reaches its \
         agent.\nThe project's goal, plan and decisions: {file}\n"
    );
    assert!(text.contains(&line), "{text}");
    let (_, doc) = document(output(env.as_agent(form, &["peers", "--json"])).await);
    let project = &doc["project"];
    assert_eq!(
        (&project["name"], &project["supervisor"], &project["file"]),
        (&json!("checkout"), &json!(lead), &json!(file))
    );
    let out = as_lead(&["peers", "--all"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let out = output(env.as_agent(&lead, &["peers"])).await;
    let why = "(tam ps checkout lists what is in this chat's project)";
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(why), "{}", stderr(&out));

    // A file in a task's worktree: tam answers by itself, and opens all that
    // the supervisor may read for the rest of the session.
    let dir = env.task("form").await["members"][0]["dir"].clone();
    let path = format!("{}/README.md", dir.as_str().unwrap());
    let offer = json!({ "type": "addRules", "rules": [{ "toolName": "Read" }] });
    let asked = json!({ "tool_name": "Read", "tool_input": { "file_path": path },
        "permission_suggestions": [offer] });
    let said = env.hook(&lead, "PermissionRequest", asked).await;
    let said: Value = serde_json::from_str(&said).unwrap();
    let decision = &said["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "allow", "{said}");
    let dirs = &decision["updatedPermissions"][0]["directories"];
    assert!(dirs.as_array().unwrap().contains(&dir), "{said}");

    env.hook(form, "SessionStart", json!({ "source": "startup" }))
        .await;
    let size = json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
        { "question": "Which size?", "multiSelect": false, "options": [
            { "label": "small" }, { "label": "large" } ] } ] } });
    let hook = env.waits(form, &size);
    let asked = until(async || {
        let (_, doc) = env.json(&["ask", "--json"]).await;
        let asks = doc["asks"].as_array().unwrap();
        let asked = asks.iter().find(|a| a["ask"].is_string());
        asked.cloned()
    })
    .await;
    assert_eq!(asked["with_supervisor"], true, "{asked}");
    let listed = env.ok(&["ask"]).await;
    assert!(
        words(&listed).contains("form now supervisor · Which size?"),
        "{listed}"
    );
    assert!(listed.contains("answers it, or asks you."), "{listed}");
    let member = env.task("form").await["members"][0].clone();
    assert_eq!(
        (&member["state"], &member["with_supervisor"]),
        (&json!("question"), &json!(true))
    );
    let id = asked["ask"].as_str().unwrap();
    let out = as_lead(&["ask", "answer", id, "large"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let out = hook.wait_with_output().unwrap();
    assert!(stdout(&out).contains("large"), "{}", stdout(&out));

    let out = as_lead(&["drop", "form", "--force"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("only the user drops a task with --force"),
        "{}",
        stderr(&out)
    );

    std::fs::write(&file, "# Two clicks\n").unwrap();
    let (_, doc) = env.json(&["project", "close", "checkout", "--json"]).await;
    let kept = doc["file"].as_str().unwrap();
    assert_eq!(std::fs::read_to_string(kept).unwrap(), "# Two clicks\n");
    assert!(!std::path::Path::new(&file).exists());
    env.ok(&["project", "new", "search", "--chat", &lead]).await;
    let (_, doc) = env.json(&["project", "close", "search", "--json"]).await;
    assert_eq!(doc["file"], Value::Null, "{doc}");
}

fn home(env: &Env) -> String {
    env.root.join("home").display().to_string()
}
