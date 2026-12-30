//! A task's brief and directory: what its members work from, and where they
//! keep notes, outside their worktrees.
//!
//! Each task has a directory under `tasks/` next to the ledger, named after
//! the task (encoded: one path component, never another task's, never
//! hidden). It holds `scratch/`, always there, for the members' transient
//! notes, and `brief.md`, the brief unless the user gave a reference (a
//! URL, a ticket id, a path: recorded in the ledger, never fetched).
//!
//! The directory is made when it is first needed (an agent starts, the
//! brief is asked for), so tasks recorded before briefs existed get one
//! too. A marker holds the task's creation time: a directory an earlier
//! task of the same name left is moved aside, never inherited; one without a
//! marker, made by hand, is the task's. When tasks merge, the directory of each one merged away goes into the merged
//! task's scratch (`from-<task>`), and the merged task's own follows its new
//! name. When the task is dropped, scratch goes with it, but the briefs its
//! members wrote in are kept in `tasks/.dropped/`: its own, and those of the
//! tasks merged into it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tam_proto::{TaskBrief, TaskInfo};

use crate::provider::TaskAccess;

/// The local brief, in the task's directory.
const BRIEF_FILE: &str = "brief.md";
/// Holds the creation time of the task the directory belongs to.
const MARKER: &str = ".task";
/// Where dropped tasks' briefs (and directories left behind) are kept.
pub(crate) const DROPPED: &str = ".dropped";
/// What the directories of tasks merged away are called in the scratch
/// directory of the task they went into, before their own name.
const MERGED: &str = "from-";
/// The file in that directory with the brief's reference, when the task merged
/// away had one.
const REFERENCE_FILE: &str = "reference.txt";
/// First line of the comment the template opens with.
const TEMPLATE_COMMENT: &str = "<!-- tam:";
/// What the title of the template opens with, before the task's name.
const TITLE: &str = "# Brief: ";
/// The heading of what the members agree on.
const SHARED: &str = "## Shared";

/// The directory holding the tasks' directories: `tasks/` next to the
/// ledger.
pub fn tasks_root(ledger_path: &Path) -> PathBuf {
    ledger_path
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join("tasks")
}

pub fn task_dir(root: &Path, name: &str) -> PathBuf {
    root.join(component(name))
}

