//! The turns tam keeps of the members' agents, for `tam diff --turn`
//! (#114): a snapshot of the member's worktree at the prompt that started
//! each ([`tam_worktree::snapshot`]). What a turn changed is what differs
//! between its snapshot and the next turn's, or the worktree now.
//!
//! In `turns/<member id>/<number>/` next to the ledger, for the user alone
//! (they hold what is in files): `turn.json`, and what the repository lacks
//! of the tree. Nothing is written in the repository. The last ones of a
//! member are kept (`[turns] keep` in the config), until it is dropped.
//!
//! `daemon/turns.rs` says which prompts start a turn, and has the agent
//! wait for the snapshot.

use std::collections::HashMap;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tam_proto::Turn;
use tam_worktree::snapshot::{self, Limits};
use tempfile::TempDir;
use tracing::warn;

/// How many turns of a member are kept when the config does not say.
pub const KEEP: u32 = 10;

/// How long an agent waits for the snapshot of its worktree before it
/// starts on a prompt. One that takes longer goes on beside it.
pub const HOLD: Duration = Duration::from_secs(1);

/// What is kept of a turn next to its snapshot.
const RECORD: &str = "turn.json";
/// How the directory of a snapshot being taken begins.
const TAKING: &str = ".taking-";

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    number: u32,
    at: u64,
    tree: Option<String>,
    note: Option<String>,
}

/// How many turns of a member to keep, from the text of a config file:
/// `Err` says what is wrong with it.
fn parse_keep(text: &str) -> Result<u32, String> {
    let config: toml::Table =
        toml::from_str(text).map_err(|e| format!("the config cannot be read: {e}"))?;
    let Some(turns) = config.get("turns") else {
        return Ok(KEEP);
    };
    let Some(turns) = turns.as_table() else {
        return Err("[turns] is not a table".into());
    };
    let number = match turns.get("keep") {
        None | Some(toml::Value::Boolean(true)) => Some(KEEP),
        Some(toml::Value::Boolean(false)) => Some(0),
        Some(toml::Value::Integer(n)) => u32::try_from(*n).ok(),
        Some(_) => None,
    };
    number.ok_or_else(|| "turns.keep is a number of turns, false or true".into())
}

