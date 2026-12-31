//! Projects from the command line (#116): `tam project`, what `tam ps` says
//! of a project, and what `--project` takes.
//!
//! A project is named by its name (unique among projects) or by its id,
//! which stays when the name changes. Where a chat is needed, its name also
//! reaches the chat that supervises it: that is the daemon's
//! (`ResolveTarget`).

use anyhow::Result;
use serde::Serialize;
use tam_proto::{Placed, ProjectChange, ProjectInfo, SessionChoice, ShellInfo, Supervisor};

use crate::chat::{self, Chat};
use crate::client::{caller, Client, Target};
use crate::schema;
use crate::script::{self, ErrorKind};
use crate::task::{Task, TaskStatus};
use crate::when::{self, Clock};

#[derive(Debug, Clone)]
pub struct Project {
    pub info: ProjectInfo,
    pub tasks: Vec<Task>,
    /// The one that supervises it first.
    pub chats: Vec<Chat>,
    /// Its own, and those in its tasks' worktrees.
    pub shells: Vec<ShellInfo>,
}

impl Project {
    pub fn status(&self) -> TaskStatus {
        status(&self.tasks, &self.chats)
    }

    /// The latest activity of its tasks and prompt to its chats; a chat never
    /// prompted counts by its creation.
    pub fn last(&self) -> Option<u64> {
        let tasks = self.tasks.iter().filter_map(|t| t.last_activity);
        tasks.chain(self.chats.iter().map(Chat::last)).max()
    }

    /// How many of its agents run, but the one that supervises it.
    fn running(&self) -> usize {
        let members = self.tasks.iter().flat_map(|t| &t.members);
        let chats = self.chats.iter();
        let chats = chats.filter(|c| c.info.id != self.info.supervisor && c.agent.is_some());
        members.filter(|m| m.agent_info.is_some()).count() + chats.count()
    }

    /// Its shells that are not in a worktree.
    pub fn own_shells(&self) -> impl Iterator<Item = &ShellInfo> {
        self.shells.iter().filter(|s| s.member.is_none())
    }
}

/// What a project shows of what is in it: the most urgent status, those
/// snoozed left out.
pub fn status<'a>(
    tasks: impl IntoIterator<Item = &'a Task>,
    chats: impl IntoIterator<Item = &'a Chat>,
) -> TaskStatus {
    let tasks = tasks.into_iter().filter(|t| t.snooze.is_none());
    let chats = chats.into_iter().filter(|c| c.info.snooze.is_none());
    tasks
        .map(Task::status)
        .chain(chats.map(Chat::status))
        .min_by_key(TaskStatus::sort_priority)
        .unwrap_or(TaskStatus::Idle)
}

/// What `tam ps` lists: the projects with what is in them, then the rest.
#[derive(Debug, Default)]
pub struct Listing {
    pub projects: Vec<Project>,
    pub tasks: Vec<Task>,
    pub chats: Vec<Chat>,
    pub shells: Vec<ShellInfo>,
}

impl Listing {
    /// Put each of `tasks`, `chats` and `shells` with its project, in the
    /// order given.
    pub fn new(
        projects: Vec<ProjectInfo>,
        mut tasks: Vec<Task>,
        mut chats: Vec<Chat>,
        mut shells: Vec<ShellInfo>,
    ) -> Self {
        let projects = projects
            .into_iter()
            .map(|info| {
                let inside = |project: &Option<String>| project.as_ref() == Some(&info.id);
                let tasks = take(&mut tasks, |t| inside(&t.project));
                let mut chats = take(&mut chats, |c| inside(&c.info.project));
                // Stable: the others as they came.
                chats.sort_by_key(|c| c.info.id != info.supervisor);
                let members = |id: &String| tasks.iter().any(|t| t.member(id).is_some());
                let shells = take(&mut shells, |s| {
                    inside(&s.project) || s.member.as_ref().is_some_and(members)
                });
                Project {
                    info,
                    tasks,
                    chats,
                    shells,
                }
            })
            .collect();
        Self {
            projects,
            tasks,
            chats,
            shells,
        }
    }