/// `name` as one path component, that no other name gives. Bytes other than
/// ASCII letters, digits, `-`, `_` and `.` are percent-encoded (`feat/x` is
/// `feat%2Fx`), and so is a leading `.`.
pub(crate) fn component(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for (i, b) in name.bytes().enumerate() {
        match b {
            b'.' if i == 0 => encoded.push_str("%2E"),
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => encoded.push(b as char),
            _ => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    if encoded.is_empty() {
        encoded.push('%');
    }
    encoded
}

/// The brief of task `name`, whose reference (if any) is `reference`.
pub fn info(root: &Path, name: &str, reference: Option<String>) -> TaskBrief {
    TaskBrief {
        reference,
        dir: task_dir(root, name),
    }
}

/// Make sure `task`'s directory is there: its scratch directory, and the
/// local brief (a template) while the brief has no reference. Never
/// overwrites a brief. A directory that is not this task's is moved to
/// `.dropped/` first.
pub fn ensure(root: &Path, task: &TaskInfo, reference: Option<String>) -> Result<TaskBrief> {
    let brief = info(root, &task.name, reference);
    let dir = &brief.dir;
    let marker = dir.join(MARKER);
    let created = task.created_at.to_string();
    if dir.exists() && !belongs(dir, task)? {
        set_aside(root, dir)?;
    }
    fs::create_dir_all(brief.scratch())
        .with_context(|| format!("cannot create {}", brief.scratch().display()))?;
    if !marker.exists() {
        write(&marker, &created)?;
    }
    if let Some(file) = brief.file() {
        if !file.exists() {
            write(&file, &template(task))?;
        }
    }
    Ok(brief)
}

/// Whether `dir` is the directory of `task`, not one left by an earlier
/// task of that name. Without a marker, it was made by hand before the task
/// first needed it: the task's.
fn belongs(dir: &Path, task: &TaskInfo) -> Result<bool> {
    let marker = dir.join(MARKER);
    match fs::read_to_string(&marker) {
        Ok(at) => Ok(at.trim() == task.created_at.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", marker.display())),
    }
}

/// Move a directory no task has to `.dropped/`.
fn set_aside(root: &Path, dir: &Path) -> Result<()> {
    let aside = free_path(&root.join(DROPPED), &dir_name(dir), "")?;
    rename(dir, &aside)
}

/// Move the directories after tasks `from` were merged into `into`. `task` is
/// the merged task, under the name it has now (perhaps one of `from`'s). The
/// directory of `into` takes that name; what those of `from` held goes into
/// its scratch, with the reference each had for a brief. Returns, per task of
/// `from`, where that is (`None`: it held nothing), or why it could not be
/// moved: it stays where it was, or in `.dropped/` when the merged task has
/// its name.
///
/// Running agents get no access to the new paths: they keep the directories
/// their start gave them.
pub fn merged(
    root: &Path,
    into: &TaskInfo,
    from: &[(TaskInfo, Option<String>)],
    task: &TaskInfo,
    reference: Option<String>,
) -> Result<Vec<Result<Option<PathBuf>>>> {
    ensure(root, into, reference.clone())?;
    let old = task_dir(root, &into.name);
    let dir = task_dir(root, &task.name);
    let kept: Vec<Result<Option<PathBuf>>> = from
        .iter()
        .map(|(from, reference)| {
            let name = absorb(root, &old, from, reference.as_deref())?;
            Ok(name.map(|name| dir.join("scratch").join(name)))
        })
        .collect();
    if dir != old {
        // One directory under two names on a disk that ignores case.
        let same = dir.canonicalize().ok() == old.canonicalize().ok();
        if dir.exists() && !same {
            set_aside(root, &dir)?;
        }
        rename(&old, &dir)?;
    }
    let brief = ensure(root, task, reference)?;
    // A brief nobody wrote in is written again, with a heading for each member
    // there is now.
    if let Some(file) = brief.file() {
        if fs::read_to_string(&file).is_ok_and(|c| !is_written(&c)) {
            write(&file, &template(task))?;
        }
    }
    Ok(kept)
}

/// Move the directory of task `from` into the scratch directory of `into`
/// (a directory), with the reference that task had. Returns the name it has
/// there; `None` when there was nothing in it to keep: it is removed.
fn absorb(
    root: &Path,
    into: &Path,
    from: &TaskInfo,
    reference: Option<&str>,
) -> Result<Option<String>> {
    let dir = task_dir(root, &from.name);
    let mine = dir.exists() && belongs(&dir, from)?;
    let blank = !mine || is_blank(&dir);
    let to = match blank && reference.is_none() {
        true => None,
        false => {
            let stem = format!("{MERGED}{}", dir_name(&dir));
            let to = free_path(&into.join("scratch"), &stem, "")?;
            if blank {
                fs::create_dir(&to).with_context(|| format!("cannot create {}", to.display()))?;
            } else {
                rename(&dir, &to)?;
                let _ = fs::remove_file(to.join(MARKER));
            }
            if let Some(reference) = reference {
                write(&to.join(REFERENCE_FILE), &format!("{reference}\n"))?;
            }
            Some(dir_name(&to))
        }
    };
    if mine && blank {
        fs::remove_dir_all(&dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    }
    Ok(to)
}

/// Whether a task's directory holds only what tam put there: a brief nobody
/// wrote in and an empty scratch directory. What cannot be read is not.
fn is_blank(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        let Ok(entry) = entry else {
            return false;
        };
        let path = entry.path();
        match entry.file_name().to_str() {
            Some(MARKER) => true,
            Some(BRIEF_FILE) => fs::read_to_string(path).is_ok_and(|c| !is_written(&c)),
            Some("scratch") => fs::read_dir(path).is_ok_and(|mut e| e.next().is_none()),
            _ => false,
        }
    })
}

/// The local brief as tam writes it: a heading per member, under which it
/// writes, and one for what the members agree on.
pub fn template(task: &TaskInfo) -> String {
    let mut out = format!(
        "{TITLE}{name}\n\n\
         {TEMPLATE_COMMENT} what the members of task {name} work from. Each member writes under\n\
         its own heading; what the members agree on (an API shape, a name) goes under\n\
         Shared. Transient notes go in scratch/, next to this file. -->\n\n\
         {SHARED}\n",
        name = task.name
    );
    for member in &task.members {
        out.push_str(&format!("\n{}\n", heading(&member.name, &member.id)));
    }
    out
}

/// The heading a member writes under in the brief. With its id: short
/// names can change (when a member leaves), ids do not.
pub fn heading(name: &str, id: &str) -> String {
    format!("## {name} ({id})")
}

/// Whether a local brief holds more than tam's template: a line that is
/// neither blank, nor one of the template's headings, nor its comment.
pub fn is_written(content: &str) -> bool {
    let mut in_comment = false;
    for line in content.lines().map(str::trim) {
        if in_comment || line.starts_with(TEMPLATE_COMMENT) {
            in_comment = !line.ends_with("-->");
            continue;
        }
        let member = line.starts_with("## ") && line.contains(" (m-") && line.ends_with(')');
        if !line.is_empty() && !line.starts_with(TITLE) && line != SHARED && !member {
            return true;
        }
    }
    false
}

/// Remove the directory of a dropped task: scratch goes; the local briefs
/// its members wrote in are kept in `.dropped/`, its own and those of the
/// tasks merged into it. Returns where.
pub fn retire(root: &Path, name: &str, dropped_at: u64) -> Result<Vec<PathBuf>> {
    let dir = task_dir(root, name);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let stamp = date(dropped_at);
    let mut kept = Vec::new();
    for (stem, file) in written_briefs(&dir, &dir_name(&dir)) {
        let to = free_path(&root.join(DROPPED), &format!("{stem}-{stamp}"), ".md")?;
        rename(&file, &to)?;
        kept.push(to);
    }
    fs::remove_dir_all(&dir).with_context(|| format!("cannot remove {}", dir.display()))?;
    Ok(kept)
}

/// The briefs written in below a task's directory, each with the name to
/// keep it under: the task's, `<stem>`, then `<stem>-from-<task>` for each
/// task merged into it, and for those merged into that one before.
fn written_briefs(dir: &Path, stem: &str) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let file = dir.join(BRIEF_FILE);
    if fs::read_to_string(&file).is_ok_and(|c| is_written(&c)) {
        found.push((stem.to_string(), file));
    }
    let mut merged: Vec<PathBuf> = fs::read_dir(dir.join("scratch"))
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| dir_name(path).starts_with(MERGED) && path.is_dir() && !path.is_symlink())
        .collect();
    merged.sort();
    for dir in merged {
        found.extend(written_briefs(&dir, &format!("{stem}-{}", dir_name(&dir))));
    }
    found
}

