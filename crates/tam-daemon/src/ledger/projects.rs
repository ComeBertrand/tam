//! Projects (#116) in the ledger: a goal, with the chat that supervises it
//! and the tasks and chats that are part of it (`TaskInProject`,
//! `ChatInProject`; a shell's is with the shell, in the daemon's memory).
//!
//! A project has a stable id (`p-…`) and a name that can change. Its
//! supervisor is one of its chats: as long as it supervises, it cannot be
//! closed or taken out, and autoclean leaves it. Closing a project forgets
//! the project alone: what was in it is on its own again. A chat's autoclean
//! clock starts again when it joins or leaves a project, and when it no
//! longer supervises one: its last turn may be long ago.

use std::path::Path;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use tam_proto::{ProjectChange, ProjectInfo, ProjectRules, Snooze};

use super::{is_chat_id, new_id, now, Entry, Ledger, LedgerEvent, State};
use crate::project;

/// What can be changed of a project (`Ledger::change_project`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    pub name: String,
    /// The supervising chat's id.
    pub supervisor: String,
    /// How many of its agents may run at once; `None`: what the config says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "ProjectRules::is_empty")]
    pub rules: ProjectRules,
}

/// An open project folded from its events.
#[derive(Debug, Clone)]
pub(super) struct ProjectRecord {
    id: String,
    settings: ProjectSettings,
    created_at: u64,
    pub(super) snooze: Option<Snooze>,
    /// When it last woke from a snooze: the autoclean clock of its chats
    /// starts again then.
    pub(super) woken_at: Option<u64>,
    /// Order of its `ProjectCreated`: projects are listed in creation order.
    order: usize,
    /// Its events, kept for compaction, tagged with their order.
    pub(super) events: Vec<(usize, LedgerEvent)>,
}

/// The chat that supervises a new project.
pub enum Supervisor<'a> {
    /// An open chat, by id.
    Chat(&'a str),
    /// A chat to create with the project (see [`Ledger::create_chat`]).
    New { dir: &'a Path, provider: &'a str },
}

impl ProjectRecord {
    /// Keep `event` as the only one of its kind (the latest wins).
    fn replace(&mut self, seq: usize, event: LedgerEvent) {
        let kind = std::mem::discriminant(&event);
        self.events
            .retain(|(_, e)| std::mem::discriminant(e) != kind);
        self.events.push((seq, event));
    }
}

impl State {
    pub(super) fn apply_project(&mut self, seq: usize, event: LedgerEvent) {
        match &event {
            LedgerEvent::ProjectCreated {
                project,
                settings,
                timestamp,
            } => {
                if self.projects.contains_key(project) {
                    return; // ids are unique: a second one is bogus
                }
                let record = ProjectRecord {
                    id: project.clone(),
                    settings: settings.clone(),
                    created_at: *timestamp,
                    snooze: None,
                    woken_at: None,
                    order: seq,
                    events: Vec::new(),
                };
                let record = self.projects.entry(record.id.clone()).or_insert(record);
                record.events.push((seq, event));
            }
            LedgerEvent::ProjectChanged {
                project, settings, ..
            } => {
                let Some(record) = self.projects.get_mut(project) else {
                    return;
                };
                record.settings = settings.clone();
                record.replace(seq, event);
            }
            LedgerEvent::ProjectSnoozed {
                project,
                until,
                timestamp,
            } => {
                let Some(record) = self.projects.get_mut(project) else {
                    return;
                };
                record.snooze = Some(Snooze {
                    at: *timestamp,
                    until: *until,
                });
                record.replace(seq, event);
            }
            LedgerEvent::ProjectWoken { project, timestamp } => {
                let Some(record) = self.projects.get_mut(project) else {
                    return;
                };
                record.snooze = None;
                record.woken_at = Some(*timestamp);
                record
                    .events
                    .retain(|(_, e)| !matches!(e, LedgerEvent::ProjectSnoozed { .. }));
                record.replace(seq, event);
            }
            LedgerEvent::ProjectClosed { project, timestamp } => {
                // This event is not kept, nor the project's others: what is
                // kept of its tasks and chats must fold to the same state
                // without them.
                self.projects.remove(project);
                let inside = |p: &Option<String>| p.as_ref() == Some(project);
                for task in self.tasks.values_mut().filter(|t| inside(&t.project)) {
                    task.project = None;
                    task.events
                        .retain(|(_, e)| !matches!(e, LedgerEvent::TaskInProject { .. }));
                }
                for chat in self.chats.values_mut().filter(|c| inside(&c.project)) {
                    chat.project = None;
                    chat.placed_at = Some(*timestamp);
                    for (_, kept) in &mut chat.history.events {
                        if let LedgerEvent::ChatInProject {
                            project, timestamp, ..
                        } = kept
                        {
                            (*project, *timestamp) = (None, chat.placed_at.unwrap_or_default());
                        }
                    }
                }
            }
            // Only the latest is kept: a task's while it is in an open project,
            // a chat's always, for its autoclean clock.
            LedgerEvent::TaskInProject { task, project, .. } => {
                let project = self.open_project(project.as_deref());
                let Some(record) = self.tasks.get_mut(task) else {
                    return;
                };
                record.project = project;
                record
                    .events
                    .retain(|(_, e)| !matches!(e, LedgerEvent::TaskInProject { .. }));
                if record.project.is_some() {
                    record.events.push((seq, event));
                }
            }
            LedgerEvent::ChatInProject {
                chat,
                project,
                timestamp,
            } => {
                let project = self.open_project(project.as_deref());
                let Some(record) = self.chats.get_mut(chat) else {
                    return;
                };
                record.project = project;
                record.placed_at = Some(*timestamp);
                record.history.replace(seq, event);
            }
            _ => {}
        }
    }

