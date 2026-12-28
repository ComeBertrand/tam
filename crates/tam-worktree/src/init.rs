use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{approval, git};

#[derive(Debug, Deserialize, Default)]
struct ProjectConfigFile {
    init: Option<InitConfig>,
}

#[derive(Debug, Deserialize, Default)]
struct InitConfig {
    include: Option<Vec<String>>,
    commands: Option<Vec<String>>,
}

/// Where init reports what it does, and what its commands print.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    /// This process's stderr, as it comes.
    Stderr,
    /// Nowhere: the end of a failed command's output is in the error.
    Error,
}

/// Lines of a failed command's output kept in the error ([`run_quietly`]).
const OUTPUT_LINES: usize = 12;
/// Bytes at the end of the output they are taken from.
const OUTPUT_WINDOW: u64 = 16 * 1024;

/// Parsed `.tam.toml` configuration for initializing new worktrees.
#[derive(Debug, Default)]
pub struct ProjectInit {
    /// File globs to copy from the main checkout (e.g. `[".env", ".claude/**"]`).
    pub include: Vec<String>,
    /// Shell commands to run in the new worktree (e.g. `["npm install"]`).
    pub commands: Vec<String>,
}

/// Load project init config from `.tam.toml`. Refused when an `include`
/// names something outside the repository.
pub fn load_project_config(repo_root: &Path) -> Result<ProjectInit> {
    let config_path = repo_root.join(".tam.toml");

    if !config_path.exists() {
        return Ok(ProjectInit::default());
    }

    let content = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read {}", config_path.display()))?;
    let file: ProjectConfigFile = toml::from_str(&content)
        .with_context(|| format!("failed to parse {}", config_path.display()))?;

    let init = file.init.unwrap_or_default();
    let include = init.include.unwrap_or_default();
    if let Some(pattern) = include.iter().find(|p| !stays_inside(p)) {
        bail!(
            "{}: include {pattern:?} leads outside the repository: only a path relative to its \
             root, without '..', can be copied",
            config_path.display()
        );
    }
    Ok(ProjectInit {
        include,
        commands: init.commands.unwrap_or_default(),
    })
}

/// Whether an `include` pattern is a relative path without `..`.
fn stays_inside(pattern: &str) -> bool {
    Path::new(pattern)
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Whether writing to `file` under `root` lands under `root`, following the
/// symlinks on the way, dangling ones too (`canonicalize` cannot tell for
/// those, and a write creates what they point to).
fn lands_inside(root: &Path, file: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let parts = |path: &Path| -> Vec<PathBuf> {
        let parts = path.components().rev();
        parts.map(|c| PathBuf::from(c.as_os_str())).collect()
    };
    let mut path = root.clone();
    // Still to walk, the next one last.
    let mut left = parts(file);
    let mut links = 0;
    while let Some(part) = left.pop() {
        if part == Path::new("..") {
            path.pop();
            continue;
        }
        // Absolute, it replaces the path.
        let next = path.join(&part);
        match fs::read_link(&next) {
            Ok(link) => {
                links += 1;
                // A loop.
                if links > 40 {
                    return false;
                }
                left.extend(parts(&link));
            }
            Err(_) => path = next,
        }
    }
    path.starts_with(&root)
}

/// Expand a pattern relative to a directory, supporting globs.
/// If the pattern contains glob characters, expand it; otherwise treat it as a literal path.
fn expand_pattern(base: &Path, pattern: &str) -> Vec<PathBuf> {
    if pattern.contains('*') || pattern.contains('?') || pattern.contains('[') {
        let glob = match globset::Glob::new(pattern) {
            Ok(g) => g.compile_matcher(),
            Err(_) => return Vec::new(),
        };
        collect_files(base, base, &glob).unwrap_or_default()
    } else {
        let path = base.join(pattern);
        if path.is_dir() {
            collect_dir_files(base, &path).unwrap_or_default()
        } else if path.exists() {
            vec![PathBuf::from(pattern)]
        } else {
            Vec::new()
        }
    }
}

/// Recursively collect all files under `dir`, returning paths relative to `base`.
fn collect_dir_files(base: &Path, dir: &Path) -> Result<Vec<PathBuf>> {
    let mut results = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(results),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            results.extend(collect_dir_files(base, &path)?);
        } else {
            let rel = path.strip_prefix(base).unwrap_or(&path);
            results.push(rel.to_path_buf());
        }
    }
    Ok(results)
}

