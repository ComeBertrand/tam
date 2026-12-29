//! A worktree as it is now, as a git tree kept outside its repository: the
//! files git tracks, with their changes, staged or not, and the new ones it
//! does not ignore.
//!
//! Made on a copy of the worktree's index, and what the repository does not
//! have goes in a directory of the snapshot's own. The index, the branches,
//! the stash and the objects of the repository are left as they are: nothing
//! shows there, nothing goes with a push, no commit counts as held by it.
//! The rest of the tree is the repository's: git may prune there, after two
//! weeks by default, a file that was staged then changed again.
//!
//! Not in the tree: edits to files marked `assume-unchanged` or
//! `skip-worktree`, which git does not report; files that cannot be read;
//! what changed inside a submodule or another repository, but for the commit
//! it is on.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tempfile::TempDir;

use crate::git;

/// Overrides what in the user's configuration would run their hooks or file
/// monitor, write next to the worktree's index, refuse a file, wait for the
/// disk or add advice to git's errors. Their filters still run.
const CONFIG: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.splitIndex=false",
    "core.safecrlf=false",
    "core.fsync=none",
    "advice.addEmbeddedRepo=false",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Id of its tree.
    pub tree: String,
    /// The directory that holds what the repository lacks of it.
    pub store: PathBuf,
}

/// What a snapshot may hold and take: over it, there is none.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Changed and new files, and their bytes.
    pub files: usize,
    pub bytes: u64,
    /// A new file over this many bytes is not copied: a line with its size
    /// and the time it changed stands for it.
    pub new_file: u64,
    /// How many of those.
    pub large_files: usize,
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 20_000,
            bytes: 50 << 20,
            new_file: 5 << 20,
            large_files: 100,
            time: Duration::from_secs(30),
        }
    }
}

/// Take a snapshot of `worktree` (its root) into the directory `store`, which
/// is made readable by the user alone. An error leaves nothing in `store`.
/// Writes nothing in the repository.
pub fn take(worktree: &Path, store: &Path, limits: &Limits) -> Result<Snapshot> {
    take_in(worktree, store, limits).inspect_err(|_| {
        let _ = fs::remove_dir_all(objects(store));
    })
}

fn take_in(worktree: &Path, store: &Path, limits: &Limits) -> Result<Snapshot> {
    let until = Instant::now() + limits.time;
    let objects = objects(store);
    let cannot = || format!("cannot write in {}", store.display());
    // Without it, git does not take the worktree for a repository.
    fs::create_dir_all(&objects).with_context(cannot)?;
    fs::set_permissions(store, Permissions::from_mode(0o700)).with_context(cannot)?;
    let work = Work {
        worktree,
        borrowed: search_path(&[&git::common_dir(worktree)?.join("objects")]),
        objects,
        tmp: tempfile::tempdir_in(store).with_context(cannot)?,
        until,
        limit: limits.time,
    };
    let index = git::git_dir(worktree)?.join("index");
    match copy_index(&index, &work.index()) {
        // None yet: nothing is tracked.
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        copied => copied.with_context(|| format!("cannot copy {}", index.display()))?,
    }
    let large = work.large_files(limits)?;
    work.add_all(&large)?;
    work.stand_in(&large)?;
    // Not all of a partial clone's objects are there.
    let tree = work.git(&["write-tree", "--missing-ok"], None)?;
    Ok(Snapshot {
        tree: String::from_utf8_lossy(&tree).trim().to_string(),
        store: store.to_path_buf(),
    })
}

/// `git diff` from a snapshot of `worktree` to another one, run there: for
/// the caller to add options and paths to.
pub fn diff(worktree: &Path, from: &Snapshot, to: &Snapshot) -> Command {
    let stores = [objects(&from.store), objects(&to.store)];
    let mut cmd = git::command();
    cmd.args(["diff", &from.tree, &to.tree])
        .current_dir(worktree)
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            search_path(&[&stores[0], &stores[1]]),
        );
    cmd
}

/// Copy an index with its modification time: git compares the content of the
/// files that are no older than their index, as an edit within the same
/// second may leave a file's size and time as the index has them.
fn copy_index(index: &Path, to: &Path) -> std::io::Result<()> {
    let mut index = File::open(index)?;
    let written = index.metadata()?.modified()?;
    let mut copy = File::create(to)?;
    std::io::copy(&mut index, &mut copy)?;
    copy.set_modified(written)
}

