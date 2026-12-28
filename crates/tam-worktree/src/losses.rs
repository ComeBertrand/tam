//! What removing a worktree loses that `git status` does not say there:
//! edits its index hides (files marked `assume-unchanged` or
//! `skip-worktree`), and the work of the repositories inside it, its
//! submodules and the ones under ignored directories.
//!
//! An ignored file is no work (build output), nor is a repository with
//! nothing of its own: build tools clone dependencies into ignored
//! directories. A repository has work when its files have uncommitted
//! changes, or when its git directory goes with the worktree (a submodule's
//! is in the worktree's own) and holds commits that came from nowhere else.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};

use crate::git;

/// See [`find`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Losses {
    /// Uncommitted changes, as `git status --porcelain` lines with paths
    /// from the worktree's root: edits its index hides, and the changes in
    /// the repositories inside it.
    pub uncommitted: Vec<String>,
    /// Commits and stashes that go with the repositories inside it
    /// (`<path>: <short sha> <subject>`).
    pub commits: Vec<String>,
}

/// What removing `worktree` (the root of a linked worktree) loses that its
/// `git status` does not list. A part that cannot be checked is reported as
/// a change, saying why. Read-only.
///
/// Reads the names in every ignored directory (as removing them does), and
/// the content of the hidden files only.
pub fn find(worktree: &Path) -> Losses {
    let mut losses = Losses::default();
    // What goes with the worktree: its directory, and its git directory.
    let removed: Vec<PathBuf> = [Ok(worktree.to_path_buf()), git::git_dir(worktree)]
        .into_iter()
        .flatten()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    inside(worktree, Path::new(""), &removed, &mut losses);
    losses
}

/// The losses of the working tree at `dir` (`at` in the worktree) its status
/// does not list.
fn inside(dir: &Path, at: &Path, removed: &[PathBuf], losses: &mut Losses) {
    let mut repos = Vec::new();
    let result = Index::read(dir).and_then(|index| {
        for (path, flag) in edited(dir, &index.hidden)? {
            let path = at.join(path);
            losses
                .uncommitted
                .push(format!(" M {} ({flag})", path.display()));
        }
        repos.extend(index.submodules);
        Ok(())
    });
    let result = result.and_then(|()| {
        for ignored in ignored_dirs(dir)? {
            find_repos(dir, ignored, &mut repos);
        }
        Ok(())
    });
    if let Err(e) = result {
        losses.uncommitted.push(cannot_check(at, &e));
    }
    for repo in repos {
        let at = at.join(&repo);
        let dir = dir.join(&repo);
        if let Err(e) = repository(&dir, &at, removed, losses) {
            losses.uncommitted.push(cannot_check(&at, &e));
        }
        inside(&dir, &at, removed, losses);
    }
}

fn cannot_check(at: &Path, e: &anyhow::Error) -> String {
    let at = if at.as_os_str().is_empty() {
        Path::new(".")
    } else {
        at
    };
    format!("?? {} (cannot be checked: {e:#})", at.display())
}

/// The work of the repository whose working tree is at `dir`: its status,
/// and the commits and stashes only it holds.
fn repository(dir: &Path, at: &Path, removed: &[PathBuf], losses: &mut Losses) -> Result<()> {
    for line in git::uncommitted_changes(dir)? {
        // `XY <path>`
        let (state, path) = line.split_at_checked(3).unwrap_or(("", &line));
        losses
            .uncommitted
            .push(format!("{state}{}/{path}", at.display()));
    }
    let common = git::common_dir(dir)?.canonicalize()?;
    let commits = if removed.iter().any(|r| common.starts_with(r)) {
        let mut commits = own_commits(dir, &common)?;
        commits.extend(git::stashes(dir)?);
        commits
    } else if git::resolves(dir, "HEAD") && git::current_branch(dir)?.is_none() {
        // A worktree of a repository that stays: it keeps its branches.
        git::commits_only_on(dir, None)?
    } else {
        Vec::new()
    };
    losses.commits.extend(
        commits
            .into_iter()
            .map(|commit| format!("{}: {commit}", at.display())),
    );
    Ok(())
}