/// Recursively collect files under `dir` that match `glob`, returning paths relative to `base`.
fn collect_files(base: &Path, dir: &Path, glob: &globset::GlobMatcher) -> Result<Vec<PathBuf>> {
    let mut results = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(results),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap_or(&path);
        if path.is_dir() {
            results.extend(collect_files(base, &path, glob)?);
        } else if glob.is_match(rel) {
            results.push(rel.to_path_buf());
        }
    }
    Ok(results)
}

/// Copy include files from source to target directory. One that a symlink of
/// the target's branch leads out of it is skipped: the copy would overwrite
/// a file elsewhere, often the source itself (which empties it).
fn copy_include_files(
    source: &Path,
    target: &Path,
    patterns: &[String],
    report: Report,
) -> Result<()> {
    for pattern in patterns {
        let files = expand_pattern(source, pattern);
        for file in &files {
            if !lands_inside(target, file) {
                if report == Report::Stderr {
                    eprintln!(
                        "skipped {}: a symlink leads it outside the worktree",
                        file.display()
                    );
                }
                continue;
            }
            let src = source.join(file);
            let dst = target.join(file);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src, &dst).with_context(|| format!("failed to copy {}", file.display()))?;
            if report == Report::Stderr {
                eprintln!("copied {}", file.display());
            }
        }
    }
    Ok(())
}

/// Run commands sequentially in the target directory. Stops on first failure.
/// With [`Report::Stderr`] their output goes to stderr, with the rest of
/// what init reports: stdout is the caller's (e.g. `tam new --json`). With
/// [`Report::Error`] they have no input either: the terminal is the
/// caller's.
fn run_commands(target: &Path, commands: &[String], report: Report) -> Result<()> {
    for cmd in commands {
        let mut command = Command::new("sh");
        command.arg("-c").arg(cmd).current_dir(target);
        // A file, not a pipe: a process the command leaves in the background
        // would hold the pipe open, and reading it would never end.
        let mut output = None;
        match report {
            Report::Stderr => {
                eprintln!("running: {}", cmd);
                command.stdout(std::io::stderr());
            }
            Report::Error => {
                let file = tempfile::tempfile().context("cannot keep the commands' output")?;
                command
                    .stdin(Stdio::null())
                    .stdout(file.try_clone()?)
                    .stderr(file.try_clone()?);
                output = Some(file);
            }
        }
        let status = command
            .status()
            .with_context(|| format!("failed to run: {}", cmd))?;
        if !status.success() {
            let mut error = format!(
                "command failed (exit {}): {}",
                status.code().unwrap_or(-1),
                cmd
            );
            for line in output.map(last_lines).unwrap_or_default() {
                error.push('\n');
                error.push_str(&line);
            }
            bail!(error);
        }
    }
    Ok(())
}

/// The last lines of a command's output, as plain text (nothing when it
/// cannot be read: the error stands without it).
fn last_lines(mut output: fs::File) -> Vec<String> {
    let mut bytes = Vec::new();
    let read = output.seek(SeekFrom::End(0)).and_then(|len| {
        output.seek(SeekFrom::Start(len.saturating_sub(OUTPUT_WINDOW)))?;
        output.read_to_end(&mut bytes)
    });
    if read.is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text
        .lines()
        .map(plain)
        .filter(|line| !line.is_empty())
        .collect();
    lines[lines.len().saturating_sub(OUTPUT_LINES)..].to_vec()
}