    fn open_project(&self, id: Option<&str>) -> Option<String> {
        id.filter(|id| self.projects.contains_key(*id))
            .map(str::to_string)
    }

    pub(super) fn supervised_by(&self, id: &str) -> Option<&ProjectRecord> {
        self.projects.values().find(|p| p.settings.supervisor == id)
    }

    fn project_info(&self, project: &ProjectRecord) -> ProjectInfo {
        ProjectInfo {
            id: project.id.clone(),
            name: project.settings.name.clone(),
            supervisor: project.settings.supervisor.clone(),
            created_at: project.created_at,
            snooze: project.snooze.map(Box::new),
            file: project::file(&self.projects_root, &project.id),
            max_agents: project.settings.agents.unwrap_or(self.project_agents),
            branch: project.settings.branch.clone(),
            rules: project.settings.rules.clone(),
        }
    }
}

impl Ledger {
    /// Open projects, in creation order.
    pub fn projects(&self) -> Vec<ProjectInfo> {
        let mut projects: Vec<&ProjectRecord> = self.state.projects.values().collect();
        projects.sort_by_key(|p| p.order);
        let info = |p| self.state.project_info(p);
        projects.into_iter().map(info).collect()
    }

    pub fn project(&self, id: &str) -> Option<ProjectInfo> {
        let project = self.state.projects.get(id)?;
        Some(self.state.project_info(project))
    }

    /// Find a project from what a user typed: its id, or its name.
    pub fn resolve_project(&self, target: &str) -> Result<ProjectInfo> {
        if let Some(project) = self.project(target) {
            return Ok(project);
        }
        let mut named = self.state.projects.values();
        match named.find(|p| p.settings.name == target) {
            Some(project) => Ok(self.state.project_info(project)),
            None => bail!("project '{}' not found", target),
        }
    }

    /// The project that member (or chat) `id` is part of.
    pub fn project_of(&self, id: &str) -> Option<ProjectInfo> {
        self.project(self.entry_project(&self.entry_of(id)?)?)
    }

    pub fn supervised_by(&self, id: &str) -> Option<ProjectInfo> {
        let project = self.state.supervised_by(id)?;
        Some(self.state.project_info(project))
    }

    /// Id of the project an entry is part of.
    pub fn entry_project(&self, entry: &Entry) -> Option<&str> {
        match entry {
            Entry::Task(name) => self.state.tasks.get(name)?.project.as_deref(),
            Entry::Chat(id) => self.state.chats.get(id)?.project.as_deref(),
            Entry::Project(_) => None,
        }
    }

    /// The tasks and chats of project `id`: its supervisor first, then its
    /// other chats in creation order, then its tasks by name.
    pub fn project_entries(&self, id: &str) -> Vec<Entry> {
        let supervisor = self.project(id).map(|p| p.supervisor);
        let mut chats: Vec<_> = self.state.chats.values().collect();
        chats.retain(|c| c.project.as_deref() == Some(id));
        chats.sort_by_key(|c| (Some(&c.id) != supervisor.as_ref(), c.order));
        let mut tasks: Vec<_> = self.state.tasks.values().collect();
        tasks.retain(|t| t.project.as_deref() == Some(id));
        let chats = chats.into_iter().map(|c| Entry::Chat(c.id.clone()));
        let tasks = tasks.into_iter().map(|t| Entry::Task(t.name.clone()));
        chats.chain(tasks).collect()
    }

