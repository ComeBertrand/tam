//! `tam snooze` and `tam wake` (#114): what they print and refuse, and how
//! `tam ps` shows what is snoozed. See `common`; when a snooze ends is the
//! daemon's `tests/snooze.rs`, what a WHEN means `when.rs`.

mod common;

use common::{document, output, stderr, words, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snooze_and_wake() {
    let env = Env::start("").await;
    env.repo("api");
    env.repo("web");
    env.ok(&["new", "fix", "-r", "api", "--no-start"]).await;
    let both = ["new", "both", "-r", "api", "-r", "web", "--no-start"];
    env.ok(&both).await;
    let (_, chat) = env
        .json(&["chat", "api", "-n", "deploy", "-d", "--json"])
        .await;
    let chat = chat["chat"].as_str().unwrap().to_string();

    // Tomorrow at 9:00 is 9 to 33 hours away, give or take one when the
    // clocks change.
    let (code, doc) = env.json(&["snooze", "fix", "tomorrow", "--json"]).await;
    assert_eq!(code, Some(0), "{doc}");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["task"], "fix");
    let (at, until) = (&doc["snooze"]["at"], &doc["snooze"]["until"]);
    let ahead = until.as_u64().unwrap() - at.as_u64().unwrap();
    assert!(
        (9 * 3600 - 3600..=33 * 3600 + 3600).contains(&ahead),
        "{ahead}"
    );
    assert_eq!(env.task("fix").await["snooze"], doc["snooze"]);
    assert_eq!(env.task("both").await["snooze"], Value::Null);

    let ps = env.ok(&["ps"]).await;
    let (listed, snoozed) = ps.split_once("SNOOZED").expect("a table");
    assert!(listed.contains("both") && !listed.contains("fix"), "{ps}");
    assert!(words(snoozed).contains("fix tomorrow 09:00"), "{ps}");

    let said = env.ok(&["snooze", "deploy"]).await;
    assert_eq!(
        said,
        format!("Snoozed chat 'deploy' ({chat}) until something new happens (tam wake {chat}).\n")
    );
    assert_eq!(env.chat(&chat).await["snooze"]["until"], Value::Null);
    assert_eq!(env.chat(&chat).await["closes_at"], Value::Null);
    let ps = env.ok(&["ps"]).await;
    assert!(
        words(&ps).contains(&format!("'deploy' ({chat}) no end")),
        "{ps}"
    );
    let said = env.ok(&["snooze", "fix", "3", "days", "14:00"]).await;
    assert!(said.starts_with("Snoozed task 'fix' until "), "{said}");
    assert!(said.ends_with(" 14:00.\n"), "{said}");

    let question = json!({ "tool_name": "AskUserQuestion", "tool_input": {
        "questions": [{ "question": "Deploy now?", "options": [] }] } });
    env.hook(&chat, "PreToolUse", question).await;
    assert_eq!(env.chat(&chat).await["snooze"], Value::Null);

    let (code, doc) = env.json(&["wake", "fix", "--json"]).await;
    assert_eq!((code, &doc["task"]), (Some(0), &json!("fix")), "{doc}");
    assert_eq!(doc["snooze"], Value::Null);
    assert_eq!(env.ok(&["wake", "fix"]).await, "Woke task 'fix'.\n");
    assert!(!env.ok(&["ps"]).await.contains("SNOOZED"));

    for when in [&["soon"][..], &["2020-01-01"], &["monday", "at", "noon"]] {
        let args = [&["snooze", "fix"], when].concat();
        let out = env.run(&args).await;
        assert_eq!(out.status.code(), Some(2), "{when:?}: {}", stderr(&out));
        let said = stderr(&out);
        assert!(said.contains(&when.join(" ")), "{when:?}: {said}");
        assert!(said.contains("Usage: tam snooze"), "{when:?}: {said}");
    }
    assert_eq!(env.task("fix").await["snooze"], Value::Null);

    let mut shell = env.tam(&env.root, &["shell", "-r", "api", "-d", "--json"]);
    shell.current_dir(env.root.join("home"));
    let (_, shell) = document(output(shell).await);
    let shell = shell["shell"].as_str().unwrap().to_string();
    for (name, why) in [
        ("nope", "not found"),
        ("both/web", "the whole task"),
        (shell.as_str(), "not a task, a chat or a project"),
    ] {
        for command in ["snooze", "wake"] {
            let (code, doc) = env.json(&[command, name, "--json"]).await;
            assert_eq!(code, Some(3), "{command} {name}: {doc}");
            assert_eq!(doc["error"]["kind"], "not_found", "{doc}");
            let message = doc["error"]["message"].as_str().unwrap();
            assert!(message.contains(why), "{command} {name}: {message}");
        }
    }
}
