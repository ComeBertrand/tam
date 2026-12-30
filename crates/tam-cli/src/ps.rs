//! `tam ps`'s text: the projects first, a row each, nothing of what is in
//! them (`tam ps PROJECT` prints that: the tables below); the chats, a row
//! each, with their ids; then the shells on main checkouts, with their ids;
//! then a row per task, and below a task with several members a row per
//! member (its status, worktree and context), and below a member (or a task
//! of one) a row per shell in its worktree, as in the dashboard's list; then
//! what is wrong with worktrees; last, in a table of their own, the snoozed
//! projects, chats and tasks, and when they wake. `tam ps --json` is
//! `script::ps`.

use anyhow::Result;

use crate::chat::{describe, time_left, Chat, Closes};
use crate::client::Client;
use crate::health;
use crate::project::{Listing, Project};
use crate::script;
use crate::task::{Member, Task};
use crate::when::{self, Clock};
use crate::{format_age, shorten_home};
use tam_proto::ShellInfo;

const HEADER: [&str; 6] = ["STATUS", "TASK", "RUNS", "LAST", "DIR", "CTX"];
/// The columns aligned to the right: RUNS, LAST, CTX.
const RIGHT: [bool; 6] = [false, false, true, true, false, true];
const SPACING: &str = "  ";

pub async fn ps(project: Option<&str>, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let only = crate::project::asked(&mut client, project).await?;
    // Fresh worktree health from the daemon.
    let mut infos = client.reconcile().await?;
    let mut chats = client.list_chats().await?;
    let mut shells = client.list_shells().await?;
    let agents = client.list_agents().await.unwrap_or_default();
    let mut projects = client.list_projects().await?;
    if let Some(only) = &only {
        projects.retain(|p| p.id == only.id);
        let inside = |project: &Option<String>| project.as_ref() == Some(&only.id);
        infos.retain(|t| inside(&t.project));
        chats.retain(|c| inside(&c.project));
        shells.retain(|s| match &s.member {
            Some(member) => infos.iter().any(|t| t.member(member).is_some()),
            None => inside(&s.project),
        });
    }

    let tasks = infos.iter().cloned();
    let mut tasks: Vec<Task> = tasks.map(|t| Task::from_info(t, &agents)).collect();
    tasks.sort_by_key(|t| (t.status().sort_priority(), t.name.clone()));
    // Most urgent first, else in creation order.
    let with_agents = chats.iter().cloned().map(|c| Chat::new(c, &agents));
    let mut with_agents: Vec<Chat> = with_agents.collect();
    with_agents.sort_by_key(|c| c.status().sort_priority());
    let mut listing = Listing::new(projects, tasks, with_agents, shells.clone());
    if json {
        let projects = &listing.projects;
        return script::ps(&mut client, infos, chats, shells, &agents, projects).await;
    }
    if only.is_some() {
        if let Some(project) = listing.projects.pop() {
            println!("{}", heading(&project));
            println!();
            listing = Listing::inside(project);
        }
    }
    for line in text(listing, Clock::system()) {
        println!("{line}");
    }
    Ok(())
}

fn heading(project: &Project) -> String {
    let info = &project.info;
    let chat = project.chats.iter().find(|c| c.info.id == info.supervisor);
    let chat = chat.map_or(info.supervisor.clone(), |c| describe(&c.info));
    let branch = info.branch.as_ref();
    let branch = branch.map_or_else(String::new, |b| format!(" on branch '{b}'"));
    format!("Project '{}'{branch}, supervised by chat {chat}", info.name)
}

/// `listing` as `tam ps` prints it, line by line: its tables that have rows,
/// a blank line between them, each in the order given.
pub fn text(listing: Listing, clock: Clock) -> Vec<String> {
    let Listing {
        projects,
        tasks,
        chats,
        shells,
    } = listing;
    let (asleep_projects, projects): (Vec<Project>, Vec<Project>) =
        projects.into_iter().partition(|p| p.info.snooze.is_some());
    let (asleep, tasks): (Vec<Task>, Vec<Task>) =
        tasks.into_iter().partition(|t| t.snooze.is_some());
    let (asleep_chats, chats): (Vec<Chat>, Vec<Chat>) =
        chats.into_iter().partition(|c| c.info.snooze.is_some());
    let elsewhere = !(asleep.is_empty() && projects.is_empty() && asleep_projects.is_empty());
    let listed = if tasks.is_empty() && elsewhere {
        Vec::new()
    } else {
        lines(&tasks, &shells)
    };
    [
        project_lines(&projects),
        chat_lines(&chats),
        shell_lines(&shells),
        listed,
        snoozed_lines(&asleep_projects, &asleep_chats, &asleep, &shells, clock),
    ]
    .into_iter()
    .filter(|table| !table.is_empty())
    .collect::<Vec<_>>()
    .join(&String::new())
}