/// Commits of HEAD and the local branches that came from no other
/// repository, as far as this one can tell.
fn own_commits(dir: &Path, common: &Path) -> Result<Vec<String>> {
    let mut known = fetched(dir, common);
    // The commits a shallow clone ends at came with it.
    if let Ok(shallow) = fs::read_to_string(common.join("shallow")) {
        known.extend(shallow.lines().map(str::to_string));
    }
    git::commits_on_no_remote(dir, &known)
}

/// Commits HEAD was on before anything was made in this repository, so that
/// came from another one: a submodule's pinned commit is often on no branch
/// of its remote (fetched by its id), and a tag may be too. Read from the
/// reflog, from the repository's start up to the first entry that may have
/// made a commit. A commit made without HEAD moving does not show there: not
/// with linked worktrees, which have a HEAD of their own.
fn fetched(dir: &Path, common: &Path) -> Vec<String> {
    let has_worktrees =
        fs::read_dir(common.join("worktrees")).is_ok_and(|mut d| d.next().is_some());
    let log = git::git_dir(dir)
        .and_then(|git_dir| Ok(fs::read_to_string(git_dir.join("logs").join("HEAD"))?));
    let Ok(log) = log else {
        return Vec::new();
    };
    // `<old> <new> <who> <when>\t<message>`; a log cut by expiry does not
    // start from nothing.
    let from_the_start = log.bytes().take_while(|b| *b != b' ').all(|b| b == b'0');
    if has_worktrees || !from_the_start {
        return Vec::new();
    }
    log.lines()
        .map_while(|line| {
            let (ids, message) = line.split_once('\t')?;
            let moved = ["clone: ", "checkout: ", "reset: "]
                .iter()
                .any(|m| message.starts_with(m))
                || message.ends_with(": Fast-forward");
            moved.then(|| ids.split(' ').nth(1).map(str::to_string))?
        })
        .collect()
}

/// What `git ls-files` says of a working tree's index.
#[derive(Default)]
struct Index {
    /// Files whose changes git does not look at.
    hidden: Vec<Hidden>,
    /// Checked out submodules.
    submodules: Vec<PathBuf>,
}

struct Hidden {
    path: OsString,
    /// Its mode and object id, as `<mode> <id>`.
    entry: String,
    flag: &'static str,
}

impl Index {
    fn read(dir: &Path) -> Result<Self> {
        let mut index = Self::default();
        // `<tag> <mode> <id> <stage>\t<path>`
        for line in git::git_records(dir, &["ls-files", "-v", "--stage", "-z"])? {
            let Some(tab) = line.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let path = OsStr::from_bytes(&line[tab + 1..]);
            let head = String::from_utf8_lossy(&line[..tab]);
            let mut words = head.split(' ');
            let (Some(tag), Some(mode), Some(id)) = (words.next(), words.next(), words.next())
            else {
                continue;
            };
            if mode == "160000" {
                if dir.join(path).join(".git").symlink_metadata().is_ok() {
                    index.submodules.push(path.into());
                }
                continue;
            }
            let flag = match tag {
                "S" | "s" => "skip-worktree",
                t if t.starts_with(|c: char| c.is_ascii_lowercase()) => "assume-unchanged",
                _ => continue,
            };
            // Absent: a sparse checkout, or a deletion, which loses nothing.
            if dir.join(path).symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                index.hidden.push(Hidden {
                    path: path.into(),
                    entry: format!("{mode} {id}"),
                    flag,
                });
            }
        }
        Ok(index)
    }
}

