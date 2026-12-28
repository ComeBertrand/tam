//! Asking the user to approve the commands of a repository's `.tam.toml`
//! before they run in a new worktree (see `tam_worktree::approval`): `tam
//! new` and `tam repair` before they create anything, and `tam approve`.
//! The dashboard has its own dialog (`Mode::ConfirmCommands`).
//!
//! Only the user approves: never without a terminal, nor from an agent.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{bail, Result};
use tam_worktree::approval::{self, Pending};

/// The unapproved commands of these repositories (main checkouts).
pub fn pending<'a>(repos: impl IntoIterator<Item = &'a Path>) -> Result<Vec<Pending>> {
    let mut all: Vec<Pending> = Vec::new();
    for repo in repos {
        if let Some(pending) = approval::pending(repo)? {
            if !all.contains(&pending) {
                all.push(pending);
            }
        }
    }
    Ok(all)
}

/// What needs approval, for the user to read: each repository and its
/// commands.
pub fn lines(pending: &[Pending]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in pending {
        lines.push(format!("{}:", p.repo.join(".tam.toml").display()));
        lines.extend(p.lines().into_iter().map(|line| format!("  {line}")));
    }
    lines
}

/// Have the user approve what these repositories run in a new worktree:
/// `Err`, before anything is created, unless they do.
pub fn ensure<'a>(repos: impl IntoIterator<Item = &'a Path>) -> Result<()> {
    let pending = pending(repos)?;
    if pending.is_empty() {
        return Ok(());
    }
    if !can_ask() {
        let by_hand: Vec<String> = pending
            .iter()
            .map(|p| format!("  tam approve {}", quoted(&p.repo)))
            .collect();
        bail!(
            "nothing was created: these commands would run in the new worktree, and the user has \
             not approved them\n{}\nThe user can, in a terminal of their own (not an agent's):\n{}",
            lines(&pending).join("\n"),
            by_hand.join("\n")
        );
    }
    if !ask(&pending)? {
        bail!("nothing was created: the commands were not approved");
    }
    Ok(())
}

/// `tam approve [REPO]`.
pub fn run(repo: Option<&str>) -> Result<()> {
    let root = match repo {
        Some(repo) => crate::repos::named(repo)?,
        None => crate::repos::main_checkout(&std::fs::canonicalize(".")?)?,
    };
    let pending = pending([root.as_path()])?;
    if pending.is_empty() {
        println!(
            "Nothing to approve in {}: its .tam.toml runs no command, is not tracked by git, or \
             is approved already.",
            root.display()
        );
        return Ok(());
    }
    if !can_ask() {
        bail!(
            "only the user approves commands, in a terminal of their own (not an agent's)\n{}",
            lines(&pending).join("\n")
        );
    }
    if !ask(&pending)? {
        bail!("not approved");
    }
    println!("Approved. Asked again if the commands change.");
    Ok(())
}

/// Show the commands and ask; a yes is recorded.
fn ask(pending: &[Pending]) -> Result<bool> {
    eprintln!("These commands run in each new worktree. They come from the repository:");
    for line in lines(pending) {
        eprintln!("  {line}");
    }
    if !crate::confirm("Approve them? [y/N] ")? {
        return Ok(false);
    }
    for p in pending {
        approval::approve(p)?;
    }
    Ok(true)
}

/// Whether the user is there to answer: a terminal, and not an agent's.
fn can_ask() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && std::env::var_os("TAM_AGENT_ID").is_none_or(|id| id.is_empty())
}

/// The path as a shell takes it.
fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    let plain = |c: char| c.is_alphanumeric() || "/._-+@".contains(c);
    if path.chars().all(plain) {
        path
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}
