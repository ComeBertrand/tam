//! What a project (#116) has beside the ledger, and what its agents are told
//! of it.
//!
//! Its directory, `projects/<id>/` next to the ledger (the id: a project can
//! change its name), holds `project.md`: the memory of the chat that
//! supervises it, whose agent keeps it and must be able to go on from it
//! alone. Every agent of the project can read it. It is made with the project,
//! or when first needed; tam never changes it once somebody wrote in it. When
//! the project is closed, what somebody wrote there is kept in
//! `projects/.dropped/`.
//!
//! The user's own instructions for the agents that supervise are in
//! `supervisor.md`, next to tam's config: given to them with their role.
//!
//! What the daemon does for the chat that supervises a project is in
//! `daemon/supervisor.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tam_proto::ProjectInfo;
use tracing::warn;

use crate::brief::{component, date, dir_name, free_path, rename, write, DROPPED};

const FILE: &str = "project.md";
/// How the template's comment starts: [`is_written`] skips it by that.
const TEMPLATE_COMMENT: &str = "<!-- tam:";
const TITLE: &str = "# Project: ";
const HEADINGS: [&str; 6] = [
    "## Goal",
    "## Done when",
    "## Branch",
    "## Tasks",
    "## Decisions",
    "## Events",
];

/// How many agents of a project may run at once, its supervisor's apart, when
/// neither the project nor the config says.
pub const AGENTS: u32 = 4;

/// Most characters a hook adds to an agent's context: Claude replaces more by
/// the path of a file it does not say to read.
pub const MAX_CONTEXT: usize = 10_000;
/// Most characters of a note. The rest is for what may come with it (what
/// changed, whose answer it was).
const MAX_NOTE: usize = MAX_CONTEXT - 1000;
/// Most characters of its list of what is in the project.
const MAX_LIST: usize = 2500;

/// The directory holding the projects' directories: `projects/` next to the
/// ledger.
pub fn root(ledger_path: &Path) -> PathBuf {
    ledger_path
        .parent()
        .unwrap_or_else(|| Path::new("/"))
        .join("projects")
}

pub fn file(root: &Path, id: &str) -> PathBuf {
    root.join(id).join(FILE)
}

/// Make sure the project's directory and file are there. What somebody wrote
/// is left alone; a template nobody wrote in takes the project's name.
pub fn ensure(project: &ProjectInfo) -> Result<()> {
    let file = &project.file;
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let template = template(&project.name);
    let blank = match fs::read_to_string(file) {
        Ok(text) => text != template && !is_written(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
    };
    match blank {
        true => write(file, &template),
        false => Ok(()),
    }
}

/// The directory of a closed project goes. When somebody wrote in it, it is
/// kept whole in `.dropped/`, under the project's name: returns where its
/// file is then.
pub fn retire(root: &Path, project: &ProjectInfo, closed_at: u64) -> Result<Option<PathBuf>> {
    let Some(dir) = project.file.parent().filter(|dir| dir.exists()) else {
        return Ok(None);
    };
    if is_blank(dir) {
        fs::remove_dir_all(dir).with_context(|| format!("cannot remove {}", dir.display()))?;
        return Ok(None);
    }
    let stem = format!("{}-{}", component(&project.name), date(closed_at));
    let kept = free_path(&root.join(DROPPED), &stem, "")?;
    rename(dir, &kept)?;
    let file = kept.join(FILE);
    Ok(Some(if file.exists() { file } else { kept }))
}

fn template(name: &str) -> String {
    let mut out = format!(
        "{TITLE}{name}\n\n\
         {TEMPLATE_COMMENT} the memory of the chat that supervises project {name}. Its agent keeps it\n\
         up to date and must be able to go on from it alone. Every agent of the project can\n\
         read it. -->\n"
    );
    for heading in HEADINGS {
        out.push_str(&format!("\n{heading}\n"));
    }
    out
}

/// Whether the file holds more than tam's template: a line that is neither
/// blank, nor one of its headings, nor in its comment.
fn is_written(text: &str) -> bool {
    let mut in_comment = false;
    text.lines().map(str::trim).any(|line| {
        if in_comment || line.starts_with(TEMPLATE_COMMENT) {
            in_comment = !line.ends_with("-->");
            return false;
        }
        !line.is_empty() && !line.starts_with(TITLE) && !HEADINGS.contains(&line)
    })
}

/// Whether a project's directory holds only what tam put there. What cannot
/// be read is not.
fn is_blank(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        entry.is_ok_and(|entry| {
            dir_name(&entry.path()) == FILE
                && fs::read_to_string(entry.path()).is_ok_and(|text| !is_written(&text))
        })
    })
}

