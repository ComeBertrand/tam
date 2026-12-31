//! `DropTask` without `force` refuses to lose what the user's own `git
//! status` does not show in a worktree (#113), for a whole task as for one of
//! its members, and changes nothing; with `force` it drops. Against real git
//! repositories.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tam_daemon::daemon::Daemon;
use tam_proto::{NewMember, Request, Response, WorktreeReport};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

async fn start_daemon(dir: &Path) -> PathBuf {
    let sock = dir.join("test.sock");
    let daemon = Daemon::new(sock.clone(), dir.join("ledger.jsonl"));
    tokio::spawn(async move {
        let _ = daemon.run().await;
    });
    for _ in 0..40 {
        if UnixStream::connect(&sock).await.is_ok() {
            return sock;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("daemon did not start");
}

async fn request(sock: &Path, request: &Request) -> Response {
    let mut stream = UnixStream::connect(sock).await.unwrap();
    let mut json = serde_json::to_string(request).unwrap();
    json.push('\n');
    stream.write_all(json.as_bytes()).await.unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn drop_it(sock: &Path, name: &str, force: bool) -> Response {
    let drop = Request::DropTask {
        name: name.into(),
        force,
        delete_branch: false,
        from: None,
    };
    request(sock, &drop).await
}

fn git(dir: &Path, args: &[&str]) {
    let out = tam_worktree::git::command()
        .args(["-c", "protocol.file.allow=always"])
        .args(["-c", "user.name=Test", "-c", "user.email=test@test.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("conf"), "a\n").unwrap();
    std::fs::write(path.join(".gitignore"), "build/\n").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", "init"]);
}

/// Put work in the worktree that its own `git status` does not show.
type Work = fn(&Path);

fn untracked(wt: &Path) {
    git(wt, &["config", "status.showUntrackedFiles", "no"]);
    std::fs::write(wt.join("notes.txt"), "work").unwrap();
}

fn assumed_unchanged(wt: &Path) {
    git(wt, &["update-index", "--assume-unchanged", "conf"]);
    std::fs::write(wt.join("conf"), "work\n").unwrap();
}

fn skipped(wt: &Path) {
    git(wt, &["update-index", "--skip-worktree", "conf"]);
    std::fs::write(wt.join("conf"), "work\n").unwrap();
}

fn submodule_commit(wt: &Path) {
    git(wt, &["submodule", "--quiet", "update", "--init"]);
    let lib = wt.join("lib");
    git(&lib, &["commit", "-q", "--allow-empty", "-m", "work"]);
    git(wt, &["commit", "-q", "-a", "-m", "bump lib"]);
}

fn ignored_repository(wt: &Path) {
    repo(&wt.join("build/tool"));
}

#[tokio::test]
async fn a_drop_refuses_to_lose_what_git_status_hides() {
    let cases: [(&str, Work, &str); 5] = [
        ("untracked", untracked, "?? notes.txt"),
        ("assumed", assumed_unchanged, " M conf (assume-unchanged)"),
        ("skipped", skipped, " M conf (skip-worktree)"),
        ("submodule", submodule_commit, "lib: "),
        ("ignored", ignored_repository, "build/tool: "),
    ];
    for (case, work, lost) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let sock = start_daemon(&root).await;
        repo(&root.join("lib"));
        let members = ["api", "web"].map(|name| {
            let path = root.join(name);
            repo(&path);
            git(&path, &["submodule", "--quiet", "add", "../lib", "lib"]);
            git(&path, &["commit", "-q", "-m", "add lib"]);
            NewMember {
                repo_root: path,
                branch: "feat".into(),
                dir: root.join(format!("{name}--feat")),
            }
        });
        let create = Request::CreateMembers {
            task: "feat".into(),
            members: members.to_vec(),
            source: None,
            join: false,
            env: Default::default(),
            from: None,
            project: None,
            starts: false,
        };
        let resp = request(&sock, &create).await;
        assert!(matches!(resp, Response::Task { .. }), "{resp:?}");
        // Nothing to lose: build output, a submodule as it was cloned.
        let [api, web] = &members;
        for m in [api, web] {
            git(&m.dir, &["submodule", "--quiet", "update", "--init"]);
            std::fs::create_dir_all(m.dir.join("build/out")).unwrap();
            std::fs::write(m.dir.join("build/out/app.o"), "x").unwrap();
        }
        work(&web.dir);

        let reports = |resp: Response| -> Vec<WorktreeReport> {
            match resp {
                Response::DropRefused { worktrees } => worktrees,
                other => panic!("{case}: expected DropRefused, got {other:?}"),
            }
        };
        for name in ["feat", "feat/web"] {
            let worktrees = reports(drop_it(&sock, name, false).await);
            assert_eq!(worktrees.len(), 1, "{case}: {worktrees:?}");
            assert_eq!(worktrees[0].path, web.dir, "{case}");
            let listed = [&worktrees[0].uncommitted[..], &worktrees[0].nested[..]].concat();
            assert_eq!(listed.len(), 1, "{case}: {listed:?}");
            assert!(listed[0].starts_with(lost), "{case}: {listed:?}");
            assert!(api.dir.exists() && web.dir.exists(), "{case}");
        }
        // The other member has nothing to lose.
        let resp = drop_it(&sock, "feat/api", false).await;
        assert!(matches!(resp, Response::Dropped { .. }), "{case}: {resp:?}");
        assert!(!api.dir.exists(), "{case}");

        let resp = drop_it(&sock, "feat/web", true).await;
        assert!(matches!(resp, Response::Dropped { .. }), "{case}: {resp:?}");
        assert!(!web.dir.exists(), "{case}");
    }
}