    /// Record a new project named `name`, with the chat that supervises it
    /// (created with it, or an open one, which leaves the project it is part
    /// of). Refused for a chat that supervises another one, and for a name
    /// [`Ledger::check_project_name`] refuses.
    pub fn create_project(
        &mut self,
        name: &str,
        supervisor: Supervisor<'_>,
    ) -> Result<ProjectInfo> {
        let timestamp = now();
        let mut events = Vec::new();
        let chat = match supervisor {
            Supervisor::Chat(id) => self.check_supervisor(None, id)?,
            Supervisor::New { dir, provider } => {
                let (id, created) = self.new_chat(dir, provider, None, None)?;
                events.push(created);
                id
            }
        };
        let name = self.check_project_name(None, &chat, name)?;
        let id = new_id("p", |id| self.state.projects.contains_key(id));
        events.push(LedgerEvent::ProjectCreated {
            project: id.clone(),
            settings: ProjectSettings {
                name,
                supervisor: chat.clone(),
                agents: None,
                branch: None,
                rules: ProjectRules::default(),
            },
            timestamp,
        });
        events.push(LedgerEvent::ChatInProject {
            chat: chat.clone(),
            project: Some(id.clone()),
            timestamp,
        });
        events.extend(self.woken_to_supervise(&chat, timestamp));
        self.append_all(events)?;
        Ok(self.project(&id).expect("project just created"))
    }

    /// Change project `id`, all or none of `changes`. Returns whether anything
    /// changed. A new supervisor joins the project; the one before stays in
    /// it, a chat like any other, whose autoclean clock starts again.
    pub fn change_project(&mut self, id: &str, changes: &[ProjectChange]) -> Result<bool> {
        let before = self.require_project(id)?.clone();
        let mut settings = before.clone();
        for change in changes {
            match change {
                ProjectChange::Name(name) => settings.name = name.clone(),
                ProjectChange::Supervisor(chat) => {
                    let chat = self.resolve_chat(chat)?.id;
                    settings.supervisor = self.check_supervisor(Some(id), &chat)?;
                }
                ProjectChange::Agents(0) => {
                    bail!("at least one agent of a project may run at once");
                }
                ProjectChange::Agents(agents) => settings.agents = Some(*agents),
                ProjectChange::Branch(branch) => {
                    settings.branch = branch.as_deref().map(project::branch).transpose()?;
                }
                ProjectChange::Rules {
                    rules,
                    supervisor,
                    off,
                } => {
                    let list = match supervisor {
                        true => &mut settings.rules.supervisor,
                        false => &mut settings.rules.tasks,
                    };
                    for rule in rules {
                        let rule = project::rule(rule, *supervisor)?;
                        match (list.iter().position(|r| *r == rule), off) {
                            (Some(at), true) => drop(list.remove(at)),
                            (None, false) => list.push(rule),
                            (Some(_), false) => {}
                            (None, true) => bail!("'{rule}' is not one of its rules"),
                        }
                    }
                }
            }
        }
        // With the supervisor as it will be: it alone may have the same name.
        settings.name = self.check_project_name(Some(id), &settings.supervisor, &settings.name)?;
        if settings == before {
            return Ok(false);
        }
        let timestamp = now();
        let supervisor = settings.supervisor.clone();
        let mut events = vec![LedgerEvent::ProjectChanged {
            project: id.into(),
            settings,
            timestamp,
        }];
        if supervisor != before.supervisor {
            events.extend(self.woken_to_supervise(&supervisor, timestamp));
            let inside = |chat| LedgerEvent::ChatInProject {
                chat,
                project: Some(id.into()),
                timestamp,
            };
            events.extend([supervisor, before.supervisor].map(inside));
        }
        self.append_all(events)?;
        Ok(true)
    }

    /// Put tasks and chats in project `project`, out of the one they are part
    /// of, or out of any (`None`): all or none. Returns those that moved, with
    /// the project each was part of. Refused for a chat that supervises
    /// another project than that one.
    pub fn place_in_project(
        &mut self,
        project: Option<&str>,
        entries: &[Entry],
    ) -> Result<Vec<(Entry, Option<String>)>> {
        if let Some(id) = project {
            self.require_project(id)?;
        }
        let timestamp = now();
        let (mut events, mut moved) = (Vec::new(), Vec::new());
        for entry in entries {
            let event = match entry {
                Entry::Task(name) => {
                    self.require(name)?;
                    LedgerEvent::TaskInProject {
                        task: name.clone(),
                        project: project.map(str::to_string),
                        timestamp,
                    }
                }
                Entry::Chat(id) => {
                    let label = self.require_chat(id)?.label();
                    let supervised = self.supervised_by(id);
                    if let Some(other) = supervised.filter(|p| Some(p.id.as_str()) != project) {
                        bail!("chat '{}' supervises project '{}'", label, other.name);
                    }
                    LedgerEvent::ChatInProject {
                        chat: id.clone(),
                        project: project.map(str::to_string),
                        timestamp,
                    }
                }
                Entry::Project(_) => bail!("a project is part of no other"),
            };
            let was = self.entry_project(entry).map(str::to_string);
            let given_twice = moved.iter().any(|(e, _)| e == entry);
            if was.as_deref() != project && !given_twice {
                events.push(event);
                moved.push((entry.clone(), was));
            }
        }
        if !events.is_empty() {
            self.append_all(events)?;
        }
        Ok(moved)
    }