    pub fn inside(project: Project) -> Self {
        Self {
            projects: Vec::new(),
            tasks: project.tasks,
            chats: project.chats,
            shells: project.shells,
        }
    }
}

fn take<T>(from: &mut Vec<T>, pred: impl Fn(&T) -> bool) -> Vec<T> {
    let (taken, left) = std::mem::take(from).into_iter().partition(pred);
    *from = left;
    taken
}

async fn load(client: &mut Client) -> Result<Vec<Project>> {
    let projects = client.list_projects().await?;
    let agents = client.list_agents().await?;
    let tasks = client.list_tasks().await?.into_iter();
    let chats = client.list_chats().await?.into_iter();
    let shells = client.list_shells().await?;
    let tasks = tasks.map(|t| Task::from_info(t, &agents)).collect();
    let chats = chats.map(|c| Chat::new(c, &agents)).collect();
    Ok(Listing::new(projects, tasks, chats, shells).projects)
}

async fn with_content(client: &mut Client, info: &ProjectInfo) -> Result<Project> {
    let found = load(client)
        .await?
        .into_iter()
        .find(|p| p.info.id == info.id);
    found.ok_or_else(|| {
        let gone = format!("project '{}' was closed meanwhile", info.name);
        script::error(ErrorKind::NotFound, gone)
    })
}

/// The project `name` names (its name or id). The name of something else
/// gets a hint.
pub async fn find(client: &mut Client, name: &str) -> Result<ProjectInfo> {
    let e = match client.find_project(name).await {
        Err(e) if script::kind_of(&e) == ErrorKind::NotFound => e,
        found => return found,
    };
    let is = |what: String| {
        let message = format!("'{name}' is {what}, not a project (tam project lists them)");
        script::error(ErrorKind::NotFound, message)
    };
    if client.get_task(name).await.is_ok() {
        return Err(is("a task".into()));
    }
    Err(match client.resolve_target(name).await {
        Ok(Target::Member(..)) => is("a task's member".into()),
        Ok(Target::Chat(chat, _)) => is(format!("chat {}", chat.id)),
        Ok(Target::Shell(_)) => is("a shell".into()),
        Err(_) => e,
    })
}

/// The project `--project NAME` names; `None` without it.
pub async fn asked(client: &mut Client, name: Option<&str>) -> Result<Option<ProjectInfo>> {
    match name {
        Some(name) => Ok(Some(find(client, name).await?)),
        None => Ok(None),
    }
}

/// The project of the agent that runs this, else of the task whose worktree
/// holds the current directory.
async fn here(client: &mut Client) -> Result<ProjectInfo> {
    let found = match caller() {
        Some(id) => client.resolve_target(&id).await,
        None => {
            let cwd = std::fs::canonicalize(".")?;
            let found = client.resolve_member(None, Some(&cwd)).await;
            found.map(|(task, member, _)| Target::Member(task, member))
        }
    };
    let id = match found {
        Ok(Target::Member(task, _)) => task.project,
        Ok(Target::Chat(chat, _)) => chat.project,
        Ok(Target::Shell(_)) => None,
        Err(e) if script::kind_of(&e) == ErrorKind::Daemon => return Err(e),
        Err(_) => None,
    };
    match id {
        Some(id) => client.find_project(&id).await,
        None => Err(script::error(
            ErrorKind::NotFound,
            "in no project here: name one (tam project lists them)",
        )),
    }
}

pub async fn list(json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let projects = load(&mut client).await?;
    if json {
        return print_json(&schema::Projects::new(&projects));
    }
    if projects.is_empty() {
        println!("No projects.");
        return Ok(());
    }
    let listing = Listing {
        projects,
        ..Default::default()
    };
    for line in crate::ps::text(listing, Clock::system()) {
        println!("{line}");
    }
    Ok(())
}

pub struct NewProject {
    pub name: String,
    pub repo: Option<String>,
    pub chat: Option<String>,
    pub prompt: Option<String>,
    pub detach: bool,
    pub json: bool,
}

