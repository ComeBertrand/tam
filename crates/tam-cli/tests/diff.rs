//! `tam diff --turn` (#114): the real `tam` on real worktrees. See `common`;
//! which prompts start a turn is the daemon's `tests/turns.rs`.

mod common;

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use common::{git, output, script, stderr, stdout, Env};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_an_agent_changed_in_a_turn() {
    let env = Env::start("").await;
    let repo = env.repo("api");
    std::fs::create_dir(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "one\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "files"]);
    // A filter only the agent has on its `PATH`, not the daemon.
    script(&env.root.join("bin/loud"), "#!/bin/sh\ntr a-z A-Z\n");
    std::fs::write(repo.join(".git/info/attributes"), "*.loud filter=loud\n").unwrap();
    git(&repo, &["config", "filter.loud.clean", "loud"]);
    git(&repo, &["config", "filter.loud.required", "true"]);
    env.repo("web");
    env.ok(&["new", "fix", "-r", "api", "-p", "go"]).await;
    let member = env.task("fix").await["members"][0].clone();
    let (id, dir) = (member["id"].as_str().unwrap(), member["dir"].clone());
    let dir = Path::new(dir.as_str().unwrap());
    let write = |file: &str, text: &str| std::fs::write(dir.join(file), text).unwrap();
    let refused = async |args: &[&str], code| {
        let out = env.run(args).await;
        assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
        assert_eq!(stdout(&out), "");
        stderr(&out)
    };
    let prompt = async |text: &str| {
        env.hook(id, "UserPromptSubmit", json!({ "prompt": text }))
            .await;
    };

    let none = refused(&["diff", "fix", "--turn"], 3).await;
    assert!(none.starts_with("Error: no turn of fix yet: "), "{none}");

    // Of its first turn, neither what was there nor what git ignores.
    write("mine.loud", "mine\n");
    prompt("go").await;
    write("src/lib.rs", "one\ntwo\n");
    write("new", "new\n");
    std::fs::create_dir(dir.join("target")).unwrap();
    write("target/out", "built\n");
    // From inside the worktree, no name is needed, and paths are from here.
    let here = |dir: &Path, args: &[&str]| output(env.tam(dir, args));
    let all = here(&dir.join("src"), &["diff", "--turn"]).await;
    assert_eq!(all.status.code(), Some(0), "{all:?}");
    assert_eq!(stderr(&all), "Turn 1 of fix, started just now, up to now\n");
    let patch = stdout(&all);
    assert!(
        patch.contains("+++ b/src/lib.rs\n@@ -1 +1,2 @@\n one\n+two\n"),
        "{patch}"
    );
    assert!(patch.contains("new file mode 100644"), "{patch}");
    assert!(
        !patch.contains("mine") && !patch.contains("built"),
        "{patch}"
    );
    let names = ["diff", "--turn", "--", "--name-status"];
    let from_src = here(&dir.join("src"), &[&names[..], &["lib.rs"]].concat()).await;
    assert_eq!(stdout(&from_src), "M\tsrc/lib.rs\n");
    // From elsewhere, paths are from the worktree's top; the second `--` is
    // git's, between its options and the paths.
    let named = ["diff", "fix", "--turn", "--", "--name-status"];
    let both = env.ok(&named).await;
    assert_eq!(both, "A\tnew\nM\tsrc/lib.rs\n");
    let lib = env.ok(&[&named[..], &["--", "src/lib.rs"]].concat()).await;
    assert_eq!(lib, "M\tsrc/lib.rs\n");

    // The next one, once committed: the first ends where it starts.
    git(dir, &["add", "src", "new"]);
    git(dir, &["commit", "-q", "-m", "work"]);
    env.hook(id, "Stop", json!({ "last_assistant_message": "Done." }))
        .await;
    prompt("and the tests?").await;
    let nothing = env.run(&["diff", "fix", "--turn"]).await;
    assert_eq!(
        (nothing.status.code(), stdout(&nothing)),
        (Some(0), String::new())
    );
    let said = stderr(&nothing);
    assert_eq!(
        said,
        "Turn 2 of fix, started just now, up to now: nothing changed\n"
    );
    std::fs::remove_file(dir.join("new")).unwrap();
    assert_eq!(env.ok(&named).await, "D\tnew\n");
    let first = ["diff", id, "--turn", "1", "--", "--name-status"];
    let first = env.run(&first).await;
    assert_eq!(stdout(&first), both);
    let said = stderr(&first);
    assert!(said.ends_with(", up to turn 2, just now\n"), "{said}");

    // Git's own exit status: 1 for a difference with `--quiet`, 129 for an
    // option it does not know.
    let quiet = env.run(&["diff", "fix", "--turn", "--", "--quiet"]).await;
    assert_eq!(quiet.status.code(), Some(1), "{quiet:?}");
    let wrong = refused(&["diff", "fix", "--turn", "--", "--no-such"], 129).await;
    assert!(wrong.contains("usage: git diff"), "{wrong}");
    interrupted(&env, &dir.join("new")).await;

    let not = refused(&["diff", "fix", "--turn", "7"], 3).await;
    assert_eq!(not, "Error: no turn 7 of fix: tam keeps turns 1 to 2\n");
    refused(&["diff", "nope", "--turn"], 3).await;
    refused(&["diff", "fix"], 2).await;
    let swapped = refused(&["diff", "--turn", "fix"], 2).await;
    assert!(
        swapped.contains("a task's name goes before it"),
        "{swapped}"
    );
    let opened = env.ok(&["shell", "fix", "-d"]).await;
    let shell = refused(&["diff", opened.trim(), "--turn"], 3).await;
    assert!(shell.contains("is a shell"), "{shell}");
    let (_, chat) = env.json(&["chat", "api", "-d", "--json"]).await;
    let chat = chat["chat"].as_str().unwrap();
    let chat = refused(&["diff", chat, "--turn"], 3).await;
    assert!(chat.contains("is a chat, not a task"), "{chat}");
    env.ok(&["new", "fix", "-r", "web", "--join", "-d"]).await;
    let which = refused(&["diff", "fix", "--turn"], 3).await;
    assert!(which.contains("(api, web)"), "{which}");
    assert_eq!(
        env.ok(&["diff", "fix/api", "--turn", "--", "--name-only"])
            .await,
        "new\n"
    );

    // With `keep` off, the turns already kept still show, with a note, and a
    // member that has none says why. None shows once its worktree is gone.
    env.config("[turns]\nkeep = false\n");
    let last = env.run(&["diff", "fix/api", "--turn"]).await;
    let said = stderr(&last);
    let note = "\nNote: tam may not know the last turns: [turns] keep is off in the config\n";
    assert!(said.ends_with(note), "{said}");
    let web = refused(&["diff", "fix/web", "--turn"], 3).await;
    let off = "Error: tam keeps no turn of fix/web: [turns] keep is off in the config\n";
    assert_eq!(web, off);
    std::fs::remove_dir_all(dir).unwrap();
    let gone = refused(&["diff", "fix/api", "--turn"], 1).await;
    assert!(gone.contains(&dir.display().to_string()), "{gone}");
}

/// Ctrl-C and a terminal that closes are git's and its pager's affair: tam
/// goes on until they end, then removes what it wrote.
async fn interrupted(env: &Env, deleted: &Path) {
    let (tmp, started, go_on) = (
        env.root.join("tmp"),
        env.root.join("started"),
        env.root.join("go-on"),
    );
    std::fs::create_dir(&tmp).unwrap();
    let slow = env.root.join("bin").join("slow-diff");
    // Not for ever: this test may fail, or be stopped, before `$GO_ON`.
    let wait =
        "n=0; while ! [ -e \"$GO_ON\" ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n + 1)); done";
    script(
        &slow,
        &format!("#!/bin/sh\n: > \"$STARTED\"\n{wait}\necho shown\n"),
    );
    let mut cmd = env.tam(&env.root, &["diff", "fix", "--turn"]);
    cmd.env("GIT_EXTERNAL_DIFF", &slow)
        .env("STARTED", &started)
        .env("GO_ON", &go_on)
        .env("TMPDIR", &tmp)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out: Output = tokio::task::spawn_blocking(move || {
        let child = cmd.spawn().unwrap();
        let pid = Pid::from_raw(child.id() as i32);
        while !started.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut written = std::fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().path());
        assert!(written.any(|dir| dir.join("objects").is_dir()));
        for signal in [Signal::SIGINT, Signal::SIGHUP] {
            kill(pid, signal).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        }
        std::fs::write(go_on, "").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
        out
    })
    .await
    .unwrap();
    assert_eq!(
        (out.status.code(), stdout(&out)),
        (Some(0), "shown\n".into()),
        "{out:?}"
    );
    assert!(!deleted.exists());
}
