//! What the agent of a task member is told about its task and the other
//! members (its peers), and a chat's about itself: the note the daemon
//! replies to the agent's `SessionStart` hook, which Claude adds to the
//! session's context.
//!
//! The note is written when it is asked for, from the ledger as it is then:
//! at every session start, resume, `/clear` and compaction. It holds what
//! an agent needs before its first step and what rarely changes: its task,
//! its name, its peers' names, ids, repositories and worktrees, how to
//! reach them, which of their worktrees it can read, the task's brief and
//! its scratch directory, the agent that started it and the members it
//! started itself (`tam new`). What changes by the second (what the peers'
//! agents are doing) and changes in between are for `tam peers`.
//!
//! Except when a member joins, tasks merge or split, or its project changes,
//! which changes who an agent works with: those that run are told at their next
//! prompt or tool call (`daemon.rs`, `Change`), with the note as it is then
//! where the change calls for it.
//!
//! The chat that supervises a project gets another note: `project.rs`.

use std::path::{Path, PathBuf};

use tam_proto::{ChatInfo, MemberInfo, ProjectInfo, TaskBrief, TaskInfo};

use crate::ledger::{Ledger, Owner};
use crate::project;
use crate::provider::TaskAccess;

/// How many peers the note lists at most, and how many members the agent
/// started; `tam peers` and `tam ps` list them all.
const MAX_LISTED: usize = 8;

/// How the members of a task share its work, and when one writes to another
/// without being asked to.
const WORKING_TOGETHER: &str =
    "Each member does its own worktree's part of the task: leave the others' to them. Message a \
     peer before you change something its part depends on (an API, a schema, a shared name), when \
     you are blocked on its part, and when something it waits on is done; ask it about its side \
     before asking the user. It does not see this session: say in the message what it refers to.";

/// Where to read what the user runs next to a member's agent (#122).
const MEMBER_SHELLS: &str =
    "\nThe user may run commands in shells of their own in this worktree: tam output prints the \
     end of what the latest one shows, tam output <id> another's, one in a peer's worktree \
     too. tam peers lists them.";

/// The same for a chat's agent.
const CHAT_SHELLS: &str =
    "The user may run commands in shells of their own on this checkout: tam output prints the \
     end of what the latest one shows, tam output <id> another's (tam ps lists them).";

/// What an agent counts on when it hands work to another (`daemon/reports.rs`).
const REPORTS: &str = "tam tells you how they go in messages that wake you (the last message of \
                       each turn they end, a turn that fails, a question for the user, an agent \
                       that ends before its work is done): end your turn rather than poll them. \
                       tam diff <name> --turn shows what one changed in its last turn.";

/// The note for the agent of member (or chat) `id`, as the ledger is now; a
/// chat that supervises a project has `project::supervisor_note` instead.
/// `access`: what it may reach now, and the rules it was started with. `None`
/// for an unknown id.
pub fn session_note(ledger: &Ledger, id: &str, access: &TaskAccess) -> Option<String> {
    let mut started = started_note(ledger, id);
    let project = ledger.project_of(id);
    if let Some(chat) = ledger.chat(id) {
        let mut out = chat_note(&chat);
        if let Some(project) = &project {
            out.push_str(&project::member_note(project, "chat", false));
        }
        return Some(out + &started);
    }
    if !started.is_empty() {
        started.push_str(&format!("\n{REPORTS}"));
    }
    let (task, member) = ledger.member(id)?;
    let peers: Vec<(String, &MemberInfo)> = task
        .members
        .iter()
        .filter(|m| m.id != id)
        .map(|m| (ledger.address(id, &task, m), m))
        .collect();
    let root = crate::brief::tasks_root(ledger.path());
    let brief = crate::brief::info(&root, &task.name, ledger.brief(&task.name));
    let mut out = note(&task, &member, &peers);
    out.push_str(&access_note(&peers, &access.read_only));
    out.push_str(&brief_note(&brief, &member));
    out.push_str(MEMBER_SHELLS);
    let starter = ledger.starter(id);
    let same = project.as_ref().is_some_and(|project| {
        let started = starter.as_ref().map(Owner::id);
        started == Some(project.supervisor.as_str())
    });
    if let Some(starter) = starter.filter(|_| !same) {
        out.push_str(&starter_note(&starter, &ledger.address_of(id, &starter)));
    }
    if let Some(project) = &project {
        out.push_str(&project::task_note(project, &member, &access.rules, same));
    }
    out.push_str(&started);
    Some(out)
}

