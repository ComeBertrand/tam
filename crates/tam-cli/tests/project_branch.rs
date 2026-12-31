//! A project's branch and what the user lets its agents do (#116): `tam
//! project set --branch` and `allow`, what they print and refuse, for the user
//! and for agents, and where `tam new` starts then. See `common`; the rules
//! are the daemon's `tests/supervisor.rs`.

mod common;

use std::path::Path;

use common::{document, git, output, stderr, Env};
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projects_branch_and_rules_from_the_command_line() {
    let env = Env::start("").await;
    let (api, web) = (env.repo("api"), env.repo("web"));
    let main = git(&api, &["rev-parse", "main"]);
    git(&api, &["checkout", "-q", "-b", "goal"]);
    git(&api, &["commit", "-q", "--allow-empty", "-m", "goal"]);
    git(&api, &["checkout", "-q", "main"]);
    let goal = git(&api, &["rev-parse", "goal"]);
    env.ok(&["project", "new", "checkout", "-r", "api", "-d"])
        .await;
    let show = async || env.json(&["project", "show", "checkout", "--json"]).await.1;
    let doc = show().await;
    let lead = doc["supervisor"].as_str().unwrap().to_string();
    assert_eq!(doc["branch"], Value::Null);
    assert_eq!(doc["rules"], json!({ "tasks": [], "supervisor": [] }));
    let by_lead = async |args: &[&str]| output(env.as_agent(&lead, args)).await;
    let head = async |task: &str| {
        let dir = env.task(task).await["dir"].as_str().unwrap().to_string();
        git(Path::new(&dir), &["rev-parse", "HEAD"])
    };

    let set = ["project", "set", "checkout", "--branch", "goal"];
    let out = by_lead(&set).await;
    assert_eq!(
        common::stdout(&out),
        "Project 'checkout' has a branch, 'goal': the tasks started in it from now on start from \
         it, in each repository.\n"
    );
    let form = ["new", "form", "-r", "api", "--no-start"];
    let out = by_lead(&form).await;
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(head("form").await, goal);
    let page = ["new", "page", "-r", "web", "--no-start", "--json"];
    let (code, doc) = env
        .json(&[&page[..], &["--project", "checkout"]].concat())
        .await;
    assert_eq!(code, Some(1), "{doc}");
    let why = doc["error"]["message"].as_str().unwrap();
    let make = format!("git -C {} branch --no-track goal main", web.display());
    assert!(why.contains(&make), "{why}");
    assert!(why.ends_with("Nothing was created."), "{why}");
    env.ok(&["new", "alone", "-r", "api", "--no-start"]).await;
    assert_eq!(head("alone").await, main);

    let allow = ["project", "allow", "checkout"];
    let push = "Bash(git push origin {branch})";
    let pushes = [&allow[..], &[push, "Bash(gh pr create *)"]].concat();
    let out = by_lead(&pushes).await;
    assert_eq!(out.status.code(), Some(1));
    let refused = "only the user says what a project's agents do without asking";
    assert!(stderr(&out).contains(refused), "{}", stderr(&out));
    assert_eq!(
        env.ok(&pushes).await,
        "Project 'checkout' lets the agents of its tasks do this without asking you, each from \
         its next start:\n  Bash(git push origin {branch})\n  Bash(gh pr create *)\n{branch} is the \
         branch tam made for the task: where there was one of that name before, its agents still \
         ask you.\n"
    );
    let merge = ["--supervisor", "Bash(gh pr merge *)", "--json"];
    let (code, doc) = env.json(&[&allow[..], &merge].concat()).await;
    assert_eq!(code, Some(0), "{doc}");
    let rules = json!({
        "tasks": [push, "Bash(gh pr create *)"],
        "supervisor": ["Bash(gh pr merge *)"],
    });
    assert_eq!((&doc["schema_version"], &doc["rules"]), (&json!(1), &rules));
    let (code, doc) = env
        .json(&[&allow[..], &["git push", "--json"]].concat())
        .await;
    assert_eq!(code, Some(1), "{doc}");
    let why = doc["error"]["message"].as_str().unwrap();
    assert!(why.contains("'git push' is not a permission rule"), "{why}");
    let nowhere = ["project", "allow", "nope", "WebSearch", "--json"];
    assert_eq!(env.json(&nowhere).await.0, Some(3));

    let shown = env.ok(&["project", "show", "checkout"]).await;
    for line in [
        "\n  branch      goal\n",
        "\n  allowed     Bash(git push origin {branch}) (the agents of its tasks)\n",
        "\n              Bash(gh pr create *) (the agents of its tasks)\n",
        "\n  allowed     Bash(gh pr merge *) (the one that supervises it)\n",
    ] {
        assert!(shown.contains(line), "{line}: {shown}");
    }
    let ps = env.ok(&["ps", "checkout"]).await;
    let first = format!("Project 'checkout' on branch 'goal', supervised by chat {lead}\n");
    assert!(ps.starts_with(&first), "{ps}");
    let (_, doc) = env.json(&["ps", "--json"]).await;
    assert_eq!(doc["projects"][0]["branch"], "goal");
    assert_eq!(doc["projects"][0]["rules"], rules);

    let off = [
        &allow[..],
        &["Bash(gh pr merge *)", "--supervisor", "--off"],
    ]
    .concat();
    assert_eq!(
        env.ok(&off).await,
        "Project 'checkout' no longer lets the agent that supervises it do anything without \
         asking you, from its next start.\n"
    );
    let (code, _) = document(output(env.tam(&env.root, &[&off[..], &["--json"]].concat())).await);
    assert_eq!(code, Some(1), "it has none any more");
    assert_eq!(
        env.ok(&["project", "set", "checkout", "--no-branch"]).await,
        "Project 'checkout' has no branch any more: its tasks start from the default branch.\n"
    );
    assert_eq!(show().await["branch"], Value::Null);
}
