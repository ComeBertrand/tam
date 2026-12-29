//! `tam output` (#122): the end of what a shell shows, by its id, or of the
//! shell that printed something last where the caller works; and `tam peers`,
//! which lists the shells an agent can read.
//!
//! The shells run a script that prints numbered lines, then waits.

mod common;

use std::time::{Duration, Instant};

use common::{document, output, script, stderr, stdout, Env};
use serde_json::Value;

/// Open a shell that prints `count` lines `LABEL N`, then, once the file
/// `LABEL` is there, one more. Returns its id, all its lines on its screen.
async fn shell(env: &Env, args: &[&str], label: &str, count: usize) -> String {
    let program = env.root.join(format!("{label}-shell"));
    let go = env.root.join(label);
    script(
        &program,
        &format!(
            "#!/bin/sh\ni=1\nwhile [ $i -le {count} ]; do echo \"{label} $i\"; i=$((i+1)); done\n\
             while [ ! -e '{}' ]; do sleep 0.05; done\necho '{label} again'\nexec sleep 3600\n",
            go.display()
        ),
    );
    let mut cmd = env.tam(&env.root, &[&["shell", "-d"], args].concat());
    cmd.env("SHELL", &program);
    let out = output(cmd).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let id = stdout(&out).trim().to_string();
    shows(env, &id, &format!("{label} {count}")).await;
    id
}