/// What the note says of `starter`, which started the member and which its
/// agent reaches at `address`.
fn starter_note(starter: &Owner, address: &str) -> String {
    let who = match starter {
        Owner::Chat(chat) => chat_name(chat),
        Owner::Member(_, member) => format!("{address} ({})", member.id),
    };
    format!(
        "\nYou were started by the agent of {who}. Each time you end your turn, tam sends it \
         your last message: say there what you did and what is left. When you need a decision or \
         a fact it may have, ask it: tam msg {address} \"<text>\"."
    )
}

/// How to name a chat to an agent: its id, which always resolves, and its
/// name or title when it has one.
pub fn chat_name(chat: &ChatInfo) -> String {
    match chat.label() {
        label if label == chat.id => format!("chat {}", chat.id),
        label => format!("chat {} (\"{label}\")", chat.id),
    }
}

/// What a chat's agent is, in a sentence.
pub fn chat_is(chat: &ChatInfo) -> String {
    format!(
        "This session is the agent of {}, on the main checkout of repository {}.",
        chat_name(chat),
        chat.repo
    )
}

/// The note for a chat's agent: what it is, and what it can count on when
/// it hands work to a task.
fn chat_note(chat: &ChatInfo) -> String {
    format!(
        "[tam] {} The tasks you start with tam new, each a worktree of its own with its own \
         agent, know that you started them. {REPORTS}\n{CHAT_SHELLS}",
        chat_is(chat)
    )
}

/// The members `id`'s agent started that are still there; empty without
/// any.
fn started_note(ledger: &Ledger, id: &str) -> String {
    let started = ledger.started(id);
    if started.is_empty() {
        return String::new();
    }
    let mut out = "\nStarted by you and still there:".to_string();
    for (task, member) in started.iter().take(MAX_LISTED) {
        let address = ledger.address(id, task, member);
        out.push_str(&member_line(&address, member));
    }
    if started.len() > MAX_LISTED {
        out.push_str(&format!(
            "\n- and {} more (tam ps lists every task)",
            started.len() - MAX_LISTED
        ));
    }
    out
}

pub fn member_line(address: &str, member: &MemberInfo) -> String {
    format!(
        "\n- {address} ({}): repo {}, branch {}, worktree {}",
        member.id,
        member.repo,
        member.branch,
        member.dir.display()
    )
}

/// Which of the peers' worktrees the agent can read: those that are there.
fn access_note(peers: &[(String, &MemberInfo)], readable: &[PathBuf]) -> String {
    let names: Vec<&str> = peers
        .iter()
        .filter(|(_, p)| readable.contains(&p.dir))
        .map(|(address, _)| address.as_str())
        .collect();
    if names.is_empty() {
        String::new()
    } else if names.len() == peers.len() {
        "\nYou can read the other members' worktrees, not edit them.".into()
    } else {
        format!(
            "\nYou can read the worktrees of {}, not edit them.",
            names.join(", ")
        )
    }
}

/// Where the task's brief is, how to write in it, and the scratch
/// directory.
fn brief_note(brief: &TaskBrief, member: &MemberInfo) -> String {
    let location = match &brief.reference {
        Some(reference) => {
            format!("{reference} (tam does not fetch it: open it with your own tools)")
        }
        None => format!("the file {}", brief.location()),
    };
    format!(
        "\nThe task's brief, what its members work from: {location}. Write in it under your \
         own heading, \"{heading}\", and what the members agree on (an API shape, a name) under \
         \"## Shared\"; leave the other headings to their members. Transient notes go in the \
         task's scratch directory, shared by its members: {scratch}. tam peers shows the brief \
         if it changes.",
        heading = crate::brief::heading(&member.name, &member.id),
        scratch = brief.scratch().display(),
    )
}