/// `tam project new`: make a project, supervised by the chat whose agent
/// runs this, by the one named, or by a new one on a repository's main
/// checkout, whose agent is started, then attached. When that agent cannot
/// start, neither the project nor the chat is left.
pub async fn new(new: NewProject) -> Result<()> {
    let mut client = Client::connect().await?;
    let own = caller().filter(|id| tam_daemon::ledger::is_chat_id(id));
    let chat = match (&new.chat, own, &new.repo) {
        (Some(chat), _, _) => Some(chat::find(&mut client, chat).await?.id),
        (None, Some(own), None) => Some(own),
        _ => None,
    };
    if let Some(chat) = chat {
        if new.prompt.is_some() {
            return Err(script::error(
                ErrorKind::Failed,
                "--prompt starts the agent of a new chat: this project is supervised by one that \
                 is there (tam msg sends it a message)",
            ));
        }
        let ours = caller().as_ref() == Some(&chat);
        let made = client.create_project(&new.name, Supervisor::Chat(chat));
        let project = made.await?;
        let project = with_content(&mut client, &project).await?;
        if new.json {
            return print_json(&schema::ProjectDoc::new(&project));
        }
        if ours {
            println!(
                "Created {}, supervised by this chat: what you start is part of it, and what the \
                 agents you start start.",
                named(&project.info)
            );
        } else {
            println!(
                "Created {}, supervised by {}.",
                named(&project.info),
                supervisor(&project)
            );
        }
        return Ok(());
    }

    let dir = chat::repository(new.repo.as_deref(), "tam project new NAME -r REPO")?;
    let provider = Some(crate::config::load_config()?.agent);
    let made = client.create_project(&new.name, Supervisor::New { dir, provider });
    let project = made.await?;
    let (chat, _) = client.get_chat(&project.supervisor).await?;
    let started = client
        .run_chat_agent(&chat, SessionChoice::Current, new.prompt, vec![])
        .await;
    if let Err(e) = started {
        let undone = async {
            client.close_project(&project.id).await?;
            client.close_chat(&chat.id).await?;
            anyhow::Ok(())
        };
        return Err(e.context(not_started(&project.name, undone.await)));
    }
    if new.json {
        let project = with_content(&mut client, &project).await?;
        return print_json(&schema::ProjectDoc::new(&project));
    }
    let made = format!(
        "Created {}, supervised by chat {} on {}",
        named(&project),
        chat::describe(&chat),
        crate::shorten_home(&chat.dir.display().to_string())
    );
    if script::attaching(new.detach) {
        println!("{made}");
        let client = Client::connect().await?;
        return client.attach(&chat.id, &project.name).await;
    }
    println!("{made}. Attach with: tam attach {}", chat.id);
    Ok(())
}

/// The error when the agent of the chat made to supervise a new project
/// cannot start. `undone`: whether closing the project and that chat worked.
pub fn not_started(name: &str, undone: Result<()>) -> String {
    let why = format!("the agent of the chat to supervise '{name}' did not start");
    match undone {
        Ok(()) => format!("No project was made: {why}"),
        Err(e) => format!("Undoing project '{name}' failed too ({e:#}): {why}"),
    }
}

fn named(project: &ProjectInfo) -> String {
    format!("project '{}' ({})", project.name, project.id)
}

fn supervisor(project: &Project) -> String {
    let id = &project.info.supervisor;
    let chat = project.chats.iter().find(|c| c.info.id == *id);
    format!(
        "chat {}",
        chat.map_or(id.clone(), |c| chat::describe(&c.info))
    )
}

pub async fn show(name: Option<&str>, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let info = match name {
        Some(name) => find(&mut client, name).await?,
        None => here(&mut client).await?,
    };
    let project = with_content(&mut client, &info).await?;
    if json {
        return print_json(&schema::ProjectDoc::new(&project));
    }
    for line in shown(&project, Clock::system()) {
        println!("{line}");
    }
    Ok(())
}