/// The tasks' table, in the order given, each member's shells (of `shells`)
/// below it, then what is wrong with their worktrees.
fn lines(tasks: &[Task], shells: &[ShellInfo]) -> Vec<String> {
    if tasks.is_empty() {
        return vec!["No tasks.".into()];
    }
    let mut rows = vec![HEADER.map(String::from)];
    for task in tasks {
        rows.extend(task_rows(task, task.run_count.to_string(), shells));
    }

    let mut out = table(&rows, RIGHT);

    // What is wrong with the worktrees, and what to do about it.
    let notes: Vec<String> = tasks
        .iter()
        .flat_map(|t| {
            t.members
                .iter()
                .filter_map(|m| health::ps_note(&t.member_label(m), &t.name, &m.info))
        })
        .collect();
    if !notes.is_empty() {
        out.push(String::new());
        out.extend(notes);
    }
    out
}

/// A task's row, then one per member when it has several, each member's
/// shells below it. `third`: the task's third column.
fn task_rows(task: &Task, third: String, shells: &[ShellInfo]) -> Vec<[String; 6]> {
    let last = format_age(task.last_activity);
    if let [member] = &task.members[..] {
        let [status, dir, ctx] = member_cells(task, member);
        let mut rows = vec![[status, task.name.clone(), third, last, dir, ctx]];
        rows.extend(shell_rows(shells, member, ""));
        return rows;
    }
    // The task's status is its most urgent member's; the rest is each
    // member's, on its row.
    let status = task.status().indicator().to_string();
    let (name, none) = (task.name.clone(), String::new);
    let mut rows = vec![[status, name, third, last, none(), none()]];
    for (i, member) in task.members.iter().enumerate() {
        let (tree, indent) = if i + 1 == task.members.len() {
            ("└─", "   ")
        } else {
            ("├─", "│  ")
        };
        let name = format!("{tree} {}", member.info.name);
        let [status, dir, ctx] = member_cells(task, member);
        rows.push([status, name, none(), none(), dir, ctx]);
        rows.extend(shell_rows(shells, member, indent));
    }
    rows
}

/// The columns of the snoozed ones' table: the tasks', WAKES (when each
/// comes back) where theirs has RUNS.
const SNOOZED_HEADER: [&str; 6] = ["STATUS", "SNOOZED", "WAKES", "LAST", "DIR", "CTX"];
const SNOOZED_RIGHT: [bool; 6] = [false, false, false, true, false, true];

/// The table of the snoozed projects, chats (with their ids: how to name
/// one) and tasks; nothing without any.
fn snoozed_lines(
    projects: &[Project],
    chats: &[Chat],
    tasks: &[Task],
    shells: &[ShellInfo],
    clock: Clock,
) -> Vec<String> {
    let wakes = |snooze: Option<tam_proto::Snooze>| {
        snooze.map_or_else(String::new, |s| when::wakes(&s, clock))
    };
    let mut rows = vec![SNOOZED_HEADER.map(String::from)];
    for project in projects {
        rows.push([
            project.status().indicator().into(),
            format!("{} (project)", project.info.name),
            wakes(project.info.snooze.as_deref().copied()),
            format_age(project.last()),
            String::new(),
            String::new(),
        ]);
    }
    for chat in chats {
        let info = &chat.info;
        rows.push([
            chat.status().indicator().into(),
            describe(info),
            wakes(info.snooze.as_deref().copied()),
            format_age(Some(chat.last())),
            shorten_home(&info.dir.display().to_string()),
            context(chat.agent.as_ref()),
        ]);
    }
    for task in tasks {
        rows.extend(task_rows(task, wakes(task.snooze), shells));
    }
    if rows.len() == 1 {
        return Vec::new();
    }
    table(&rows, SNOOZED_RIGHT)
}