/// The note for `member` of `task`; `peers` are the other members, each
/// with the name the member's agent reaches it by.
fn note(task: &TaskInfo, member: &MemberInfo, peers: &[(String, &MemberInfo)]) -> String {
    let Some((example, _)) = peers.first() else {
        return format!(
            "[tam] This session is the agent of task {} (member {}), its only member for now. \
             If other members join (each a worktree of one repository with its own agent), \
             tam peers lists them and tam msg reaches them.",
            task.name, member.id
        );
    };
    let mut out = format!(
        "[tam] This session is the agent of {} (member {}) in task {}. Each member of a task \
         is a worktree of one repository with its own agent. The other members now:",
        member.name, member.id, task.name
    );
    for (address, peer) in peers.iter().take(MAX_LISTED) {
        out.push_str(&member_line(address, peer));
    }
    if peers.len() > MAX_LISTED {
        out.push_str(&format!(
            "\n- and {} more (tam peers lists them all)",
            peers.len() - MAX_LISTED
        ));
    }
    out.push_str(&format!(
        "\nTo message one: tam msg {example} \"<text>\" (add --wait to wait for its reply). \
         Members can join or leave later: tam peers lists the current ones and what their \
         agents are doing.\n{WORKING_TOGETHER}"
    ));
    out
}

/// What an agent is told when the answer to its question came from the agent
/// of `by`, which started it, or supervises its project (`supervised`): Claude
/// shows it as the user's.
pub fn answered_by(by: &str, supervised: Option<&ProjectInfo>) -> String {
    let why = match supervised {
        Some(project) => format!("which supervises project {}", project.name),
        None => "which started you".into(),
    };
    format!("[tam] This answer is from the agent of {by}, {why}, not from the user.")
}

/// What a member of `task` is told when `new` members join it (`tam new
/// --join`, `tam adopt --join`), each with the name to give `tam msg` from
/// there.
pub fn joined(task: &str, new: &[(String, &MemberInfo)]) -> String {
    let mut out = format!("[tam] New in this task ({task}):");
    for (address, member) in new {
        out.push_str(&member_line(address, member));
    }
    let Some((example, _)) = new.first() else {
        return out;
    };
    out.push_str(&format!(
        "\nTo message {}: tam msg {example} \"<text>\".",
        if new.len() == 1 { "it" } else { "one" }
    ));
    out
}

/// A merge of tasks `from` into task `into`, which is then named `name`
/// (`into` when it keeps its own), as the agents of the members involved are
/// told of it.
pub struct Merge<'a> {
    pub into: &'a str,
    pub from: &'a [String],
    pub name: &'a str,
}