fn shown(project: &Project, clock: Clock) -> Vec<String> {
    let info = &project.info;
    let status = project.status();
    let mut lines = vec![format!("{} ({}): {status}", info.name, info.id)];
    let mut line = |what: &str, value: String| lines.push(format!("  {what:<11} {value}"));
    if let Some(snooze) = &info.snooze {
        let until = match snooze.until {
            Some(at) => format!("until {}", when::show(at, clock)),
            None => "no end".into(),
        };
        line("snoozed", until);
    }
    line("supervisor", supervisor(project));
    if let Some(branch) = &info.branch {
        line("branch", branch.clone());
    }
    let others = project
        .chats
        .iter()
        .filter(|c| c.info.id != info.supervisor);
    let lists = [
        (
            "tasks",
            project.tasks.iter().map(|t| t.name.clone()).collect(),
        ),
        ("chats", others.map(|c| chat::describe(&c.info)).collect()),
        (
            "shells",
            project.own_shells().map(crate::shell::listed).collect(),
        ),
    ];
    for (what, list) in lists {
        let list: Vec<String> = list;
        if !list.is_empty() {
            line(what, list.join(", "));
        }
    }
    let (running, max) = (project.running(), info.max_agents);
    line(
        "agents",
        format!("{running} running, at most {max} at once"),
    );
    // A rule may be long, and is typed again to take it away: one a line.
    for (whose, rules) in [
        ("the agents of its tasks", &info.rules.tasks),
        ("the one that supervises it", &info.rules.supervisor),
    ] {
        for (n, rule) in rules.iter().enumerate() {
            let what = if n == 0 { "allowed" } else { "" };
            line(what, format!("{rule} ({whose})"));
        }
    }
    let file = info.file.display().to_string();
    line("file", crate::shorten_home(&file));
    lines
}

/// `tam project add NAME ENTRY...` (`project`), and with `None` `tam project
/// remove ENTRY...`: all of them move, or none.
pub async fn place(project: Option<&str>, entries: &[String], json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let project = asked(&mut client, project).await?;
    let mut targets = Vec::with_capacity(entries.len());
    for name in entries {
        targets.push(entry(&mut client, name).await?);
    }
    let into = project.as_ref().map(|p| p.id.as_str());
    let moved = client.place_in_project(into, targets).await?;
    let name = project.as_ref().map(|p| p.name.as_str());
    if json {
        return print_json(&schema::PlacedDoc::new(name, &moved));
    }
    for line in placed(name, &moved) {
        println!("{line}");
    }
    Ok(())
}

/// What `name` names among what a project can have, as the daemon takes it:
/// a task's name, a chat's id, or a shell's.
async fn entry(client: &mut Client, name: &str) -> Result<String> {
    if client.get_task(name).await.is_ok() {
        return Ok(name.into());
    }
    let not = |message: String| Err(script::error(ErrorKind::NotFound, message));
    if client.find_project(name).await.is_ok() {
        return not(format!(
            "'{name}' is a project: a project is part of no other"
        ));
    }
    match client.resolve_target(name).await? {
        Target::Member(task, _) if task.members.len() == 1 => Ok(task.name),
        Target::Member(task, member) => not(format!(
            "'{}' is one member of task '{}': name the whole task",
            task.member_label(&member),
            task.name
        )),
        Target::Chat(chat, _) => Ok(chat.id),
        Target::Shell(shell) => Ok(shell.id),
    }
}

/// What `add` (to `project`) and `remove` say of what moved.
fn placed(project: Option<&str>, moved: &[Placed]) -> Vec<String> {
    let labels = |moved: &[&Placed]| {
        let labels: Vec<&str> = moved.iter().map(|m| m.label.as_str()).collect();
        labels.join(", ")
    };
    // What came from the same place on one line, in the order given.
    let mut from: Vec<(Option<&str>, Vec<&Placed>)> = Vec::new();
    for m in moved {
        match from.iter_mut().find(|(was, _)| *was == m.was.as_deref()) {
            Some((_, group)) => group.push(m),
            None => from.push((m.was.as_deref(), vec![m])),
        }
    }
    let Some(project) = project else {
        if moved.is_empty() {
            return vec!["Nothing to take out: none of it is in a project.".into()];
        }
        let line = |(was, group): (Option<&str>, Vec<&Placed>)| {
            let was = was.unwrap_or_default();
            format!("Taken out of project '{was}': {}", labels(&group))
        };
        return from.into_iter().map(line).collect();
    };
    if moved.is_empty() {
        return vec![format!("All of it is in project '{project}' already.")];
    }
    let line = |(was, group): (Option<&str>, Vec<&Placed>)| {
        let was = was.map_or_else(String::new, |was| format!(" (from project '{was}')"));
        format!("Added to project '{project}': {}{was}", labels(&group))
    };
    from.into_iter().map(line).collect()
}

