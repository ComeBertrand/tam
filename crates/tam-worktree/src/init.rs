use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::git;

#[derive(Debug, Deserialize, Default)]
struct ProjectConfigFile {
    init: Option<InitConfig>,
}

#[derive(Debug, Deserialize, Default)]
struct InitConfig {
    include: Option<Vec<String>>,
    commands: Option<Vec<String>>,
}

/// Parsed `.tam.toml` configuration for initializing new worktrees.
#[derive(Debug, Default)]
pub struct ProjectInit {
    /// File globs to copy from the main checkout (e.g. `[".env", ".claude/**"]`).
    pub include: Vec<String>,
    /// Shell commands to run in the new worktree (e.g. `["npm install"]`).
    pub commands: Vec<String>,
}

/// Load project init config from `.tam.toml`.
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
    Ok(ProjectInit {
        include: init.include.unwrap_or_default(),
        commands: init.commands.unwrap_or_default(),
    })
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

/// What init does with the terminal.
#[derive(Clone, Copy, PartialEq)]
enum Output {
    /// It says what it does on stderr, its commands' output too, and the
    /// commands share the caller's terminal (`tam new`).
    Stderr,
    /// Nothing printed, and the commands run without the terminal: the
    /// caller draws on it (the dashboard). See [`run_quiet`].
    Captured,
}

/// How many of a failed command's last lines of output its error gives
/// ([`Output::Captured`]), each cut to [`TAIL_WIDTH`] characters.
const TAIL_LINES: usize = 10;
const TAIL_WIDTH: usize = 200;
/// How much of a command's output is kept for that ([`Output::Captured`]).
const KEPT: usize = 64 * 1024;

/// Copy include files from source to target directory.
fn copy_include_files(
    source: &Path,
    target: &Path,
    patterns: &[String],
    output: Output,
) -> Result<()> {
    for pattern in patterns {
        let files = expand_pattern(source, pattern);
        for file in &files {
            let src = source.join(file);
            let dst = target.join(file);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&src, &dst).with_context(|| format!("failed to copy {}", file.display()))?;
            if output == Output::Stderr {
                eprintln!("copied {}", file.display());
            }
        }
    }
    Ok(())
}

/// Run commands sequentially in the target directory. Stops on first failure.
/// With [`Output::Stderr`], their output goes to stderr, with the rest of
/// what init reports: stdout is the caller's (e.g. `tam new --json`).
fn run_commands(target: &Path, commands: &[String], output: Output) -> Result<()> {
    for cmd in commands {
        let mut command = Command::new("sh");
        command.arg("-c").arg(cmd).current_dir(target);
        let ran = match output {
            Output::Stderr => {
                eprintln!("running: {}", cmd);
                let status = command.stdout(std::io::stderr()).status();
                status.map(|status| (status, None))
            }
            Output::Captured => run_captured(command).map(|(status, out)| (status, Some(out))),
        };
        let (status, out) = ran.with_context(|| format!("failed to run: {}", cmd))?;
        if !status.success() {
            bail!(
                "command failed (exit {}): {}{}",
                status.code().unwrap_or(-1),
                cmd,
                out.as_deref().map(tail).unwrap_or_default()
            );
        }
    }
    Ok(())
}

/// Run `command` without the terminal: no stdin, a session of its own (so
/// no `/dev/tty`: a prompt fails instead of reading the caller's keys), its
/// stdout and stderr in one pipe. Returns once it exited, with the last
/// [`KEPT`] bytes it wrote.
fn run_captured(mut command: Command) -> std::io::Result<(std::process::ExitStatus, Vec<u8>)> {
    let (mut reader, writer) = std::io::pipe()?;
    command
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid().map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    // The command holds the pipe's write ends: the pipe ends once the
    // child's do, and what it left running's (a server, a watcher).
    drop(command);
    let out = Arc::new(Mutex::new(Vec::new()));
    let (ended, end) = mpsc::channel::<()>();
    // Drained to its end, however long that is: what is left running never
    // blocks on the pipe, nor dies writing to it.
    let kept = Arc::clone(&out);
    std::thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                    kept.extend_from_slice(&chunk[..n]);
                    let over = kept.len().saturating_sub(KEPT);
                    kept.drain(..over);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        drop(ended);
    });
    let status = child.wait()?;
    // What it wrote is in the pipe: read at once, unless something it left
    // running holds the pipe, then in a moment.
    let _ = end.recv_timeout(Duration::from_millis(100));
    let out = std::mem::take(&mut *out.lock().unwrap_or_else(|e| e.into_inner()));
    Ok((status, out))
}