/// How many agents of a project may run at once (`[project] agents`), from
/// the text of a config file: `Err` says what is wrong with it.
fn parse_agents(text: &str) -> Result<u32, String> {
    let config: toml::Table =
        toml::from_str(text).map_err(|e| format!("the config cannot be read: {e}"))?;
    let Some(section) = config.get("project") else {
        return Ok(AGENTS);
    };
    let Some(section) = section.as_table() else {
        return Err("[project] is not a table".into());
    };
    let agents = match section.get("agents") {
        None => Some(AGENTS),
        Some(value) => value.as_integer().and_then(|n| u32::try_from(n).ok()),
    };
    agents
        .filter(|n| *n > 0)
        .ok_or_else(|| "project.agents is a number of agents, at least 1".into())
}

/// `[project] agents` as it is now: `Err` says what is wrong with the config.
pub fn configured_agents() -> Result<u32, String> {
    let Some(path) = tam_worktree::config::config_path() else {
        return Ok(AGENTS);
    };
    match fs::read_to_string(&path) {
        Ok(text) => parse_agents(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AGENTS),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// How many agents of a project may run at once when it has no number of its
/// own: what the config says, or a number given (tests).
#[derive(Debug, Default)]
pub struct AgentLimit {
    given: Option<u32>,
    /// What was wrong with the config last time: said once in the log.
    problem: Option<String>,
}

impl AgentLimit {
    pub fn new(given: Option<u32>) -> Self {
        Self {
            given,
            problem: None,
        }
    }

    /// The number, by what the config says now ([`configured_agents`]). A
    /// config that cannot be read does not lift the limit: it is [`AGENTS`].
    pub fn by(&mut self, configured: Result<u32, String>) -> u32 {
        let (agents, problem) = match self.given.map_or(configured, Ok) {
            Ok(agents) => (agents, None),
            Err(problem) => (AGENTS, Some(problem)),
        };
        if let Some(problem) = problem
            .as_ref()
            .filter(|p| self.problem.as_ref() != Some(p))
        {
            warn!("at most {AGENTS} agents of a project at once: {problem}");
        }
        self.problem = problem;
        agents
    }
}

/// The user's instructions for the agents that supervise a project.
pub struct Instructions {
    path: PathBuf,
    /// `Err`: why they cannot be read.
    text: Result<String, String>,
}

impl Instructions {
    /// Those in `supervisor.md`, next to tam's config; `None` without any.
    pub fn load() -> Option<Self> {
        let path = tam_worktree::config::config_path()?.with_file_name("supervisor.md");
        Self::read(path)
    }

    fn read(path: PathBuf) -> Option<Self> {
        let text = match fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => return None,
            Ok(text) => Ok(text.trim().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => Err(e.to_string()),
        };
        Some(Self { path, text })
    }

    /// The end of a note that has `room` characters left: the instructions, or
    /// where to read them when they do not fit (cut, they could say something
    /// else).
    fn note(&self, room: usize) -> String {
        let path = self.path.display();
        match &self.text {
            Ok(text) => {
                let whole = format!("\n\nThe user's instructions for you ({path}):\n{text}");
                match length(&whole) <= room {
                    true => whole,
                    false => format!(
                        "\n\nThe user wrote instructions for you in {path}: read that file before \
                         anything else."
                    ),
                }
            }
            Err(why) => format!(
                "\n\nThe user wrote instructions for you in {path}, which tam cannot read ({why}): \
                 tell them."
            ),
        }
    }
}

/// The length of a text as Claude counts it.
pub fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// What the agent that supervises `project` is told when its session starts,
/// is compacted or cleared, and as it becomes the one: who it is (`who`, a
/// sentence), its role, and what is in the project now (`inside`, a line
/// each).
pub fn supervisor_note(
    project: &ProjectInfo,
    who: &str,
    inside: &[String],
    instructions: Option<&Instructions>,
) -> String {
    let ProjectInfo {
        name, max_agents, ..
    } = project;
    let file = project.file.display();
    let mut out = format!(
        "[tam] {who} It supervises project {name}: it takes the project to its goal through the \
         agents of its tasks, and writes no product code itself.\n\n\
         The project's file is your memory: {file}. This conversation can be cut at any time \
         (compaction, /clear, a restart), and you must be able to go on from the file alone. Read \
         it now, and update it after each event: the goal and what done means, the tasks in order \
         with their state, the decisions (question, answer, why, and whether the user is to review \
         it), what happened. Every agent of the project can read it; only you write it.\n\n\
         Agree with the user on the goal and on what done means. Then decide these yourself, \
         without waiting for them:\n\
         - the plan: which tasks, in which order, which at the same time;\n\
         - technical choices;\n\
         - choices of behaviour, interface, migration or scope within the goal: mark these for \
         review in the file;\n\
         - the answers to the agents' questions (tam ask);\n\
         - the fixes, reviews and rebases to ask agents for.\n\
         Decide on facts: read the code, or ask the agent that knows it. The same question gets \
         the same answer: look in the file first.\n\n\
         Leave these to the user:\n\
         - a change of the goal, and a contradiction in it that changes what gets built;\n\
         - what only they, or other people, know;\n\
         - what agents ask permission for, and the plans they submit;\n\
         - merging into the default branch or a release branch;\n\
         - dropping a task with --force, and anything outside the project.\n\
         Ask them in the message that ends your turn, not in a dialog: nothing reaches you while \
         one is open. What depends on their answer waits; the rest goes on.\n\n\
         tam new <task> -r <repo> -d -p \"<prompt>\" starts a task in the project, and what its \
         agents start is part of it too. At most {max_agents} of its agents run at once, yours \
         apart, those at their prompt included: stop one that is done to make room (tam stop \
         <task>; its session is kept). You can read the worktrees of all its tasks. tam diff \
         <task> --turn shows what a turn changed, tam ps {name} all there is in the project, tam \
         output <id> the end of what one of its shells shows. Once a task is merged, tam drop \
         <task> removes it.\n\n\
         tam tells you how each of its agents goes in messages that wake you, those you did not \
         start too: a turn that ended, with its last message, or failed, a question, an agent gone \
         before its work was done. End your turn rather than poll. You and they write to each \
         other as often as needed (tam msg <task>), but each message gives its agent a turn, whose \
         end tam tells you: write when there is something to do or to know.\n\n"
    );
    out.push_str(&list(name, inside));
    if let Some(instructions) = instructions {
        out.push_str(&instructions.note(MAX_NOTE.saturating_sub(length(&out))));
    }
    out
}

/// What is in project `name`: its lines, as many as fit, and how many more.
fn list(name: &str, inside: &[String]) -> String {
    if inside.is_empty() {
        return "Nothing else is in it yet.".into();
    }
    let mut out = "In it now:".to_string();
    for (n, line) in inside.iter().enumerate() {
        if length(&out) + length(line) > MAX_LIST {
            let more = inside.len() - n;
            out.push_str(&format!(
                "\n- and {more} more (tam ps {name} lists them all)"
            ));
            break;
        }
        out.push_str(line);
    }
    out
}

/// What the other agents of a project are told of it: `what` they run for
/// (`task`, `chat`), and whether the one that supervises it started them.
pub fn member_note(project: &ProjectInfo, what: &str, started: bool) -> String {
    let ProjectInfo {
        name, supervisor, ..
    } = project;
    let started = match started {
        true => " It started you.",
        false => "",
    };
    format!(
        "\nThis {what} is part of project {name}, which the agent of chat {supervisor} \
         supervises.{started} Each time you end your turn, tam sends it your last message: say \
         there what you did and what is left. It may answer your questions and give you more to \
         do. When you need a decision or a fact, ask it: tam msg {supervisor} \"<text>\". It \
         decides for the project, but it is not the user: only they approve what you ask \
         permission for. The project's goal, plan and decisions are in its file, which only that \
         agent writes: {}.",
        project.file.display()
    )
}

/// What the agent that supervises `project` is told once nothing in it runs
/// any more.
pub fn quiet_text(project: &ProjectInfo) -> String {
    format!(
        "Nothing runs any more in project {}, and no message is on its way to you. If its goal is \
         not reached and you do not wait for the user, go on with what is left: {}. If it is \
         reached, or only the user can say what comes next, tell them and end your turn. tam says \
         this once, until another of the project's agents has had a turn.",
        project.name,
        project.file.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn project(root: &Path) -> ProjectInfo {
        ProjectInfo {
            id: "p-0000abcd".into(),
            name: "checkout".into(),
            supervisor: "c-0000abcd".into(),
            created_at: 0,
            snooze: None,
            file: file(root, "p-0000abcd"),
            max_agents: 4,
        }
    }

    #[test]
    fn the_file_is_made_once_and_kept_when_written_in() {
        let tmp = TempDir::new().unwrap();
        let root = root(&tmp.path().join("ledger.jsonl"));
        let mut project = project(&root);
        let read = |project: &ProjectInfo| fs::read_to_string(&project.file).unwrap();
        ensure(&project).unwrap();
        assert!(read(&project).starts_with("# Project: checkout\n"));
        assert!(!is_written(&read(&project)));

        project.name = "payments".into();
        ensure(&project).unwrap();
        assert!(read(&project).starts_with("# Project: payments\n"));
        assert!(read(&project).contains("supervises project payments."));

        let written = read(&project).replace("## Goal\n", "## Goal\n\nPay in two clicks.\n");
        fs::write(&project.file, &written).unwrap();
        project.name = "checkout".into();
        ensure(&project).unwrap();
        assert_eq!(read(&project), written);

        let notes = project.file.with_file_name("notes.md");
        fs::write(&notes, "more").unwrap();
        let kept = retire(&root, &project, 0).unwrap().unwrap();
        assert_eq!(kept, root.join(".dropped/checkout-1970-01-01/project.md"));
        assert_eq!(fs::read_to_string(&kept).unwrap(), written);
        assert!(kept.with_file_name("notes.md").is_file());
        assert!(!project.file.parent().unwrap().exists());
        assert_eq!(retire(&root, &project, 0).unwrap(), None);

        // Another of that name closed the same day has a place of its own.
        ensure(&project).unwrap();
        fs::write(&project.file, "done").unwrap();
        let kept = retire(&root, &project, 0).unwrap().unwrap();
        assert_eq!(kept, root.join(".dropped/checkout-1970-01-01-2/project.md"));
    }

    #[test]
    fn a_file_nobody_wrote_in_goes_with_its_project() {
        let tmp = TempDir::new().unwrap();
        let project = project(tmp.path());
        ensure(&project).unwrap();
        assert_eq!(retire(tmp.path(), &project, 0).unwrap(), None);
        assert!(!project.file.parent().unwrap().exists());
        assert!(!tmp.path().join(DROPPED).exists());
        // Beside a file of somebody's, even an untouched one stays.
        ensure(&project).unwrap();
        fs::write(project.file.with_file_name("plan.md"), "x").unwrap();
        assert!(retire(tmp.path(), &project, 0).unwrap().is_some());
    }

    #[test]
    fn the_config_says_how_many_agents() {
        assert_eq!(parse_agents(""), Ok(AGENTS));
        assert_eq!(parse_agents("[project]\n"), Ok(AGENTS));
        assert_eq!(parse_agents("[project]\nagents = 7\n"), Ok(7));
        for (text, why) in [
            ("[project]\nagents = 0", "at least 1"),
            ("[project]\nagents = -2", "at least 1"),
            ("[project]\nagents = \"many\"", "at least 1"),
            ("project = 3", "[project] is not a table"),
            ("[project", "the config cannot be read"),
        ] {
            let problem = parse_agents(text).unwrap_err();
            assert!(problem.contains(why), "{text}: {problem}");
        }
        let mut limit = AgentLimit::default();
        assert_eq!(limit.by(Ok(7)), 7);
        assert_eq!(limit.by(Err("no".into())), AGENTS);
        assert_eq!(AgentLimit::new(Some(2)).by(Ok(7)), 2);
    }

    #[test]
    fn the_users_instructions_come_whole_or_not_at_all() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("supervisor.md");
        assert!(Instructions::read(path.clone()).is_none());
        fs::write(&path, " \n").unwrap();
        assert!(Instructions::read(path.clone()).is_none());

        fs::write(&path, "Reviews go to a new agent.\n").unwrap();
        let instructions = Instructions::read(path.clone()).unwrap();
        let whole = instructions.note(1000);
        assert!(
            whole.ends_with("supervisor.md):\nReviews go to a new agent."),
            "{whole}"
        );
        let too_long = instructions.note(50);
        assert!(!too_long.contains("Reviews go"), "{too_long}");
        assert!(too_long.contains("read that file before"), "{too_long}");

        fs::write(&path, [0xff, 0xfe]).unwrap();
        let unreadable = Instructions::read(path).unwrap().note(1000);
        assert!(unreadable.contains("which tam cannot read"), "{unreadable}");
    }

    #[test]
    fn the_projects_agents_learn_who_supervises_them() {
        let project = project(Path::new("/d/projects"));
        let note = member_note(&project, "task", false);
        let start = "\nThis task is part of project checkout, which the agent of chat c-0000abcd \
                     supervises. Each time you end your turn, tam sends it your last message: ";
        assert!(note.starts_with(start), "{note}");
        assert!(note.contains("not the user: only they approve"), "{note}");
        assert!(
            note.ends_with(" /d/projects/p-0000abcd/project.md."),
            "{note}"
        );
        let started = member_note(&project, "chat", true);
        assert!(
            started.contains("supervises. It started you. Each time"),
            "{started}"
        );
    }

    #[test]
    fn the_note_of_a_supervisor_fits_whatever_is_in_the_project() {
        let tmp = TempDir::new().unwrap();
        let mut project = project(&tmp.path().join("a-long-directory-name".repeat(4)));
        project.name = "a project whose name is long enough to matter".into();
        let line = |n: usize| {
            format!(
                "\n- a-task-with-a-long-name-{n}/frontend (m-0000{n:04}): repo frontend, branch \
                 a-task-with-a-long-name-{n}, worktree /home/somebody/worktrees/frontend--{n}; \
                 its agent does not run (tam run a-task-with-a-long-name-{n}/frontend resumes it)"
            )
        };
        let lines: Vec<String> = (0..40).map(line).collect();
        let path = tmp.path().join("supervisor.md");
        fs::write(&path, "Do as we said. ".repeat(100)).unwrap();
        let instructions = Instructions::read(path);
        let note = supervisor_note(&project, "Who.", &lines, instructions.as_ref());
        assert!(length(&note) <= MAX_NOTE, "{}", length(&note));
        assert!(
            note.contains("\n- a-task-with-a-long-name-0/frontend"),
            "{note}"
        );
        let more = note.lines().find(|l| l.contains(" more (tam ps ")).unwrap();
        assert!(more.starts_with("- and "), "{more}");

        let alone = supervisor_note(&project, "Who.", &[], None);
        assert!(alone.ends_with("Nothing else is in it yet."), "{alone}");
        // Room is left for instructions of a page.
        assert!(length(&alone) < MAX_NOTE - 2500, "{}", length(&alone));
    }
}