pub struct Changes {
    pub name: Option<String>,
    pub supervisor: Option<String>,
    pub agents: Option<u32>,
    /// `Some(None)`: no branch any more.
    pub branch: Option<Option<String>>,
}

/// `tam project set NAME`: all of `changes`, or none.
pub async fn set(target: &str, changes: Changes, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let before = find(&mut client, target).await?;
    let mut list = Vec::new();
    if let Some(name) = changes.name {
        list.push(ProjectChange::Name(name));
    }
    if let Some(chat) = changes.supervisor {
        let chat = chat::find(&mut client, &chat).await?;
        list.push(ProjectChange::Supervisor(chat.id));
    }
    if let Some(agents) = changes.agents {
        list.push(ProjectChange::Agents(agents));
    }
    if let Some(branch) = changes.branch {
        list.push(ProjectChange::Branch(branch));
    }
    let now = client.change_project(&before.id, list).await?;
    let project = with_content(&mut client, &now).await?;
    if json {
        return print_json(&schema::ProjectDoc::new(&project));
    }
    let mut said = false;
    if now.name != before.name {
        println!("Project '{}' is now '{}'.", before.name, now.name);
        said = true;
    }
    if now.supervisor != before.supervisor {
        println!(
            "Project '{}' is supervised by {}.",
            now.name,
            supervisor(&project)
        );
        said = true;
    }
    // Also the number it had from the config: it keeps it from now on.
    if changes.agents.is_some() {
        println!(
            "Project '{}': at most {} of its agents run at once now, the one that supervises it \
             apart.",
            now.name, now.max_agents
        );
        said = true;
    }
    if now.branch != before.branch {
        match &now.branch {
            Some(branch) => println!(
                "Project '{}' has a branch, '{branch}': the tasks started in it from now on start \
                 from it, in each repository.",
                now.name
            ),
            None => println!(
                "Project '{}' has no branch any more: its tasks start from the default branch.",
                now.name
            ),
        }
        said = true;
    }
    if !said {
        println!("Nothing to change: project '{}' is so already.", now.name);
    }
    Ok(())
}

/// `tam project allow NAME RULE...`: give its agents these rules, or take
/// them away (`off`).
pub async fn allow(
    target: &str,
    rules: Vec<String>,
    supervisor: bool,
    off: bool,
    json: bool,
) -> Result<()> {
    let mut client = Client::connect().await?;
    let before = find(&mut client, target).await?;
    let change = ProjectChange::Rules {
        rules,
        supervisor,
        off,
    };
    let now = client.change_project(&before.id, vec![change]).await?;
    if json {
        let project = with_content(&mut client, &now).await?;
        return print_json(&schema::ProjectDoc::new(&project));
    }
    for line in allowed(&now, supervisor) {
        println!("{line}");
    }
    Ok(())
}

/// What `tam project allow` prints: the rules of the agents of its tasks, or
/// of the one that supervises it, which each has from its next start only.
fn allowed(project: &ProjectInfo, supervisor: bool) -> Vec<String> {
    let name = &project.name;
    let (who, each, rules) = match supervisor {
        true => (
            "the agent that supervises it",
            "from its next start",
            &project.rules.supervisor,
        ),
        false => (
            "the agents of its tasks",
            "each from its next start",
            &project.rules.tasks,
        ),
    };
    if rules.is_empty() {
        return vec![format!(
            "Project '{name}' no longer lets {who} do anything without asking you, {each}."
        )];
    }
    let mut lines = vec![format!(
        "Project '{name}' lets {who} do this without asking you, {each}:"
    )];
    lines.extend(rules.iter().map(|rule| format!("  {rule}")));
    if rules.iter().any(|rule| rule.contains("{branch}")) {
        lines.push(
            "{branch} is the branch tam made for the task: where there was one of that name \
             before, its agents still ask you."
                .into(),
        );
    }
    lines
}