impl Merge<'_> {
    /// To a member of `into`: its label was `before`, it is `now`.
    pub fn here(&self, before: &str, now: &str) -> String {
        let Merge { into, from, name } = self;
        let (tasks, were) = match from {
            [one] => (format!("Task {one}"), "was"),
            several => (format!("Tasks {}", several.join(", ")), "were"),
        };
        if name == into {
            return format!(
                "[tam] {tasks} {were} merged into this task ({into}): {} members joined it.",
                match from.len() {
                    1 => "its",
                    _ => "their",
                }
            );
        }
        format!(
            "[tam] {tasks} {were} merged into this task, which is now named {name} ({into} until \
             now): this member, {before} until now, is now {now}. {} The task's directory (brief, \
             scratch) moved with its name, as below: do not write under its old path.",
            self.names()
        )
    }

    /// To a member of `origin`, one of `from`. `kept`: where what that task's
    /// directory held is now.
    pub fn away(&self, origin: &str, before: &str, now: &str, kept: Option<&Path>) -> String {
        let Merge { into, name, .. } = self;
        let mut out = match name == into {
            true => format!("[tam] Task {origin} was merged into task {into}"),
            false => format!("[tam] Tasks {origin} and {into} were merged into one, {name}"),
        };
        out.push_str(&format!(
            ": this member, {before} until now, is {now}. {}",
            self.names()
        ));
        if let Some(kept) = kept {
            let old_path = match origin == *name {
                true => "its old path is the merged task's directory, as below",
                false => "do not write under its old path",
            };
            out.push_str(&format!(
                " What the directory of {origin} held (brief, scratch) is now in {}: {old_path}.",
                kept.display()
            ));
        }
        out
    }

    /// Which names no longer lead to a member.
    fn names(&self) -> String {
        let all = self.from.iter().map(String::as_str);
        let gone: Vec<&str> = all
            .chain([self.into])
            .filter(|task| *task != self.name)
            .collect();
        format!(
            "Names through {} {} no longer resolve; member ids still do.",
            match gone.len() {
                1 => "task",
                _ => "tasks",
            },
            gone.join(", ")
        )
    }
}

/// What a member (`before`) is told when it is split out of task `from`
/// into a new task `task`.
pub fn split_away(before: &str, from: &str, task: &str) -> String {
    format!(
        "[tam] This member, {before} until now, was split out of task {from} into a task of \
         its own: {task}. The members of {from} are no longer its peers (tam msg {from}/<member> \
         or a member id still reaches them)."
    )
}

/// What the members left in a task are told when member `before` (`id`) is
/// split out of it into a new task `task`.
pub fn split_off(before: &str, id: &str, task: &str) -> String {
    format!(
        "[tam] Member {before} ({id}) was split out of this task into task {task}: it is no \
         longer a peer."
    )
}