    /// Set how many agents of a project may run at once when it has no number
    /// of its own (then its `ProjectInfo::max_agents`). Returns whether it
    /// changed.
    pub fn set_project_agents(&mut self, agents: u32) -> bool {
        std::mem::replace(&mut self.state.project_agents, agents) != agents
    }

    /// Forget a project: its tasks and chats are on their own again.
    pub fn close_project(&mut self, id: &str) -> Result<()> {
        self.require_project(id)?;
        self.append(LedgerEvent::ProjectClosed {
            project: id.into(),
            timestamp: now(),
        })
    }

    /// A chat sleeps with the project it supervises, never by itself: the end
    /// of its own snooze, if it has one.
    fn woken_to_supervise(&self, id: &str, timestamp: u64) -> Option<LedgerEvent> {
        self.snoozed(&Entry::Chat(id.into()))?;
        Some(LedgerEvent::ChatWoken {
            chat: id.into(),
            timestamp,
        })
    }

    pub(super) fn require_project(&self, id: &str) -> Result<&ProjectSettings> {
        match self.state.projects.get(id) {
            Some(project) => Ok(&project.settings),
            None => bail!("project '{}' not found", id),
        }
    }

    /// `id`, if that chat is open and supervises no project but `project`
    /// (`None`: a new one).
    fn check_supervisor(&self, project: Option<&str>, id: &str) -> Result<String> {
        let chat = self.require_chat(id)?;
        let other = self.supervised_by(id);
        if let Some(other) = other.filter(|p| Some(p.id.as_str()) != project) {
            bail!(
                "chat '{}' supervises project '{}' already",
                chat.label(),
                other.name
            );
        }
        Ok(chat.id)
    }

    /// `name`, trimmed, as the name of `project` (`None`: a new one), which
    /// chat `supervisor` supervises. Refused with a `/` or a `:`, when it reads
    /// as an id, and when it names another project, a task or another chat.
    fn check_project_name(
        &self,
        project: Option<&str>,
        supervisor: &str,
        name: &str,
    ) -> Result<String> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a project's name cannot be empty");
        }
        if name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | ':'))
        {
            bail!("a project's name cannot hold '/', ':' or control characters");
        }
        if is_project_id(name) || is_chat_id(name) || self.member(name).is_some() {
            bail!("'{}' reads as an id: give the project another name", name);
        }
        let other = self.resolve_project(name).ok();
        if other.is_some_and(|p| Some(p.id.as_str()) != project) {
            bail!("project '{}' already exists", name);
        }
        // A later task may have taken the project's name: the project keeps it.
        let kept = project.and_then(|id| self.state.projects.get(id));
        let kept = kept.is_some_and(|p| p.settings.name == name);
        if self.task(name).is_some() && !kept {
            bail!("'{}' is a task's name: give the project another one", name);
        }
        if let Some(chat) = self.chat_named(name).filter(|chat| chat != supervisor) {
            bail!("chat {} is named '{}' already", chat, name);
        }
        Ok(name.to_string())
    }
}