/// A line of output as a terminal would leave it: what a carriage return
/// wrote over (a progress bar), escape sequences and control characters
/// left out.
fn plain(line: &str) -> String {
    let line = line.trim_end();
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut text = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: up to its final byte.
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                // OSC: up to BEL, or the `ESC \` that ends it.
                Some(']') => {
                    let end = chars.find(|c| matches!(c, '\x07' | '\x1b'));
                    if end == Some('\x1b') {
                        chars.next();
                    }
                }
                _ => {}
            },
            '\t' => text.push_str("    "),
            c if c.is_control() => {}
            c => text.push(c),
        }
    }
    text.trim_end().to_string()
}

/// Run init for the given target directory.
///
/// Reads `.tam.toml` from the main repo root. Fails, with nothing copied or
/// run, when its commands need an approval they do not have (see
/// [`approval`]). In a worktree, copies the include files; then runs the
/// commands. What it does, and what the commands print, goes to stderr.
pub fn run(target: &Path) -> Result<()> {
    init(target, Report::Stderr)
}

/// [`run`] for a caller whose terminal is not to be written to nor read (the
/// dashboard draws on it): nothing is printed, the commands have no input,
/// and the error of one that fails ends with the last lines it printed.
pub fn run_quietly(target: &Path) -> Result<()> {
    init(target, Report::Error)
}

