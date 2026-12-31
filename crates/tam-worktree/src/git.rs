use anyhow::{bail, Context, Result};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variables that tie git to one repository whatever directory it runs
/// in (`git rev-parse --local-env-vars`). Git exports some of them to the
/// commands it runs: `git rebase --exec` and hooks run from a linked worktree
/// get `GIT_DIR` (and hooks an absolute `GIT_INDEX_FILE`). tam always gives
/// git the directory to work in, so an inherited one is never meant.
pub const LOCAL_ENV_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Remove [`LOCAL_ENV_VARS`] from `cmd`'s environment: for a process that
/// runs git where it is told to, e.g. `tam` started by a test.
pub fn without_local_env(cmd: &mut Command) -> &mut Command {
    for var in LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

thread_local! {
    /// The environment git runs with on this thread, set by [`with_env`].
    static ENV: RefCell<Option<BTreeMap<String, String>>> = const { RefCell::new(None) };
}

/// Run `f` with every git command it runs on this thread given `env` as its
/// environment (less [`LOCAL_ENV_VARS`]), instead of this process's: e.g. a
/// daemon running git for a client, so that hooks and filters (git-lfs) see
/// the client's `PATH` and credentials. `None`: this process's environment.
pub fn with_env<T>(env: Option<BTreeMap<String, String>>, f: impl FnOnce() -> T) -> T {
    /// Puts the previous environment back, also when `f` panics.
    struct Restore(Option<BTreeMap<String, String>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            ENV.with(|e| *e.borrow_mut() = previous);
        }
    }
    let _restore = Restore(ENV.with(|e| e.replace(env)));
    f()
}

/// A `git` command, in the environment [`with_env`] set, if any, never with
/// [`LOCAL_ENV_VARS`]: it acts on the directory it is given. Every git tam
/// runs is one of these, the tests' too.
pub fn command() -> Command {
    let mut cmd = Command::new("git");
    ENV.with(|e| {
        if let Some(env) = &*e.borrow() {
            cmd.env_clear().envs(env);
        }
    });
    without_local_env(&mut cmd);
    cmd
}

/// Check that git is available.
pub fn check_git_available() -> Result<()> {
    command()
        .arg("--version")
        .output()
        .context("git is not installed or not in PATH")?;
    Ok(())
}

/// Run a git command in the given directory and return stdout.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = command()
        .args(args)
        .current_dir(dir)
        .output()
        .context("git is not installed or not in PATH")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a git command and return its non-empty stdout lines, untrimmed