/// What its task lets the agent of member `id` reach outside its worktree: the
/// task's directory, and the other members' worktrees (read only), those that
/// exist. In a project, it reaches more (`daemon/access.rs`).
pub fn access(brief: &TaskBrief, task: &TaskInfo, id: &str) -> TaskAccess {
    TaskAccess {
        dirs: vec![brief.dir.clone()],
        writable: Vec::new(),
        read_only: task
            .members
            .iter()
            .filter(|m| m.id != id && m.dir.is_dir())
            .map(|m| m.dir.clone())
            .collect(),
        rules: Vec::new(),
    }
}

pub(crate) fn dir_name(dir: &Path) -> String {
    dir.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)
        .with_context(|| format!("cannot move {} to {}", from.display(), to.display()))
}

pub(crate) fn write(path: &Path, content: &str) -> Result<()> {
    fs::write(path, content).with_context(|| format!("cannot write {}", path.display()))
}

/// `<parent>/<stem><suffix>`, or with `-2`, `-3`… after the stem if taken.
/// Creates `parent`.
pub(crate) fn free_path(parent: &Path, stem: &str, suffix: &str) -> Result<PathBuf> {
    fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let mut path = parent.join(format!("{stem}{suffix}"));
    let mut n = 2;
    while path.exists() {
        path = parent.join(format!("{stem}-{n}{suffix}"));
        n += 1;
    }
    Ok(path)
}