/// Whether `s` has the shape of a project id.
pub fn is_project_id(s: &str) -> bool {
    super::has_id_shape(s, "p")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;
    use tam_proto::{ChatInfo, NewMember, TaskInfo};
    use tempfile::TempDir;

    struct Files {
        _tmp: TempDir,
        path: PathBuf,
    }

    impl Files {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let path = tmp.path().join("ledger.jsonl");
            Self { _tmp: tmp, path }
        }

        fn open(&self) -> Ledger {
            Ledger::open(&self.path).unwrap().0
        }

        /// The types of the lines, in order.
        fn types(&self) -> Vec<String> {
            let text = fs::read_to_string(&self.path).unwrap();
            let kind = |line: &str| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["type"].as_str().unwrap().to_string()
            };
            text.lines().map(kind).collect()
        }

        /// Make every event of type `kind` older by `secs`.
        fn age(&self, kind: &str, secs: u64) {
            let text = fs::read_to_string(&self.path).unwrap();
            let mut out = String::new();
            for line in text.lines() {
                let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
                if line["type"] == kind {
                    line["timestamp"] = (line["timestamp"].as_u64().unwrap() - secs).into();
                }
                out.push_str(&format!("{line}\n"));
            }
            fs::write(&self.path, out).unwrap();
        }
    }

    fn member(repo: &str, name: &str) -> NewMember {
        NewMember {
            repo_root: PathBuf::from("/src").join(repo),
            branch: name.into(),
            dir: format!("/w/{repo}--{name}").into(),
        }
    }

    fn chat(ledger: &mut Ledger, name: Option<&str>) -> String {
        let dir = Path::new("/src/api");
        ledger.create_chat(dir, "claude", name, None).unwrap().id
    }

    fn task(name: &str) -> Entry {
        Entry::Task(name.into())
    }

    /// Everything a client sees.
    fn seen(ledger: &Ledger) -> (Vec<ProjectInfo>, Vec<TaskInfo>, Vec<ChatInfo>) {
        (ledger.projects(), ledger.tasks(), ledger.chats())
    }

    const DAY: u64 = 86400;

    #[test]
    fn a_project_and_what_is_in_it_are_the_same_after_a_restart() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let other = chat(&mut ledger, Some("notes"));
        ledger
            .create_task("alone", &[member("web", "alone")])
            .unwrap();
        let project = ledger
            .create_project(" checkout ", Supervisor::Chat(&lead))
            .unwrap();
        assert!(is_project_id(&project.id), "{}", project.id);
        assert_eq!((&*project.name, &project.supervisor), ("checkout", &lead));
        assert_eq!(ledger.supervised_by(&lead), Some(project.clone()));
        assert_eq!(ledger.supervised_by(&other), None);
        for found in [&*project.id, "checkout"] {
            assert_eq!(ledger.resolve_project(found).unwrap(), project);
        }

        let id = Some(project.id.as_str());
        let new = [member("api", "form")];
        let form = ledger
            .create_task_by("form", &new, &[], Some(&lead), id)
            .unwrap();
        assert_eq!(form.project.as_deref(), id);
        let moved = ledger.place_in_project(id, &[task("alone"), task("form"), task("alone")]);
        assert_eq!(moved.unwrap(), [(task("alone"), None)]);
        ledger
            .place_in_project(id, &[Entry::Chat(other.clone())])
            .unwrap();
        let out = ledger.place_in_project(None, &[task("alone")]).unwrap();
        assert_eq!(out, [(task("alone"), Some(project.id.clone()))]);
        let inside = [
            Entry::Chat(lead.clone()),
            Entry::Chat(other.clone()),
            task("form"),
        ];
        assert_eq!(ledger.project_entries(&project.id), inside);
        assert_eq!(
            ledger.project_of(&form.members[0].id),
            Some(project.clone())
        );

        // Another project takes the task: it is in one at most.
        let lead2 = chat(&mut ledger, None);
        let second = ledger
            .create_project("search", Supervisor::Chat(&lead2))
            .unwrap();
        ledger
            .place_in_project(Some(&second.id), &[task("form")])
            .unwrap();
        assert_eq!(ledger.project_entries(&project.id), inside[..2]);
        ledger
            .change_project(&project.id, &[ProjectChange::Name("shop".into())])
            .unwrap();
        ledger
            .change_project(&project.id, &[ProjectChange::Name("store".into())])
            .unwrap();
        let names: Vec<String> = ledger.projects().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["store", "search"]);

        let before = seen(&ledger);
        drop(ledger);
        assert_eq!(seen(&files.open()), before);
        // Compacted: the latest of each only.
        let types = files.types();
        let count = |kind: &str| types.iter().filter(|t| *t == kind).count();
        assert_eq!(count("project_created"), 2);
        assert_eq!(count("project_changed"), 1);
        assert_eq!(count("task_in_project"), 1);
        assert_eq!(count("chat_in_project"), 3);
        assert_eq!(seen(&files.open()), before);
    }

    #[test]
    fn as_many_agents_as_the_project_says_else_the_config() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let supervisor = Supervisor::Chat(&lead);
        let id = ledger.create_project("checkout", supervisor).unwrap().id;
        let agents = |ledger: &Ledger| ledger.project(&id).unwrap().max_agents;
        assert_eq!(agents(&ledger), project::AGENTS);
        assert!(ledger.set_project_agents(6));
        assert!(!ledger.set_project_agents(6), "nothing changed");
        assert_eq!(agents(&ledger), 6);

        let changes = [ProjectChange::Agents(2)];
        assert!(ledger.change_project(&id, &changes).unwrap());
        ledger.set_project_agents(8);
        assert_eq!(agents(&ledger), 2);
        let none = ledger.change_project(&id, &[ProjectChange::Agents(0)]);
        assert!(none.is_err());
        drop(ledger);
        assert_eq!(agents(&files.open()), 2);
    }

    /// One recorded by a tam that knew nothing of the settings that came
    /// later.
    #[test]
    fn a_project_recorded_before_is_still_there() {
        let files = Files::new();
        let lead = chat(&mut files.open(), None);
        let mut text = fs::read_to_string(&files.path).unwrap();
        text.push_str(&format!(
            "{{\"type\":\"project_created\",\"project\":\"p-0000abcd\",\"settings\":{{\"name\":\
             \"checkout\",\"supervisor\":\"{lead}\"}},\"timestamp\":7}}\n"
        ));
        fs::write(&files.path, text).unwrap();
        for _ in 0..2 {
            let project = files.open().project("p-0000abcd").unwrap();
            assert_eq!((&*project.name, &project.supervisor), ("checkout", &lead));
            assert_eq!(project.max_agents, project::AGENTS);
            assert_eq!((project.branch, project.rules.is_empty()), (None, true));
        }
    }

    #[test]
    fn a_branch_and_rules_are_kept_and_taken_away() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let supervisor = Supervisor::Chat(&lead);
        let id = ledger.create_project("checkout", supervisor).unwrap().id;
        let rules = |rules: &[&str], supervisor, off| ProjectChange::Rules {
            rules: rules.iter().map(|r| r.to_string()).collect(),
            supervisor,
            off,
        };
        let (push, open) = ("Bash(git push origin {branch})", "Bash(gh pr create *)");
        let merge = "Bash(gh pr merge *)";
        let changes = [
            ProjectChange::Branch(Some(" goal ".into())),
            rules(&[push, open], false, false),
            rules(&[merge], true, false),
        ];
        assert!(ledger.change_project(&id, &changes).unwrap());
        assert!(!ledger.change_project(&id, &changes).unwrap(), "again");
        drop(ledger);
        for _ in 0..2 {
            let project = files.open().project(&id).unwrap();
            assert_eq!(project.branch.as_deref(), Some("goal"));
            assert_eq!(project.rules.tasks, [push, open]);
            assert_eq!(project.rules.supervisor, [merge]);
        }

        // One that is not there: none of the changes is made.
        let mut ledger = files.open();
        let both = [rules(&[push], false, true), rules(&[push], false, true)];
        let e = ledger.change_project(&id, &both).unwrap_err().to_string();
        assert_eq!(e, format!("'{push}' is not one of its rules"));
        for wrong in [
            rules(&["git push"], false, false),
            rules(&[push], true, false),
            ProjectChange::Branch(Some("a b".into())),
        ] {
            assert!(ledger.change_project(&id, &[wrong]).is_err());
        }
        assert_eq!(ledger.project(&id).unwrap().rules.tasks.len(), 2);
        let changes = [rules(&[push], false, true), ProjectChange::Branch(None)];
        assert!(ledger.change_project(&id, &changes).unwrap());
        let project = ledger.project(&id).unwrap();
        assert_eq!(
            (project.branch, &*project.rules.tasks),
            (None, &[open.to_string()][..])
        );
    }

    #[test]
    fn a_project_is_made_with_a_new_chat_in_one_write() {
        let files = Files::new();
        let mut ledger = files.open();
        let dir = Path::new("/src/web");
        let new = || Supervisor::New {
            dir,
            provider: "pi",
        };
        let project = ledger.create_project("search", new()).unwrap();
        let chat = ledger.chat(&project.supervisor).unwrap();
        assert_eq!((&*chat.repo, &*chat.provider), ("web", "pi"));
        assert_eq!(chat.project, Some(project.id));
        // Refused: no chat is left behind.
        let refused = ledger.create_project("search", new()).unwrap_err();
        assert_eq!(refused.to_string(), "project 'search' already exists");
        assert_eq!(ledger.chats().len(), 1);
    }

    #[test]
    fn closing_a_project_forgets_the_project_alone() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        let new = [member("api", "form")];
        let id = Some(project.id.as_str());
        ledger.create_task_by("form", &new, &[], None, id).unwrap();
        ledger
            .create_task("alone", &[member("api", "alone")])
            .unwrap();
        ledger.close_project(&project.id).unwrap();
        assert_eq!(ledger.projects(), []);
        assert!(ledger.tasks().iter().all(|t| t.project.is_none()));
        assert_eq!(ledger.tasks().len(), 2);
        assert_eq!(ledger.chat(&lead).unwrap().project, None);
        let before = seen(&ledger);
        drop(ledger);
        assert_eq!(seen(&files.open()), before);
        let types = files.types();
        assert!(
            !types.iter().any(|t| t.starts_with("project_")),
            "{types:?}"
        );
        assert!(!types.contains(&"task_in_project".into()), "{types:?}");
        let mut ledger = files.open();
        let again = ledger.create_project("checkout", Supervisor::Chat(&lead));
        assert_ne!(again.unwrap().id, project.id);
    }

    #[test]
    fn a_supervisor_is_not_closed_and_its_clock_starts_as_it_ends() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, Some("lead"));
        let next = chat(&mut ledger, None);
        drop(ledger);
        files.age("chat_created", 10 * DAY);
        let limit = Duration::from_secs(3 * DAY);
        let open = || {
            let mut ledger = files.open();
            ledger.set_chat_limit(Some(limit));
            ledger
        };
        let mut ledger = open();
        let closes = |ledger: &Ledger, id: &str| ledger.chat(id).unwrap().closes_at;
        assert!(closes(&ledger, &lead).unwrap() < now());
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        assert_eq!(closes(&ledger, &lead), None);
        let refused = ledger.close_chat(&lead).unwrap_err().to_string();
        assert_eq!(refused, "chat 'lead' supervises project 'checkout'");
        for out in [None, Some("p-00000000")] {
            assert!(ledger
                .place_in_project(out, &[Entry::Chat(lead.clone())])
                .is_err());
        }

        // Another one takes over: it joins the project, and the first is one
        // of its chats, with its whole time before it.
        let hand_over = [ProjectChange::Supervisor(next.clone())];
        assert!(ledger.change_project(&project.id, &hand_over).unwrap());
        assert!(!ledger.change_project(&project.id, &hand_over).unwrap());
        assert_eq!(closes(&ledger, &next), None);
        assert!(closes(&ledger, &lead).unwrap() > now() + 2 * DAY);
        let both = [Entry::Chat(next.clone()), Entry::Chat(lead.clone())];
        assert_eq!(ledger.project_entries(&project.id), both);
        ledger.close_project(&project.id).unwrap();
        assert!(closes(&ledger, &next).unwrap() > now() + 2 * DAY);
        let before = seen(&ledger);
        drop(ledger);
        assert_eq!(seen(&open()), before);
    }

    #[test]
    fn a_project_sleeps_with_its_chats() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let other = chat(&mut ledger, None);
        let limit = Some(Duration::from_secs(3 * DAY));
        ledger.set_chat_limit(limit);
        // Snoozed before it supervises: it sleeps with its project from then on.
        ledger.snooze(&Entry::Chat(lead.clone()), None).unwrap();
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        assert_eq!(ledger.snoozed(&Entry::Chat(lead.clone())), None);
        let inside = [Entry::Chat(other.clone())];
        ledger.place_in_project(Some(&project.id), &inside).unwrap();
        assert!(ledger.chat(&other).unwrap().closes_at.is_some());

        let entry = Entry::Project(project.id.clone());
        ledger.snooze(&entry, Some(now() + DAY)).unwrap();
        assert_eq!(ledger.chat(&other).unwrap().closes_at, None);
        assert_eq!(ledger.snoozes_over(now()), []);
        assert_eq!(
            ledger.snoozes_over(now() + DAY),
            std::slice::from_ref(&entry)
        );
        let before = seen(&ledger);
        drop(ledger);
        for kind in ["chat_created", "chat_in_project"] {
            files.age(kind, 10 * DAY);
        }
        let mut ledger = files.open();
        ledger.set_chat_limit(limit);
        assert_eq!(ledger.projects(), before.0);
        // Awake again: the time of its chats starts then, not at a last turn
        // from before.
        assert!(ledger.wake(&entry).unwrap().is_some());
        let closes = ledger.chat(&other).unwrap().closes_at.unwrap();
        assert!(closes > now() + 2 * DAY);
        drop(ledger);
        let mut ledger = files.open();
        ledger.set_chat_limit(limit);
        assert_eq!(ledger.projects()[0].snooze, None);
        assert_eq!(ledger.chat(&other).unwrap().closes_at, Some(closes));
        assert!(!files.types().contains(&"project_snoozed".into()));
    }

    #[test]
    fn tasks_merged_and_split_stay_where_they_belong() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        let id = Some(project.id.as_str());
        let of = |ledger: &Ledger, name: &str| ledger.task(name).unwrap().project;
        let members = [member("api", "form"), member("web", "form")];
        let form = ledger
            .create_task_by("form", &members, &[], None, id)
            .unwrap();
        ledger.split_member(&form.members[1].id, "page").unwrap();
        assert_eq!(of(&ledger, "page").as_deref(), id);
        ledger
            .create_task("alone", &[member("api", "alone")])
            .unwrap();
        ledger.merge_tasks("alone", &["page".into()], None).unwrap();
        assert_eq!(of(&ledger, "alone"), None);
        ledger
            .merge_tasks("form", &["alone".into()], Some("all"))
            .unwrap();
        assert_eq!(of(&ledger, "all").as_deref(), id);
        assert_eq!(ledger.task("all").unwrap().members.len(), 3);
        let before = seen(&ledger);
        drop(ledger);
        assert_eq!(seen(&files.open()), before);
        assert_eq!(seen(&files.open()), before);
    }

    #[test]
    fn a_projects_name_names_nothing_else() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, Some("checkout"));
        let other = chat(&mut ledger, Some("notes"));
        ledger
            .create_task("form", &[member("api", "form")])
            .unwrap();
        let mut refused = |name: &str| {
            let refused = ledger.create_project(name, Supervisor::Chat(&lead));
            refused.unwrap_err().to_string()
        };
        for (name, why) in [
            ("  ", "cannot be empty"),
            ("a/b", "cannot hold '/', ':'"),
            ("home:a", "cannot hold '/', ':'"),
            ("a\nb", "control characters"),
            ("p-12345678", "reads as an id"),
            (&*other, "reads as an id"),
            ("form", "is a task's name"),
            ("notes", "is named 'notes' already"),
        ] {
            let refused = refused(name);
            assert!(refused.contains(why), "{name}: {refused}");
        }
        // The one that supervises it may have the same name, no other chat.
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        for name in ["checkout", " checkout"] {
            let refused = ledger.rename_chat(&other, Some(name)).unwrap_err();
            assert!(refused.to_string().contains("already"), "{refused}");
        }
        let hand_over = [ProjectChange::Supervisor(other.clone())];
        let refused = ledger.change_project(&project.id, &hand_over).unwrap_err();
        assert!(refused.to_string().contains("is named 'checkout' already"));
        ledger.rename_chat(&lead, None).unwrap();
        let refused = ledger.rename_chat(&other, Some("checkout")).unwrap_err();
        assert!(refused.to_string().contains("names a project"));
        let refused = ledger.create_chat(Path::new("/src/api"), "claude", Some("checkout"), None);
        assert!(refused.is_err());

        // As a recipient, a project's name or id is its supervisor, unless a
        // task has that name; `resolve_chat` takes neither.
        let named = |ledger: &Ledger, name: &str| ledger.resolve_recipient(None, name).unwrap();
        assert_eq!(named(&ledger, "checkout").id(), lead);
        assert_eq!(named(&ledger, &project.id).id(), lead);
        assert!(ledger.resolve_chat("checkout").is_err());
        let error = ledger.resolve("checkout").unwrap_err().to_string();
        assert_eq!(error, "'checkout' is a project, not a task member");
        let made = ledger.create_task("checkout", &[member("web", "checkout")]);
        let made = made.unwrap().members[0].id.clone();
        assert_eq!(named(&ledger, "checkout").id(), made);
        assert_eq!(named(&ledger, &project.id).id(), lead);
        // A chat supervises one project at most.
        let twice = ledger.create_project("more", Supervisor::Chat(&lead));
        let twice = twice.unwrap_err().to_string();
        assert!(twice.contains("supervises project 'checkout' already"));
        // Handed over, the project keeps its name, though a task has it too.
        assert!(ledger.change_project(&project.id, &hand_over).unwrap());
        assert_eq!(ledger.project(&project.id).unwrap().name, "checkout");
        let form = [ProjectChange::Name("form".into())];
        let refused = ledger.change_project(&project.id, &form).unwrap_err();
        assert!(refused.to_string().contains("is a task's name"));
    }

    #[test]
    fn what_names_no_project_that_is_there_is_in_none() {
        let files = Files::new();
        let mut ledger = files.open();
        let lead = chat(&mut ledger, None);
        ledger
            .create_task("form", &[member("api", "form")])
            .unwrap();
        let project = ledger
            .create_project("checkout", Supervisor::Chat(&lead))
            .unwrap();
        ledger
            .place_in_project(Some(&project.id), &[task("form")])
            .unwrap();
        drop(ledger);
        // Its line was lost.
        let text = fs::read_to_string(&files.path).unwrap();
        let rest = text.lines().filter(|l| !l.contains("project_created"));
        fs::write(&files.path, rest.collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let ledger = files.open();
        assert_eq!(ledger.projects(), []);
        assert_eq!(ledger.task("form").unwrap().project, None);
        assert_eq!(ledger.chat(&lead).unwrap().project, None);
    }
}