/// (porcelain formats carry meaning in leading spaces).
fn git_lines(dir: &Path, args: &[&str]) -> Result<Vec<String>> {
    let output = command()
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("cannot run git in {}", dir.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Run a git command and return its NUL-terminated stdout records (`-z`), as
/// bytes: paths may be anything.
pub(crate) fn git_records(dir: &Path, args: &[&str]) -> Result<Vec<Vec<u8>>> {
    let output = command()
        .args(args)
        .current_dir(dir)
        .output()
        .with_context(|| format!("cannot run git in {}", dir.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }

    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|r| !r.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// Resolve the toplevel of the current working tree (the checkout root).
/// For the main repo this is the repo root; for a worktree it's the worktree directory.
pub fn toplevel(dir: &Path) -> Result<PathBuf> {
    let tl = git(dir, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(tl))
}

/// Resolve the main repository root (the common dir for worktrees).
pub fn repo_root(dir: &Path) -> Result<PathBuf> {
    let common_dir = git(dir, &["rev-parse", "--git-common-dir"])?;
    let git_common = PathBuf::from(&common_dir);

    // git-common-dir returns the .git dir; we want its parent
    let root = if git_common.is_absolute() {
        git_common
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or(git_common)
    } else {
        let abs = dir.join(&git_common);
        abs.canonicalize()?
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or(abs)
    };

    Ok(root)
}

/// Run `git fetch --quiet`.
pub fn fetch(dir: &Path) -> Result<()> {
    // fetch may fail if there's no remote, that's ok
    let _ = git(dir, &["fetch", "--quiet"]);
    Ok(())
}

/// Check if a local branch exists.
pub fn local_branch_exists(dir: &Path, name: &str) -> Result<bool> {
    let result = git(
        dir,
        &["show-ref", "--verify", &format!("refs/heads/{}", name)],
    );
    Ok(result.is_ok())
}

/// Check if a remote tracking branch exists (origin/<name>).
pub fn remote_branch_exists(dir: &Path, name: &str) -> Result<bool> {
    let result = git(
        dir,
        &[
            "show-ref",
            "--verify",
            &format!("refs/remotes/origin/{}", name),
        ],
    );
    Ok(result.is_ok())
}

/// Whether a remote, `origin` or another, has a branch `name`, as of the last
/// fetch.
pub fn on_a_remote(dir: &Path, name: &str) -> Result<bool> {
    let refs = format!("refs/remotes/*/{name}");
    Ok(!git(dir, &["for-each-ref", "--count=1", &refs])?.is_empty())
}

/// Detect the default branch via origin/HEAD, falling back to main then master.
pub fn default_branch(dir: &Path) -> Result<String> {
    // Try origin/HEAD
    if let Ok(output) = git(dir, &["symbolic-ref", "refs/remotes/origin/HEAD"]) {
        if let Some(branch) = output.strip_prefix("refs/remotes/origin/") {
            return Ok(branch.to_string());
        }
    }

    // Fallback: check if main exists
    if remote_branch_exists(dir, "main")? || local_branch_exists(dir, "main")? {
        return Ok("main".to_string());
    }

    // Fallback: check if master exists
    if remote_branch_exists(dir, "master")? || local_branch_exists(dir, "master")? {
        return Ok("master".to_string());
    }

    bail!("could not detect default branch")
}

/// Add a worktree.
pub fn worktree_add(dir: &Path, target: &Path, branch: &str) -> Result<()> {
    git(dir, &["worktree", "add", &target.to_string_lossy(), branch])?;
    Ok(())
}

/// How many commits only `a` has, and only `b` has.
pub fn commits_apart(dir: &Path, a: &str, b: &str) -> Result<(u32, u32)> {
    let range = format!("{a}...{b}");
    let counts = git(dir, &["rev-list", "--left-right", "--count", &range])?;
    let mut counts = counts.split_whitespace().map(str::parse::<u32>);
    match (counts.next(), counts.next()) {
        (Some(Ok(a)), Some(Ok(b))) => Ok((a, b)),
        _ => bail!("cannot compare {a} and {b}"),
    }
}

/// Add a worktree with a new branch. It tracks nothing, also when it starts
/// from a remote branch: it is not that branch.
pub fn worktree_add_new_branch(
    dir: &Path,
    target: &Path,
    branch: &str,
    start_point: &str,
) -> Result<()> {
    git(
        dir,
        &[
            "worktree",
            "add",
            "--no-track",
            "-b",
            branch,
            &target.to_string_lossy(),
            start_point,
        ],
    )?;
    Ok(())
}

/// Remove a worktree.
pub fn worktree_remove(dir: &Path, target: &Path) -> Result<()> {
    git(dir, &["worktree", "remove", &target.to_string_lossy()])?;
    Ok(())
}

/// Force-remove a worktree (allows dirty/locked worktrees).
pub fn worktree_remove_force(dir: &Path, target: &Path) -> Result<()> {
    git(
        dir,
        &["worktree", "remove", "--force", &target.to_string_lossy()],
    )?;
    Ok(())
}

/// Delete a local branch: `git branch -d` (refused unless merged), or
/// `git branch -D` with `force`.
pub fn delete_branch(dir: &Path, name: &str, force: bool) -> Result<()> {
    git(dir, &["branch", if force { "-D" } else { "-d" }, name])?;
    Ok(())
}

/// Branch checked out in the working tree at `dir`, `None` on a detached HEAD.
pub fn current_branch(dir: &Path) -> Result<Option<String>> {
    let branch = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok((branch != "HEAD").then_some(branch))
}

/// Uncommitted changes in the working tree at `dir`, as `git status
/// --porcelain` lines: modified, staged and untracked files (untracked
/// directories collapsed), ignored files left out, whatever the user's
/// configuration hides from their own `git status`. A submodule is listed
/// when it is on another commit, not for the changes in it: see
/// [`crate::losses`], also for the edits the index hides.
pub fn uncommitted_changes(dir: &Path) -> Result<Vec<String>> {
    git_lines(
        dir,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )
}

/// Commits (`<short sha> <subject>`) of HEAD and the local branches of the
/// repository at `dir` that are neither on a remote-tracking branch nor in
/// the history of `known` commits (ids it does not have are ignored).
pub(crate) fn commits_on_no_remote(dir: &Path, known: &[String]) -> Result<Vec<String>> {
    let head = resolves(dir, "HEAD");
    if !head && git_lines(dir, &["for-each-ref", "--count=1", "refs/heads"])?.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["log", "--ignore-missing", "--format=%h %s"];
    args.extend(head.then_some("HEAD"));
    args.extend(["--branches", "--not", "--remotes"]);
    args.extend(known.iter().map(String::as_str));
    git_lines(dir, &args)
}

/// The stashes of the repository at `dir` (`<short sha> <description>`).
pub(crate) fn stashes(dir: &Path) -> Result<Vec<String>> {
    git_lines(dir, &["stash", "list", "--format=%h %gs"])
}

/// The git directory of the working tree at `dir`: a linked worktree's or a
/// submodule's own.
pub(crate) fn git_dir(dir: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(
        dir,
        &["rev-parse", "--absolute-git-dir"],
    )?))
}

/// Commits (`<short sha> <subject>`, newest first) reachable from the HEAD of
/// the working tree at `dir` and from no branch other than `branch`, no tag
/// and no remote-tracking branch: the commits only `branch` (or a detached
/// HEAD) holds.
pub fn commits_only_on(dir: &Path, branch: Option<&str>) -> Result<Vec<String>> {
    let exclude = branch.map(|b| format!("--exclude={b}"));
    let mut args = vec!["log", "--format=%h %s", "HEAD", "--not"];
    args.extend(exclude.as_deref());
    args.extend(["--branches", "--tags", "--remotes"]);
    git_lines(dir, &args)
}

/// List worktrees. Returns list of worktree paths.
pub fn worktree_list(dir: &Path) -> Result<Vec<PathBuf>> {
    let output = git(dir, &["worktree", "list", "--porcelain"])?;
    let paths = output
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect();
    Ok(paths)
}

/// The repository's common git directory (`.git` of the main checkout, or the
/// bare repository), from any of its worktrees.
pub fn common_dir(dir: &Path) -> Result<PathBuf> {
    let common = PathBuf::from(git(dir, &["rev-parse", "--git-common-dir"])?);
    if common.is_absolute() {
        Ok(common)
    } else {
        Ok(dir.join(common).canonicalize()?)
    }
}

/// Whether the index of the worktree whose git directory is `git_dir` has
/// staged changes (differs from its HEAD). Needs no working tree: it also
/// reads the index of a worktree whose directory is gone.
pub fn has_staged_changes(git_dir: &Path) -> Result<bool> {
    let output = command()
        .arg("--git-dir")
        .arg(git_dir)
        .args(["diff", "--cached", "--quiet"])
        .current_dir(git_dir)
        .output()
        .context("git is not installed or not in PATH")?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!(
            "cannot read the index of {}: {}",
            git_dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// A worktree of a repository, as `git worktree list --porcelain` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    /// Its directory, as git recorded it (absolute, symlinks resolved).
    pub path: PathBuf,
    /// Branch checked out there; `None` on a detached HEAD (also during a
    /// rebase) and for a bare repository.
    pub branch: Option<String>,
    /// The bare repository itself (no working tree).
    pub bare: bool,
    /// Locked (`git worktree lock`): git refuses to remove or prune it.
    pub locked: bool,
    /// Git would prune it, e.g. its directory is gone. Older git versions do
    /// not report it: check the directory instead.
    pub prunable: bool,
}

/// The worktrees of the repository containing `dir`, main checkout first.
pub fn worktree_entries(dir: &Path) -> Result<Vec<WorktreeEntry>> {
    let mut entries: Vec<WorktreeEntry> = Vec::new();
    for line in git_lines(dir, &["worktree", "list", "--porcelain"])? {
        let (key, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        if key == "worktree" {
            entries.push(WorktreeEntry {
                path: PathBuf::from(value),
                branch: None,
                bare: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue;
        };
        match key {
            "branch" => {
                entry.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).into())
            }
            "bare" => entry.bare = true,
            "locked" => entry.locked = true,
            "prunable" => entry.prunable = true,
            _ => {} // HEAD <sha>, detached
        }
    }
    Ok(entries)
}

/// Commits (`<short sha> <subject>`, newest first) of the local branch
/// `branch` that no other branch, tag or remote-tracking branch holds: what
/// deleting it loses. Needs no worktree.
pub fn branch_commits_only_on(dir: &Path, branch: &str) -> Result<Vec<String>> {
    let tip = format!("refs/heads/{branch}");
    // Relative to refs/heads/, as `--branches` takes it.
    let exclude = format!("--exclude={branch}");
    git_lines(
        dir,
        &[
            "log",
            "--format=%h %s",
            &tip,
            "--not",
            &exclude,
            "--branches",
            "--tags",
            "--remotes",
        ],
    )
}

/// Whether `rev` names a commit in the repository containing `dir`.
pub fn resolves(dir: &Path, rev: &str) -> bool {
    git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Create a real git repo with an initial commit.
    fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init"]).unwrap();
        git(path, &["config", "user.email", "test@test.com"]).unwrap();
        git(path, &["config", "user.name", "Test"]).unwrap();
        // Create initial commit so we have a branch
        fs::write(path.join("README.md"), "# test").unwrap();
        git(path, &["add", "."]).unwrap();
        git(path, &["commit", "-m", "init"]).unwrap();
    }

    #[test]
    fn test_with_env_is_the_whole_environment_of_git_on_this_thread() {
        let tmp = TempDir::new().unwrap();
        init_repo(tmp.path());
        let mut env: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        env.insert("GIT_AUTHOR_NAME".into(), "From Env".into());

        let ident = with_env(Some(env), || {
            git(tmp.path(), &["var", "GIT_AUTHOR_IDENT"]).unwrap()
        });
        assert!(ident.starts_with("From Env <"), "{ident}");
        // Only within: then this process's environment again.
        let ident = git(tmp.path(), &["var", "GIT_AUTHOR_IDENT"]).unwrap();
        assert!(ident.starts_with("Test <"), "{ident}");
    }

    #[test]
    fn test_git_acts_on_its_directory_whatever_git_dir_says() {
        let tmp = TempDir::new().unwrap();
        let (here, other) = (tmp.path().join("here"), tmp.path().join("other"));
        init_repo(&here);
        init_repo(&other);

        // In an environment given with `with_env`.
        let mut env: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let other_git = other.join(".git").to_string_lossy().into_owned();
        env.insert("GIT_DIR".into(), other_git.clone());
        env.insert("GIT_INDEX_FILE".into(), format!("{other_git}/index"));
        with_env(Some(env), || git(&here, &["branch", "x"]).unwrap());
        assert!(local_branch_exists(&here, "x").unwrap());
        assert!(!local_branch_exists(&other, "x").unwrap());

        // In this process's (set for a whole process in tam-cli's
        // tests/git_dir.rs): every variable is removed.
        let removed: Vec<_> = command()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for var in LOCAL_ENV_VARS {
            assert!(removed.iter().any(|r| r == var), "{var} is passed to git");
        }
    }

    #[test]
    fn test_repo_root_regular_repo() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myrepo");
        init_repo(&repo);

        let root = repo_root(&repo).unwrap();
        assert_eq!(root.canonicalize().unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn test_repo_root_from_worktree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myrepo");
        init_repo(&repo);

        let wt_path = tmp.path().join("myrepo--feature");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                &wt_path.to_string_lossy(),
            ],
        )
        .unwrap();

        let root = repo_root(&wt_path).unwrap();
        assert_eq!(root.canonicalize().unwrap(), repo.canonicalize().unwrap());
    }

    #[test]
    fn test_local_branch_exists() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        // The default branch (main or master) should exist
        let default = git(&repo, &["branch", "--show-current"]).unwrap();
        assert!(local_branch_exists(&repo, &default).unwrap());
        assert!(!local_branch_exists(&repo, "nonexistent-branch").unwrap());
    }

    #[test]
    fn test_local_branch_exists_after_create() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        git(&repo, &["branch", "feature-x"]).unwrap();
        assert!(local_branch_exists(&repo, "feature-x").unwrap());
    }

    #[test]
    fn test_default_branch_fallback_to_main() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        // Ensure we're on main
        let _ = git(&repo, &["branch", "-M", "main"]);

        let branch = default_branch(&repo).unwrap();
        assert!(branch == "main" || branch == "master");
    }

    #[test]
    fn test_worktree_add_and_list() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let wt_path = tmp.path().join("repo--feature");
        worktree_add_new_branch(&repo, &wt_path, "feature", "HEAD").unwrap();

        let worktrees = worktree_list(&repo).unwrap();
        assert!(worktrees.len() >= 2); // main + the new worktree
        let wt_canonical = wt_path.canonicalize().unwrap();
        assert!(
            worktrees
                .iter()
                .any(|p| p.canonicalize().unwrap_or_default() == wt_canonical),
            "worktree list should contain the new worktree"
        );
    }

    #[test]
    fn test_worktree_add_existing_branch() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        git(&repo, &["branch", "existing-branch"]).unwrap();

        let wt_path = tmp.path().join("repo--existing");
        worktree_add(&repo, &wt_path, "existing-branch").unwrap();

        assert!(wt_path.exists());
        let worktrees = worktree_list(&repo).unwrap();
        assert!(worktrees.len() >= 2);
    }

    #[test]
    fn test_worktree_remove() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        let wt_path = tmp.path().join("repo--feature");
        worktree_add_new_branch(&repo, &wt_path, "feature", "HEAD").unwrap();
        assert!(wt_path.exists());

        worktree_remove(&repo, &wt_path).unwrap();
        assert!(!wt_path.exists());
    }

    #[test]
    fn test_worktree_entries() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let _ = git(&repo, &["branch", "-M", "main"]);
        let path = |name: &str| tmp.path().canonicalize().unwrap().join(name);
        for name in ["feat/x", "detached", "locked", "deleted"] {
            let wt = tmp.path().join(name.replace('/', "-"));
            worktree_add_new_branch(&repo, &wt, name, "HEAD").unwrap();
        }
        git(&path("detached"), &["checkout", "-q", "--detach"]).unwrap();
        git(
            &repo,
            &["worktree", "lock", "--reason", "usb disk", "../locked"],
        )
        .unwrap();
        fs::remove_dir_all(path("deleted")).unwrap();

        let entries = worktree_entries(&repo).unwrap();
        let summary: Vec<(PathBuf, Option<&str>, bool, bool)> = entries
            .iter()
            .map(|e| (e.path.clone(), e.branch.as_deref(), e.locked, e.bare))
            .collect();
        assert_eq!(
            summary,
            // Main checkout first, then by path.
            [
                (path("repo"), Some("main"), false, false),
                (path("deleted"), Some("deleted"), false, false),
                (path("detached"), None, false, false),
                (path("feat-x"), Some("feat/x"), false, false),
                (path("locked"), Some("locked"), true, false),
            ]
        );
        assert!(entries[1].prunable, "{:?}", entries[1]);
        assert!(!entries[3].prunable);
        // Asked from a linked worktree, the list is the same.
        assert_eq!(worktree_entries(&path("feat-x")).unwrap(), entries);
    }

    #[test]
    fn test_fetch_no_remote() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);

        // Should not error even without a remote
        fetch(&repo).unwrap();
    }
}
