//! What an agent leaves in the background once its turn is over (#114), from
//! the command line: `tam ps`, `tam wait`, `tam result` and `tam peers` say
//! it is not done. See `common`; for how long is the daemon's
//! `tests/background.rs`.

mod common;

use common::{stderr, stdout, words, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_with_work_in_the_background_is_not_done() {
    let env = Env::start("").await;
    env.repo("api");
    env.ok(&["new", "fix", "-r", "api", "-p", "go"]).await;
    let id = env.task("fix").await["members"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    env.hook(&id, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    let left = json!({
        "last_assistant_message": "The tests run.",
        "background_tasks": [
            { "id": "b1", "type": "shell", "status": "running",
              "description": "Run the tests", "command": "make test" },
            { "id": "a2", "type": "subagent", "status": "running",
              "description": "Read the docs", "agent_type": "Explore" },
        ],
        "session_crons": [],
    });
    env.hook(&id, "Stop", left).await;

    let ps = env.ok(&["ps"]).await;
    assert!(words(&ps).contains("◈ ready fix"), "{ps}");
    let member = env.task("fix").await["members"][0].clone();
    assert_eq!(member["status"], "ready", "{member}");
    assert_eq!(member["state"], "ready", "{member}");
    let background = json!({ "busy": true, "work": [
        { "kind": "shell", "summary": "Run the tests", "at": null },
        { "kind": "subagent", "summary": "Read the docs", "at": null },
    ] });
    assert_eq!(member["background"], background);

    // No wait takes it, whether it says until when or not.
    for until in [&[][..], &["-u", "ready"]] {
        let wait = [&["wait", "fix", "-t", "1", "--json"], until].concat();
        let (code, doc) = env.json(&wait).await;
        assert_eq!(code, Some(4), "{doc}");
        assert_eq!(doc["members"][0]["state"], "ready", "{doc}");
        assert_eq!(doc["members"][0]["background"], background, "{doc}");
        let message = doc["error"]["message"].as_str().unwrap();
        let why = "'fix' is ready (in the background: Run the tests · 1 more)";
        assert!(message.ends_with(why), "{message}");
    }

    let result = env.run(&["result", "fix"]).await;
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(stdout(&result), "The tests run.\n");
    let not_done = "'fix' is not done (in the background: Run the tests · 1 more)";
    assert!(stderr(&result).contains(not_done), "{}", stderr(&result));
    let (_, doc) = env.json(&["result", "fix", "--json"]).await;
    assert_eq!(doc["members"][0]["background"], background, "{doc}");
    let peers = env.ok(&["peers", "--all"]).await;
    assert!(
        peers.contains("in the background: Run the tests · 1 more"),
        "{peers}"
    );

    env.turn(&id, "<task-notification>…</task-notification>", "All pass.")
        .await;
    assert_eq!(env.ok(&["wait", "fix"]).await, "fix: ready\n");
    let result = env.run(&["result", "fix"]).await;
    assert_eq!(stdout(&result), "All pass.\n");
    assert_eq!(stderr(&result), "");
    let member = env.task("fix").await["members"][0].clone();
    assert_eq!(member["background"], Value::Null);
}