/// `YYYY-MM-DD` (UTC) of a Unix timestamp.
pub(crate) fn date(timestamp: u64) -> String {
    // Days to civil date (Howard Hinnant's algorithm).
    let z = (timestamp / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tam_proto::MemberInfo;
    use tempfile::TempDir;

    fn task(name: &str, created_at: u64) -> TaskInfo {
        let member = |id: &str, name: &str| MemberInfo {
            id: id.into(),
            name: name.into(),
            repo: name.into(),
            repo_root: None,
            branch: "feat".into(),
            dir: PathBuf::from("/w").join(name),
            health: None,
            by: None,
        };
        TaskInfo {
            name: name.into(),
            members: vec![member("m-1", "api"), member("m-2", "web")],
            created_at,
            run_count: 0,
            last_activity: None,
            snooze: None,
            project: None,
        }
    }

    #[test]
    fn directory_names_are_one_component_and_never_shared() {
        let root = Path::new("/d/tasks");
        let name = |task: &str| dir_name(&task_dir(root, task));
        assert_eq!(name("feat-x_1.2"), "feat-x_1.2");
        assert_eq!(name("feat/x"), "feat%2Fx");
        assert_eq!(name("feat%2Fx"), "feat%252Fx");
        assert_eq!(name(".."), "%2E.");
        assert_eq!(name(".dropped"), "%2Edropped");
        assert_eq!(name("é"), "%C3%A9");
        assert_eq!(name(""), "%");
        assert_eq!(task_dir(root, "a/b").parent(), Some(root));
    }

    #[test]
    fn the_template_is_not_written_until_a_member_writes() {
        let feat = task("feat", 1);
        let template = template(&feat);
        assert!(template.contains("\n## Shared\n"), "{template}");
        assert!(template.contains("\n## api (m-1)\n"), "{template}");
        assert!(template.contains("\n## web (m-2)\n"), "{template}");
        assert!(!is_written(&template));
        assert!(!is_written(&format!("{template}\n## docs (m-3)\n\n")));
        assert!(is_written(&format!("{template}POST /items -> 201\n")));
        assert!(is_written("no heading at all"));
        // Headings of the members' own say something.
        assert!(is_written(&format!(
            "{template}### POST /items returns 201\n"
        )));
        assert!(!is_written(""));
    }

    #[test]
    fn ensure_makes_the_directory_once_and_never_inherits_one() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("tasks");
        let feat = task("feat/x", 100);

        let brief = ensure(&root, &feat, None).unwrap();
        assert_eq!(brief.dir, root.join("feat%2Fx"));
        let file = brief.file().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), template(&feat));
        assert!(brief.scratch().is_dir());

        // Again: the members' writing stays.
        fs::write(&file, "agreed: POST /items\n").unwrap();
        fs::write(brief.scratch().join("notes"), "x").unwrap();
        ensure(&root, &feat, None).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "agreed: POST /items\n");

        // With a reference, no local brief is made.
        let other = task("other", 100);
        let linked = ensure(&root, &other, Some("CS-1".into())).unwrap();
        assert_eq!(linked.reference.as_deref(), Some("CS-1"));
        assert!(!linked.dir.join(BRIEF_FILE).exists());
        assert!(linked.scratch().is_dir());

        // A task re-created under the same name starts afresh; what the
        // earlier one left is moved aside.
        let again = task("feat/x", 200);
        let brief = ensure(&root, &again, None).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), template(&again));
        assert!(!brief.scratch().join("notes").exists());
        let aside = root.join(DROPPED).join("feat%2Fx");
        assert_eq!(
            fs::read_to_string(aside.join(BRIEF_FILE)).unwrap(),
            "agreed: POST /items\n"
        );
    }

    #[test]
    fn retire_keeps_a_written_brief_only() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("tasks");
        let at = 1_794_873_600 + 3_600;
        assert_eq!(date(at), "2026-11-17");
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");

        let feat = task("feat", 1);
        ensure(&root, &feat, None).unwrap();
        assert!(retire(&root, "feat", at).unwrap().is_empty());
        assert!(!task_dir(&root, "feat").exists());
        assert!(!root.join(DROPPED).exists());

        for _ in 0..2 {
            let brief = ensure(&root, &feat, None).unwrap();
            fs::write(brief.file().unwrap(), "agreed\n").unwrap();
            fs::write(brief.scratch().join("notes"), "x").unwrap();
            retire(&root, "feat", at).unwrap();
            assert!(!brief.dir.exists());
        }
        let dropped = root.join(DROPPED);
        assert_eq!(
            fs::read_to_string(dropped.join("feat-2026-11-17.md")).unwrap(),
            "agreed\n"
        );
        assert!(dropped.join("feat-2026-11-17-2.md").is_file());
        // A task that never had a directory.
        assert!(retire(&root, "never", at).unwrap().is_empty());
    }

    #[test]
    fn a_brief_written_before_the_task_needs_its_directory_is_the_task_s() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("tasks");
        let read = |path: PathBuf| fs::read_to_string(path).unwrap();
        let by_hand = |name: &str| {
            let dir = task_dir(&root, name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(BRIEF_FILE), format!("{name}: by hand\n")).unwrap();
        };
        let (feat, ui) = (task("feat", 1), task("ui", 2));
        by_hand("feat");
        let brief = ensure(&root, &feat, None).unwrap();
        assert_eq!(read(brief.file().unwrap()), "feat: by hand\n");
        // Merged before it needed it: as any other.
        by_hand("ui");
        let kept = merged(&root, &feat, &[(ui, None)], &feat, None).unwrap();
        let from_ui = root.join("feat/scratch/from-ui");
        assert_eq!(kept[0].as_ref().unwrap().as_ref(), Some(&from_ui));
        assert_eq!(read(from_ui.join(BRIEF_FILE)), "ui: by hand\n");
        assert_eq!(read(brief.file().unwrap()), "feat: by hand\n");
        assert!(!root.join(DROPPED).exists());

        // One whose owner cannot be told stays where it is.
        let ops = task("ops", 3);
        fs::create_dir_all(root.join("ops").join(MARKER)).unwrap();
        assert!(ensure(&root, &ops, None).is_err());
        assert!(root.join("ops").exists());
    }

    #[test]
    fn a_merge_keeps_what_each_task_wrote() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("tasks");
        let read = |path: PathBuf| fs::read_to_string(path).unwrap();
        let (feat, ui, docs, ops) = (
            task("feat", 1),
            task("ui", 2),
            task("docs", 3),
            task("ops", 4),
        );
        // ui wrote a brief and a note, docs had a reference, ops nothing.
        let brief = ensure(&root, &ui, None).unwrap();
        fs::write(brief.file().unwrap(), "POST /items\n").unwrap();
        fs::write(brief.scratch().join("notes"), "x").unwrap();
        ensure(&root, &docs, Some("CS-1".into())).unwrap();
        ensure(&root, &ops, None).unwrap();
        let from = [
            (ui, None),
            (docs, Some("CS-1".to_string())),
            (ops.clone(), None),
        ];
        let kept = merged(&root, &feat, &from, &feat, None).unwrap();
        let kept: Vec<Option<PathBuf>> = kept.into_iter().map(Result::unwrap).collect();
        let scratch = root.join("feat/scratch");
        assert_eq!(
            kept,
            [
                Some(scratch.join("from-ui")),
                Some(scratch.join("from-docs")),
                None
            ]
        );
        assert_eq!(read(scratch.join("from-ui/brief.md")), "POST /items\n");
        assert_eq!(read(scratch.join("from-ui/scratch/notes")), "x");
        assert_eq!(read(scratch.join("from-docs/reference.txt")), "CS-1\n");
        for gone in ["ui", "docs", "ops"] {
            assert!(!root.join(gone).exists(), "{gone}");
        }
        assert_eq!(read(root.join("feat/brief.md")), template(&feat));

        // Then feat is merged into ops, and the result is named feat while
        // feat's directory is still there: every brief written in is kept, and
        // again at the drop.
        let brief = ensure(&root, &ops, None).unwrap();
        fs::write(brief.file().unwrap(), "runbook\n").unwrap();
        let named = TaskInfo {
            name: "feat".into(),
            ..ops.clone()
        };
        let kept = merged(&root, &ops, &[(feat, None)], &named, None).unwrap();
        let from_feat = root.join("feat/scratch/from-feat");
        assert_eq!(kept[0].as_ref().unwrap().as_ref(), Some(&from_feat));
        assert!(!root.join("ops").exists());
        assert_eq!(read(root.join("feat/brief.md")), "runbook\n");
        assert_eq!(
            read(from_feat.join("scratch/from-ui/brief.md")),
            "POST /items\n"
        );
        ensure(&root, &named, None).unwrap();
        assert_eq!(read(root.join("feat/brief.md")), "runbook\n");
        let kept = retire(&root, "feat", 0).unwrap();
        let dropped = root.join(DROPPED);
        assert_eq!(
            kept,
            [
                dropped.join("feat-1970-01-01.md"),
                dropped.join("feat-from-feat-from-ui-1970-01-01.md")
            ]
        );
        assert_eq!(read(kept[1].clone()), "POST /items\n");
        assert!(!root.join("feat").exists());
    }

    #[test]
    fn a_new_name_takes_the_directory_along() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("tasks");
        let read = |path: PathBuf| fs::read_to_string(path).unwrap();
        let (feat, ui) = (task("feat", 1), task("ui", 2));
        let brief = ensure(&root, &feat, None).unwrap();
        fs::write(brief.scratch().join("notes"), "x").unwrap();
        // One no task has is in the way: moved aside.
        fs::create_dir_all(root.join("all")).unwrap();
        fs::write(root.join("all/brief.md"), "stale\n").unwrap();
        let all = task("all", 1);
        let kept = merged(&root, &feat, &[(ui, None)], &all, None).unwrap();
        assert!(kept[0].as_ref().unwrap().is_none());
        assert!(!root.join("feat").exists());
        assert_eq!(read(root.join("all/scratch/notes")), "x");
        // Nobody wrote in the brief: it names the task as it is.
        assert_eq!(read(root.join("all/brief.md")), template(&all));
        assert_eq!(read(root.join(".dropped/all/brief.md")), "stale\n");
    }

    #[test]
    fn access_reaches_the_task_directory_and_existing_peers() {
        let tmp = TempDir::new().unwrap();
        let mut feat = task("feat", 1);
        for m in &mut feat.members {
            m.dir = tmp.path().join(&m.name);
        }
        fs::create_dir_all(&feat.members[1].dir).unwrap();
        let brief = info(&tmp.path().join("tasks"), "feat", None);
        let access = access(&brief, &feat, "m-1");
        assert_eq!(access.dirs, std::slice::from_ref(&brief.dir));
        assert_eq!(access.read_only, std::slice::from_ref(&feat.members[1].dir));
        // A peer whose worktree is gone is left out.
        let access = super::access(&brief, &feat, "m-2");
        assert!(access.read_only.is_empty());
    }
}