pub async fn close(target: &str, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let info = find(&mut client, target).await?;
    let project = with_content(&mut client, &info).await?;
    let kept = client.close_project(&info.id).await?;
    if json {
        return print_json(&schema::ProjectDoc::closed(&project, kept.as_deref()));
    }
    let left = left(
        project.tasks.len(),
        project.chats.len(),
        project.own_shells().count(),
    );
    println!("Closed project '{}'. {left}", info.name);
    if let Some(kept) = kept {
        println!("Its file is kept: {}", kept.display());
    }
    Ok(())
}

/// `chats` is at least 1, the one that supervised it: `counts` is never
/// empty.
pub fn left(tasks: usize, chats: usize, shells: usize) -> String {
    let counts = counts(tasks, chats, shells);
    format!("What was in it stays, on its own: {counts}.")
}

pub fn counts(tasks: usize, chats: usize, shells: usize) -> String {
    let parts = [(tasks, "task"), (chats, "chat"), (shells, "shell")];
    let parts = parts.into_iter().filter(|(n, _)| *n > 0);
    let parts: Vec<String> = parts
        .map(|(n, what)| match n {
            1 => format!("1 {what}"),
            n => format!("{n} {what}s"),
        })
        .collect();
    parts.join(", ")
}

fn print_json<T: Serialize>(doc: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(doc)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands, ProjectCommand};
    use clap::Parser;
    use tam_proto::{ChatInfo, Snooze, TaskInfo};

    fn info() -> ProjectInfo {
        ProjectInfo {
            id: "p-0000abcd".into(),
            name: "checkout".into(),
            supervisor: "c-0000abcd".into(),
            created_at: 0,
            snooze: None,
            file: "/d/projects/p-0000abcd/project.md".into(),
            max_agents: 4,
            branch: None,
            rules: Default::default(),
        }
    }

    fn chat(id: &str, name: Option<&str>) -> Chat {
        let info = ChatInfo {
            id: id.into(),
            name: name.map(str::to_string),
            repo: "api".into(),
            dir: "/src/api".into(),
            provider: "claude".into(),
            created_at: 10,
            keep: false,
            session: None,
            last_turn_at: None,
            run_count: 0,
            title: None,
            last_prompt: None,
            closes_at: None,
            snooze: None,
            project: Some("p-0000abcd".into()),
        };
        Chat::new(info, &[])
    }

    fn task(name: &str) -> Task {
        let info = TaskInfo {
            name: name.into(),
            members: Vec::new(),
            created_at: 0,
            run_count: 0,
            last_activity: Some(20),
            snooze: None,
            project: Some("p-0000abcd".into()),
        };
        Task::from_info(info, &[])
    }

    #[test]
    fn what_a_project_is_and_what_is_in_it() {
        let clock = Clock {
            now: 0,
            offset: |_| 0,
        };
        let chats = vec![chat("c-0000beef", Some("notes")), chat("c-0000abcd", None)];
        let tasks = vec![task("form"), task("page")];
        let listing = Listing::new(vec![info()], tasks, chats, vec![]);
        let project = &listing.projects[0];
        assert_eq!(project.last(), Some(20));
        // The tasks here have no member, so they read as gone: less urgent
        // than the idle chats.
        assert_eq!(project.status(), TaskStatus::Idle);
        assert_eq!(
            shown(project, clock),
            [
                "checkout (p-0000abcd): idle",
                "  supervisor  chat c-0000abcd",
                "  tasks       form, page",
                "  chats       'notes' (c-0000beef)",
                "  agents      0 running, at most 4 at once",
                "  file        /d/projects/p-0000abcd/project.md",
            ]
        );
        let mut ready = project.clone();
        ready.info.branch = Some("goal".into());
        let rule = |rule: &str| rule.to_string();
        ready.info.rules.tasks = vec![rule("Bash(git push origin {branch})"), rule("WebSearch")];
        ready.info.rules.supervisor = vec![rule("Bash(gh pr merge *)")];
        let lines = shown(&ready, clock);
        assert_eq!(lines[2], "  branch      goal");
        assert_eq!(
            lines[6..9],
            [
                "  allowed     Bash(git push origin {branch}) (the agents of its tasks)",
                "              WebSearch (the agents of its tasks)",
                "  allowed     Bash(gh pr merge *) (the one that supervises it)",
            ]
        );
        assert_eq!(
            allowed(&ready.info, true),
            [
                "Project 'checkout' lets the agent that supervises it do this without asking you, \
                 from its next start:",
                "  Bash(gh pr merge *)",
            ]
        );
        let lines = allowed(&ready.info, false);
        assert_eq!(lines[1], "  Bash(git push origin {branch})");
        assert_eq!(
            lines[3..],
            [
                "{branch} is the branch tam made for the task: where there was one of that name \
              before, its agents still ask you."
            ]
        );
        ready.info.rules.tasks.remove(0);
        assert_eq!(allowed(&ready.info, false)[1..], ["  WebSearch"]);
        assert_eq!(
            allowed(&project.info, false),
            [
                "Project 'checkout' no longer lets the agents of its tasks do anything without \
                 asking you, each from its next start."
            ]
        );
        let mut asleep = project.clone();
        asleep.info.snooze = Some(Box::new(Snooze { at: 0, until: None }));
        assert_eq!(shown(&asleep, clock)[1], "  snoozed     no end");
        assert_eq!(
            left(2, 1, 0),
            "What was in it stays, on its own: 2 tasks, 1 chat."
        );
    }

    #[test]
    fn what_moved_is_said_by_where_it_was() {
        let of = |label: &str, was: Option<&str>| Placed {
            label: label.into(),
            was: was.map(str::to_string),
        };
        let moved = [
            of("form", None),
            of("page", Some("shop")),
            of("Shell #1", None),
        ];
        assert_eq!(
            placed(Some("checkout"), &moved),
            [
                "Added to project 'checkout': form, Shell #1",
                "Added to project 'checkout': page (from project 'shop')",
            ]
        );
        assert_eq!(
            placed(None, &moved[1..2]),
            ["Taken out of project 'shop': page"]
        );
        assert_eq!(
            placed(Some("checkout"), &[]),
            ["All of it is in project 'checkout' already."]
        );
        assert_eq!(
            placed(None, &[]),
            ["Nothing to take out: none of it is in a project."]
        );
    }

    #[test]
    fn the_project_commands_parse() {
        let parse = |args: &[&str]| {
            let args = ["tam", "project"].iter().chain(args);
            Cli::try_parse_from(args).map(|cli| match cli.command {
                Some(Commands::Project { json, command }) => (json, command),
                _ => panic!("not a project command"),
            })
        };
        assert!(matches!(parse(&["--json"]), Ok((true, None))));
        assert!(matches!(
            parse(&["add", "checkout", "form", "c-1"]),
            Ok((_, Some(ProjectCommand::Add { entries, .. }))) if entries.len() == 2
        ));
        assert!(matches!(
            parse(&["set", "checkout", "--name", "shop", "--supervisor", "notes"]),
            Ok((
                _,
                Some(ProjectCommand::Set {
                    name: Some(_),
                    supervisor: Some(_),
                    ..
                })
            ))
        ));
        assert!(matches!(
            parse(&["set", "checkout", "--no-branch"]),
            Ok((
                _,
                Some(ProjectCommand::Set {
                    no_branch: true,
                    ..
                })
            ))
        ));
        assert!(matches!(
            parse(&["allow", "checkout", "Bash(git push)", "WebSearch", "--supervisor"]),
            Ok((_, Some(ProjectCommand::Allow { rules, supervisor: true, off: false, .. })))
                if rules.len() == 2
        ));
        for refused in [
            &["add", "checkout"][..],
            &["remove"],
            &["set", "checkout"],
            &["set", "checkout", "--branch", "goal", "--no-branch"],
            &["allow", "checkout"],
            &["new"],
            &["new", "checkout", "--chat", "notes", "-r", "api"],
            &["new", "checkout", "--chat", "notes", "-p", "go"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        // A new member goes where its task is.
        let joins = ["tam", "new", "form", "--join", "--project", "checkout"];
        assert!(Cli::try_parse_from(joins).is_err());
    }
}