/// What an agent that runs is told of `changes`, in `room` characters: the
/// latest ones that fit, then its whole `note`, which says how things are.
pub fn told(changes: Vec<String>, note: Option<String>, room: usize) -> Option<String> {
    // With its line break.
    let length = |text: &str| project::length(text) + 1;
    let mut room = room.saturating_sub(note.as_deref().map_or(0, length));
    let mut told = Vec::new();
    for change in changes.into_iter().rev() {
        let Some(left) = room.checked_sub(length(&change)) else {
            break;
        };
        room = left;
        told.push(change);
    }
    told.reverse();
    told.extend(note);
    (!told.is_empty()).then(|| told.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn member(id: &str, name: &str, repo: &str) -> MemberInfo {
        MemberInfo {
            id: id.into(),
            name: name.into(),
            repo: repo.into(),
            repo_root: None,
            branch: "feat".into(),
            dir: PathBuf::from("/w").join(format!("{repo}--feat")),
            health: None,
            by: None,
        }
    }

    fn task(members: Vec<MemberInfo>) -> TaskInfo {
        TaskInfo {
            name: "feat".into(),
            members,
            created_at: 0,
            run_count: 0,
            last_activity: None,
            snooze: None,
            project: None,
        }
    }

    #[test]
    fn the_oldest_changes_make_room_for_the_note() {
        let changes = || vec!["one".to_string(), "two".into(), "three".into()];
        let told = |note: Option<&str>, room| told(changes(), note.map(str::to_string), room);
        let all = "one\ntwo\nthree\nwhole note";
        assert_eq!(told(Some("whole note"), 100).unwrap(), all);
        for (room, some) in [(12, "whole note"), (17, "three\nwhole note")] {
            assert_eq!(told(Some("whole note"), room).unwrap(), some);
        }
        assert_eq!(told(None, 100).unwrap(), "one\ntwo\nthree");
        assert_eq!(told(None, 2), None);
    }

    #[test]
    fn a_member_learns_its_task_and_peers() {
        let api = member("m-1", "api", "backend");
        let web = member("m-2", "web", "frontend");
        let feat = task(vec![api.clone(), web.clone()]);
        assert_eq!(
            note(&feat, &api, &[("web".into(), &web)]),
            "[tam] This session is the agent of api (member m-1) in task feat. Each member of \
             a task is a worktree of one repository with its own agent. The other members now:\n\
             - web (m-2): repo frontend, branch feat, worktree /w/frontend--feat\n\
             To message one: tam msg web \"<text>\" (add --wait to wait for its reply). Members \
             can join or leave later: tam peers lists the current ones and what their agents \
             are doing.\n\
             Each member does its own worktree's part of the task: leave the others' to them. \
             Message a peer before you change something its part depends on (an API, a schema, a \
             shared name), when you are blocked on its part, and when something it waits on is \
             done; ask it about its side before asking the user. It does not see this session: \
             say in the message what it refers to."
        );
    }

    #[test]
    fn an_only_member_learns_how_to_find_later_ones() {
        let api = member("m-1", "api", "backend");
        let note = note(&task(vec![api.clone()]), &api, &[]);
        assert!(note.starts_with("[tam] This session is the agent of task feat (member m-1), its only member for now."), "{note}");
        assert!(note.contains("tam peers"), "{note}");
        // Nobody to share the work with yet.
        assert!(!note.contains(WORKING_TOGETHER), "{note}");
    }

    #[test]
    fn a_member_learns_the_brief_and_what_it_can_read() {
        let api = member("m-1", "api", "backend");
        let web = member("m-2", "web", "frontend");
        let docs = member("m-3", "docs", "docs");
        let peers = [("web".to_string(), &web), ("docs".to_string(), &docs)];
        assert_eq!(access_note(&peers, &[]), "");
        assert_eq!(
            access_note(&peers, std::slice::from_ref(&web.dir)),
            "\nYou can read the worktrees of web, not edit them."
        );
        assert_eq!(
            access_note(&peers, &[web.dir.clone(), docs.dir.clone()]),
            "\nYou can read the other members' worktrees, not edit them."
        );

        let local = TaskBrief {
            reference: None,
            dir: PathBuf::from("/d/tasks/feat"),
        };
        assert_eq!(
            brief_note(&local, &api),
            "\nThe task's brief, what its members work from: the file /d/tasks/feat/brief.md. \
             Write in it under your own heading, \"## api (m-1)\", and what the members agree \
             on (an API shape, a name) under \"## Shared\"; leave the other headings to their \
             members. Transient notes go in the task's scratch directory, shared by its members: \
             /d/tasks/feat/scratch. tam peers shows the brief if it changes."
        );
        let linked = TaskBrief {
            reference: Some("https://t/CS-1".into()),
            ..local
        };
        let note = brief_note(&linked, &api);
        assert!(
            note.starts_with(
                "\nThe task's brief, what its members work from: https://t/CS-1 (tam does not \
                 fetch it: open it with your own tools). Write in it"
            ),
            "{note}"
        );
    }

    #[test]
    fn a_member_learns_who_started_it() {
        let api = member("m-1", "api", "backend");
        let by_member = Owner::Member(task(vec![api.clone()]), api);
        assert_eq!(
            starter_note(&by_member, "api"),
            "\nYou were started by the agent of api (m-1). Each time you end your turn, tam sends \
             it your last message: say there what you did and what is left. When you need a \
             decision or a fact it may have, ask it: tam msg api \"<text>\"."
        );
        let mut chat = chat(None);
        let note = starter_note(&Owner::Chat(chat.clone()), "c-1");
        assert!(note.contains("by the agent of chat c-1. Each"), "{note}");
        assert!(note.ends_with("tam msg c-1 \"<text>\"."), "{note}");
        // Its name is for reading: only the id is sure to resolve.
        chat.name = Some("plan".into());
        let note = starter_note(&Owner::Chat(chat), "c-1");
        assert!(note.contains("of chat c-1 (\"plan\"). Each"), "{note}");
    }

    #[test]
    fn a_chat_learns_what_it_is_and_what_it_started() {
        assert_eq!(
            chat_note(&chat(Some("plan"))),
            "[tam] This session is the agent of chat c-1 (\"plan\"), on the main checkout of \
             repository api. The tasks you start with tam new, each a worktree of its own with \
             its own agent, know that you started them. tam tells you how they go in messages \
             that wake you (the last message of each turn they end, a turn that fails, a question \
             for the user, an agent that ends before its work is done): end your turn rather than \
             poll them. tam diff <name> --turn shows what one changed in its last turn.\n\
             The user may run commands in shells of their own on this checkout: tam output prints \
             the end of what the latest one shows, tam output <id> another's (tam ps lists them)."
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let mut ledger = Ledger::open(&tmp.path().join("ledger.jsonl")).unwrap().0;
        let src = std::path::Path::new("/src/api");
        let id = ledger.create_chat(src, "claude", None, None).unwrap().id;
        let bare = session_note(&ledger, &id, &TaskAccess::default()).unwrap();
        assert!(bare.ends_with(CHAT_SHELLS), "{bare}");
        let mut ids = Vec::new();
        for i in 0..10 {
            let new = tam_proto::NewMember {
                repo_root: "/src/api".into(),
                branch: format!("fix-{i}"),
                dir: format!("/w/api--fix-{i}").into(),
            };
            let name = format!("fix-{i}");
            let task = ledger
                .create_task_by(&name, &[new], &[], Some(&id), None)
                .unwrap();
            ids.push(task.members[0].id.clone());
        }
        let note = session_note(&ledger, &id, &TaskAccess::default()).unwrap();
        let list = note.strip_prefix(&bare).unwrap();
        let first = format!(
            "\nStarted by you and still there:\n- fix-0 ({}): repo api, branch fix-0, worktree \
             /w/api--fix-0\n- fix-1 (",
            ids[0]
        );
        assert!(list.starts_with(&first), "{list}");
        let end = "\n- and 2 more (tam ps lists every task)";
        assert!(list.ends_with(end), "{list}");
        let note = session_note(&ledger, &ids[0], &TaskAccess::default()).unwrap();
        assert!(note.contains(MEMBER_SHELLS), "{note}");
        let starter = format!("started by the agent of chat {id}. Each");
        assert!(note.contains(&starter), "{note}");
        assert!(!note.contains(REPORTS), "{note}");
        // One that starts others learns what a chat knows from the start.
        let new = tam_proto::NewMember {
            repo_root: "/src/api".into(),
            branch: "sub".into(),
            dir: "/w/api--sub".into(),
        };
        ledger
            .create_task_by("sub", &[new], &[], Some(&ids[0]), None)
            .unwrap();
        let note = session_note(&ledger, &ids[0], &TaskAccess::default()).unwrap();
        let sub = "worktree /w/api--sub\ntam tells you how they go";
        assert!(note.contains(sub) && note.ends_with(REPORTS), "{note}");
        ledger.close_chat(&id).unwrap();
        let note = session_note(&ledger, &ids[0], &TaskAccess::default()).unwrap();
        assert!(!note.contains("started by"), "{note}");
    }

    fn chat(name: Option<&str>) -> ChatInfo {
        ChatInfo {
            id: "c-1".into(),
            name: name.map(str::to_string),
            provider: "claude".into(),
            repo: "api".into(),
            dir: "/src/api".into(),
            created_at: 0,
            keep: false,
            session: None,
            last_turn_at: None,
            closes_at: None,
            run_count: 0,
            title: None,
            last_prompt: None,
            snooze: None,
            project: None,
        }
    }

    #[test]
    fn long_peer_lists_are_cut() {
        let members: Vec<MemberInfo> = (0..12)
            .map(|i| member(&format!("m-{i}"), &format!("r{i}"), &format!("r{i}")))
            .collect();
        let peers: Vec<(String, &MemberInfo)> =
            members[1..].iter().map(|m| (m.name.clone(), m)).collect();
        let note = note(&task(members.clone()), &members[0], &peers);
        assert_eq!(
            note.lines().filter(|l| l.starts_with("- r")).count(),
            MAX_LISTED
        );
        assert!(
            note.contains("- and 3 more (tam peers lists them all)"),
            "{note}"
        );
        assert!(note.contains("tam msg r1 "), "{note}");
    }

    #[test]
    fn a_member_that_joins_is_announced() {
        let docs = member("m-3", "docs", "docs");
        let web = member("m-2", "web", "frontend");
        assert_eq!(
            joined("feat", &[("docs".into(), &docs)]),
            "[tam] New in this task (feat):\n\
             - docs (m-3): repo docs, branch feat, worktree /w/docs--feat\n\
             To message it: tam msg docs \"<text>\"."
        );
        let both = joined("feat", &[("docs".into(), &docs), ("feat/web".into(), &web)]);
        assert!(both.contains("\n- feat/web (m-2): repo frontend"), "{both}");
        assert!(both.contains("To message one: tam msg docs"), "{both}");
    }

    #[test]
    fn merges_and_splits_say_what_changed() {
        let (one, two) = (["ui".to_string()], ["ui".to_string(), "docs".to_string()]);
        let merge = |from, name| Merge {
            into: "feat",
            from,
            name,
        };
        assert_eq!(
            merge(&one, "feat").here("feat", "feat/api"),
            "[tam] Task ui was merged into this task (feat): its members joined it."
        );
        assert_eq!(
            merge(&two, "feat").here("feat", "feat/api"),
            "[tam] Tasks ui, docs were merged into this task (feat): their members joined it."
        );
        assert_eq!(
            merge(&two, "feat").away("ui", "ui", "feat/web", None),
            "[tam] Task ui was merged into task feat: this member, ui until now, is feat/web. \
             Names through tasks ui, docs no longer resolve; member ids still do."
        );
        let kept = Path::new("/d/tasks/feat/scratch/from-ui");
        let away = merge(&one, "feat").away("ui", "ui", "feat/web", Some(kept));
        assert!(
            away.ends_with(
                "Names through task ui no longer resolve; member ids still do. What the \
                 directory of ui held (brief, scratch) is now in /d/tasks/feat/scratch/from-ui: \
                 do not write under its old path."
            ),
            "{away}"
        );

        // Under another name, a merged task's too.
        assert_eq!(
            merge(&one, "all").here("feat", "all/api"),
            "[tam] Task ui was merged into this task, which is now named all (feat until now): \
             this member, feat until now, is now all/api. Names through tasks ui, feat no longer \
             resolve; member ids still do. The task's directory (brief, scratch) moved with its \
             name, as below: do not write under its old path."
        );
        assert_eq!(
            merge(&one, "ui").away("ui", "ui", "ui/web", None),
            "[tam] Tasks ui and feat were merged into one, ui: this member, ui until now, is \
             ui/web. Names through task feat no longer resolve; member ids still do."
        );
        // Its old path is where it is to write now.
        let kept = Path::new("/d/tasks/ui/scratch/from-ui");
        let away = merge(&one, "ui").away("ui", "ui", "ui/web", Some(kept));
        assert!(
            away.ends_with(
                "What the directory of ui held (brief, scratch) is now in \
                 /d/tasks/ui/scratch/from-ui: its old path is the merged task's directory, as \
                 below."
            ),
            "{away}"
        );
        let split = split_away("feat/web", "feat", "web");
        assert!(
            split.contains("split out of task feat into a task of its own: web."),
            "{split}"
        );
        assert_eq!(
            split_off("feat/web", "m-2", "web"),
            "[tam] Member feat/web (m-2) was split out of this task into task web: it is no \
             longer a peer."
        );
    }
}