fn objects(store: &Path) -> PathBuf {
    store.join("objects")
}

/// Object directories as `GIT_ALTERNATE_OBJECT_DIRECTORIES` takes them:
/// separated by `:`, one that has some or begins with `"` in C-style quotes.
fn search_path(dirs: &[&Path]) -> OsString {
    let mut out = Vec::new();
    for dir in dirs {
        if !out.is_empty() {
            out.push(b':');
        }
        let bytes = dir.as_os_str().as_bytes();
        if !bytes.contains(&b':') && !bytes.starts_with(b"\"") {
            out.extend_from_slice(bytes);
            continue;
        }
        out.push(b'"');
        for &b in bytes {
            if matches!(b, b'"' | b'\\') {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'"');
    }
    OsString::from_vec(out)
}

/// A new file too large to copy.
struct Large {
    path: OsString,
    /// What stands for it: another line once it changes, whatever its size.
    line: String,
}

/// A snapshot being taken.
struct Work<'a> {
    worktree: &'a Path,
    /// Where git writes objects, and where it finds the repository's.
    objects: PathBuf,
    borrowed: OsString,
    /// The copy of the index, and what git reads and says.
    tmp: TempDir,
    until: Instant,
    limit: Duration,
}

impl Work<'_> {
    fn index(&self) -> PathBuf {
        self.tmp.path().join("index")
    }

    /// Run git on the copy of the index, with the file `stdin`; its output.
    fn git<S: AsRef<OsStr>>(&self, args: &[S], stdin: Option<&Path>) -> Result<Vec<u8>> {
        self.git_or_status(args, stdin, 0)
    }

    /// As [`Self::git`], exiting with status `ok` being no failure either.
    fn git_or_status<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        stdin: Option<&Path>,
        ok: i32,
    ) -> Result<Vec<u8>> {
        let name = args[0].as_ref().to_string_lossy().into_owned();
        // Files, not pipes: nothing to read while it runs.
        let out = self.tmp.path().join("out");
        let err = self.tmp.path().join("err");
        let mut cmd = git::command();
        for config in CONFIG {
            cmd.args(["-c", config]);
        }
        // git-lfs keeps a copy of each file it cleans, by default in the
        // repository: here, with the temporary files. The tree has pointers.
        let mut lfs = OsString::from("lfs.storage=");
        lfs.push(self.tmp.path().join("lfs"));
        let mut child = cmd
            .arg("-c")
            .arg(lfs)
            .args(args)
            .current_dir(self.worktree)
            .env("GIT_INDEX_FILE", self.index())
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.borrowed)
            .stdin(match stdin {
                Some(path) => Stdio::from(File::open(path)?),
                None => Stdio::null(),
            })
            .stdout(File::create(&out)?)
            .stderr(File::create(&err)?)
            .spawn()
            .context("cannot run git")?;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= self.until {
                let _ = child.kill();
                let _ = child.wait();
                bail!("git {name} took too long (over {:?} in all)", self.limit);
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if !status.success() && status.code() != Some(ok) {
            let said = fs::read(&err).unwrap_or_default();
            let said = String::from_utf8_lossy(&said);
            let why = said.lines().rfind(|l| !l.trim().is_empty());
            bail!("git {name} failed: {}", why.unwrap_or("no reason given"));
        }
        Ok(fs::read(&out)?)
    }

    /// The new files too large to copy. An error when the worktree is over
    /// one of `limits`.
    fn large_files(&self, limits: &Limits) -> Result<Vec<Large>> {
        let list = |which: &str| {
            let mut paths = self
                .git(&["ls-files", "-z", which, "--exclude-standard"], None)?
                .split(|b| *b == 0)
                .filter(|path| !path.is_empty())
                .map(|path| OsString::from_vec(path.to_vec()))
                .collect::<Vec<_>>();
            // A file in conflict is there once per side.
            paths.dedup();
            anyhow::Ok(paths)
        };
        // `None`: deleted, or not a file (a link, a repository).
        let file = |path: &OsStr| {
            let meta = self.worktree.join(path).symlink_metadata().ok()?;
            meta.is_file().then_some(meta)
        };
        let changed = list("--modified")?;
        let new = list("--others")?;
        let files = changed.len() + new.len();
        if files > limits.files {
            bail!(
                "{files} files are changed, or new and not ignored: over {}",
                limits.files
            );
        }
        let mut bytes: u64 = changed.iter().filter_map(|p| Some(file(p)?.len())).sum();
        let mut large = Vec::new();
        for path in new {
            let Some(meta) = file(&path) else { continue };
            if meta.len() <= limits.new_file {
                bytes += meta.len();
                continue;
            }
            let line = format!(
                "Too large for tam to copy: {} bytes, changed at {}.{:09}\n",
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
            );
            large.push(Large { path, line });
        }
        if large.len() > limits.large_files {
            bail!(
                "{} new files that are not ignored have over {} MB each: over {}",
                large.len(),
                limits.new_file >> 20,
                limits.large_files
            );
        }
        if bytes > limits.bytes {
            bail!(
                "the files that are changed, or new and not ignored, have {} MB: over {}",
                bytes >> 20,
                limits.bytes >> 20
            );
        }
        Ok(large)
    }

    /// Have the copy of the index say what the worktree has, but for `large`
    /// files.
    fn add_all(&self, large: &[Large]) -> Result<()> {
        let mut pathspecs = b".\0".to_vec();
        for file in large {
            pathspecs.extend_from_slice(b":(exclude,top,literal)");
            pathspecs.extend_from_slice(file.path.as_bytes());
            pathspecs.push(0);
        }
        let list = self.tmp.path().join("pathspecs");
        fs::write(&list, pathspecs)?;
        let mut from = OsString::from("--pathspec-from-file=");
        from.push(&list);
        let args = [
            OsStr::new("add"),
            OsStr::new("--all"),
            OsStr::new("--ignore-errors"),
            &from,
            OsStr::new("--pathspec-file-nul"),
        ];
        // 1: all but the files it cannot read.
        self.git_or_status(&args, None, 1)?;
        Ok(())
    }

    /// Put the lines that stand for `large` files in the copy of the index.
    fn stand_in(&self, large: &[Large]) -> Result<()> {
        if large.is_empty() {
            return Ok(());
        }
        let mut args: Vec<OsString> = ["hash-object", "-w", "--no-filters", "--"]
            .map(OsString::from)
            .to_vec();
        for (i, file) in large.iter().enumerate() {
            let at = self.tmp.path().join(format!("large-{i}"));
            fs::write(&at, &file.line)?;
            args.push(at.into());
        }
        let ids = String::from_utf8_lossy(&self.git(&args, None)?).into_owned();
        let mut entries = Vec::new();
        for (id, file) in ids.lines().zip(large) {
            entries.extend_from_slice(format!("100644 {id} 0\t").as_bytes());
            entries.extend_from_slice(file.path.as_bytes());
            entries.push(0);
        }
        let list = self.tmp.path().join("entries");
        fs::write(&list, entries)?;
        let args = ["update-index", "-z", "--replace", "--index-info"];
        self.git(&args, Some(&list))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    /// A repository with a commit, and a linked worktree on branch `work`.
    struct Fixture {
        _tmp: TempDir,
        repo: PathBuf,
        dir: PathBuf,
        stores: PathBuf,
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = git::command()
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            // Not in the background, while the test looks.
            .args(["-c", "maintenance.auto=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    impl Fixture {
        /// With `files` in the commit.
        fn new(files: &[(&str, &str)]) -> Self {
            Self::in_dir("repo", files)
        }

        fn in_dir(name: &str, files: &[(&str, &str)]) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let repo = root.join(name);
            fs::create_dir(&repo).unwrap();
            run(&repo, &["init", "-q", "-b", "main"]);
            for (path, text) in files {
                write(repo.join(path), text);
            }
            run(&repo, &["add", "--all"]);
            run(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
            let dir = root.join("work");
            run(
                &repo,
                &["worktree", "add", "-q", dir.to_str().unwrap(), "-b", "work"],
            );
            Self {
                stores: root.join("stores"),
                _tmp: tmp,
                repo,
                dir,
            }
        }

        fn write(&self, path: &str, text: &str) {
            write(self.dir.join(path), text);
        }

        fn take(&self, name: &str) -> Snapshot {
            self.limited(name, &Limits::default()).unwrap()
        }

        fn limited(&self, name: &str, limits: &Limits) -> Result<Snapshot> {
            take(&self.dir, &self.stores.join(name), limits)
        }

        fn diff(&self, from: &Snapshot, to: &Snapshot, args: &[&str]) -> String {
            let out = diff(&self.dir, from, to).args(args).output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        }

        fn changed(&self, from: &Snapshot, to: &Snapshot) -> Vec<String> {
            self.diff(from, to, &["--name-status", "--no-renames"])
                .lines()
                .map(|l| l.replace('\t', " "))
                .collect()
        }

        /// Every file of the repository's git directory, by path, with its
        /// content.
        fn git_dir(&self) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut files = BTreeMap::new();
            let mut left = vec![self.repo.join(".git")];
            while let Some(dir) = left.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        left.push(path);
                    } else {
                        let content = fs::read(&path).unwrap();
                        files.insert(path, content);
                    }
                }
            }
            files
        }
    }

    #[test]
    fn says_what_changed_since_and_not_what_was_there_before() {
        let f = Fixture::new(&[
            ("a.txt", "one\n"),
            ("b.txt", "one\n"),
            ("gone.txt", "one\n"),
            ("same.txt", "one\n"),
            (".gitignore", "*.log\n"),
        ]);
        f.write("a.txt", "one\ntwo\n");
        f.write("b.txt", "one\nstaged\n");
        run(&f.dir, &["add", "b.txt"]);
        f.write("notes/new.txt", "new\n");
        fs::remove_file(f.dir.join("same.txt")).unwrap();
        let before = f.take("1");
        assert_eq!(f.take("again").tree, before.tree);

        f.write("a.txt", "one\ntwo\nthree\n");
        f.write("notes/new.txt", "newer\n");
        f.write("notes/other.txt", "other\n");
        f.write("build.log", "ignored\n");
        fs::remove_file(f.dir.join("gone.txt")).unwrap();
        // Staging and committing change nothing to it.
        run(&f.dir, &["add", "notes"]);
        run(
            &f.dir,
            &["commit", "-q", "-m", "notes, and what was staged"],
        );
        let after = f.take("2");
        assert_eq!(
            f.changed(&before, &after),
            [
                "M a.txt",
                "D gone.txt",
                "M notes/new.txt",
                "A notes/other.txt"
            ]
        );
        let patch = f.diff(&before, &after, &["--", "a.txt"]);
        assert!(patch.ends_with("one\n two\n+three"), "{patch}");
        assert_eq!(f.changed(&after, &f.take("3")), Vec::<String>::new());
    }

    #[test]
    fn only_the_user_can_read_it() {
        let f = Fixture::new(&[]);
        let store = f.stores.join("1");
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, Permissions::from_mode(0o755)).unwrap();
        f.write("secret.txt", "secret\n");
        f.take("1");
        let mode = fs::metadata(&store).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// The filter stands for git-lfs: it keeps what it is given where
    /// `lfs.storage` says, else in the git directory. Under another name: the
    /// machine may have git-lfs set up.
    #[test]
    fn git_lfs_keeps_nothing_in_the_repository() {
        let f = Fixture::new(&[(".gitattributes", "*.bin filter=large\n")]);
        let before = f.take("1");
        let clean = "dir=$(git config lfs.storage || git rev-parse --git-common-dir) && \
                     mkdir -p \"$dir\" && cat > \"$dir/kept\" && echo pointer";
        run(&f.repo, &["config", "filter.large.clean", clean]);
        f.write("large.bin", "large\n");
        let git_dir = f.git_dir();
        let after = f.take("2");
        assert_eq!(f.git_dir(), git_dir);
        let patch = f.diff(&before, &after, &[]);
        assert!(patch.ends_with("\n+pointer"), "{patch}");
        let left = fs::read_dir(f.stores.join("2")).unwrap();
        let left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["objects"]);
    }

    /// The index, the refs, the stash, the objects: all as they were; no
    /// hook of the user's runs; and drop's checks see none of it.
    #[test]
    fn leaves_the_repository_as_it_is() {
        let f = Fixture::new(&[("a.txt", "one\n"), ("b.txt", "one\n")]);
        let ran = f.stores.with_file_name("hook-ran");
        let hook = f.repo.join(".git/hooks/post-index-change");
        write(hook.clone(), &format!("#!/bin/sh\n: > {}\n", ran.display()));
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        for config in ["core.splitIndex", "core.untrackedCache", "add.ignoreErrors"] {
            run(&f.repo, &["config", config, "true"]);
        }
        run(&f.repo, &["config", "core.safecrlf", "true"]);
        run(&f.repo, &["config", "core.autocrlf", "input"]);
        f.write("a.txt", "stashed\n");
        run(&f.dir, &["stash", "-q"]);
        f.write("a.txt", "two\r\n");
        f.write("b.txt", "staged\n");
        run(&f.dir, &["add", "b.txt"]);
        f.write("new.txt", "new\n");
        run(&f.dir, &["commit", "-q", "-m", "not pushed"]);
        let _ = fs::remove_file(&ran);

        let before = f.git_dir();
        let status = run(&f.dir, &["--no-optional-locks", "status", "--porcelain"]);
        let snapshot = f.take("1");
        let after = f.git_dir();
        let paths = before.keys().chain(after.keys());
        let changed: Vec<_> = paths.filter(|p| before.get(*p) != after.get(*p)).collect();
        assert!(changed.is_empty(), "{changed:?}");
        assert!(!ran.exists(), "a hook ran");
        assert_eq!(status, " M a.txt\n?? new.txt");
        assert_eq!(
            run(&f.dir, &["--no-optional-locks", "status", "--porcelain"]),
            status
        );
        assert!(!git::resolves(
            &f.dir,
            &format!("{}^{{tree}}", snapshot.tree)
        ));
        assert_eq!(git::commits_only_on(&f.dir, Some("work")).unwrap().len(), 1);
        let left: Vec<_> = fs::read_dir(&snapshot.store)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["objects"]);
    }

    /// An edit that leaves the size and the time of a file as the index has
    /// them, being made within the second that wrote both.
    #[test]
    fn sees_an_edit_within_the_second_of_the_index() {
        let f = Fixture::new(&[("a.txt", "one\n")]);
        run(&f.repo, &["config", "core.trustctime", "false"]);
        let (file, index) = (
            f.dir.join("a.txt"),
            git::git_dir(&f.dir).unwrap().join("index"),
        );
        let then = std::time::SystemTime::now() - Duration::from_secs(10);
        let set = |path: &Path| {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(then).unwrap();
        };
        set(&file);
        run(&f.dir, &["update-index", "--refresh"]);
        let before = f.take("1");
        f.write("a.txt", "two\n");
        set(&file);
        set(&index);
        assert_eq!(f.changed(&before, &f.take("2")), ["M a.txt"]);
    }

    /// Files and directories in each other's place, a link, a conflict, a
    /// file that cannot be read, repositories inside: none stops it.
    #[test]
    fn takes_any_worktree() {
        let f = Fixture::new(&[("file", "1\n"), ("dir/in", "1\n"), ("both", "1\n")]);
        run(&f.dir, &["checkout", "-q", "-b", "theirs"]);
        f.write("both", "theirs\n");
        run(&f.dir, &["commit", "-q", "-a", "-m", "theirs"]);
        run(&f.dir, &["checkout", "-q", "work"]);
        f.write("both", "ours\n");
        run(&f.dir, &["commit", "-q", "-a", "-m", "ours"]);
        let before = f.take("1");

        let merge = git::command()
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["merge", "-q", "theirs"])
            .current_dir(&f.dir)
            .output()
            .unwrap();
        assert!(!merge.status.success(), "no conflict");
        fs::remove_file(f.dir.join("file")).unwrap();
        f.write("file/in", "2\n");
        fs::remove_dir_all(f.dir.join("dir")).unwrap();
        symlink("file", f.dir.join("dir")).unwrap();
        f.write("secret", "no one reads it\n");
        let secret = f.dir.join("secret");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        for (repo, commit) in [("empty-repo", false), ("other-repo", true)] {
            f.write(&format!("{repo}/x"), "x\n");
            run(&f.dir.join(repo), &["init", "-q"]);
            if commit {
                run(&f.dir.join(repo), &["add", "x"]);
                run(&f.dir.join(repo), &["commit", "-q", "-m", "x"]);
            }
        }
        // A name git would take for a pattern, or for several paths.
        f.write(":(top)*", "2\n");
        f.write("a\nb\u{e9}", "2\n");

        let after = f.take("2");
        let mut expected = vec![
            "A :(top)*",
            "A \"a\\nb\\303\\251\"",
            "M both",
            "A dir",
            "D dir/in",
            "D file",
            "A file/in",
            "A other-repo",
        ];
        if fs::read(&secret).is_ok() {
            // Run by root.
            expected.push("A secret");
        }
        assert_eq!(f.changed(&before, &after), expected);
        let conflict = f.diff(&before, &after, &["--", "both"]);
        assert!(conflict.contains("+<<<<<<< HEAD"), "{conflict}");
    }

    #[test]
    fn takes_a_worktree_with_nothing_in_it() {
        let f = Fixture::new(&[]);
        let empty = f.take("1");
        f.write("first", "1\n");
        assert_eq!(f.changed(&empty, &f.take("2")), ["A first"]);
        // No index at all: nothing was ever tracked.
        fs::remove_file(git::git_dir(&f.dir).unwrap().join("index")).unwrap();
        assert_eq!(f.changed(&empty, &f.take("3")), ["A first"]);
    }

    #[test]
    fn a_large_new_file_is_said_not_copied() {
        let f = Fixture::new(&[("tracked", "1\n")]);
        let limits = Limits {
            new_file: 1000,
            ..Limits::default()
        };
        let take = |name: &str| f.limited(name, &limits).unwrap();
        let before = take("1");
        f.write("data/:(big)*", &"x\n".repeat(1000));
        f.write("tracked", &"y\n".repeat(1000));
        let new = take("2");
        assert_eq!(f.changed(&before, &new), ["A data/:(big)*", "M tracked"]);
        let patch = f.diff(&before, &new, &["--", "data"]);
        assert!(
            patch.contains("+Too large for tam to copy: 2000 bytes, changed at "),
            "{patch}"
        );
        assert!(!patch.contains("+x"), "{patch}");
        // One git tracks is copied: git has versions of it already.
        let tracked = f.diff(&before, &new, &["--", "tracked"]);
        assert_eq!(tracked.matches("+y").count(), 1000);

        assert_eq!(new.tree, take("3").tree);
        // Written again, as large.
        std::thread::sleep(Duration::from_millis(20));
        f.write("data/:(big)*", &"z\n".repeat(1000));
        assert_eq!(f.changed(&new, &take("4")), ["M data/:(big)*"]);
    }

    #[test]
    fn too_much_or_too_long_is_no_snapshot() {
        let f = Fixture::new(&[("a.txt", "one\n"), ("b.slow", "one\n")]);
        f.write("a.txt", "two\n");
        f.write("new-1", &"x".repeat(3000));
        f.write("new-2", &"x".repeat(3000));
        let all = Limits::default();
        let refused = |limits: Limits| {
            let error = f.limited("no", &limits).unwrap_err().to_string();
            let left = fs::read_dir(f.stores.join("no")).unwrap().count();
            assert_eq!(left, 0, "{error}");
            error
        };
        assert_eq!(
            refused(Limits { files: 2, ..all }),
            "3 files are changed, or new and not ignored: over 2"
        );
        assert_eq!(
            refused(Limits { bytes: 5000, ..all }),
            "the files that are changed, or new and not ignored, have 0 MB: over 0"
        );
        let few = Limits {
            new_file: 2000,
            large_files: 1,
            ..all
        };
        assert_eq!(
            refused(few),
            "2 new files that are not ignored have over 0 MB each: over 1"
        );

        write(f.repo.join(".git/info/attributes"), "*.slow filter=slow\n");
        run(&f.repo, &["config", "filter.slow.clean", "sleep 5"]);
        run(&f.repo, &["config", "filter.slow.required", "true"]);
        f.write("b.slow", "two, longer\n");
        let started = Instant::now();
        let time = Duration::from_millis(300);
        let error = refused(Limits { time, ..all });
        assert!(
            error.contains("took too long (over 300ms in all)"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        run(&f.repo, &["config", "filter.slow.clean", "false"]);
        assert!(refused(all).contains("'slow' failed"), "{}", refused(all));

        let gone = take(&f.dir.join("no-such-dir"), &f.stores, &all);
        assert!(gone.is_err());
    }

    /// The path of the repository and of a store, as git's list of object
    /// directories takes them.
    #[test]
    fn paths_with_colons_and_quotes() {
        let list = |dirs: &[&str]| {
            let dirs: Vec<&Path> = dirs.iter().map(Path::new).collect();
            search_path(&dirs).into_string().unwrap()
        };
        assert_eq!(list(&["/a", "/b c"]), "/a:/b c");
        assert_eq!(list(&["/a:b\"c\\d", "/e"]), r#""/a:b\"c\\d":/e"#);

        let f = Fixture::in_dir("a:\"repo\" \\ b", &[("a.txt", "one\n")]);
        let before = f.take("one: \"two\"");
        f.write("a.txt", "two\n");
        f.write("new", "new\n");
        let after = f.take("two:");
        assert_eq!(f.changed(&before, &after), ["M a.txt", "A new"]);
    }
}