/// The `hidden` files whose content is not the index's. Compared by git
/// itself (line endings, filters), through an index of its own that has
/// these files only, without their flags.
fn edited(dir: &Path, hidden: &[Hidden]) -> Result<Vec<(PathBuf, &'static str)>> {
    if hidden.is_empty() {
        return Ok(Vec::new());
    }
    let tmp = tempfile::tempdir().context("cannot check the files hidden from git")?;
    let command = |args: &[&str]| {
        let mut cmd = git::command();
        // Nothing of the user's that would hide them again, or write next
        // to the worktree's index.
        for config in [
            "core.ignoreStat=false",
            "core.fsmonitor=false",
            "core.splitIndex=false",
        ] {
            cmd.args(["-c", config]);
        }
        cmd.args(args)
            .current_dir(dir)
            .env("GIT_INDEX_FILE", tmp.path().join("index"));
        cmd
    };
    let mut entries = Vec::new();
    for h in hidden {
        entries.extend_from_slice(h.entry.as_bytes());
        entries.push(b'\t');
        entries.extend_from_slice(h.path.as_bytes());
        entries.push(0);
    }
    let mut child = command(&["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run git")?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(&entries));
    if !child.wait()?.success() || written.is_err() {
        bail!("git cannot compare the files hidden from it");
    }
    // Says by its status that some differ.
    command(&["update-index", "-q", "--refresh"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    let output = command(&["diff-files", "--name-only", "-z"]).output()?;
    if !output.status.success() {
        bail!(
            "git diff-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let flags: HashMap<&[u8], &'static str> =
        hidden.iter().map(|h| (h.path.as_bytes(), h.flag)).collect();
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter_map(|path| {
            let flag = flags.get(path)?;
            Some((PathBuf::from(OsStr::from_bytes(path)), *flag))
        })
        .collect())
}

/// The directories git ignores in the working tree at `dir`, relative to it.
fn ignored_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let records = git::git_records(
        dir,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=normal",
            "--ignored=matching",
        ],
    )?;
    Ok(records
        .into_iter()
        .filter_map(|r| {
            let path = r.strip_prefix(b"!! ")?.strip_suffix(b"/")?;
            Some(PathBuf::from(OsString::from_vec(path.to_vec())))
        })
        .collect())
}

/// Add the repositories in `start` (a directory in `root`, itself included)
/// to `repos`, not looking into them. Links are not followed; a directory
/// that cannot be read is passed over (nor can it be removed).
fn find_repos(root: &Path, start: PathBuf, repos: &mut Vec<PathBuf>) {
    let mut left = vec![start];
    while let Some(at) = left.pop() {
        let dir = root.join(&at);
        // A `.git` that git does not take for a repository's (a fixture, a
        // worktree whose repository is gone) is an ignored file.
        if dir.join(".git").symlink_metadata().is_ok() && is_repo_root(&dir) {
            repos.push(at);
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        left.extend(
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| at.join(e.file_name())),
        );
    }
}

fn is_repo_root(dir: &Path) -> bool {
    let resolved = |p: &Path| p.canonicalize().ok();
    git::toplevel(dir).is_ok_and(|top| resolved(&top).is_some() && resolved(&top) == resolved(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = git::command()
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
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init(dir: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        for (file, text) in files {
            fs::write(dir.join(file), text).unwrap();
        }
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    }

    /// A repository `app` ignoring `build/` and its worktree `wt`.
    fn worktree() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("app");
        init(
            &repo,
            &[
                (".gitignore", "build/\n"),
                ("conf", "a\n"),
                ("other", "a\n"),
            ],
        );
        let wt = tmp.path().join("wt");
        git(&repo, &["worktree", "add", "-q", "-b", "feat", "../wt"]);
        (tmp, repo, wt)
    }

    /// The same, with a submodule `lib` pinned at a commit on no branch of
    /// its remote (it was, when it was pinned).
    fn with_submodule() -> (TempDir, PathBuf, PathBuf) {
        let (tmp, repo, wt) = worktree();
        let lib = tmp.path().join("lib-remote");
        init(&lib, &[("lib.c", "1\n")]);
        git(&lib, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        git(&lib, &["checkout", "-q", "-b", "gone"]);
        git(&lib, &["commit", "-q", "--allow-empty", "-m", "squashed"]);
        let pin = git(&lib, &["rev-parse", "HEAD"]);
        git(&lib, &["checkout", "-q", "main"]);
        git(&lib, &["branch", "-q", "-D", "gone"]);
        git(
            &wt,
            &["submodule", "--quiet", "add", "../lib-remote", "lib"],
        );
        git(&wt.join("lib"), &["fetch", "-q", "origin", &pin]);
        git(&wt.join("lib"), &["checkout", "-q", &pin]);
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", "add lib"]);
        // As a clone of the repository gets it: a fresh worktree.
        git(&repo, &["worktree", "remove", "--force", "../wt"]);
        git(&repo, &["worktree", "add", "-q", "../wt", "feat"]);
        git(&wt, &["submodule", "--quiet", "update", "--init"]);
        assert_eq!(git(&wt.join("lib"), &["rev-parse", "HEAD"]), pin);
        (tmp, repo, wt)
    }

    #[test]
    fn untracked_files_whatever_the_users_config() {
        let (_tmp, repo, wt) = with_submodule();
        git(&repo, &["config", "status.showUntrackedFiles", "no"]);
        git(
            &wt.join("lib"),
            &["config", "status.showUntrackedFiles", "no"],
        );
        git(&repo, &["config", "diff.ignoreSubmodules", "all"]);
        fs::write(wt.join("new"), "x").unwrap();
        fs::write(wt.join("lib/new"), "x").unwrap();
        assert_eq!(git::uncommitted_changes(&wt).unwrap(), ["?? new"]);
        assert_eq!(find(&wt).uncommitted, ["?? lib/new"]);
    }

    #[test]
    fn edits_hidden_by_the_index() {
        let (_tmp, repo, wt) = worktree();
        // Would mark the files of any index git writes.
        git(&repo, &["config", "core.ignoreStat", "true"]);
        git(&repo, &["config", "core.autocrlf", "true"]);
        git(&wt, &["update-index", "--assume-unchanged", "conf"]);
        git(&wt, &["update-index", "--skip-worktree", "other"]);
        assert_eq!(find(&wt), Losses::default());
        // The same content, as git sees it.
        fs::write(wt.join("conf"), "a\r\n").unwrap();
        assert_eq!(find(&wt), Losses::default());

        fs::write(wt.join("conf"), "mine\n").unwrap();
        fs::write(wt.join("other"), "mine\n").unwrap();
        assert!(git::uncommitted_changes(&wt).unwrap().is_empty());
        assert_eq!(
            find(&wt).uncommitted,
            [" M conf (assume-unchanged)", " M other (skip-worktree)"]
        );
        // Read-only: still hidden, and still so once more.
        assert!(git::uncommitted_changes(&wt).unwrap().is_empty());
        assert_eq!(find(&wt).uncommitted.len(), 2);
    }

    #[test]
    fn a_sparse_checkout_loses_nothing() {
        let (_tmp, _repo, wt) = worktree();
        git(&wt, &["sparse-checkout", "set", "--no-cone", "/conf"]);
        assert!(!wt.join("other").exists());
        assert_eq!(find(&wt), Losses::default());
    }

    #[test]
    fn submodule_commits_pushed_nowhere() {
        let (_tmp, _repo, wt) = with_submodule();
        let lib = wt.join("lib");
        // Its pin is on no branch of the remote, and is no work of its own.
        assert_eq!(find(&wt), Losses::default());

        git(&lib, &["commit", "-q", "--allow-empty", "-m", "local"]);
        // Pinned by the branch, which keeps no commit of it.
        git(&wt, &["commit", "-q", "-a", "-m", "bump lib"]);
        assert!(git::uncommitted_changes(&wt).unwrap().is_empty());
        let losses = find(&wt);
        assert!(losses.uncommitted.is_empty(), "{losses:?}");
        let [commit] = losses.commits.as_slice() else {
            panic!("one commit expected: {losses:?}");
        };
        assert!(
            commit.starts_with("lib: ") && commit.ends_with(" local"),
            "{commit}"
        );

        // On another branch than HEAD's, and stashed.
        git(&lib, &["checkout", "-q", "-b", "wip"]);
        git(&lib, &["checkout", "-q", "HEAD^"]);
        fs::write(lib.join("lib.c"), "2\n").unwrap();
        git(&lib, &["stash", "-q"]);
        let commits = find(&wt).commits;
        assert_eq!(commits.len(), 2, "{commits:?}");
        assert!(commits[1].contains("WIP on"), "{commits:?}");
        git(&lib, &["stash", "drop", "-q"]);

        // Pushed: the remote has it.
        git(&lib, &["push", "-q", "origin", "wip"]);
        assert!(find(&wt).commits.is_empty());
    }

    #[test]
    fn without_a_reflog_a_commit_on_no_remote_branch_is_a_loss() {
        let (_tmp, _repo, wt) = with_submodule();
        let log = git::git_dir(&wt.join("lib")).unwrap().join("logs/HEAD");
        fs::remove_file(log).unwrap();
        let commits = find(&wt).commits;
        assert_eq!(commits.len(), 1, "{commits:?}");
        assert!(commits[0].ends_with(" squashed"), "{commits:?}");
    }

    #[test]
    fn repositories_in_ignored_directories() {
        let (tmp, _repo, wt) = worktree();
        // Build output, and a dependency a build tool cloned, on a tag.
        fs::create_dir_all(wt.join("build/out")).unwrap();
        fs::write(wt.join("build/out/app.o"), "x").unwrap();
        fs::create_dir_all(wt.join("build/fixture/.git")).unwrap();
        let dep = tmp.path().join("dep");
        init(&dep, &[("dep.c", "1\n")]);
        git(&dep, &["checkout", "-q", "--detach"]);
        git(&dep, &["commit", "-q", "--allow-empty", "-m", "release"]);
        git(&dep, &["tag", "v1"]);
        git(&dep, &["checkout", "-q", "main"]);
        let url = format!("file://{}", dep.display());
        git(&wt, &["clone", "-q", &url, "build/_deps/full"]);
        let full = wt.join("build/_deps/full");
        git(
            &full,
            &["-c", "advice.detachedHead=false", "checkout", "-q", "v1"],
        );
        let shallow = [
            "clone",
            "-q",
            "--depth=1",
            "--branch=v1",
            &url,
            "build/_deps/shallow",
        ];
        git(&wt, &shallow);
        assert_eq!(find(&wt), Losses::default());

        // One with work in it.
        let own = wt.join("build/deep/own");
        init(&own, &[("a", "1\n")]);
        fs::write(own.join("b"), "1\n").unwrap();
        fs::write(full.join("dep.c"), "2\n").unwrap();
        assert!(git::uncommitted_changes(&wt).unwrap().is_empty());
        let mut losses = find(&wt);
        losses.uncommitted.sort();
        assert_eq!(
            losses.uncommitted,
            [" M build/_deps/full/dep.c", "?? build/deep/own/b"]
        );
        assert_eq!(losses.commits.len(), 1, "{losses:?}");
        assert!(losses.commits[0].starts_with("build/deep/own: "));
    }

    #[test]
    fn a_worktree_inside_keeps_its_branch() {
        let (_tmp, repo, wt) = worktree();
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "side", "../wt/build/side"],
        );
        let side = wt.join("build/side");
        git(&side, &["commit", "-q", "--allow-empty", "-m", "kept"]);
        assert_eq!(find(&wt), Losses::default());
        // On no branch, its commits go.
        git(&side, &["checkout", "-q", "--detach"]);
        git(&side, &["commit", "-q", "--allow-empty", "-m", "detached"]);
        let commits = find(&wt).commits;
        assert_eq!(commits.len(), 1, "{commits:?}");
        assert!(commits[0].ends_with(" detached"));
    }
}
