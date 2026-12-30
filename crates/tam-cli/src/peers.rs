//! `tam peers`: the other members of the caller's task (of every task with
//! `--all`), what their agents are doing, how to name them to `tam msg` from
//! where it runs, the shells open in their worktrees and its own, and the
//! project the task is part of.
//!
//! The caller is the member of `$TAM_AGENT_ID` (an agent tam started, any
//! provider), else the member whose worktree holds the current directory.
//! Everything is asked of the daemon when the command runs: membership and
//! the task's brief can change while a session runs.

use anyhow::{bail, Result};
use serde_json::{json, Value};
use tam_proto::{AgentInfo, AgentState, ProjectInfo, Request, Response, ShellInfo};

use crate::client::Client;
use crate::shell::of_member;
use crate::task::{Member, Task};
use crate::when::Clock;

/// Version of the `--json` output.
const SCHEMA_VERSION: u32 = 1;

/// Longest description of what a member's agent is doing.
const DESCRIPTION_LEN: usize = 100;

/// The member `tam peers` runs for.
struct Caller {
    task: String,
    member: String,
    /// Run by the member's agent: the short names of its task's members
    /// resolve for it.
    agent: bool,
}

/// One member listed, with the name the caller gives it to `tam msg`.
struct Row<'a> {
    task: &'a Task,
    member: &'a Member,
    address: String,
}

