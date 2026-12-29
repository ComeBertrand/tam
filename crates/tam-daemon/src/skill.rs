//! The skill that teaches a Claude Code session to delegate with tam (#122),
//! as a Claude Code plugin (`claude-plugin/` in this crate, embedded): of the
//! same version as the commands it names.
//!
//! An agent tam starts is given it at its start ([`written`], then
//! `--plugin-dir`). A session tam did not start has it once the user installed
//! it in Claude's own directory ([`install`], `tam skill install`); one tam
//! starts then has the one it is given, not both: Claude takes a plugin of
//! `--plugin-dir` over an installed one of its name.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::provider::{fnv, write_atomically};

/// The plugin's manifest, without a version: [`files`] gives it tam's.
const MANIFEST: &str = include_str!("../claude-plugin/.claude-plugin/plugin.json");
/// The skill, as Claude reads it.
pub const SKILL: &str = include_str!("../claude-plugin/skills/tam/SKILL.md");
/// The version of tam the skill is for.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The file `install` leaves beside what it wrote, with its digest: it tells
/// tam's own copy from one the user made or changed.
const STAMP: &str = ".tam-installed";

/// The plugin's files, by their path in it.
fn files() -> BTreeMap<PathBuf, Vec<u8>> {
    let mut manifest: Value = serde_json::from_str(MANIFEST).expect("the manifest is JSON");
    manifest["version"] = VERSION.into();
    let manifest = format!("{manifest:#}\n");
    [
        (".claude-plugin/plugin.json", manifest),
        ("skills/tam/SKILL.md", SKILL.to_string()),
    ]
    .map(|(path, contents)| (PathBuf::from(path), contents.into_bytes()))
    .into()
}

/// What tells one content from another: each file's path and bytes.
fn digest(files: &BTreeMap<PathBuf, Vec<u8>>) -> String {
    let mut all = Vec::new();
    for (path, contents) in files {
        all.extend(path.to_string_lossy().bytes());
        all.push(0);
        all.extend((contents.len() as u64).to_le_bytes());
        all.extend(contents);
    }
    format!("{:016x}", fnv(&all))
}

/// Where tam writes what it starts agents with: `agents/` next to the ledger.
pub fn agents_dir(ledger_path: &Path) -> PathBuf {
    ledger_path
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join("agents")
}

/// The plugin's directory in `agents`, written where it is missing or not as
/// it should be. It is named after what it holds, as pi's extension is: a
/// daemon of another version writes its own, and none changes under the agents
/// that run.
pub fn written(agents: &Path) -> io::Result<PathBuf> {
    let files = files();
    let dir = agents.join(format!("claude-{}", digest(&files)));
    for (path, contents) in &files {
        let path = dir.join(path);
        if fs::read(&path).ok().as_ref() != Some(contents) {
            write_atomically(&path, contents)?;
        }
    }
    Ok(dir)
}

/// What [`install`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Installed {
    New,
    Updated,
    /// It was there, of this version.
    Already,
    /// A copy tam had not written, or changed since, was there: it is at this
    /// path now.
    Replaced(PathBuf),
}

/// Where the skill is installed in Claude's directory: a plugin among its
/// skills.
pub fn installed_dir(claude_dir: &Path) -> PathBuf {
    claude_dir.join("skills").join("tam")
}

/// Install the skill in Claude's directory, for the sessions tam does not
/// start, or update the copy tam installed. Anything else at its place (a copy
/// made or edited by hand, a link) is left alone and refused, unless `replace`:
/// it is then moved out of Claude's skills, and kept.
pub fn install(claude_dir: &Path, replace: bool) -> Result<Installed> {
    let dir = installed_dir(claude_dir);
    let new = files();
    let done = match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Installed::New,
        Err(e) => return Err(e).with_context(|| format!("cannot look at {}", dir.display())),
        Ok(there) => match there.is_dir().then(|| as_installed(&dir)).flatten() {
            Some(digest_there) if digest_there == digest(&new) => return Ok(Installed::Already),
            Some(_) => {
                fs::remove_dir_all(&dir)
                    .with_context(|| format!("cannot remove {}", dir.display()))?;
                Installed::Updated
            }
            None if replace => {
                let kept = free_name(claude_dir, "tam-skill-replaced");
                fs::rename(&dir, &kept).with_context(|| {
                    format!("cannot move {} to {}", dir.display(), kept.display())
                })?;
                Installed::Replaced(kept)
            }
            None => bail!(
                "{} is not as tam installs it (made or changed by hand); tam skill install --replace puts tam's there and keeps this one in {}",
                dir.display(),
                claude_dir.display()
            ),
        },
    };
    let stamp = format!(
        "{}\nInstalled by tam {VERSION}; tam skill install updates it.\n",
        digest(&new)
    );
    let stamp = (PathBuf::from(STAMP), stamp.into_bytes());
    // The stamp last: without it, a copy cut short is not taken for tam's.
    for (path, contents) in new.into_iter().chain([stamp]) {
        let path = dir.join(path);
        write_atomically(&path, &contents)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(done)
}

/// The digest of what tam installed in `dir`, when `dir` still holds that and
/// nothing else.
fn as_installed(dir: &Path) -> Option<String> {
    let mut there = BTreeMap::new();
    read_all(dir, Path::new(""), &mut there).ok()?;
    let stamp = String::from_utf8(there.remove(Path::new(STAMP))?).ok()?;
    let digest = digest(&there);
    (stamp.lines().next() == Some(digest.as_str())).then_some(digest)
}

