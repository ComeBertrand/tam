//! End to end: the commands of a `.tam.toml` git tracks run only once the
//! user approved them, with the real `tam` on throwaway repositories.
//!
//! Every command runs with temporary XDG directories and HOME, and without
//! the caller's `TAM_AGENT_ID`/`TAM_SOCKET`: it can never reach a real daemon.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use tam_daemon::daemon::Daemon;

fn tam(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tam"));
    cmd.args(args).current_dir(root.join("api"));
    isolate(&mut cmd, root);
    cmd
}

fn isolate(cmd: &mut Command, root: &Path) {
    cmd.env("XDG_RUNTIME_DIR", root.join("rt"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root.join("home"))
        .env_remove("TAM_AGENT_ID")
        .env_remove("TAM_SOCKET")
        .stdin(Stdio::null());
    tam_worktree::git::without_local_env(cmd);
}

async fn output(mut cmd: Command) -> Output {
    tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn git(dir: &Path, args: &[&str]) {
    let out = tam_worktree::git::command()
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
}

fn commit_commands(repo: &Path, commands: &str) {
    std::fs::write(
        repo.join(".tam.toml"),
        format!("[init]\ncommands = [{commands}]\n"),
    )
    .unwrap();
    git(repo, &["add", ".tam.toml"]);
    git(repo, &["commit", "-q", "-m", "commands"]);
}

/// Approve as the user would, from the library: `tam approve` needs a
/// terminal.
async fn approve(root: &Path) {
    let repo = root.join("api");
    let commands = tam_worktree::init::load_project_config(&repo)
        .unwrap()
        .commands;
    std::env::set_var("XDG_DATA_HOME", root.join("data"));
    tam_worktree::approval::approve(&tam_worktree::approval::Pending { repo, commands }).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_commands_wait_for_the_user() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("api");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("config/tam")).unwrap();
    std::fs::write(
        root.join("config/tam/config.toml"),
        format!(
            "[worktree]\nroot = '{}'\nauto_init = true\n",
            root.join("wt").display()
        ),
    )
    .unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit_commands(&repo, "'touch first'");
    let daemon = Daemon::new(root.join("rt/tam/sock"), root.join("data/tam/ledger.jsonl"));
    tokio::spawn(async move { daemon.run().await });
    while !root.join("rt/tam/sock").exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let run = |args: &[&str]| output(tam(&root, args));
    let exists = |path: &str| root.join("wt").join(path).exists();

    // Refused before anything is made, saying what and how; also as JSON.
    let out = run(&["new", "one", "--no-start"]).await;
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("$ touch first"), "{err}");
    assert!(
        err.contains(&format!("tam approve {}", repo.display())),
        "{err}"
    );
    assert!(!exists("api--one"));
    let branches = tam_worktree::git::local_branch_exists(&repo, "one").unwrap();
    assert!(!branches, "no branch left");
    let out = run(&["new", "one", "--no-start", "--json"]).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("not approved"), "{out:?}");

    let out = run(&["approve"]).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!root.join("data/tam/approvals").exists());

    approve(&root).await;
    let out = run(&["new", "one", "--no-start"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(exists("api--one/first"));
    let out = run(&["approve"]).await;
    assert!(out.status.success());
    assert!(text(&out.stdout).starts_with("Nothing to approve"));

    // A change asks again: a repair recreates nothing meanwhile.
    commit_commands(&repo, "'touch first', 'touch second'");
    // One in place is refused for that, not for its commands.
    let out = run(&["repair", "one/api"]).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!text(&out.stderr).contains("approve"), "{out:?}");
    std::fs::remove_dir_all(root.join("wt/api--one")).unwrap();
    let out = run(&["repair", "one"]).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("$ touch second"), "{out:?}");
    assert!(!exists("api--one"));
    approve(&root).await;
    let out = run(&["repair", "one"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(exists("api--one/second"));

    // An include outside the repository: refused, nothing made.
    let mine = root.join("home/mine");
    std::fs::write(&mine, "mine").unwrap();
    let own = std::fs::read(repo.join(".tam.toml")).unwrap();
    let include = format!("[init]\ninclude = ['{}']\n", mine.display());
    std::fs::write(repo.join(".tam.toml"), include).unwrap();
    let out = run(&["new", "two", "--no-start"]).await;
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("outside the repository"));
    assert!(!exists("api--two"));
    assert_eq!(std::fs::read_to_string(&mine).unwrap(), "mine");
    std::fs::write(repo.join(".tam.toml"), own).unwrap();

    // The user's own file, not tracked: never asked.
    git(&repo, &["rm", "-q", "--cached", ".tam.toml"]);
    git(&repo, &["commit", "-q", "-m", "untracked"]);
    std::fs::write(
        repo.join(".tam.toml"),
        "[init]\ncommands = ['touch mine']\n",
    )
    .unwrap();
    let out = run(&["new", "two", "--no-start"]).await;
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(exists("api--two/mine"));
}