/// The last [`TAIL_LINES`] lines of `out` that have text, as plain text
/// (what a line was redrawn to after a `\r`; escape sequences and other
/// control characters left out), each on a line of its own after a
/// newline and two spaces. Empty when `out` has none.
fn tail(out: &[u8]) -> String {
    let text = String::from_utf8_lossy(out);
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let line = line.rsplit('\r').find(|s| !s.trim().is_empty());
            let line = line.unwrap_or_default();
            plain(line).chars().take(TAIL_WIDTH).collect::<String>()
        })
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = lines.len().saturating_sub(TAIL_LINES);
    lines[start..]
        .iter()
        .map(|line| format!("\n  {}", line.trim_end()))
        .collect()
}

/// `line` without escape sequences (CSI, such as colours, OSC, such as a
/// title, character sets, two-character ones) and other control
/// characters; a tab is a space.
fn plain(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // A CSI's parameters and intermediates, then its final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // An OSC (a title), up to BEL or ST (whose `\` goes too).
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x1b' {
                            chars.next();
                        }
                        if c == '\x07' || c == '\x1b' {
                            break;
                        }
                    }
                }
                // A character set: one more character.
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                }
                _ => {}
            },
            '\t' => text.push(' '),
            c if c.is_control() => {}
            c => text.push(c),
        }
    }
    text
}

/// Run init for the given target directory.
///
/// Resolves the working tree toplevel, then reads `.tam.toml` (or legacy fallbacks)
/// from the main repo root. If the toplevel is a worktree (different from the main repo),
/// copies include files. Then runs commands. What it does, and the
/// commands' output, go to stderr.
pub fn run(target: &Path) -> Result<()> {
    init(target, Output::Stderr)
}

/// [`run`] for a caller that draws on the terminal (the dashboard): nothing
/// is printed, and the commands run without the terminal (no stdin, no
/// `/dev/tty`), their output kept. A command that fails says so, then its
/// output's last lines, a line each.
pub fn run_quiet(target: &Path) -> Result<()> {
    init(target, Output::Captured)
}