/// Every file of `dir`, by its path in it. A link, or what is neither a file
/// nor a directory, is an error: tam wrote none.
fn read_all(dir: &Path, below: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> io::Result<()> {
    for entry in fs::read_dir(dir.join(below))? {
        let entry = entry?;
        let path = below.join(entry.file_name());
        match entry.file_type()? {
            t if t.is_dir() => read_all(dir, &path, files)?,
            t if t.is_file() => {
                files.insert(path, fs::read(entry.path())?);
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(())
}

/// `<parent>/<stem>`, or with `-2`, `-3`… if there is one (a link to nothing
/// is one).
fn free_name(parent: &Path, stem: &str) -> PathBuf {
    let mut path = parent.join(stem);
    let mut n = 2;
    while fs::symlink_metadata(&path).is_ok() {
        path = parent.join(format!("{stem}-{n}"));
        n += 1;
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plugin_is_one_claude_loads() {
        let files = files();
        let manifest = &files[Path::new(".claude-plugin/plugin.json")];
        let manifest: Value = serde_json::from_slice(manifest).unwrap();
        assert_eq!(manifest["name"], "tam");
        assert_eq!(manifest["version"], VERSION);
        // Its version is the binary's: none to forget at a release.
        let source: Value = serde_json::from_str(MANIFEST).unwrap();
        assert!(source.get("version").is_none());

        let front = SKILL.strip_prefix("---\n").unwrap();
        let (front, _) = front.split_once("\n---\n").unwrap();
        let keys: Vec<&str> = front.lines().filter_map(|l| l.split(": ").next()).collect();
        assert_eq!(keys, ["name", "description"]);
        assert!(front.starts_with("name: tam\n"));
        // Claude cuts a description past this.
        assert!(front.len() < 1536, "{}", front.len());
    }

    #[test]
    fn it_is_written_once_and_again_when_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let agents = agents_dir(&tmp.path().join("ledger.jsonl"));
        let dir = written(&agents).unwrap();
        assert_eq!(dir.parent(), Some(agents.as_path()));
        let skill = dir.join("skills/tam/SKILL.md");
        let written_at = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
        let first = written_at(&skill);
        assert_eq!(written(&agents).unwrap(), dir);
        assert_eq!(written_at(&skill), first, "left as it is");

        fs::write(&skill, "something else").unwrap();
        fs::remove_file(dir.join(".claude-plugin/plugin.json")).unwrap();
        assert_eq!(written(&agents).unwrap(), dir);
        assert_eq!(fs::read_to_string(&skill).unwrap(), SKILL);
        assert!(dir.join(".claude-plugin/plugin.json").exists());

        // Nowhere to write it: an error, for the caller to do without.
        fs::write(tmp.path().join("file"), "").unwrap();
        assert!(written(&tmp.path().join("file")).is_err());
    }

    #[test]
    fn installed_then_updated_never_over_the_user_s() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let dir = installed_dir(&claude);
        let skill = dir.join("skills/tam/SKILL.md");
        assert_eq!(install(&claude, false).unwrap(), Installed::New);
        assert_eq!(fs::read_to_string(&skill).unwrap(), SKILL);
        assert_eq!(install(&claude, false).unwrap(), Installed::Already);

        // As an older tam installed it, with a file this one has not.
        let old: BTreeMap<PathBuf, Vec<u8>> = [
            ("skills/tam/SKILL.md", "older"),
            ("skills/tam/more.md", "more"),
        ]
        .map(|(path, text)| (PathBuf::from(path), text.as_bytes().to_vec()))
        .into();
        let as_older = || {
            fs::remove_dir_all(&dir).unwrap();
            for (path, text) in &old {
                write_atomically(&dir.join(path), text).unwrap();
            }
            fs::write(dir.join(STAMP), format!("{}\nby tam 0.0.1\n", digest(&old))).unwrap();
        };
        as_older();
        assert_eq!(install(&claude, false).unwrap(), Installed::Updated);
        assert_eq!(fs::read_to_string(&skill).unwrap(), SKILL);
        assert!(!dir.join("skills/tam/more.md").exists());

        // Changed since, with something added, or never tam's: refused, and
        // nothing touched.
        let refused = |what: &str| {
            let error = install(&claude, false).unwrap_err().to_string();
            assert!(error.contains("--replace"), "{what}: {error}");
        };
        as_older();
        fs::write(&skill, "mine").unwrap();
        refused("edited");
        assert_eq!(fs::read_to_string(&skill).unwrap(), "mine");
        as_older();
        fs::write(dir.join("notes.md"), "mine").unwrap();
        refused("added to");
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "by hand").unwrap();
        refused("made by hand");

        // Replaced when told to: kept, out of Claude's skills.
        let kept = claude.join("tam-skill-replaced");
        let done = install(&claude, true).unwrap();
        assert_eq!(done, Installed::Replaced(kept.clone()));
        let by_hand = fs::read_to_string(kept.join("SKILL.md")).unwrap();
        assert_eq!(by_hand, "by hand");
        assert_eq!(install(&claude, true).unwrap(), Installed::Already);

        // A link (to a copy kept with one's dotfiles) is the user's too: the
        // link is moved, what it leads to stays.
        let elsewhere = tmp.path().join("dotfiles");
        fs::rename(&dir, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        refused("a link");
        let kept = claude.join("tam-skill-replaced-2");
        let done = install(&claude, true).unwrap();
        assert_eq!(done, Installed::Replaced(kept.clone()));
        assert_eq!(fs::read_link(&kept).unwrap(), elsewhere);
        assert!(elsewhere.join("skills/tam/SKILL.md").exists());
        assert!(!fs::symlink_metadata(&dir).unwrap().is_symlink());
    }
}
