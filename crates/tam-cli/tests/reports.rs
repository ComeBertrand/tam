//! Reports (#104, #114) from the command line: the agent that ran `tam new`
//! is told what the new one did, but for what its own commands showed it or
//! did. See `common`; what is reported, and when, is the daemon's
//! `tests/reports.rs`.

mod common;

use common::{output, stderr, stdout, words, Env};
use serde_json::{json, Value};

/// What `tam inbox-wait`, run by an agent's hook, shows it.
async fn inbox(env: &Env, agent: &str) -> String {
    let out = output(env.as_agent(agent, &["inbox-wait"])).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    stderr(&out)
}

/// The kinds of the reports sent so far, those taken back included.
fn sent(env: &Env) -> Vec<String> {
    let log = std::fs::read_dir(env.root.join("log")).unwrap();
    log.map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect::<String>()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["kind"] == "message.sent")
        .filter_map(|line| Some(line["report"].as_str()?.to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agent_that_runs_tam_new_is_told_what_came_of_it() {
    let env = Env::start("").await;
    env.repo("api");
    let (_, doc) = env.json(&["chat", "api", "-d", "--json"]).await;
    let chat = doc["chat"].as_str().unwrap().to_string();
    let by_chat = async |args: &[&str]| {
        let out = output(env.as_agent(&chat, args)).await;
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    };

    // `tam new` says that reports will come, but only to an agent.
    let new = by_chat(&["new", "fix", "-r", "api", "-d", "-p", "fix the login"]).await;
    assert!(
        new.contains("\ntam tells you when a turn there ends"),
        "{new}"
    );
    let own = env.ok(&["new", "own", "-r", "api", "-d", "-p", "go"]).await;
    assert!(!own.contains("tells you"), "{own}");
    let id = env.task("fix").await["members"][0]["id"].clone();
    let fix = id.as_str().unwrap();

    env.turn(fix, "fix the login", "Fixed: a stale token.")
        .await;
    let told = inbox(&env, &chat).await;
    let said = "from tam:\n'fix' finished its turn. Its last message:\n\nFixed: a stale token.";
    assert!(told.contains(said), "{told}");
    env.hook(&chat, "UserPromptSubmit", json!({ "prompt": told }))
        .await;
    let history = by_chat(&["history", &chat]).await;
    let line = "report delivered 'fix' finished its turn. Its last message: Fixed: a stale token.";
    assert!(words(&history).contains(line), "{history}");

    // What it reads itself is not reported: a result after a wait, then a
    // reply (`sent`, below, has neither).
    by_chat(&["msg", "fix", "and the logout?"]).await;
    let asked = inbox(&env, fix).await;
    env.turn(fix, &asked, "Logout fixed.").await;
    assert_eq!(by_chat(&["wait", "fix"]).await, "fix: ready\n");
    assert_eq!(by_chat(&["result", "fix"]).await, "Logout fixed.\n");
    let ask = ["msg", "fix", "--wait", "which endpoint?"];
    let (reply, ()) = tokio::join!(by_chat(&ask), async {
        let asked = inbox(&env, fix).await;
        env.turn(fix, &asked, "/logout").await;
    });
    assert_eq!(reply, "/logout\n");

    // An agent it starts with `tam run -p` owes it a result too: the user
    // stopping that agent is told, its own drop is not.
    env.ok(&["stop", "fix"]).await;
    let run = ["run", "fix", "-d", "--new-session", "-p", "go on"];
    by_chat(&run).await;
    env.hook(fix, "UserPromptSubmit", json!({ "prompt": "go on" }))
        .await;
    env.ok(&["stop", "fix"]).await;
    let told = inbox(&env, &chat).await;
    let stopped = "The user stopped the agent of 'fix', its work unfinished.";
    assert!(told.contains(stopped), "{told}");
    env.hook(&chat, "UserPromptSubmit", json!({ "prompt": told }))
        .await;
    by_chat(&run).await;
    env.hook(fix, "UserPromptSubmit", json!({ "prompt": "go on" }))
        .await;
    by_chat(&["drop", "fix", "-f"]).await;

    // The next report is the only one that waits: its own drop sent none.
    by_chat(&["new", "docs", "-r", "api", "-d", "-p", "go"]).await;
    let id = env.task("docs").await["members"][0]["id"].clone();
    let docs = id.as_str().unwrap();
    env.turn(docs, "go", "Written.").await;
    let told = inbox(&env, &chat).await;
    assert!(told.contains("'docs' finished its turn."), "{told}");
    assert_eq!(sent(&env), ["finished", "exited", "finished"]);

    // Agents that start one another: the seventh is past the loop guard, so
    // its starter is told to wait for it itself.
    let mut last = "own".to_string();
    for n in 1..=7 {
        let id = env.task(&last).await["members"][0]["id"].clone();
        last = format!("t{n}");
        let new = ["new", &last, "-r", "api", "-d", "-p", "go"];
        let out = output(env.as_agent(id.as_str().unwrap(), &new)).await;
        let said = words(&stdout(&out));
        let (told, held) = ("tells you when", "only once your user prompts you");
        assert_eq!(
            (said.contains(told), said.contains(held)),
            (n < 7, n == 7),
            "{said}"
        );
        assert_eq!(said.ends_with("Until then: tam wait t7"), n == 7, "{said}");
    }
}