/// The rows of a member's shells, by number, below its row (`indent`: the
/// tree drawn so far): `└─ Shell #2 (sh-…)`, its id being how to name it.
/// No status, time or context: a shell has none.
fn shell_rows(shells: &[ShellInfo], member: &Member, indent: &str) -> Vec<[String; 6]> {
    let mine = crate::shell::of_member(shells, member.id());
    let last = mine.len().saturating_sub(1);
    mine.iter()
        .enumerate()
        .map(|(i, shell)| {
            let tree = if i == last { "└─" } else { "├─" };
            let mut row: [String; 6] = Default::default();
            row[1] = format!("{indent}{tree} {}", crate::shell::listed(shell));
            row
        })
        .collect()
}

/// The columns of the table of the shells on main checkouts: named by
/// their ids, where they opened as chats show it, then what they are doing
/// (`shell::doing`), when one is doing something.
const SHELL_HEADER: [&str; 4] = ["SHELL", "ID", "DIR", "NOW"];

/// The table of the shells on main checkouts and other directories (those
/// in a task's worktree are below its member), in the order given; nothing
/// without them.
fn shell_lines(shells: &[ShellInfo]) -> Vec<String> {
    let mut rows = vec![SHELL_HEADER.map(String::from)];
    for shell in shells.iter().filter(|s| s.member.is_none()) {
        rows.push([
            shell.label(),
            shell.id.clone(),
            shorten_home(&shell.dir.display().to_string()),
            crate::shell::doing(shell).unwrap_or_default(),
        ]);
    }
    if rows.len() == 1 {
        return Vec::new();
    }
    if rows[1..].iter().all(|row| row[3].is_empty()) {
        let rows: Vec<[String; 3]> = rows
            .into_iter()
            .map(|[shell, id, dir, _]| [shell, id, dir])
            .collect();
        return table(&rows, [false; 3]);
    }
    table(&rows, [false; 4])
}

const PROJECT_HEADER: [&str; 5] = ["STATUS", "PROJECT", "TASKS", "LAST", "SUPERVISOR"];
const PROJECT_RIGHT: [bool; 5] = [false, false, true, true, false];

fn project_lines(projects: &[Project]) -> Vec<String> {
    if projects.is_empty() {
        return Vec::new();
    }
    let mut rows = vec![PROJECT_HEADER.map(String::from)];
    for project in projects {
        rows.push([
            project.status().indicator().into(),
            project.info.name.clone(),
            project.tasks.len().to_string(),
            format_age(project.last()),
            project.info.supervisor.clone(),
        ]);
    }
    table(&rows, PROJECT_RIGHT)
}

/// The columns of the chats' table: a chat is shown by its label (its
/// name, else Claude's title, else its id) and named by its id; CLOSES is
/// when autoclean closes it.
const CHAT_HEADER: [&str; 8] = [
    "STATUS", "CHAT", "ID", "RUNS", "LAST", "CLOSES", "DIR", "CTX",
];
const CHAT_RIGHT: [bool; 8] = [false, false, false, true, true, true, false, true];

/// The chats' table, in the order given; nothing without chats.
fn chat_lines(chats: &[Chat]) -> Vec<String> {
    if chats.is_empty() {
        return Vec::new();
    }
    let mut rows = vec![CHAT_HEADER.map(String::from)];
    for chat in chats {
        let info = &chat.info;
        rows.push([
            chat.status().indicator().into(),
            info.label(),
            info.id.clone(),
            info.run_count.to_string(),
            format_age(Some(chat.last())),
            closes(&chat.info, crate::task::now()),
            shorten_home(&info.dir.display().to_string()),
            context(chat.agent.as_ref()),
        ]);
    }
    table(&rows, CHAT_RIGHT)
}

/// When autoclean closes the chat, from `now`: within how long, rounded
/// up (`in 3d` from a turn just now), `due` once that time is past (it
/// closes when its agent is done and nobody is attached), `kept`, or `-`
/// when it never does for now ([`Closes::Off`]).
fn closes(chat: &tam_proto::ChatInfo, now: u64) -> String {
    match Closes::of(chat, now) {
        Closes::Kept => "kept".into(),
        Closes::Off => "-".into(),
        Closes::Due => "due".into(),
        Closes::In(left) => format!("in {}", time_left(left)),
    }
}