fn init(target: &Path, output: Output) -> Result<()> {
    let toplevel = git::toplevel(target).context("not inside a git repository")?;
    let repo_root = git::repo_root(target).context("not inside a git repository")?;
    let config = load_project_config(&repo_root)?;

    if config.include.is_empty() && config.commands.is_empty() {
        if output == Output::Stderr {
            eprintln!("nothing to do: no [init] config in .tam.toml");
        }
        return Ok(());
    }

    // Copy include files only when toplevel differs from repo root (i.e. we're in a worktree)
    if !config.include.is_empty() {
        let toplevel_canonical = toplevel.canonicalize().unwrap_or_else(|_| toplevel.clone());
        let root_canonical = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.clone());
        if toplevel_canonical != root_canonical {
            copy_include_files(&repo_root, &toplevel, &config.include, output)?;
        }
    }

    if !config.commands.is_empty() {
        run_commands(&toplevel, &config.commands, output)?;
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
            Output::Stderr,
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
    fn test_copy_include_glob_pattern() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("source");
        let target = tmp.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();

        fs::write(source.join("data_users.csv"), "id,name").unwrap();
        fs::write(source.join("data_orders.csv"), "id,total").unwrap();
        fs::write(source.join("other.csv"), "should not copy").unwrap();

        copy_include_files(&source, &target, &["data_*.csv".into()], Output::Stderr).unwrap();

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

        copy_include_files(&source, &target, &["config/*.toml".into()], Output::Stderr).unwrap();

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

        copy_include_files(&source, &target, &[".cache".into()], Output::Stderr).unwrap();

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
            Output::Stderr,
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

        copy_include_files(&source, &target, &["*.xyz".into()], Output::Stderr).unwrap();
    }

    // --- run_commands tests ---

    #[test]
    fn test_run_commands_success() {
        let tmp = TempDir::new().unwrap();
        run_commands(tmp.path(), &["echo hello > out.txt".into()], Output::Stderr).unwrap();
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
        let result = run_commands(tmp.path(), &["false".into()], Output::Stderr);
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
            Output::Stderr,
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
            Output::Stderr,
        );
        assert!(result.is_err());
        assert!(tmp.path().join("first.txt").exists());
        assert!(!tmp.path().join("third.txt").exists());
    }

    #[test]
    fn test_run_commands_captured_keeps_the_terminal_out() {
        let tmp = TempDir::new().unwrap();
        // What the command finds, in a file: no stdin, no terminal to open
        // (a session of its own, so its process group's leader).
        run_commands(
            tmp.path(),
            &[concat!(
                "echo out; echo err >&2; ",
                "if read -r line; then echo stdin >> seen; fi; ",
                "if (: > /dev/tty) 2>/dev/null; then echo tty >> seen; fi; ",
                "test \"$(ps -o pgid= -p $$ | tr -d ' ')\" = $$ && echo leader >> seen",
            )
            .into()],
            Output::Captured,
        )
        .unwrap();
        let seen = fs::read_to_string(tmp.path().join("seen")).unwrap_or_default();
        assert_eq!(seen.trim(), "leader", "{seen}");
    }

    #[test]
    fn test_run_commands_captured_failure_ends_with_the_output() {
        let tmp = TempDir::new().unwrap();
        let script = concat!(
            "for i in $(seq 1 30); do echo line $i; done; ",
            "printf 'npm \\033[31mERR!\\033[0m\\tbroken\\n' >&2; ",
            "printf '10%%\\r55%%\\r\\n'; ",
            "exit 3",
        );
        let err = run_commands(tmp.path(), &[script.into()], Output::Captured).unwrap_err();
        let message = err.to_string();
        let lines: Vec<&str> = message.lines().collect();
        assert_eq!(lines[0], format!("command failed (exit 3): {script}"));
        // The last ten lines with text, plain.
        assert_eq!(lines.len(), 11, "{message}");
        assert_eq!(lines[1], "  line 23");
        assert_eq!(lines[9], "  npm ERR! broken");
        assert_eq!(lines[10], "  55%");
    }

    #[test]
    fn test_run_commands_captured_success_says_nothing() {
        let tmp = TempDir::new().unwrap();
        run_commands(
            tmp.path(),
            &["echo hello > out.txt; echo chatter".into()],
            Output::Captured,
        )
        .unwrap();
        assert!(tmp.path().join("out.txt").exists());
    }

    #[test]
    fn test_run_commands_captured_waits_for_the_command_only() {
        let tmp = TempDir::new().unwrap();
        // What it leaves running holds its output: not waited for.
        let started = std::time::Instant::now();
        let script = "sleep 10 & echo started";
        run_commands(tmp.path(), &[script.into()], Output::Captured).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        let script = "sleep 10 & echo why; exit 4";
        let err = run_commands(tmp.path(), &[script.into()], Output::Captured).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().ends_with("exit 4\n  why"), "{err}");
    }

    #[test]
    fn test_plain_leaves_out_escapes_and_controls() {
        assert_eq!(plain("\x1b[1;32mok\x1b[0m\tdone\x07"), "ok done");
        assert_eq!(plain("\x1b7saved\x1b8"), "saved");
        assert_eq!(plain("\x1b]0;npm install\x07added"), "added");
        assert_eq!(plain("\x1b]0;title\x1b\\\x1b(Bok"), "ok");
        assert_eq!(plain("plain"), "plain");
        assert_eq!(tail(b""), "");
        assert_eq!(tail(b"\n \n"), "");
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
        git_cmd(&repo, &["add", "."]);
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
        git_cmd(&repo, &["add", "."]);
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
}