/// As tam's config file has it now: a change applies at the next prompt.
fn configured_keep() -> Result<u32, String> {
    let Some(path) = tam_worktree::config::config_path() else {
        return Ok(KEEP);
    };
    match fs::read_to_string(&path) {
        Ok(text) => parse_keep(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(KEEP),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub struct Turns {
    root: PathBuf,
    /// Instead of the config's (tests).
    given: Option<u32>,
    /// [`HOLD`], but in tests.
    hold: Duration,
    /// The last turn started of each member, by its id: its number and
    /// time. Its snapshot may not be there yet.
    last: HashMap<String, (u32, u64)>,
}

impl Turns {
    /// Those kept next to the ledger at `ledger_path`: `keep` of them for
    /// each member, whatever the config says, when given. An agent waits
    /// `hold` for a snapshot.
    pub fn new(ledger_path: &Path, keep: Option<u32>, hold: Duration) -> Self {
        let dir = ledger_path.parent().unwrap_or_else(|| Path::new("/"));
        Self {
            root: dir.join("turns"),
            given: keep,
            hold,
            last: HashMap::new(),
        }
    }

    fn keep(&self) -> Result<u32, String> {
        self.given.map_or_else(configured_keep, Ok)
    }

    /// Why no turn is kept, when none is.
    pub fn off(&self) -> Option<String> {
        match self.keep() {
            Ok(0) => Some("[turns] keep is off in the config".into()),
            Ok(_) => None,
            // A typo next to `keep = false` must not start copying files.
            Err(problem) => Some(problem),
        }
    }

    /// Before any starts: remove those of members that are gone (`is_member`
    /// takes an id), and the snapshots a daemon did not finish.
    pub fn sweep(&self, is_member: impl Fn(&str) -> bool) {
        for dir in entries(&self.root) {
            let id = dir.file_name().unwrap_or_default().to_string_lossy();
            if !is_member(&id) {
                remove(&dir);
                continue;
            }
            for dir in entries(&dir) {
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                if name.starts_with(TAKING) {
                    remove(&dir);
                }
            }
        }
    }

    /// A turn of `member` starts at time `at`, in its worktree `dir`:
    /// numbered now, for [`Started::take`] to have its snapshot. `None` when
    /// none are kept.
    pub fn start(&mut self, member: &str, dir: &Path, at: u64) -> Option<Started> {
        let keep = match self.keep() {
            Ok(0) => return None,
            Ok(keep) => keep,
            Err(problem) => {
                warn!("no turn is kept for tam diff: {problem}");
                return None;
            }
        };
        let into = self.root.join(member);
        let last = self.last.get(member).map(|(number, _)| *number);
        let last = last.or_else(|| numbers(&into).last().copied());
        let number = last.unwrap_or_default() + 1;
        self.last.insert(member.to_string(), (number, at));
        Some(Started {
            member: member.to_string(),
            number,
            at,
            dir: dir.to_path_buf(),
            into,
            keep,
            hold: self.hold,
            begun: Instant::now(),
        })
    }

    /// The turns kept of `member`, oldest first; the last one also while its
    /// snapshot is still being taken.
    pub fn of(&self, member: &str) -> Vec<Turn> {
        let into = self.root.join(member);
        let mut turns: Vec<Turn> = numbers(&into)
            .into_iter()
            .filter_map(|number| {
                let store = into.join(number.to_string());
                let record = fs::read(store.join(RECORD)).ok()?;
                let record: Record = serde_json::from_slice(&record).ok()?;
                Some(Turn {
                    number: record.number,
                    at: record.at,
                    tree: record.tree,
                    store,
                    note: record.note,
                })
            })
            .collect();
        if let Some(&(number, at)) = self.last.get(member) {
            if turns.last().is_none_or(|t| t.number < number) {
                turns.push(Turn {
                    number,
                    at,
                    tree: None,
                    store: into.join(number.to_string()),
                    note: Some("it is still being taken, try again in a moment".into()),
                });
            }
        }
        turns
    }

    /// `members` are dropped: the directories to remove, with [`remove`].
    #[must_use]
    pub fn forget(&mut self, members: &[String]) -> Vec<PathBuf> {
        members
            .iter()
            .map(|member| {
                self.last.remove(member);
                self.root.join(member)
            })
            .filter(|dir| dir.exists())
            .collect()
    }
}

/// The numbers of the turns kept in the member's directory `into`, in order.
fn numbers(into: &Path) -> Vec<u32> {
    let mut numbers: Vec<u32> = entries(into)
        .iter()
        .filter_map(|dir| dir.file_name()?.to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    numbers
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).collect()
}

/// Remove a directory of turns. Blocking: there may be many files.
pub fn remove(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!("cannot remove {}: {e}", dir.display());
        }
        _ => {}
    }
}

/// A turn that starts, its snapshot to be taken.
pub struct Started {
    pub member: String,
    pub number: u32,
    at: u64,
    dir: PathBuf,
    /// The directory of the member's turns.
    into: PathBuf,
    keep: u32,
    /// How long the agent waits for it.
    pub hold: Duration,
    begun: Instant,
}

/// A turn whose snapshot was taken, or could not be: to be kept.
pub struct Taken {
    /// Removed unless it is kept.
    store: TempDir,
    into: PathBuf,
    number: u32,
    keep: u32,
    pub took: Duration,
    /// Why there is no snapshot.
    pub problem: Option<String>,
}

impl Started {
    /// Take the snapshot. Blocking (runs git): not under a lock. `Err`:
    /// nothing can be kept, not even why.
    pub fn take(self, limits: &Limits) -> Result<Taken> {
        let cannot = || format!("cannot write in {}", self.into.display());
        let mut dirs = DirBuilder::new();
        dirs.recursive(true).mode(0o700);
        dirs.create(&self.into).with_context(cannot)?;
        let mut taking = tempfile::Builder::new();
        let store = taking.prefix(TAKING).tempdir_in(&self.into);
        let store = store.with_context(cannot)?;

        let snapshot = snapshot::take(&self.dir, store.path(), limits);
        let took = self.begun.elapsed();
        let (tree, problem) = match snapshot {
            Ok(snapshot) => (Some(snapshot.tree), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        let late = tree.as_ref().and(took.checked_sub(self.hold)).map(|late| {
            format!(
                "it took {:.1}s, the agent being at work for the last {:.1}s of them: what it \
                 changed then may be missing",
                took.as_secs_f64(),
                late.as_secs_f64(),
            )
        });
        let record = Record {
            number: self.number,
            at: self.at,
            tree,
            note: problem.clone().or(late),
        };
        fs::write(store.path().join(RECORD), serde_json::to_vec(&record)?).with_context(cannot)?;
        Ok(Taken {
            store,
            into: self.into,
            number: self.number,
            keep: self.keep,
            took,
            problem,
        })
    }
}

impl Taken {
    /// Keep the turn. Its member is still there: checked in the same hold of
    /// the state, so that nothing comes back once it is dropped. Returns the
    /// older turns' directories, to remove.
    pub fn keep(self) -> Result<Vec<PathBuf>> {
        let at = self.into.join(self.number.to_string());
        fs::rename(self.store.keep(), &at)
            .with_context(|| format!("cannot write {}", at.display()))?;
        let numbers = numbers(&self.into);
        let over = numbers.len().saturating_sub(self.keep as usize);
        Ok(numbers[..over]
            .iter()
            .map(|n| self.into.join(n.to_string()))
            .collect())
    }

    /// The member was dropped meanwhile: its directory, to remove. The drop
    /// may not have done it, files being written there.
    #[must_use]
    pub fn discard(self) -> PathBuf {
        self.into
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn how_many_the_config_keeps() {
        assert_eq!(parse_keep(""), Ok(KEEP));
        assert_eq!(parse_keep("[chat]\nautoclean = 0"), Ok(KEEP));
        assert_eq!(parse_keep("[turns]"), Ok(KEEP));
        assert_eq!(parse_keep("[turns]\nkeep = true"), Ok(KEEP));
        assert_eq!(parse_keep("[turns]\nkeep = 3"), Ok(3));
        assert_eq!(parse_keep("[turns]\nkeep = 0"), Ok(0));
        assert_eq!(parse_keep("[turns]\nkeep = false"), Ok(0));
        let wrong = "turns.keep is a number of turns, false or true";
        for text in ["-1", "\"no\"", "1.5"] {
            let error = parse_keep(&format!("[turns]\nkeep = {text}")).unwrap_err();
            assert_eq!(error, wrong, "{text}");
        }
        assert_eq!(
            parse_keep("turns = 1").unwrap_err(),
            "[turns] is not a table"
        );
        assert!(parse_keep("[turns").unwrap_err().starts_with("the config"));
    }

    /// Longer than any snapshot here takes.
    const LONG: Duration = Duration::from_secs(60);

    /// A worktree that git knows, and the turns of a member in it.
    struct Fixture {
        tmp: TempDir,
        turns: Turns,
    }

    impl Fixture {
        fn new(keep: u32) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("w");
            fs::create_dir(&dir).unwrap();
            let init = tam_worktree::git::command()
                .args(["init", "-q"])
                .current_dir(&dir)
                .status();
            assert!(init.unwrap().success());
            let turns = Turns::new(&tmp.path().join("ledger.jsonl"), Some(keep), LONG);
            Self { tmp, turns }
        }

        fn started(&mut self, member: &str, at: u64) -> Started {
            let dir = self.tmp.path().join("w");
            self.turns.start(member, &dir, at).unwrap()
        }

        /// A whole turn, kept.
        fn turn(&mut self, member: &str, at: u64) {
            let taken = self.started(member, at).take(&Limits::default()).unwrap();
            assert_eq!(taken.problem, None);
            taken.keep().unwrap().iter().for_each(|dir| remove(dir));
        }

        fn numbers(&self, member: &str) -> Vec<u32> {
            self.turns.of(member).iter().map(|t| t.number).collect()
        }
    }

    #[test]
    fn the_last_ones_stay() {
        let mut f = Fixture::new(2);
        assert_eq!(f.turns.of("m-1"), []);
        for at in [10, 20, 30] {
            f.turn("m-1", at);
        }
        f.turn("m-2", 40);
        assert_eq!(f.numbers("m-1"), [2, 3]);
        assert_eq!(f.numbers("m-2"), [1]);
        let last = &f.turns.of("m-1")[1];
        assert_eq!((last.at, last.note.as_deref()), (30, None));
        assert!(last.tree.is_some() && last.store.join("objects").is_dir());
        let root = f.tmp.path().join("turns");
        let mode = fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // Another daemon goes on with the numbers.
        f.turns = Turns::new(&f.tmp.path().join("ledger.jsonl"), Some(3), LONG);
        f.turn("m-1", 50);
        assert_eq!(f.numbers("m-1"), [2, 3, 4]);

        // Dropped, one of the two with a snapshot under way.
        let under_way = f.started("m-1", 60).take(&Limits::default()).unwrap();
        for dir in f.turns.forget(&["m-1".into(), "m-3".into()]) {
            remove(&dir);
        }
        assert_eq!(f.turns.of("m-1"), []);
        remove(&under_way.discard());
        assert_eq!(entries(&root), [root.join("m-2")]);
    }

    #[test]
    fn one_without_a_snapshot_says_why() {
        let mut f = Fixture::new(5);
        f.turn("m-1", 10);
        let under_way = f.started("m-1", 20);
        let last = f.turns.of("m-1").pop().unwrap();
        assert_eq!((last.number, last.at, last.tree), (2, 20, None));
        assert!(last.note.unwrap().contains("still being taken"));

        let none = Limits {
            files: 0,
            ..Limits::default()
        };
        fs::write(f.tmp.path().join("w/new"), "new\n").unwrap();
        let taken = under_way.take(&none).unwrap();
        let problem = taken.problem.clone();
        assert!(problem.as_ref().unwrap().contains("over 0"), "{problem:?}");
        taken.keep().unwrap();
        let last = f.turns.of("m-1").pop().unwrap();
        assert_eq!((last.number, last.tree, last.note), (2, None, problem));
    }

    #[test]
    fn a_snapshot_the_agent_did_not_wait_for_says_so() {
        let mut f = Fixture::new(5);
        let mut started = f.started("m-1", 10);
        started.begun -= LONG + Duration::from_millis(2500);
        started.take(&Limits::default()).unwrap().keep().unwrap();
        let turn = f.turns.of("m-1").pop().unwrap();
        assert!(turn.tree.is_some());
        let note = turn.note.unwrap();
        assert!(note.starts_with("it took 62."), "{note}");
        assert!(note.contains("for the last 2."), "{note}");
    }

    #[test]
    fn what_a_daemon_left_goes_at_the_next_start() {
        let mut f = Fixture::new(5);
        f.turn("m-1", 10);
        f.turn("m-2", 10);
        let root = f.tmp.path().join("turns");
        fs::create_dir(root.join("m-1").join(format!("{TAKING}x"))).unwrap();
        f.turns.sweep(|id| id == "m-1");
        assert!(!root.join("m-2").exists());
        assert_eq!(entries(&root.join("m-1")), [root.join("m-1/1")]);
    }

    #[test]
    fn none_when_the_config_says_so() {
        let mut f = Fixture::new(0);
        let dir = f.tmp.path().join("w");
        assert!(f.turns.start("m-1", &dir, 10).is_none());
        let off = f.turns.off().unwrap();
        assert_eq!(off, "[turns] keep is off in the config");
        assert_eq!(f.turns.of("m-1"), []);
        assert_eq!(Fixture::new(1).turns.off(), None);
    }
}
