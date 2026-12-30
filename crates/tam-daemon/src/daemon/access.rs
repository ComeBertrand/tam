//! What an agent may reach outside the directory it runs in, as its task and
//! its project (#116) are now: given to it when it starts
//! (`provider::TaskAccess`), and followed while it runs. A member joins its
//! task, its task or chat is put in a project: Claude would ask its user for
//! files tam lets it reach. So tam answers such a request itself
//! (`answer::granted`), with all it gives for the rest of the session. The
//! agent never waits, and nobody is told that it does. A request a rule of the
//! user's raises is theirs, but the first one in a directory the session does
//! not reach: Claude does not say which rules a file there falls under.

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tam_proto::ProjectInfo;
use tam_worktree::git;
use tokio::sync::Mutex;
use tracing::warn;

use super::{run_git, DaemonState};
use crate::ledger::Entry;
use crate::provider::{self, TaskAccess};
use crate::{answer, brief, project};

impl DaemonState {
    /// What the agent of `id` (a member or a chat) may reach: a member, its
    /// task's directory and the other members' worktrees; in a project, its
    /// file; the one that supervises it, all that is in the project. The
    /// directories tam makes are there after this, or left out when they
    /// cannot be made: the agent does without. Without the rules of its
    /// project, which it has from its start ([`rules`]).
    pub(super) fn access(&self, id: &str) -> TaskAccess {
        let mut access = TaskAccess::default();
        if let Some((task, _)) = self.ledger.member(id) {
            match self.ensure_brief(&task) {
                Ok(brief) => access = brief::access(&brief, &task, id),
                Err(e) => warn!(task = %task.name, "cannot make the task's directory: {e:#}"),
            }
        }
        let Some(project) = self.ledger.project_of(id) else {
            return access;
        };
        let dir = project.file.parent().unwrap_or(Path::new("/"));
        let dir = dir.to_path_buf();
        let supervises = project.supervisor == id;
        if let Err(e) = project::ensure(&project) {
            warn!(project = %project.id, "cannot make the project's directory: {e:#}");
        } else if self.ledger.is_chat(id) {
            // Never read only: a rule holds for all of a session, and this chat
            // may come to supervise the project in it, whose file it writes.
            access.writable.extend(supervises.then(|| dir.clone()));
            access.dirs.push(dir);
        } else {
            access.read_only.push(dir);
        }
        if supervises {
            self.supervised_access(&project, &mut access);
        }
        access
    }

    /// What the agent that supervises `project` reaches of what is in it: the
    /// tasks' directories (briefs) and worktrees, and the main checkouts of
    /// the other chats, but for its own.
    fn supervised_access(&self, project: &ProjectInfo, access: &mut TaskAccess) {
        let own = self.ledger.chat(&project.supervisor).map(|chat| chat.dir);
        for entry in self.ledger.project_entries(&project.id) {
            match entry {
                Entry::Task(name) => {
                    let dir = brief::task_dir(&self.tasks_root(), &name);
                    access.dirs.extend(dir.is_dir().then_some(dir));
                    let members = self.ledger.task(&name).map(|task| task.members);
                    let dirs = members.into_iter().flatten().map(|member| member.dir);
                    access.read_only.extend(dirs.filter(|dir| dir.is_dir()));
                }
                Entry::Chat(id) => {
                    let dir = self.ledger.chat(&id).map(|chat| chat.dir);
                    let new = dir
                        .filter(|dir| Some(dir) != own.as_ref() && !access.read_only.contains(dir));
                    access.read_only.extend(new);
                }
                Entry::Project(_) => {}
            }
        }
    }
}

/// What the user lets the agent of `id` (a member or a chat) do without asking,
/// for its start: the rules of its project. An agent may have made its task, on
/// a branch it chose: those about that branch are left out for the repository's
/// default one, where what goes is the user's to say, and for one whose name
/// would allow more ([`project::rules_on`]).
pub(super) async fn rules(state: &Mutex<DaemonState>, id: &str) -> Vec<String> {
    let (rules, member) = {
        let state = state.lock().await;
        let Some(ProjectInfo {
            supervisor, rules, ..
        }) = state.ledger.project_of(id)
        else {
            return Vec::new();
        };
        match state.ledger.member(id) {
            Some((_, member)) => (rules.tasks, member),
            None if supervisor == id => return rules.supervisor,
            // Another chat has no branch of its own, nor work to push.
            None => return Vec::new(),
        }
    };
    if !project::name_branch(&rules) {
        return rules;
    }
    let dir = member.dir.clone();
    let default = run_git(move || git::default_branch(&dir)).await;
    let own = matches!(&default, Ok(default) if *default != member.branch);
    let given = project::rules_on(own.then_some(&member.branch), &rules);
    if given.len() < rules.len() {
        warn!(
            id = %id, branch = %member.branch, ?default,
            "started without its project's rules about its branch"
        );
    }
    given
}

/// What agent `id`'s permission request is answered, when it asks for nothing
/// but what tam lets it reach: the hook's output.
pub(super) async fn granted(
    state: &Arc<Mutex<DaemonState>>,
    id: &str,
    event: &str,
    payload: Option<&Value>,
) -> Option<String> {
    let payload = payload.filter(|_| event == "PermissionRequest")?;
    let access = {
        let state = state.lock().await;
        let agent = state.agents.get(id)?;
        let owner = agent.owner()?;
        provider::grants_access(agent.provider_name()).then(|| state.access(owner))?
    };
    // Outside the lock: it looks where the path leads on disk.
    let output = answer::granted(payload, &access)?;
    let tool = payload.get("tool_name").and_then(Value::as_str);
    let given = json!({ "id": id, "tool": tool });
    state.lock().await.activity.record("access.given", given);
    Some(output)
}
