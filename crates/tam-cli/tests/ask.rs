//! `tam ask` (#114): the questions agents wait on, listed, read and answered
//! from the command line, by the user and by the agent that started the one
//! that asks. See `common`; who may answer what is the daemon's
//! `tests/ask.rs`, what a typed answer means is tested in `src/ask.rs`.

mod common;

use std::io::Write;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use common::{document, output, stderr, stdout, words, Env, SESSION};
use serde_json::{json, Value};

/// `AskUserQuestion`, as hooks tell of it.
fn questions() -> Value {
    json!({ "tool_name": "AskUserQuestion", "tool_input": { "questions": [
        { "question": "Which database?", "header": "DB", "multiSelect": false, "options": [
            { "label": "Postgres", "description": "what prod has" }, { "label": "SQLite" } ] },
        { "question": "Which checks?", "multiSelect": true, "options": [
            { "label": "lint" }, { "label": "test" } ] },
    ] } })
}

/// The hook of agent `agent` that waits for the answer to `request`, as
/// Claude runs it.
fn waits(env: &Env, agent: &str, request: Value) -> Child {
    let mut payload = json!({ "hook_event_name": "PermissionRequest", "session_id": SESSION });
    let fields = payload.as_object_mut().unwrap();
    fields.extend(request.as_object().unwrap().clone());
    let mut hook = env.as_agent(agent, &["hook-notify"]);
    hook.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut hook = hook.spawn().unwrap();
    let mut stdin = hook.stdin.take().unwrap();
    stdin.write_all(payload.to_string().as_bytes()).unwrap();
    hook
}

/// Agent `agent` asks its questions: the hook that waits for the answer, and
/// what `tam ask list --json` has of them.
async fn asks(env: &Env, agent: &str) -> (Child, Value) {
    let hook = waits(env, agent, questions());
    let ask = until(async || {
        let (code, doc) = env.json(&["ask", "list", "--json"]).await;
        assert_eq!(code, Some(0), "{doc}");
        let listed = doc["asks"].as_array().unwrap();
        let asked = |a: &&Value| a["id"] == agent && a["ask"].is_string();
        listed.iter().find(asked).cloned()
    });
    (hook, ask.await)
}

