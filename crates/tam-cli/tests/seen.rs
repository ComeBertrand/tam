//! Results the user has seen (#114), from the command line: `tam result` and
//! `tam msg --wait` show one to whoever runs them, and `tam ps` tells what is
//! new from what is not. See `common`; what else counts is the daemon's
//! `tests/seen.rs`.

mod common;

use common::{output, stderr, stdout, words, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_shown_to_the_user_is_not_new_to_them() {
    let env = Env::start("").await;
    env.repo("api");
    env.ok(&["new", "fix", "-r", "api", "-p", "go"]).await;
    env.ok(&["new", "docs", "-r", "api", "-p", "go"]).await;
    let member = env.task("fix").await["members"][0]["id"].clone();
    let fix = member.as_str().unwrap();
    let member = env.task("docs").await["members"][0]["id"].clone();
    let docs = member.as_str().unwrap();
    env.hook(docs, "UserPromptSubmit", json!({ "prompt": "go" }))
        .await;
    env.turn(fix, "go", "Fixed.").await;

    let seen = async || {
        let member = env.task("fix").await["members"][0].clone();
        assert_eq!(member["status"], "ready", "{member}");
        member["seen"].clone()
    };
    assert_eq!(seen().await, false);
    assert!(words(&env.ok(&["ps"]).await).contains("◆ ready fix"));

    // None of these shows it to the user: another agent's `tam result`, `tam
    // wait --json`, which a program reads, and a plain wait, which prints no
    // result.
    let read = output(env.as_agent(docs, &["result", "fix"])).await;
    assert_eq!(stdout(&read), "Fixed.\n");
    env.json(&["wait", "fix", "--json"]).await;
    env.ok(&["wait", "fix"]).await;
    assert_eq!(seen().await, false);

    // The user reads it: it goes below what works.
    assert_eq!(env.ok(&["result", "fix"]).await, "Fixed.\n");
    assert_eq!(seen().await, true);
    let ps = words(&env.ok(&["ps"]).await);
    let (work, read) = (ps.find("● run docs"), ps.find("◇ ready fix"));
    assert!(work.is_some() && work < read, "{ps}");

    // Its next response is new again; one that `tam msg --wait` gets the user
    // is not.
    env.turn(fix, "and the logout?", "Fixed too.").await;
    assert_eq!(seen().await, false);
    let (asked, ()) = tokio::join!(env.run(&["msg", "fix", "--wait", "which?"]), async {
        let inbox = output(env.as_agent(fix, &["inbox-wait"])).await;
        env.turn(fix, &stderr(&inbox), "/logout").await;
    });
    assert_eq!(stdout(&asked), "/logout\n");
    assert_eq!(seen().await, true);

    // Without an agent, there is nothing to see.
    env.ok(&["stop", "fix"]).await;
    let member = env.task("fix").await["members"][0].clone();
    assert_eq!(member["seen"], Value::Null);
}