/// `tam peers`; `from` is the caller's agent id.
pub async fn peers(all: bool, json: bool, from: Option<String>) -> Result<()> {
    let mut client = Client::connect().await?;
    let caller = caller(&mut client, from.as_deref()).await?;
    if caller.is_none() && !all {
        let inside = match from.as_deref() {
            Some(chat) => project_of_chat(&mut client, chat).await,
            None => None,
        };
        bail!(
            "not in a task: run tam peers from an agent tam started or from a task's worktree, \
             or list every task's members with --all{}",
            inside.map_or(String::new(), |project| format!(
                " (tam ps {} lists what is in this chat's project)",
                project.name
            ))
        );
    }
    let infos = client.list_tasks().await?;
    let agents = client.list_agents().await.unwrap_or_default();
    let tasks: Vec<Task> = infos
        .into_iter()
        .map(|info| Task::from_info(info, &agents))
        .collect();

    // The shells open next to them. Extra: a failure leaves the list without.
    let shells = client.list_shells().await.unwrap_or_default();
    // The caller's task first, then the others (by name) with --all.
    let own = caller.as_ref().map(|c| c.task.as_str());
    let listed = tasks
        .iter()
        .filter(|t| Some(t.name.as_str()) == own)
        .chain(tasks.iter().filter(|t| all && Some(t.name.as_str()) != own));
    let mut rows = Vec::new();
    for task in listed {
        for member in &task.members {
            if caller.as_ref().is_some_and(|c| c.member == member.info.id) {
                continue;
            }
            let address = address(&mut client, caller.as_ref(), task, member).await;
            rows.push(Row {
                task,
                member,
                address,
            });
        }
    }
    let me = caller.as_ref().and_then(|c| {
        let task = tasks.iter().find(|t| t.name == c.task)?;
        Some((c, task, task.member(&c.member)?))
    });
    // The caller's task's brief, as the daemon has it now.
    let brief = match &caller {
        Some(caller) => client.get_brief(&caller.member).await.ok(),
        None => None,
    };
    let project = match me.and_then(|(_, task, _)| task.project.as_deref()) {
        Some(id) => client.find_project(id).await.ok(),
        None => None,
    };

    if json {
        let out = json!({
            "schema_version": SCHEMA_VERSION,
            "self": me.map(|(_, task, member)| member_json(task, member, &shells, None)),
            "peers": rows
                .iter()
                .map(|r| member_json(r.task, r.member, &shells, Some(&r.address)))
                .collect::<Vec<_>>(),
            "brief": brief
                .as_ref()
                .map(|(task, brief)| crate::brief::BriefView::new(task, brief)),
            "project": project.as_ref().map(|p| json!({
                "id": p.id,
                "name": p.name,
                "supervisor": p.supervisor,
                "file": p.file,
            })),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if let Some((caller, task, member)) = me {
        let who = if caller.agent {
            "You are"
        } else {
            "This worktree is"
        };
        println!(
            "{who} {} ({}) in task {}.",
            member.info.name,
            member.id(),
            task.name
        );
        if let Some(line) = started_by(&mut client, caller, member, &tasks).await {
            println!("{line}");
        }
    }
    if let Some(project) = &project {
        for line in in_project(project) {
            println!("{line}");
        }
    }
    if let Some((task, brief)) = &brief {
        for line in crate::brief::lines(task, brief) {
            println!("{line}");
        }
    }
    let own: Vec<&ShellInfo> = me.map_or_else(Vec::new, |(_, _, m)| of_member(&shells, m.id()));
    if !own.is_empty() {
        println!("Shells in this worktree (tam output ID prints what one shows):");
        for shell in own {
            println!("  {}", crate::shell::listed(shell));
        }
    }
    if rows.is_empty() {
        match me {
            Some((_, task, _)) if !all => println!(
                "No other members in task {}. tam peers --all lists the members of every task.",
                task.name
            ),
            _ => println!("No other members."),
        }
        return Ok(());
    }
    for line in table(&rows, &shells) {
        println!("{line}");
    }
    println!("To message one: tam msg NAME \"<text>\"");
    Ok(())
}

/// The member the command runs for: the member of the agent id, else of
/// the current directory.
async fn caller(client: &mut Client, agent: Option<&str>) -> Result<Option<Caller>> {
    if let Some(id) = agent.filter(|id| !id.is_empty()) {
        // A member's agent runs under the member id.
        let request = Request::ResolveMember {
            target: Some(id.to_string()),
            dir: None,
            from: None,
        };
        if let Response::Member { task, member, .. } = client.send(request).await? {
            return Ok(Some(Caller {
                task: task.name,
                member: member.id,
                agent: true,
            }));
        }
    }
    let cwd = std::fs::canonicalize(".")?;
    let request = Request::ResolveMember {
        target: None,
        dir: Some(cwd),
        from: None,
    };
    Ok(match client.send(request).await? {
        Response::Member { task, member, .. } => Some(Caller {
            task: task.name,
            member: member.id,
            agent: false,
        }),
        _ => None,
    })
}

/// Who started the caller's member, and how to reach them; `None` when the
/// user did, or they are gone.
async fn started_by(
    client: &mut Client,
    caller: &Caller,
    member: &Member,
    tasks: &[Task],
) -> Option<String> {
    let by = member.info.by.as_deref()?;
    let starter = tasks.iter().find_map(|t| Some((t, t.member(by)?)));
    let (who, address) = match starter {
        Some((task, starter)) => {
            let address = address(client, Some(caller), task, starter).await;
            (format!("{address} ({by})"), address)
        }
        None => {
            let chats = client.list_chats().await.ok()?;
            let chat = chats.into_iter().find(|c| c.id == by)?;
            (crate::chat::describe(&chat), chat.id)
        }
    };
    Some(format!(
        "Started by {who}: tam msg {address} \"<text>\" reaches its agent."
    ))
}

fn in_project(project: &ProjectInfo) -> [String; 2] {
    let ProjectInfo {
        name, supervisor, ..
    } = project;
    [
        format!(
            "In project {name}, which chat {supervisor} supervises: tam msg {supervisor} \
             \"<text>\" reaches its agent."
        ),
        format!(
            "The project's goal, plan and decisions: {}",
            project.file.display()
        ),
    ]
}

async fn project_of_chat(client: &mut Client, chat: &str) -> Option<ProjectInfo> {
    let chats = client.list_chats().await.ok()?;
    let project = chats.into_iter().find(|c| c.id == chat)?.project?;
    client.find_project(&project).await.ok()
}

/// How the caller names `member` to `tam msg`: an agent of the same task
/// by its short name, when that resolves to it (a task may have the same
/// name); anyone else by its label.
async fn address(
    client: &mut Client,
    caller: Option<&Caller>,
    task: &Task,
    member: &Member,
) -> String {
    let label = task.member_label(member);
    let Some(caller) = caller.filter(|c| c.agent && c.task == task.name) else {
        return label;
    };
    let request = Request::ResolveMember {
        target: Some(member.info.name.clone()),
        dir: None,
        from: Some(caller.member.clone()),
    };
    match client.send(request).await {
        Ok(Response::Member { member: found, .. }) if found.id == member.info.id => {
            member.info.name.clone()
        }
        _ => label,
    }
}

/// A member in `--json` output; `address` for a peer.
fn member_json(task: &Task, member: &Member, shells: &[ShellInfo], address: Option<&str>) -> Value {
    let agent = member.agent_info.as_ref();
    let shells: Vec<Value> = of_member(shells, member.id())
        .into_iter()
        .map(|s| json!({ "id": s.id, "name": s.label(), "command": s.command, "cwd": s.cwd }))
        .collect();
    let mut out = json!({
        "task": task.name,
        "id": member.info.id,
        "name": member.info.name,
        "label": task.member_label(member),
        "repo": member.info.repo,
        "branch": member.info.branch,
        "dir": member.info.dir,
        "status": task.member_status(member).to_string(),
        "agent": agent.map(|a| &a.provider),
        "description": agent.and_then(description),
        "health": member.info.health,
        "by": member.info.by,
        "shells": shells,
    });
    if let Some(address) = address {
        out["address"] = address.into();
    }
    out
}

/// One line on what a member's agent is doing or did last: what it waits
/// on, why its turn failed, what it is not done with in the background,
/// else the start of its last response.
fn description(agent: &AgentInfo) -> Option<String> {
    let detail = &agent.detail;
    let text = if let Some(pending) = &detail.pending {
        match (agent.state, &pending.tool) {
            (AgentState::Question, _) => format!("asks: {}", pending.summary),
            (_, Some(tool)) => format!("waits for permission: {tool}: {}", pending.summary),
            (_, None) => format!("waits: {}", pending.summary),
        }
    } else if let Some(error) = &detail.error {
        match &error.message {
            Some(message) => format!("failed: {}: {message}", error.kind),
            None => format!("failed: {}", error.kind),
        }
    } else if agent.is_busy() {
        crate::background::line(detail.background.as_ref(), Clock::system())?
    } else {
        format!("last response: {}", detail.last_message.as_deref()?)
    };
    Some(one_line(&text, DESCRIPTION_LEN))
}

/// `text` on one line, cut to `max` characters.
fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// The rows as aligned columns under a header, each followed (indented) by
/// its description when there is one, and the shells in its worktree.
fn table(rows: &[Row], shells: &[ShellInfo]) -> Vec<String> {
    let header = [
        "NAME", "ID", "STATUS", "AGENT", "REPO", "BRANCH", "WORKTREE",
    ];
    let cells: Vec<[String; 7]> = rows
        .iter()
        .map(|r| {
            let m = &r.member.info;
            [
                r.address.clone(),
                m.id.clone(),
                r.task.member_status(r.member).to_string(),
                r.member
                    .agent_info
                    .as_ref()
                    .map_or("-".into(), |a| a.provider.clone()),
                m.repo.clone(),
                m.branch.clone(),
                m.dir.display().to_string(),
            ]
        })
        .collect();
    let mut widths = header.map(|h| h.chars().count());
    for row in &cells {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: &[&str]| {
        let mut out = String::new();
        for (i, (cell, width)) in cells.iter().zip(widths).enumerate() {
            if i + 1 == cells.len() {
                out.push_str(cell);
            } else {
                let pad = width - cell.chars().count();
                out.push_str(&format!("{cell}{}  ", " ".repeat(pad)));
            }
        }
        out
    };
    let mut out = vec![line(&header)];
    for (row, cells) in rows.iter().zip(&cells) {
        out.push(line(&cells.each_ref().map(String::as_str)));
        if let Some(description) = row.member.agent_info.as_ref().and_then(description) {
            out.push(format!("{}  {description}", " ".repeat(widths[0])));
        }
        for shell in of_member(shells, row.member.id()) {
            let shell = crate::shell::listed(shell);
            out.push(format!("{}  {shell}", " ".repeat(widths[0])));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tam_proto::{AgentDetail, AgentError, MemberInfo, Pending, TaskInfo};

    fn agent(state: AgentState, detail: AgentDetail) -> AgentInfo {
        AgentInfo {
            id: "m-2".into(),
            provider: "claude".into(),
            dir: PathBuf::from("/w/web--feat"),
            state,
            pid: None,
            uptime_secs: 0,
            viewers: 0,
            context_percent: None,
            task: None,
            detail: Box::new(detail),
            state_since: None,
        }
    }

    #[test]
    fn descriptions_say_what_the_agent_waits_on_or_said() {
        let pending = |tool: Option<&str>| AgentDetail {
            pending: Some(Pending {
                tool: tool.map(str::to_string),
                summary: "cargo test".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            description(&agent(AgentState::Blocked, pending(Some("Bash")))).as_deref(),
            Some("waits for permission: Bash: cargo test")
        );
        assert_eq!(
            description(&agent(
                AgentState::Question,
                pending(Some("AskUserQuestion"))
            ))
            .as_deref(),
            Some("asks: cargo test")
        );
        let failed = AgentDetail {
            error: Some(AgentError {
                kind: "rate_limit".into(),
                message: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            description(&agent(AgentState::Error, failed)).as_deref(),
            Some("failed: rate_limit")
        );
        let said = AgentDetail {
            last_message: Some(format!("Done.\n\n{}", "x".repeat(200))),
            ..Default::default()
        };
        let said = description(&agent(AgentState::Ready, said)).unwrap();
        assert!(said.starts_with("last response: Done. xxx"), "{said}");
        assert_eq!(said.chars().count(), DESCRIPTION_LEN + 1);
        assert_eq!(
            description(&agent(AgentState::Working, AgentDetail::default())),
            None
        );
    }

    #[test]
    fn rows_are_aligned_with_descriptions_below() {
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
        let detail = AgentDetail {
            last_message: Some("Agreed: POST /items".into()),
            ..Default::default()
        };
        let task = Task::from_info(
            TaskInfo {
                name: "feat".into(),
                members: vec![member("m-1", "api"), member("m-2", "frontend")],
                created_at: 0,
                run_count: 1,
                last_activity: None,
                snooze: None,
                project: None,
            },
            &[agent(AgentState::Ready, detail)],
        );
        let rows: Vec<Row> = task
            .members
            .iter()
            .map(|m| Row {
                task: &task,
                member: m,
                address: m.info.name.clone(),
            })
            .collect();
        let shell = ShellInfo {
            id: "sh-0000abcd".into(),
            member: Some("m-2".into()),
            name: None,
            dir: "/w/frontend".into(),
            repo: Some("frontend".into()),
            number: 1,
            pid: 7,
            opened_at: 0,
            viewers: 0,
            command: Some("npm test".into()),
            cwd: None,
            last_output_at: 0,
            project: None,
        };
        assert_eq!(
            table(&rows, &[shell]),
            [
                "NAME      ID   STATUS  AGENT   REPO      BRANCH  WORKTREE",
                "api       m-1  idle    -       api       feat    /w/api",
                "frontend  m-2  ready   claude  frontend  feat    /w/frontend",
                "          last response: Agreed: POST /items",
                "          Shell #1 (sh-0000abcd) · npm test",
            ]
        );
    }
}