/// What `seen` finds, once it does.
async fn until<T>(mut seen: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(seen) = seen().await {
            return seen;
        }
        assert!(Instant::now() < deadline, "not in 30 s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The answers a hook that waited gives Claude.
fn given(hook: Child) -> Value {
    let out = hook.wait_with_output().unwrap();
    let out: Value = serde_json::from_slice(&out.stdout).unwrap();
    let decision = &out["hookSpecificOutput"]["decision"];
    assert_eq!(decision["behavior"], "allow", "{out}");
    decision["updatedInput"]["answers"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn questions_are_listed_read_and_answered() {
    let env = Env::start("").await;
    env.repo("api");
    let plan = ["chat", "api", "-n", "plan", "-d", "--json"];
    let (_, chat) = env.json(&plan).await;
    let chat = chat["chat"].as_str().unwrap().to_string();
    let new = env.as_agent(&chat, &["new", "fix", "-r", "api", "-d", "-p", "go"]);
    assert!(output(new).await.status.success());
    env.ok(&["new", "docs", "-r", "api", "-d"]).await;
    let member = async |name: &str| {
        let id = env.task(name).await["members"][0]["id"].clone();
        id.as_str().unwrap().to_string()
    };
    let (fix, docs) = (member("fix").await, member("docs").await);

    let none = "No agent waits for the answer to a question.\n";
    assert_eq!(env.ok(&["ask"]).await, none);
    for list in [&["ask", "--json"][..], &["ask", "list", "--json"]] {
        let (_, doc) = env.json(list).await;
        assert_eq!(doc, json!({ "schema_version": 1, "asks": [] }));
    }

    let (hook, listed) = asks(&env, &fix).await;
    let ask = listed["ask"].as_str().unwrap().to_string();
    let text = env.ok(&["ask"]).await;
    let row = format!("{ask} fix now Which database? (+1 more)");
    assert!(words(&text).contains(&row), "{text}");
    let read = env.ok(&["ask", "read", "fix"]).await;
    let asked = format!(
        "'fix' asks ({ask}, just now):\n\nQuestion 1: Which database?\n1. Postgres: what prod \
         has\n2. SQLite\n\nQuestion 2: Which checks? (one or more)\n1. lint\n2. test\n\nTo \
         answer: tam ask answer {ask} \"<answer 1>\" \"<answer 2>\" (an option's number or text, \
         several separated by commas, or your own words)\n"
    );
    assert_eq!(read, asked);
    let (_, doc) = env.json(&["ask", "read", &ask, "--json"]).await;
    // The daemon says "now" until it notes the state, within a second.
    let since = |doc: &serde_json::Value| doc["since"].as_u64().unwrap();
    assert!(since(&doc) - since(&listed) <= 2, "{listed} {doc}");
    let expected = json!({
        "schema_version": 1,
        "ask": ask, "task": "fix", "id": fix, "label": "fix", "by": chat, "since": doc["since"],
        "questions": [
            { "question": "Which database?", "header": "DB", "multi_select": false, "options": [
                { "label": "Postgres", "description": "what prod has" },
                { "label": "SQLite", "description": null } ] },
            { "question": "Which checks?", "header": null, "multi_select": true, "options": [
                { "label": "lint", "description": null },
                { "label": "test", "description": null } ] },
        ],
    });
    assert_eq!(doc, expected);
    let sent = env.ok(&["msg", "fix", "use the new API"]).await;
    let why = "the agent of 'fix' waits for the answer to a question (tam ask read fix)";
    assert!(sent.contains(why), "{sent}");

    let refusals = [
        (
            docs.as_str(),
            &["1", "1"][..],
            "only the user, or the agent that started 'fix'",
        ),
        (&chat, &["1"], "1 answer for 2 questions"),
        (
            &chat,
            &["3", "1"],
            "'Which database?' has no option 3 (1 to 2)",
        ),
    ];
    for (agent, answers, why) in refusals {
        let args = [&["ask", "answer", &ask], answers, &["--json"]].concat();
        let (code, doc) = document(output(env.as_agent(agent, &args)).await);
        assert_eq!((code, &doc["error"]["kind"]), (Some(1), &json!("failed")));
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.starts_with(why), "{message}");
    }
    let out = env.run(&["ask", "answer", "fix"]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));

    let args = ["ask", "answer", &ask, "2", "lint, and the docs", "--json"];
    let (code, doc) = document(output(env.as_agent(&chat, &args)).await);
    assert_eq!(code, Some(0), "{doc}");
    let expected = json!({
        "schema_version": 1, "ask": ask, "task": "fix", "id": fix, "label": "fix",
        "answers": [
            { "question": "Which database?", "answer": "SQLite" },
            { "question": "Which checks?", "answer": "lint, and the docs" },
        ],
    });
    assert_eq!(doc, expected);
    let answers = given(hook);
    let expected = json!({ "Which database?": "SQLite", "Which checks?": "lint, and the docs" });
    assert_eq!(answers, expected);
    let mut over = questions();
    over["tool_input"]["answers"] = answers;
    let told = env.hook(&fix, "PostToolUse", over.clone()).await;
    let whose = format!("This answer is from the agent of {chat}, which started you");
    assert!(told.contains(&whose), "{told}");

    let (hook, _) = asks(&env, &fix).await;
    let said = env.ok(&["ask", "answer", "fix", "postgres", "1,2"]).await;
    let expected = "Answered 'fix':\n  Which database? Postgres\n  Which checks? lint, test\n";
    assert_eq!(said, expected);
    let expected = json!({ "Which database?": "Postgres", "Which checks?": "lint, test" });
    assert_eq!(given(hook), expected);
    over["tool_input"]["answers"] = expected;
    assert_eq!(env.hook(&fix, "PostToolUse", over).await, "");

    let (hook, listed) = asks(&env, &chat).await;
    assert_eq!(listed["chat"], json!(chat), "{listed}");
    assert_eq!(
        (&listed["label"], &listed["by"]),
        (&json!("plan"), &Value::Null)
    );
    let said = env.ok(&["ask", "answer", "plan", "1", "2"]).await;
    let whose = format!("Answered chat 'plan' ({chat}):\n");
    assert!(said.starts_with(&whose), "{said}");
    given(hook);

    // One that only its terminal takes the answer to (no hook waits).
    env.hook(&docs, "PreToolUse", questions()).await;
    let (_, doc) = env.json(&["ask", "read", "docs", "--json"]).await;
    assert_eq!(doc["ask"], Value::Null, "{doc}");
    let question = &doc["questions"][0];
    assert_eq!(question["question"], "Which database? (+1 more)", "{doc}");
    let text = env.ok(&["ask", "list"]).await;
    let row = "- docs now Which database? (+1 more)";
    assert!(words(&text).contains(row), "{text}");
    assert!(text.contains("tam attach FROM"), "{text}");
    let out = env.run(&["ask", "answer", "docs", "1", "1"]).await;
    let why = "'docs' takes the answer in its terminal only: tam attach docs";
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains(why), "{}", stderr(&out));

    let make = json!({ "tool_name": "Bash", "tool_input": { "command": "make" } });
    let hook = waits(&env, &docs, make.clone());
    until(async || (env.task("docs").await["members"][0]["state"] == "blocked").then_some(()))
        .await;
    let shell = env.json(&["shell", "docs", "-d", "--json"]).await.1;
    let shell = shell["shell"].as_str().unwrap().to_string();
    for (name, why) in [
        ("docs", "it waits for its user to approve something (make)"),
        ("fix", "'fix' asks no question: it is working"),
        ("nope", "not found"),
        (ask.as_str(), "no agent waits on"),
        (shell.as_str(), "not a task member or a chat"),
    ] {
        for command in [&["read"][..], &["answer"]] {
            let mut args = [&["ask"], command, &[name]].concat();
            args.extend((command[0] == "answer").then_some("1"));
            args.push("--json");
            let (code, doc) = env.json(&args).await;
            assert_eq!(code, Some(3), "{args:?}: {doc}");
            assert_eq!(doc["error"]["kind"], "not_found", "{doc}");
            let message = doc["error"]["message"].as_str().unwrap();
            assert!(message.contains(why), "{args:?}: {message}");
        }
    }
    assert_eq!(env.ok(&["ask"]).await, none);
    // Nothing of that reached the permission: the user says yes to it in the
    // terminal.
    env.hook(&docs, "PostToolUse", make).await;
    let out = hook.wait_with_output().unwrap();
    assert_eq!((out.status.code(), stdout(&out)), (Some(0), String::new()));
}