/// Wait until shell `id` shows `line` last.
async fn shows(env: &Env, id: &str, line: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let text = env.ok(&["output", id]).await;
        if text.lines().last() == Some(line) {
            return;
        }
        assert!(Instant::now() < deadline, "{id} shows {text}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_shell_is_printed() {
    let env = Env::start("").await;
    env.repo("api");
    env.repo("web");
    env.repo("docs");
    let (code, doc) = env
        .json(&[
            "new",
            "feat",
            "-r",
            "api",
            "-r",
            "web",
            "--no-start",
            "--json",
        ])
        .await;
    assert_eq!(code, Some(0), "{doc}");
    let ids: Vec<&str> = (0..2)
        .map(|i| doc["members"][i]["id"].as_str().unwrap())
        .collect();
    let (api, web) = (ids[0], ids[1]);
    env.ok(&["new", "solo", "-r", "docs", "--no-start"]).await;

    // Nowhere, or where no shell is open: not found.
    let out = env.run(&["output"]).await;
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("name a shell by its id"),
        "{}",
        stderr(&out)
    );
    let out = output(env.as_agent(api, &["output"])).await;
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    let why = stderr(&out);
    assert!(
        why.contains("no shell is open in the worktree of 'feat/api'"),
        "{why}"
    );

    // By its id: its last 100 lines, saying how many there are; or as many
    // as asked.
    let first = shell(&env, &["feat/api"], "one", 130).await;
    let out = env.run(&["output", &first]).await;
    let lines: Vec<String> = stdout(&out).lines().map(str::to_string).collect();
    assert_eq!((lines.len(), lines[0].as_str()), (100, "one 31"));
    assert_eq!(
        stderr(&out),
        "The last 100 of 130 lines (--all prints them all):\n"
    );
    assert_eq!(
        env.ok(&["output", &first, "-n", "2"]).await,
        "one 129\none 130\n"
    );
    let out = env.run(&["output", &first, "--all"]).await;
    assert_eq!(stdout(&out).lines().count(), 130);
    assert_eq!(stderr(&out), "");

    // From the worktree's agent, with no id: the only one, then of two the
    // one that printed something last, and which.
    let agent = output(env.as_agent(api, &["output", "-n", "1"])).await;
    assert_eq!(stdout(&agent), "one 130\n");
    assert!(!stderr(&agent).contains("Shell #"), "{}", stderr(&agent));
    let second = shell(&env, &["feat/api"], "two", 3).await;
    let out = output(env.as_agent(api, &["output"])).await;
    assert_eq!(stdout(&out), "two 1\ntwo 2\ntwo 3\n", "{}", stderr(&out));
    let which = format!("Shell #2 of feat/api ({second}), the latest of the 2 shells open here:\n");
    assert_eq!(stderr(&out), which);
    std::fs::write(env.root.join("one"), "").unwrap();
    shows(&env, &first, "one again").await;
    // The user, from the worktree itself.
    let dir = env.root.join("wt").join("api--feat");
    let out = output(env.tam(&dir, &["output", "-n", "1"])).await;
    assert_eq!(stdout(&out), "one again\n", "{}", stderr(&out));

    let as_json = |target: &str| {
        let args = ["output", target, "-n", "2", "--json"];
        let cmd = env.as_agent(web, &args);
        async move { document(output(cmd).await) }
    };
    let (code, doc) = as_json(&second).await;
    assert_eq!(code, Some(0), "{doc}");
    let expected = serde_json::json!({
        "schema_version": 1, "shell": second, "name": "Shell #2", "task": "feat", "member": api,
        "repo": "api", "dir": dir, "command": null, "text": "two 2\ntwo 3", "lines": 2, "kept": 3,
    });
    assert_eq!(doc, expected);

    // A member's id is no shell: the error names `tam result`. A shell outside
    // its task is refused to an agent, not to the user.
    let (code, doc) = as_json(api).await;
    assert_eq!(
        (code, &doc["error"]["kind"]),
        (Some(3), &"not_found".into())
    );
    let why = doc["error"]["message"].as_str().unwrap();
    assert!(why.contains("is a task member, not a shell"), "{why}");
    assert!(why.contains("tam result feat/api"), "{why}");
    let elsewhere = shell(&env, &["solo"], "solo", 1).await;
    let (code, doc) = as_json(&elsewhere).await;
    assert_eq!(code, Some(1), "{doc}");
    let why = doc["error"]["message"].as_str().unwrap();
    assert!(why.contains("not in a worktree of your task"), "{why}");
    let out = env.run(&["output", &first, "-n", "0"]).await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));

    // A chat's agent reads those on its main checkout.
    let (_, chat) = env.json(&["chat", "api", "-d", "--json"]).await;
    let chat = chat["chat"].as_str().unwrap().to_string();
    let main = shell(&env, &["-r", "api"], "main", 2).await;
    let out = output(env.as_agent(&chat, &["output"])).await;
    assert_eq!(stdout(&out), "main 1\nmain 2\n", "{}", stderr(&out));
    let out = output(env.as_agent(&chat, &["output", &first])).await;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let out = output(env.as_agent(api, &["output", &main])).await;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));

    // `tam peers` lists those a member's agent can read.
    env.ok(&["rename", &second, "tests"]).await;
    let text = stdout(&output(env.as_agent(web, &["peers"])).await);
    assert!(text.contains(&format!("  Shell #1 ({first})")), "{text}");
    assert!(text.contains(&format!("  tests ({second})")), "{text}");
    assert!(
        !text.contains(&elsewhere) && !text.contains(&main),
        "{text}"
    );
    let text = stdout(&output(env.as_agent(api, &["peers"])).await);
    assert!(
        text.contains("Shells in this worktree (tam output ID prints what one shows):\n  Shell #1"),
        "{text}"
    );
    let (_, doc) = document(output(env.as_agent(api, &["peers", "--json"])).await);
    let own = doc["self"]["shells"].as_array().unwrap();
    assert_eq!((own.len(), &own[1]["name"]), (2, &"tests".into()));
    assert_eq!(own[0]["id"], *first);
    assert_eq!(doc["peers"][0]["shells"], serde_json::json!([]));

    // The activity log counts the lines, and has none of them.
    let log = std::fs::read_dir(env.root.join("data/tam/log")).unwrap();
    let log: String = log
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect();
    let line = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|l| l["cmd"] == "output" && l["n"] == 2 && l["exit"] == 0)
        .unwrap();
    assert_eq!((&line["lines"], &line["len"]), (&2.into(), &16.into()));
    assert!(!log.contains("one 129"), "{log}");
}