/// Rows as lines, each column as wide as its widest cell.
pub fn table<const N: usize>(rows: &[[String; N]], right: [bool; N]) -> Vec<String> {
    let width = |c: usize| rows.iter().map(|r| r[c].chars().count()).max();
    let widths: Vec<usize> = (0..N).map(|c| width(c).unwrap_or(0)).collect();
    rows.iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .zip(right)
                .map(|((cell, &w), right)| {
                    if right {
                        format!("{cell:>w$}")
                    } else {
                        format!("{cell:<w$}")
                    }
                })
                .collect();
            cells.join(SPACING).trim_end().to_string()
        })
        .collect()
}

/// An agent's context use, `-` without one.
fn context(agent: Option<&tam_proto::AgentInfo>) -> String {
    agent
        .and_then(|a| a.context_percent)
        .map_or_else(|| "-".into(), |p| format!("{p}%"))
}

/// A member's status, worktree and context.
fn member_cells(task: &Task, member: &Member) -> [String; 3] {
    [
        task.member_status(member).indicator().into(),
        shorten_home(&member.info.dir.display().to_string()),
        context(member.agent_info.as_ref()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tam_proto::{AgentDetail, AgentInfo, AgentState, MemberHealth, MemberInfo, TaskInfo};

    fn member(id: &str, name: &str, branch: &str) -> MemberInfo {
        MemberInfo {
            id: id.into(),
            name: name.into(),
            repo: name.into(),
            repo_root: None,
            branch: branch.into(),
            dir: format!("/w/{name}--{branch}").into(),
            health: Some(MemberHealth::Ok {
                branch: Some(branch.into()),
            }),
            by: None,
        }
    }

    fn agent(id: &str, state: AgentState, ctx: Option<u8>) -> AgentInfo {
        AgentInfo {
            id: id.into(),
            provider: "claude".into(),
            dir: "/w".into(),
            state,
            pid: Some(1),
            uptime_secs: 60,
            viewers: 0,
            context_percent: ctx,
            task: None,
            detail: Box::new(AgentDetail::default()),
            state_since: None,
        }
    }

    fn task(name: &str, members: Vec<MemberInfo>, runs: usize, agents: &[AgentInfo]) -> Task {
        let info = TaskInfo {
            name: name.into(),
            members,
            created_at: 0,
            run_count: runs,
            last_activity: Some(crate::task::now() - 300),
            snooze: None,
            project: None,
        };
        Task::from_info(info, agents)
    }

    /// Where `needle` starts in `line`, in characters.
    fn column(line: &str, needle: &str) -> usize {
        let at = line
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} in {line:?}"));
        line[..at].chars().count()
    }

    #[test]
    fn a_row_per_task_and_per_member_of_a_task_with_several() {
        let agents = [
            agent("m-fix", AgentState::Working, Some(45)),
            agent("m-api", AgentState::Idle, Some(12)),
            agent("m-web", AgentState::Ready, None),
        ];
        let tasks = [
            task(
                "api-and-web",
                vec![
                    member("m-api", "api", "api-and-web"),
                    member("m-web", "web", "api-and-web"),
                ],
                5,
                &agents,
            ),
            task(
                "fix-nav",
                vec![member("m-fix", "app", "fix-nav")],
                3,
                &agents,
            ),
        ];
        let lines = lines(&tasks, &[]);
        let shown = lines.join("\n");
        assert_eq!(lines.len(), 5, "{shown}");
        let [header, multi, api, web, single] = &lines[..] else {
            unreachable!()
        };

        // The task: its most urgent member's status, its runs and activity,
        // nothing that is a member's.
        assert!(multi.starts_with("◆ ready"), "{shown}");
        assert!(multi.ends_with("5    5m"), "{shown}");
        // Each member: its own status, worktree and context.
        assert!(api.starts_with("○ idle"), "{shown}");
        assert!(api.contains("├─ api"), "{shown}");
        assert!(api.ends_with("/w/api--api-and-web  12%"), "{shown}");
        assert!(web.starts_with("◆ ready"), "{shown}");
        assert!(web.contains("└─ web"), "{shown}");
        assert!(web.ends_with("/w/web--api-and-web    -"), "{shown}");
        // A single member is the task's row.
        assert!(single.starts_with("● run"), "{shown}");
        assert!(single.ends_with("/w/app--fix-nav      45%"), "{shown}");

        // Columns line up, long names included.
        assert_eq!(column(header, "TASK"), column(multi, "api-and-web"));
        assert_eq!(column(header, "TASK"), column(single, "fix-nav"));
        assert_eq!(column(header, "TASK"), column(api, "├─"));
        assert_eq!(column(header, "DIR"), column(api, "/w/"));
        assert_eq!(column(header, "DIR"), column(single, "/w/"));
    }

    #[test]
    fn notes_name_members_by_their_label() {
        let mut gone = member("m-web", "web", "both");
        gone.health = Some(MemberHealth::Gone {
            cannot_repair: None,
        });
        let tasks = [task(
            "both",
            vec![member("m-api", "api", "both"), gone],
            1,
            &[],
        )];
        let lines = lines(&tasks, &[]);
        let shown = lines.join("\n");
        assert!(lines[3].starts_with("∅ gone"), "{shown}");
        assert_eq!(lines[4], "", "{shown}");
        assert!(
            lines[5].starts_with("both/web: worktree /w/web--both is gone"),
            "{shown}"
        );
    }

    #[test]
    fn the_snoozed_ones_come_last_in_a_table_of_their_own() {
        let clock = Clock {
            now: 1_000_000 - 1_000_000 % 86_400,
            offset: |_| 0,
        };
        let asleep = |until| Some(tam_proto::Snooze { at: 0, until });
        let agents = [agent("m-web", AgentState::Ready, Some(7))];
        let mut later = task("later", vec![member("m-later", "app", "later")], 2, &[]);
        later.snooze = asleep(None);
        let mut both = task(
            "both",
            vec![
                member("m-api", "api", "both"),
                member("m-web", "web", "both"),
            ],
            5,
            &agents,
        );
        both.snooze = asleep(Some(clock.now + 86_400 + 9 * 3600));
        let mut deploy = chat("c-0000abcd", Some("deploy"), &[]);
        deploy.info.snooze = asleep(Some(clock.now + 3600)).map(Box::new);
        let fix = task("fix", vec![member("m-fix", "app", "fix")], 1, &[]);
        let shells = [
            shell("sh-0000web1", Some("m-web"), 1, "/w/web--both"),
            shell("sh-0000main", None, 1, "/src/api"),
        ];

        let loose = |tasks, chats, shells: &[ShellInfo]| {
            text(Listing::new(vec![], tasks, chats, shells.to_vec()), clock)
        };
        let lines = loose(
            vec![both.clone(), fix, later.clone()],
            vec![chat("c-1111beef", None, &[]), deploy.clone()],
            &shells,
        );
        let shown = lines.join("\n");
        let tables: Vec<Vec<&str>> = shown
            .split("\n\n")
            .map(|table| table.lines().collect())
            .collect();
        let [chats, checkouts, tasks, snoozed] = &tables[..] else {
            panic!("{shown}")
        };
        assert!(
            chats.len() == 2 && chats[1].contains("c-1111beef"),
            "{shown}"
        );
        assert!(checkouts[1].contains("sh-0000main"), "{shown}");
        assert!(tasks.len() == 2 && tasks[1].contains("fix"), "{shown}");
        let [header, chat_row, multi, api, web, web_shell, single] = &snoozed[..] else {
            panic!("{shown}")
        };
        assert!(header.starts_with("STATUS   SNOOZED"), "{shown}");
        // Named by its id, as the other chats.
        assert!(chat_row.contains("'deploy' (c-0000abcd) "), "{shown}");
        assert!(multi.starts_with("◆ ready  both"), "{shown}");
        assert!(multi.contains("tomorrow 09:00"), "{shown}");
        assert!(api.contains("├─ api") && web.contains("└─ web"), "{shown}");
        assert!(
            web.contains("/w/web--both") && web.ends_with(" 7%"),
            "{shown}"
        );
        assert!(web_shell.contains("└─ Shell #1 (sh-0000web1)"), "{shown}");
        assert!(
            single.contains("later") && single.contains("no end"),
            "{shown}"
        );
        for row in [chat_row, multi, single] {
            let wakes = ["01:00", "tomorrow", "no end"]
                .iter()
                .find(|w| row.contains(**w));
            assert_eq!(
                column(header, "WAKES"),
                column(row, wakes.unwrap()),
                "{shown}"
            );
        }

        // Nothing else: their table alone, without "No tasks.": there is one.
        let lines = loose(vec![later], vec![], &[]);
        assert!(lines[0].starts_with("STATUS  SNOOZED"), "{lines:?}");
        assert_eq!(lines.len(), 2, "{lines:?}");
        // A chat snoozed is no task.
        let lines = loose(vec![], vec![deploy], &[]);
        assert_eq!(
            (lines[0].as_str(), lines.len()),
            ("No tasks.", 4),
            "{lines:?}"
        );
        assert_eq!(loose(vec![], vec![], &[]), ["No tasks."]);
    }

    fn project(id: &str, name: &str, supervisor: &str) -> tam_proto::ProjectInfo {
        tam_proto::ProjectInfo {
            id: id.into(),
            name: name.into(),
            supervisor: supervisor.into(),
            created_at: 0,
            snooze: None,
            file: format!("/d/projects/{id}/project.md").into(),
            max_agents: 4,
            branch: None,
            rules: Default::default(),
        }
    }

    #[test]
    fn a_project_is_one_row_and_its_content_on_demand() {
        let clock = Clock {
            now: 1_000_000,
            offset: |_| 0,
        };
        let agents = [
            agent("m-form", AgentState::Error, Some(20)),
            agent("m-late", AgentState::Question, None),
            agent("c-0000lead", AgentState::Working, Some(7)),
        ];
        let inside = |mut task: Task| {
            task.project = Some("p-1".into());
            task
        };
        let form = task("form", vec![member("m-form", "api", "form")], 1, &agents);
        // Snoozed in it: its status does not count.
        let mut late = inside(task(
            "late",
            vec![member("m-late", "api", "late")],
            1,
            &agents,
        ));
        late.snooze = Some(tam_proto::Snooze { at: 0, until: None });
        let page = task("page", vec![member("m-page", "web", "page")], 1, &[]);
        let alone = task("alone", vec![member("m-alone", "web", "alone")], 1, &[]);
        let mut chats = [
            chat("c-0000note", Some("notes"), &[]),
            chat("c-0000lead", None, &agents),
            chat("c-0000solo", None, &[]),
        ];
        for chat in &mut chats[..2] {
            chat.info.project = Some("p-1".into());
        }
        let mut logs = shell("sh-0000logs", None, 1, "/src/api");
        logs.project = Some("p-1".into());
        let shells = vec![
            shell("sh-0000form", Some("m-form"), 1, "/w/api--form"),
            logs,
            shell("sh-0000free", None, 1, "/src/web"),
        ];
        let mut asleep = project("p-2", "search", "c-gone");
        asleep.snooze = Some(Box::new(tam_proto::Snooze { at: 0, until: None }));
        let all = || {
            Listing::new(
                vec![project("p-1", "checkout", "c-0000lead"), asleep.clone()],
                vec![
                    alone.clone(),
                    inside(form.clone()),
                    late.clone(),
                    inside(page.clone()),
                ],
                chats.to_vec(),
                shells.clone(),
            )
        };

        let shown = text(all(), clock).join("\n");
        let tables: Vec<Vec<&str>> = shown.split("\n\n").map(|t| t.lines().collect()).collect();
        let [projects, chats, checkouts, tasks, snoozed] = &tables[..] else {
            panic!("{shown}")
        };
        let words =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_string).collect() };
        assert_eq!(
            words(projects[0]),
            ["STATUS", "PROJECT", "TASKS", "LAST", "SUPERVISOR"]
        );
        assert_eq!(
            words(projects[1]),
            ["✗", "error", "checkout", "3", "5m", "c-0000lead"]
        );
        assert_eq!(projects.len(), 2, "{shown}");
        // What is in it is in no other table.
        assert_eq!((chats.len(), checkouts.len(), tasks.len()), (2, 2, 2));
        assert!(chats[1].contains("c-0000solo"), "{shown}");
        assert!(checkouts[1].contains("sh-0000free"), "{shown}");
        assert!(tasks[1].contains("alone"), "{shown}");
        assert!(snoozed[1].contains("search (project)"), "{shown}");
        assert!(snoozed[1].contains("no end"), "{shown}");

        // Asked for: the tables of what is in it, its supervisor first.
        let mut projects = all().projects;
        let checkout = projects.swap_remove(0);
        assert_eq!(
            heading(&checkout),
            "Project 'checkout', supervised by chat c-0000lead"
        );
        let mut branched = checkout.clone();
        branched.info.branch = Some("goal".into());
        assert_eq!(
            heading(&branched),
            "Project 'checkout' on branch 'goal', supervised by chat c-0000lead"
        );
        let own: Vec<&str> = checkout.own_shells().map(|s| &*s.id).collect();
        assert_eq!(own, ["sh-0000logs"]);
        let shown = text(Listing::inside(checkout), clock).join("\n");
        let at = |needle: &str| shown.find(needle).unwrap_or_else(|| panic!("{shown}"));
        assert!(at("c-0000lead") < at("c-0000note"), "{shown}");
        assert!(at("sh-0000logs") < at("sh-0000form"), "{shown}");
        assert!(
            at("form") < at("page") && at("page") < at("late"),
            "{shown}"
        );
        for other in ["alone", "solo", "free"] {
            assert!(!shown.contains(other), "{shown}");
        }

        // Nothing but a project: no "No tasks.", it may have some.
        let listing = Listing::new(vec![asleep.clone()], vec![], vec![], vec![]);
        let shown = text(listing, clock);
        assert!(shown[0].starts_with("STATUS  SNOOZED"), "{shown:?}");
    }

    #[test]
    fn no_tasks() {
        assert_eq!(lines(&[], &[]), ["No tasks."]);
        assert!(chat_lines(&[]).is_empty());
        assert!(shell_lines(&[]).is_empty());
    }

    fn shell(id: &str, member: Option<&str>, number: u32, dir: &str) -> ShellInfo {
        ShellInfo {
            id: id.into(),
            member: member.map(str::to_string),
            dir: dir.into(),
            name: None,
            repo: Some("api".into()),
            number,
            pid: 1,
            opened_at: 0,
            viewers: 0,
            command: None,
            cwd: None,
            last_output_at: 0,
            project: None,
        }
    }

    #[test]
    fn a_members_shells_are_below_it_named_by_their_ids() {
        let tasks = [
            task(
                "both",
                vec![
                    member("m-api", "api", "both"),
                    member("m-web", "web", "both"),
                ],
                1,
                &[],
            ),
            task("fix", vec![member("m-fix", "app", "fix")], 1, &[]),
        ];
        // Opened in any order; below their member by number.
        let shells = [
            shell("sh-0000fix3", Some("m-fix"), 3, "/w/app--fix"),
            shell("sh-0000api1", Some("m-api"), 1, "/w/api--both"),
            shell("sh-0000fix1", Some("m-fix"), 1, "/w/app--fix"),
            shell("sh-0000web1", Some("m-web"), 1, "/w/web--both"),
            // On a main checkout: in a table of its own.
            shell("sh-0000main", None, 1, "/src/api"),
        ];
        let lines = lines(&tasks, &shells);
        let shown = lines.join("\n");
        let [header, both, api, api_shell, web, web_shell, fix, fix1, fix3] = &lines[..] else {
            panic!("{shown}")
        };
        assert!(both.contains("both"), "{shown}");
        assert!(api.contains("├─ api"), "{shown}");
        assert!(web.contains("└─ web"), "{shown}");
        assert!(fix.contains("fix"), "{shown}");
        // No status, runs, time, directory or context: its name and id.
        assert_eq!(
            api_shell.trim_start(),
            "│  └─ Shell #1 (sh-0000api1)",
            "{shown}"
        );
        assert_eq!(
            web_shell.trim_start(),
            "└─ Shell #1 (sh-0000web1)",
            "{shown}"
        );
        assert_eq!(column(web_shell, "└─"), column(web, "└─") + 3, "{shown}");
        assert_eq!(fix1.trim_start(), "├─ Shell #1 (sh-0000fix1)", "{shown}");
        assert_eq!(fix3.trim_start(), "└─ Shell #3 (sh-0000fix3)", "{shown}");
        assert_eq!(column(header, "TASK"), column(fix1, "├─"), "{shown}");
        assert_eq!(column(header, "TASK"), column(api_shell, "│"), "{shown}");
        assert!(!shown.contains("sh-0000main"), "{shown}");

        let table = shell_lines(&shells);
        let shown = table.join("\n");
        let [header, main] = &table[..] else {
            panic!("{shown}")
        };
        assert_eq!(header, "SHELL     ID           DIR", "{shown}");
        assert_eq!(main, "Shell #1  sh-0000main  /src/api", "{shown}");

        // What they are doing: what runs, else where they went.
        let mut shells = shells;
        for shell in &mut shells {
            match shell.id.as_str() {
                "sh-0000main" => shell.cwd = Some("/src/api/docs".into()),
                "sh-0000fix3" => shell.command = Some("cargo test".into()),
                _ => shell.cwd = Some(shell.dir.clone()),
            }
        }
        let table = shell_lines(&shells);
        assert_eq!(
            table[0], "SHELL     ID           DIR       NOW",
            "{table:?}"
        );
        assert_eq!(
            table[1], "Shell #1  sh-0000main  /src/api  /src/api/docs",
            "{table:?}"
        );
        let shown = super::lines(&tasks, &shells).join("\n");
        assert!(
            shown.contains("└─ Shell #3 (sh-0000fix3) · cargo test"),
            "{shown}"
        );
        assert!(shown.contains("├─ Shell #1 (sh-0000fix1)\n"), "{shown}");
    }

    fn chat(id: &str, name: Option<&str>, agents: &[AgentInfo]) -> Chat {
        let info = tam_proto::ChatInfo {
            provider: "claude".into(),
            id: id.into(),
            name: name.map(str::to_string),
            repo: "api".into(),
            dir: "/src/api".into(),
            created_at: crate::task::now() - 2 * 86400,
            keep: false,
            session: None,
            last_turn_at: None,
            run_count: 1,
            title: None,
            last_prompt: None,
            closes_at: None,
            snooze: None,
            project: None,
        };
        Chat::new(info, agents)
    }

    #[test]
    fn closes_says_when_autoclean_closes_a_chat() {
        let mut info = chat("c-0000abcd", None, &[]).info;
        let now = 1_000_000;
        for (at, shown) in [
            (None, "-"),
            (Some(now - 1), "due"),
            (Some(now), "due"),
            (Some(now + 30), "in 1m"),
            (Some(now + 600), "in 10m"),
            (Some(now + 3599), "in 1h"),
            (Some(now + 5 * 3600), "in 5h"),
            (Some(now + 86399), "in 1d"),
            (Some(now + 3 * 86400), "in 3d"),
            (Some(now + 3 * 86400 - 1), "in 3d"),
            (Some(now + 2 * 86400 + 1), "in 3d"),
        ] {
            info.closes_at = at;
            assert_eq!(closes(&info, now), shown, "{at:?}");
        }
        info.keep = true;
        assert_eq!(closes(&info, now), "kept");
    }

    #[test]
    fn a_row_per_chat_shown_by_its_label_named_by_its_id() {
        let agents = [agent("c-0000abcd", AgentState::Ready, Some(12))];
        let now = crate::task::now();
        let mut named = chat("c-0000abcd", Some("login-bug"), &agents);
        named.info.last_turn_at = Some(now - 300);
        named.info.run_count = 2;
        named.info.closes_at = Some(now + 2 * 86400 + 3600);
        let mut unnamed = chat("c-1111beef", None, &agents);
        unnamed.info.keep = true;
        let mut titled = chat("c-2222cafe", None, &agents);
        titled.info.title = Some("Fix the login".into());
        let lines = chat_lines(&[named, unnamed, titled]);
        let shown = lines.join("\n");
        let [header, named, unnamed, titled] = &lines[..] else {
            panic!("{shown}")
        };
        // Unnamed, Claude's title shows; its id still names it.
        assert!(titled.contains("Fix the login  c-2222cafe"), "{shown}");
        assert!(header.starts_with("STATUS   CHAT"), "{shown}");
        assert!(named.starts_with("◆ ready  login-bug"), "{shown}");
        assert!(
            named.ends_with("c-0000abcd     2    5m   in 3d  /src/api  12%"),
            "{shown}"
        );
        // No agent: idle. Never prompted: its age. Kept: never closed.
        assert!(unnamed.starts_with("○ idle   c-1111beef "), "{shown}");
        assert_eq!(column(header, "ID"), column(titled, "c-2222cafe"));
        assert!(
            unnamed.ends_with("1    2d    kept  /src/api    -"),
            "{shown}"
        );
        // Autoclean off.
        assert!(
            titled.ends_with("1    2d       -  /src/api    -"),
            "{shown}"
        );
        assert_eq!(column(header, "ID"), column(named, "c-0000abcd"));
        assert_eq!(column(header, "DIR"), column(unnamed, "/src/api"));
    }
}
