//! Approval of the commands a repository's `.tam.toml` runs in new worktrees.
//!
//! A `.tam.toml` git tracks comes with the repository: a pull can add a
//! command to it. Its commands run only once the user approved them, as they
//! are: another content asks again. One git does not track is the user's own
//! file, and needs no approval.
//!
//! An approval is a file under `$XDG_DATA_HOME/tam/approvals`, named after a
//! hash of the repository and the commands, holding both as text. It guards
//! against a changed repository, not against a program running as the user,
//! who can write that file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::{git, init, xdg};

/// Commands of a repository the user has not approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// The repository's main checkout, resolved: where the file is read.
    pub repo: PathBuf,
    /// In the order they run.
    pub commands: Vec<String>,
}

/// The commands of the repository at `repo` (its main checkout) that need
/// approval before [`init::run`] runs them; `None`: no command, a file git
/// does not track, or commands approved already.
pub fn pending(repo: &Path) -> Result<Option<Pending>> {
    pending_in(repo, init::load_project_config(repo)?.commands, dir())
}

/// [`pending`] for `commands` as already read, so that what is checked is
/// what runs.
pub(crate) fn pending_commands(repo: &Path, commands: &[String]) -> Result<Option<Pending>> {
    pending_in(repo, commands.to_vec(), dir())
}

/// Record the user's approval of these commands in this repository.
pub fn approve(pending: &Pending) -> Result<()> {
    let dir = dir().context("no home directory to keep the approval in")?;
    approve_in(pending, &dir)
}

fn dir() -> Option<PathBuf> {
    Some(xdg::data_home()?.join("tam").join("approvals"))
}

fn pending_in(
    repo: &Path,
    commands: Vec<String>,
    approvals: Option<PathBuf>,
) -> Result<Option<Pending>> {
    if commands.is_empty() || !tracked(repo) {
        return Ok(None);
    }
    let repo = repo
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", repo.display()))?;
    let pending = Pending { repo, commands };
    let approved = approvals.is_some_and(|dir| dir.join(pending.key()).is_file());
    Ok((!approved).then_some(pending))
}

fn approve_in(pending: &Pending, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    // Whole or not at all: its presence is the approval.
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("cannot write in {}", dir.display()))?;
    writeln!(file, "{}", pending.repo.display())?;
    for line in pending.lines() {
        writeln!(file, "{line}")?;
    }
    file.persist(dir.join(pending.key()))
        .with_context(|| format!("cannot write in {}", dir.display()))?;
    Ok(())
}

/// Whether git tracks the repository's `.tam.toml`; `true` when git cannot
/// tell, so that the user is asked. Matched in any case: on a
/// case-insensitive file system, a tracked `.TAM.toml` is the file read.
fn tracked(repo: &Path) -> bool {
    git::command()
        .args(["--icase-pathspecs", "ls-files", "--", ".tam.toml"])
        .current_dir(repo)
        .output()
        .map_or(true, |out| !out.status.success() || !out.stdout.is_empty())
}

impl Pending {
    /// Hash of the repository and the commands, each preceded by its length:
    /// the same text split into other commands gives another key.
    fn key(&self) -> String {
        let mut hash = Sha256::new();
        let repo = self.repo.as_os_str().as_encoded_bytes();
        for part in std::iter::once(repo).chain(self.commands.iter().map(String::as_bytes)) {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        format!("{:x}", hash.finalize())
    }

    /// The commands to show the user, a line each (`$ npm install`; the
    /// further lines of one indented). What a terminal would not print as it
    /// is (escape sequences, characters of no width) is escaped, so that
    /// nothing of them hides.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for command in &self.commands {
            for (i, line) in command.split('\n').enumerate() {
                let prefix = if i == 0 { "$ " } else { "  " };
                lines.push(format!("{prefix}{}", printable(line)));
            }
        }
        lines
    }
}

fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| match c {
            '\'' | '"' | '\\' => vec![c],
            c => c.escape_debug().collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) {
        let out = git::command().args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    /// A repository whose `.tam.toml` runs `commands`, not tracked yet.
    fn repo(dir: &Path, commands: &str) -> PathBuf {
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        write(&repo, commands);
        repo.canonicalize().unwrap()
    }

    fn write(repo: &Path, commands: &str) {
        fs::write(
            repo.join(".tam.toml"),
            format!("[init]\ncommands = [{commands}]\n"),
        )
        .unwrap();
    }

    fn check(repo: &Path, approvals: &Path) -> Option<Pending> {
        let commands = init::load_project_config(repo).unwrap().commands;
        pending_in(repo, commands, Some(approvals.into())).unwrap()
    }

    #[test]
    fn only_a_tracked_file_needs_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let approvals = tmp.path().join("approvals");
        let repo = repo(tmp.path(), "'make deps'");
        assert_eq!(check(&repo, &approvals), None);
        git_in(&repo, &["add", ".tam.toml"]);
        assert_eq!(
            check(&repo, &approvals),
            Some(Pending {
                repo: repo.clone(),
                commands: vec!["make deps".into()],
            })
        );
        // Tracked without a command: nothing to approve.
        write(&repo, "");
        assert_eq!(check(&repo, &approvals), None);
    }

    #[test]
    fn asked_once_per_content() {
        let tmp = tempfile::tempdir().unwrap();
        let approvals = tmp.path().join("approvals");
        let repo = repo(tmp.path(), "'make deps'");
        git_in(&repo, &["add", ".tam.toml"]);
        approve_in(&check(&repo, &approvals).unwrap(), &approvals).unwrap();
        assert_eq!(check(&repo, &approvals), None);

        // A command added, or the same text split otherwise: asked again.
        write(&repo, "'make deps', 'curl evil'");
        assert!(check(&repo, &approvals).is_some());
        write(&repo, "'make', ' deps'");
        assert!(check(&repo, &approvals).is_some());
        // Back to what was approved: not asked again.
        write(&repo, "'make deps'");
        assert_eq!(check(&repo, &approvals), None);

        // Another repository with the same commands is its own approval.
        let other = self::repo(&tmp.path().join("other"), "'make deps'");
        git_in(&other, &["add", ".tam.toml"]);
        assert!(check(&other, &approvals).is_some());
    }

    #[test]
    fn asked_when_git_cannot_tell() {
        let tmp = tempfile::tempdir().unwrap();
        // Not a repository.
        write(tmp.path(), "'make deps'");
        assert!(check(tmp.path(), &tmp.path().join("approvals")).is_some());
    }

    #[test]
    fn nothing_of_a_command_hides() {
        let pending = Pending {
            repo: "/src/api".into(),
            commands: vec![
                "echo \"it's\" é \\n".into(),
                "curl evil\u{1b}[2K\rnpm install".into(),
                "a\u{202e}b\nc".into(),
            ],
        };
        assert_eq!(
            pending.lines(),
            [
                "$ echo \"it's\" é \\n",
                "$ curl evil\\u{1b}[2K\\rnpm install",
                "$ a\\u{202e}b",
                "  c",
            ]
        );
    }
}
