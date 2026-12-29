//! `tam new` run by an agent (#104): the task remembers who started it, for
//! `tam peers` and `tam ps --json`.

mod common;

use common::{document, output, stdout, Env};
use serde_json::Value;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_remembers_the_agent_that_started_it() {
    let env = Env::start("").await;
    env.repo("api");
    env.repo("web");
    let (_, chat) = env
        .json(&["chat", "api", "--name", "plan", "-d", "--json"])
        .await;
    let chat = chat["chat"].as_str().unwrap().to_string();

    let new = |agent: &str, args: &[&str]| env.as_agent(agent, args);
    let args = ["new", "fix", "-r", "api", "-d", "--json"];
    let (code, doc) = document(output(new(&chat, &args)).await);
    assert_eq!(code, Some(0), "{doc}");
    let fix = doc["members"][0]["id"].as_str().unwrap().to_string();
    let args = ["new", "fix", "--join", "-r", "web", "-d", "--json"];
    let (code, doc) = document(output(new(&fix, &args)).await);
    assert_eq!(code, Some(0), "{doc}");
    let web = doc["members"][0]["id"].as_str().unwrap().to_string();
    env.ok(&["new", "own", "-r", "api", "-d"]).await;

    let by = |doc: &Value| -> Vec<Value> {
        let members = doc["members"].as_array().unwrap();
        members.iter().map(|m| m["by"].clone()).collect()
    };
    assert_eq!(by(&env.task("fix").await), [&*chat, &*fix]);
    assert_eq!(by(&env.task("own").await), [Value::Null]);

    let (_, doc) = document(output(env.as_agent(&fix, &["peers", "--json"])).await);
    assert_eq!(doc["self"]["by"], *chat, "{doc}");
    assert_eq!(doc["peers"][0]["by"], *fix, "{doc}");
    let text = stdout(&output(env.as_agent(&fix, &["peers"])).await);
    let line = format!("Started by 'plan' ({chat}): tam msg {chat} \"<text>\" reaches its agent.");
    assert!(text.contains(&line), "{text}");
    let text = stdout(&output(env.as_agent(&web, &["peers"])).await);
    let line = format!("Started by api ({fix}): tam msg api \"<text>\" reaches its agent.");
    assert!(text.contains(&line), "{text}");

    // One closed since has no name to give; its id is what was recorded.
    env.ok(&["close", &chat, "-y"]).await;
    let text = stdout(&output(env.as_agent(&fix, &["peers"])).await);
    assert!(!text.contains("Started by"), "{text}");
    assert_eq!(by(&env.task("fix").await), [&*chat, &*fix]);
}
