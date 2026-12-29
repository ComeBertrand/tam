//! `tam diff NAME --turn [N]` (#114): what an agent changed in a turn. The
//! daemon keeps a snapshot of its worktree at the prompt that starts each
//! (`tam_daemon::turns`); `git diff` compares it with the next turn's, or
//! with one taken now, in a temporary directory.
//!
//! The patch is git's, with the user's options, colours and pager, and all
//! there is on stdout; what is compared is said on stderr.

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tam_proto::Turn;
use tam_worktree::git;
use tam_worktree::snapshot::{self, Limits, Snapshot};
use tam_worktree::worktree::same_path;

use crate::client::{Client, Target};
use crate::script::{self, ErrorKind};
use crate::{activity, chat, format_age, health, resolve_target, shell};

/// `tam diff`: turn `number` of the member `name` names (default: of the
/// current directory), by default its last one. `git_args` go to `git diff`.
pub async fn diff(name: Option<&str>, number: Option<u32>, git_args: &[OsString]) -> Result<()> {
    let mut client = Client::connect().await?;
    let (task, member) = match resolve_target(&mut client, name).await? {
        Target::Member(task, member) => (task, member),
        Target::Chat(chat, _) => {
            return Err(script::error(
                ErrorKind::NotFound,
                format!(
                    "{} is a chat, not a task: its agent works on the repository's main \
                     checkout, where the changes of a turn are not told from others'",
                    chat::describe(&chat)
                ),
            ))
        }
        Target::Shell(shell) => return Err(shell::misnamed(&shell, "a task")),
    };
    let label = task.member_label(&member);
    let (turns, off) = client.list_turns(&member.id).await?;
    drop(client);
    let Some((turn, until)) = pick(&turns, number) else {
        return Err(script::error(
            ErrorKind::NotFound,
            not_kept(&label, &turns, number, off.as_deref()),
        ));
    };
    let from = match snapshot_of(turn) {
        Some(from) => from,
        None => bail!(
            "no snapshot of {label} at the start of turn {}: {}",
            turn.number,
            turn.note.as_deref().unwrap_or("it was not kept")
        ),
    };
    if let Some(problem) = health::problem(&member) {
        bail!("{label}: {problem}");
    }

    // Where the snapshot taken now is, deleted once git has read it.
    let mut tmp = None;
    let (to, up_to) = match until.and_then(|next| Some((snapshot_of(next)?, next))) {
        Some((to, next)) => (to, format!("turn {}, {}", next.number, ago(next.at))),
        None => {
            let cannot = || format!("cannot compare with {} as it is", member.dir.display());
            let tmp = tmp.insert(tempfile::tempdir().with_context(cannot)?);
            let now = snapshot::take(&member.dir, tmp.path(), &Limits::default());
            (now.with_context(cannot)?, "now".to_string())
        }
    };
    let same = from.tree == to.tree;
    eprintln!(
        "Turn {} of {label}, started {}, up to {up_to}{}",
        turn.number,
        ago(turn.at),
        if same { ": nothing changed" } else { "" }
    );
    for turn in [Some(turn), until].into_iter().flatten() {
        if let Some(note) = &turn.note {
            eprintln!("Note on the snapshot of turn {}: {note}", turn.number);
        }
    }
    if let (Some(off), None) = (off, number) {
        eprintln!("Note: tam may not know the last turns: {off}");
    }
    if same {
        return Ok(());
    }

    activity::leave_interrupts();
    let status = snapshot::diff(&run_from(&member.dir), &from, &to)
        .args(git_args)
        .status()
        .context("cannot run git")?;
    drop(tmp);
    match (status.code(), status.signal()) {
        // Its reader had enough of it (`| head`).
        (Some(0), _) | (_, Some(libc::SIGPIPE)) => Ok(()),
        (code, signal) => activity::exit(code.unwrap_or(128 + signal.unwrap_or(0))),
    }
}

/// Where git runs: the paths it is given are from the current directory in
/// the worktree, as with any git command, else from the worktree's top.
fn run_from(worktree: &Path) -> PathBuf {
    std::env::current_dir()
        .ok()
        .filter(|here| git::toplevel(here).is_ok_and(|top| same_path(&top, worktree)))
        .unwrap_or_else(|| worktree.to_path_buf())
}

/// The turn asked for (`None`: the last one), and the one its changes stop
/// at: the next that has a snapshot (`None`: now).
fn pick(turns: &[Turn], number: Option<u32>) -> Option<(&Turn, Option<&Turn>)> {
    let at = match number {
        Some(number) => turns.iter().position(|t| t.number == number)?,
        None => turns.len().checked_sub(1)?,
    };
    let next = turns[at + 1..].iter().find(|t| t.tree.is_some());
    Some((&turns[at], next))
}

/// Why there is no such turn.
fn not_kept(label: &str, turns: &[Turn], number: Option<u32>, off: Option<&str>) -> String {
    let (first, last) = match (turns.first(), turns.last(), off) {
        (Some(first), Some(last), _) => (first.number, last.number),
        (_, _, Some(off)) => return format!("tam keeps no turn of {label}: {off}"),
        _ => {
            return format!(
                "no turn of {label} yet: tam keeps a snapshot of its worktree at each prompt \
                 its agent gets, from the next one on"
            )
        }
    };
    let kept = if first == last {
        format!("turn {first} only")
    } else {
        format!("turns {first} to {last}")
    };
    let number = number.unwrap_or_default();
    format!("no turn {number} of {label}: tam keeps {kept}")
}

fn snapshot_of(turn: &Turn) -> Option<Snapshot> {
    Some(Snapshot {
        tree: turn.tree.clone()?,
        store: turn.store.clone(),
    })
}

/// How long ago `at` was: `12m ago`, `just now`.
fn ago(at: u64) -> String {
    match format_age(Some(at)).as_str() {
        "now" => "just now".into(),
        age => format!("{age} ago"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(number: u32, snapshot: bool) -> Turn {
        Turn {
            number,
            at: 0,
            tree: snapshot.then(|| "tree".to_string()),
            store: "/turns".into(),
            note: None,
        }
    }

    #[test]
    fn a_turn_stops_at_the_next_one_that_has_a_snapshot() {
        let turns = [turn(4, true), turn(5, true), turn(6, false), turn(7, true)];
        let picked = |number| {
            let (turn, next) = pick(&turns, number)?;
            Some((turn.number, next.map(|t| t.number)))
        };
        assert_eq!(picked(None), Some((7, None)));
        assert_eq!(picked(Some(7)), Some((7, None)));
        assert_eq!(picked(Some(6)), Some((6, Some(7))));
        assert_eq!(picked(Some(5)), Some((5, Some(7))));
        assert_eq!(picked(Some(4)), Some((4, Some(5))));
        assert_eq!(picked(Some(3)), None);
        assert_eq!(pick(&[], None), None);
    }

    #[test]
    fn a_turn_not_kept_says_which_are() {
        let turns = [turn(4, true), turn(5, true)];
        assert_eq!(
            not_kept("fix", &turns, Some(2), None),
            "no turn 2 of fix: tam keeps turns 4 to 5"
        );
        assert_eq!(
            not_kept("fix", &turns[..1], Some(5), Some("off")),
            "no turn 5 of fix: tam keeps turn 4 only"
        );
        assert_eq!(
            not_kept("fix", &[], None, Some("[turns] keep is off")),
            "tam keeps no turn of fix: [turns] keep is off"
        );
        assert!(not_kept("fix", &[], Some(1), None).starts_with("no turn of fix yet: "));
    }
}