fn init(target: &Path, report: Report) -> Result<()> {
    let toplevel = git::toplevel(target).context("not inside a git repository")?;
    let repo_root = git::repo_root(target).context("not inside a git repository")?;
    let config = load_project_config(&repo_root)?;

    if config.include.is_empty() && config.commands.is_empty() {
        if report == Report::Stderr {
            eprintln!("nothing to do: no [init] config in .tam.toml");
        }
        return Ok(());
    }

    // Callers ask before creating the worktree; checked again here because
    // the file may have changed since.
    if let Some(pending) = approval::pending_commands(&repo_root, &config.commands)? {
        bail!(
            "the commands of {} are not approved: nothing was run (tam approve shows them and asks)",
            pending.repo.join(".tam.toml").display()
        );
    }

    // Copy include files only when toplevel differs from repo root (i.e. we're in a worktree)
    if !config.include.is_empty() {
        let toplevel_canonical = toplevel.canonicalize().unwrap_or_else(|_| toplevel.clone());
        let root_canonical = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.clone());
        if toplevel_canonical != root_canonical {
            copy_include_files(&repo_root, &toplevel, &config.include, report)?;
        }
    }

    if !config.commands.is_empty() {
        run_commands(&toplevel, &config.commands, report)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn git_cmd(dir: &Path, args: &[&str]) -> String {
        let output = crate::git::command()
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git_cmd(path, &["init"]);
        git_cmd(path, &["config", "user.email", "test@test.com"]);
        git_cmd(path, &["config", "user.name", "Test"]);
        fs::write(path.join("README.md"), "# test").unwrap();
        git_cmd(path, &["add", "."]);
        git_cmd(path, &["commit", "-m", "init"]);
        let _ = git_cmd(path, &["branch", "-M", "main"]);
    }

    // --- load_project_config tests ---

    #[test]
    fn test_load_no_config_file() {
        let tmp = TempDir::new().unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert!(config.include.is_empty());
        assert!(config.commands.is_empty());
    }

    #[test]
    fn test_load_empty_config() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(".tam.toml"), "").unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert!(config.include.is_empty());
        assert!(config.commands.is_empty());
    }

    #[test]
    fn test_load_include_only() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".tam.toml"),
            "[init]\ninclude = [\".env\", \"config/*.toml\"]\n",
        )
        .unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert_eq!(config.include, vec![".env", "config/*.toml"]);
        assert!(config.commands.is_empty());
    }

    #[test]
    fn test_load_commands_only() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".tam.toml"),
            "[init]\ncommands = [\"npm install\"]\n",
        )
        .unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert!(config.include.is_empty());
        assert_eq!(config.commands, vec!["npm install"]);
    }

    #[test]
    fn test_load_full_config() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".tam.toml"),
            "[init]\ninclude = [\".env\"]\ncommands = [\"npm install\", \"cargo build\"]\n",
        )
        .unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert_eq!(config.include, vec![".env"]);
        assert_eq!(config.commands, vec!["npm install", "cargo build"]);
    }

    #[test]
    fn test_load_invalid_toml() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(".tam.toml"), "{{invalid").unwrap();
        assert!(load_project_config(tmp.path()).is_err());
    }

    #[test]
    fn test_load_ignores_legacy_files() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join(".worktree-init.toml"),
            "[init]\ninclude = [\".env\"]\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(".yawn.toml"),
            "[init]\ninclude = [\".env\"]\n",
        )
        .unwrap();
        let config = load_project_config(tmp.path()).unwrap();
        assert!(config.include.is_empty());
    }

    // --- copy_include_files tests ---

    #[test]
    fn test_copy_include_literal_files() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(source.join(".env"), "SECRET=123").unwrap();
        fs::create_dir_all(source.join("config")).unwrap();
        fs::write(source.join("config/local.toml"), "[db]\nhost=localhost").unwrap();

        copy_include_files(
            &source,
            &target,
            &[".env".into(), "config/local.toml".into()],
            Report::Stderr,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(target.join(".env")).unwrap(),
            "SECRET=123"
        );
        assert_eq!(
            fs::read_to_string(target.join("config/local.toml")).unwrap(),
            "[db]\nhost=localhost"
        );
    }

    #[test]
    fn an_include_outside_the_repository_is_refused() {
        let tmp = TempDir::new().unwrap();
        let load = |pattern: &str| {
            let config = format!("[init]\ninclude = ['ok', '{pattern}']\n");
            fs::write(tmp.path().join(".tam.toml"), config).unwrap();
            load_project_config(tmp.path())
        };
        for pattern in ["/home/me/.bashrc", "/etc/*", "../x", "a/../../x", "*/../x"] {
            let error = load(pattern).unwrap_err().to_string();
            assert!(error.contains(pattern), "{error}");
        }
        for pattern in ["./.env", "..env", ".claude/**", "a..b/c", "."] {
            assert!(load(pattern).is_ok(), "{pattern}");
        }
    }

    #[test]
    fn a_symlink_never_leads_a_copy_outside_the_worktree() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let (source, target) = (tmp.path().join("source"), tmp.path().join("target"));
        for dir in [&home, &source.join("shared"), &target.join("shared")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(home.join("rc"), "mine").unwrap();
        // The branch's links, in both checkouts: a directory and a file
        // elsewhere, one that points nowhere yet, a loop, and one inside.
        for checkout in [&source, &target] {
            symlink(&home, checkout.join("dir")).unwrap();
            symlink(home.join("rc"), checkout.join("file")).unwrap();
            symlink("../../home/new", checkout.join("shared/dangling")).unwrap();
            symlink("loop", checkout.join("loop")).unwrap();
            symlink("shared/env", checkout.join("inside")).unwrap();
        }
        fs::write(source.join("shared/env"), "A=1").unwrap();
        // The user's own link, not in the branch: its content is copied.
        symlink(home.join("rc"), source.join("own")).unwrap();

        let copy = |pattern: &str| {
            copy_include_files(&source, &target, &[pattern.into()], Report::Error).unwrap();
        };
        for pattern in ["dir/rc", "dir", "file", "fil*", "loop"] {
            copy(pattern);
            assert_eq!(fs::read_to_string(home.join("rc")).unwrap(), "mine");
        }
        fs::remove_file(source.join("shared/dangling")).unwrap();
        fs::write(source.join("shared/dangling"), "x").unwrap();
        copy("shared/dangling");
        assert!(!home.join("new").exists());

        copy("inside");
        assert_eq!(
            fs::read_to_string(target.join("shared/env")).unwrap(),
            "A=1"
        );
        copy("own");
        assert_eq!(fs::read_to_string(target.join("own")).unwrap(), "mine");
    }

    #[test]
    fn test_copy_include_glob_pattern() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(source.join("data_users.csv"), "id,name").unwrap();
        fs::write(source.join("data_orders.csv"), "id,total").unwrap();
        fs::write(source.join("other.csv"), "should not copy").unwrap();

        copy_include_files(&source, &target, &["data_*.csv".into()], Report::Stderr).unwrap();

        assert!(target.join("data_users.csv").exists());
        assert!(target.join("data_orders.csv").exists());
        assert!(!target.join("other.csv").exists());
    }

    #[test]
    fn test_copy_include_glob_in_subdir() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::create_dir_all(source.join("config")).unwrap();
        fs::write(source.join("config/dev.toml"), "dev").unwrap();
        fs::write(source.join("config/test.toml"), "test").unwrap();
        fs::write(source.join("config/keep.json"), "not matched").unwrap();

        copy_include_files(&source, &target, &["config/*.toml".into()], Report::Stderr).unwrap();

        assert!(target.join("config/dev.toml").exists());
        assert!(target.join("config/test.toml").exists());
        assert!(!target.join("config/keep.json").exists());
    }

    #[test]
    fn test_copy_include_directory() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::create_dir_all(source.join(".cache/sub")).unwrap();
        fs::write(source.join(".cache/a.txt"), "aaa").unwrap();
        fs::write(source.join(".cache/sub/b.txt"), "bbb").unwrap();

        copy_include_files(&source, &target, &[".cache".into()], Report::Stderr).unwrap();

        assert_eq!(
            fs::read_to_string(target.join(".cache/a.txt")).unwrap(),
            "aaa"
        );
        assert_eq!(
            fs::read_to_string(target.join(".cache/sub/b.txt")).unwrap(),
            "bbb"
        );
    }

    #[test]
    fn test_copy_include_missing_source() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(source.join(".env"), "SECRET=123").unwrap();

        copy_include_files(
            &source,
            &target,
            &[".env".into(), "missing-file".into()],
            Report::Stderr,
        )
        .unwrap();
        assert!(target.join(".env").exists());
        assert!(!target.join("missing-file").exists());
    }

    #[test]
    fn test_copy_include_no_glob_matches() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        copy_include_files(&source, &target, &["*.xyz".into()], Report::Stderr).unwrap();
    }

    // --- run_commands tests ---

    #[test]
    fn test_run_commands_success() {
        let tmp = TempDir::new().unwrap();
        run_commands(tmp.path(), &["echo hello > out.txt".into()], Report::Stderr).unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join("out.txt"))
                .unwrap()
                .trim(),
            "hello"
        );
    }

    #[test]
    fn test_run_commands_failure() {
        let tmp = TempDir::new().unwrap();
        let result = run_commands(tmp.path(), &["false".into()], Report::Stderr);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("command failed"));
    }

    #[test]
    fn test_run_commands_sequential() {
        let tmp = TempDir::new().unwrap();
        run_commands(
            tmp.path(),
            &[
                "echo first > first.txt".into(),
                "echo second > second.txt".into(),
            ],
            Report::Stderr,
        )
        .unwrap();
        assert!(tmp.path().join("first.txt").exists());
        assert!(tmp.path().join("second.txt").exists());
    }

    #[test]
    fn test_run_commands_stops_on_failure() {
        let tmp = TempDir::new().unwrap();
        let result = run_commands(
            tmp.path(),
            &[
                "echo first > first.txt".into(),
                "false".into(),
                "echo third > third.txt".into(),
            ],
            Report::Stderr,
        );
        assert!(result.is_err());
        assert!(tmp.path().join("first.txt").exists());
        assert!(!tmp.path().join("third.txt").exists());
    }

    #[test]
    fn a_quiet_failure_says_what_the_command_printed() {
        let tmp = TempDir::new().unwrap();
        let quiet = |cmd: &str| run_commands(tmp.path(), &[cmd.into()], Report::Error);

        quiet("echo out; echo err >&2").unwrap();
        // No terminal to read from: the end of the input at once.
        quiet("cat > input && test ! -s input").unwrap();

        let error = quiet(
            "echo out; printf '10%%\\r\\033[31mred\\033[0m\\r\\n' >&2; \
             printf '\\033]0;title\\007done\\n'; exit 3",
        )
        .unwrap_err()
        .to_string();
        let lines: Vec<&str> = error.lines().collect();
        assert!(lines[0].starts_with("command failed (exit 3)"), "{error}");
        assert_eq!(lines[1..], ["out", "red", "done"]);

        // The end of a long output.
        let error = quiet("seq 1 50000; false").unwrap_err().to_string();
        assert_eq!(error.lines().count(), 1 + OUTPUT_LINES);
        assert!(error.ends_with("\n49999\n50000"), "{error}");
    }

    #[test]
    fn a_process_left_in_the_background_is_not_waited_for() {
        let tmp = TempDir::new().unwrap();
        let started = std::time::Instant::now();
        run_commands(tmp.path(), &["sleep 20 &".into()], Report::Error).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    // --- integration tests ---

    #[test]
    fn test_run_on_worktree_copies_files_and_runs_commands() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myproject");
        init_repo(&repo);

        // Set up .tam.toml and include files
        fs::write(
            repo.join(".tam.toml"),
            "[init]\ninclude = [\".env\"]\ncommands = [\"echo done > .init_marker\"]\n",
        )
        .unwrap();
        fs::write(repo.join(".env"), "DB_HOST=localhost").unwrap();
        // Not the .tam.toml: tracked, its commands would need approval.
        git_cmd(&repo, &["add", ".env"]);
        git_cmd(&repo, &["commit", "-m", "add config"]);

        // Create a worktree
        let wt_path = tmp.path().join("myproject--feature");
        git_cmd(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                &wt_path.to_string_lossy(),
            ],
        );

        // Run init on the worktree
        run(&wt_path).unwrap();

        assert_eq!(
            fs::read_to_string(wt_path.join(".env")).unwrap(),
            "DB_HOST=localhost"
        );
        assert!(wt_path.join(".init_marker").exists());
    }

    #[test]
    fn test_run_on_main_repo_skips_copy_runs_commands() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myproject");
        init_repo(&repo);

        fs::write(
            repo.join(".tam.toml"),
            "[init]\ninclude = [\".env\"]\ncommands = [\"echo done > .init_marker\"]\n",
        )
        .unwrap();
        fs::write(repo.join(".env"), "DB_HOST=localhost").unwrap();
        // Not the .tam.toml: tracked, its commands would need approval.
        git_cmd(&repo, &["add", ".env"]);
        git_cmd(&repo, &["commit", "-m", "add config"]);

        // Run init on the main repo itself
        run(&repo).unwrap();

        // Commands should have run
        assert!(repo.join(".init_marker").exists());
    }

    #[test]
    fn test_run_no_config() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myproject");
        init_repo(&repo);

        // Should silently succeed with no config file
        run(&repo).unwrap();
    }

    #[test]
    fn tracked_commands_not_approved_are_not_run() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("myproject");
        init_repo(&repo);
        fs::write(
            repo.join(".tam.toml"),
            "[init]\ninclude = [\".env\"]\ncommands = [\"echo done > .init_marker\"]\n",
        )
        .unwrap();
        git_cmd(&repo, &["add", ".tam.toml"]);

        // Looks in the user's real approvals: none is for this temporary
        // path.
        let error = run(&repo).unwrap_err().to_string();
        assert!(error.contains("not approved"), "{error}");
        assert!(!repo.join(".init_marker").exists());
    }
}
