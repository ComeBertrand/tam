//! Shells from the command line (#83): `tam shell` opens one, `tam attach`
//! and `tam stop` take a shell's id, `tam ps` lists them, and the commands
//! that act on agents or tasks say when a name is a shell's. The dashboard
//! shares the wording (where a shell runs, what a drop closes).
//!
//! A shell has no name a command takes but its id (`sh-…`): every hint tam
//! prints names it by its id. The name a user gives it (`tam rename`, `N`
//! in the dashboard) is a label only.

use std::path::{Path, PathBuf};

use anyhow::Result;
use tam_proto::{ShellInfo, ShellPlace};

use crate::client::{Client, Target};
use crate::schema;
use crate::script::{self, ErrorKind};

/// Where a shell runs, as the user knows it: its member's label (the task's
/// name, or `<task>/<member>`), else its repository, else its directory.
pub fn place(shell: &ShellInfo, member_label: Option<String>) -> String {
    member_label.unwrap_or_else(|| where_(shell))
}

/// Where a shell not in a worktree runs: its repository, else its
/// directory (`~`).
pub fn where_(shell: &ShellInfo) -> String {
    match &shell.repo {
        Some(repo) => repo.clone(),
        None => crate::shorten_home(&shell.dir.display().to_string()),
    }
}

/// What a shell is doing, shown next to its label: what runs in it
/// (`cargo test`), else where it went (its current directory, when not
/// where it opened); `None` at its prompt where it opened.
pub fn doing(shell: &ShellInfo) -> Option<String> {
    if let Some(command) = &shell.command {
        return Some(command.clone());
    }
    let cwd = shell.cwd.as_ref().filter(|cwd| **cwd != shell.dir)?;
    Some(crate::shorten_home(&cwd.display().to_string()))
}

/// How a shell is listed below where it runs: `Shell #3 (sh-…) · cargo
/// test`, with its id, which is how to name it.
pub fn listed(shell: &ShellInfo) -> String {
    let doing = doing(shell).map_or_else(String::new, |d| format!(" · {d}"));
    format!("{} ({}){doing}", shell.label(), shell.id)
}

/// `Shell #3 of fix-api` (`logs of fix-api`, named).
pub fn named(shell: &ShellInfo, place: &str) -> String {
    format!("{} of {place}", shell.label())
}

/// `1 shell`, `3 shells`.
pub fn count(n: usize) -> String {
    match n {
        1 => "1 shell".into(),
        n => format!("{n} shells"),
    }
}

/// What a drop closes of a task's (or a member's) `n` shells, when it has
/// any: `Its shell closes with it`, `Its 3 shells close with it`.
pub fn closes_with_it(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("Its shell closes with it".into()),
        n => Some(format!("Its {n} shells close with it")),
    }
}

/// Those of `shells` that run in the worktree of member `id`, by number.
pub fn of_member<'a>(shells: &'a [ShellInfo], id: &str) -> Vec<&'a ShellInfo> {
    let mut of: Vec<&ShellInfo> = shells
        .iter()
        .filter(|s| s.member.as_deref() == Some(id))
        .collect();
    of.sort_by_key(|s| s.number);
    of
}

/// How many of `shells` run in the worktrees of `members` (member ids).
pub fn of_members(shells: &[ShellInfo], members: &[String]) -> usize {
    shells
        .iter()
        .filter(|s| s.member.as_ref().is_some_and(|m| members.contains(m)))
        .count()
}

/// The error for a shell's id given to a command that does not take one
/// (`not`: what the command takes, e.g. `a task`). "Not found" (exit 3),
/// as a chat named where a task is needed.
pub fn misnamed(shell: &ShellInfo, not: &str) -> anyhow::Error {
    let id = &shell.id;
    script::error(
        ErrorKind::NotFound,
        format!(
            "'{id}' is a shell ({}), not {not}: tam attach {id} types into it, tam stop {id} \
             closes it",
            shell.label()
        ),
    )
}

/// `Shell #3 of fix-api`, its member's label asked of the daemon.
pub async fn describe(client: &mut Client, shell: &ShellInfo) -> String {
    let label = member_of(client, shell).await.map(|(_, label)| label);
    named(shell, &place(shell, label))
}

/// The task and label of the member whose worktree `shell` runs in.
async fn member_of(client: &mut Client, shell: &ShellInfo) -> Option<(String, String)> {
    let member = shell.member.as_ref()?;
    let (task, member, _) = client.resolve_member(Some(member), None).await.ok()?;
    let label = task.member_label(&member);
    Some((task.name, label))
}

/// `tam rename SHELL [NAME]`: name a shell, or with no name take its name
/// away (it is `Shell #3` again). A label only: no command takes it.
pub async fn rename(
    client: &mut Client,
    target: &str,
    name: Option<&str>,
    json: bool,
) -> Result<()> {
    let shell = match client.resolve_target(target).await? {
        Target::Shell(shell) => shell,
        // A shell's id is never a member's or a chat's.
        _ => unreachable!("'{target}' has the shape of a shell's id"),
    };
    let renamed = client.rename_shell(&shell.id, name).await?;
    if json {
        let task = member_of(client, &renamed).await.map(|(task, _)| task);
        return print_json(&schema::ShellDoc::new(&renamed, task));
    }
    match &renamed.name {
        Some(name) => println!("Shell {} is named '{name}'.", renamed.id),
        None => println!(
            "Shell {} has no name: it is {}.",
            renamed.id,
            renamed.label()
        ),
    }
    Ok(())
}

/// What `tam shell` was asked for.
pub struct NewShell {
    pub target: Option<String>,
    pub repo: Option<String>,
    pub project: Option<String>,
    pub detach: bool,
    pub json: bool,
}

/// `tam shell`: open a shell on a task member's worktree or a main
/// checkout, in our environment and through `[spawn] wrapper` (as the
/// dashboard does: `Client::open_shell`), then attach; or say what opened.
pub async fn open(new: NewShell) -> Result<()> {
    let mut client = Client::connect().await?;
    let asked = crate::project::asked(&mut client, new.project.as_deref()).await?;
    let Place {
        on,
        member,
        project,
    } = match (&new.target, &new.repo) {
        (_, Some(repo)) => Place::checkout(crate::repos::named(repo)?),
        (Some(target), None) => named_place(&mut client, target).await?,
        (None, None) => place_here(&mut client).await?,
    };
    if let (Some(asked), Some((task, _))) = (&asked, &member) {
        return Err(script::error(
            ErrorKind::Failed,
            format!(
                "a shell in the worktree of task '{task}' is where that task is: put the task in \
                 project '{}' (tam project add)",
                asked.name
            ),
        ));
    }
    let project = asked.map(|p| p.id).or(project);
    let shell = client.open_shell(on, project.as_deref()).await?;
    let (task, label) = member.unzip();
    let what = named(&shell, &place(&shell, label));

    if script::attaching(new.detach || new.json) {
        let client = Client::connect().await?;
        return client
            .attach(&shell.id, &format!("{what} ({})", shell.id))
            .await;
    }
    if new.json {
        return print_json(&schema::ShellDoc::new(&shell, task));
    }
    // The id alone on stdout: a script takes it from there.
    eprintln!(
        "Opened {what} in {}. Attach with: tam attach {}",
        crate::shorten_home(&shell.dir.display().to_string()),
        shell.id
    );
    println!("{}", shell.id);
    Ok(())
}

struct Place {
    on: ShellPlace,
    /// On a member: its task's name, and the member's label.
    member: Option<(String, String)>,
    /// On a chat's checkout: the project the chat is part of.
    project: Option<String>,
}

impl Place {
    /// By id: the name may mean another member once resolved again.
    fn member(task: tam_proto::TaskInfo, member: tam_proto::MemberInfo) -> Self {
        let label = task.member_label(&member);
        Self {
            on: ShellPlace::Member(member.id),
            member: Some((task.name, label)),
            project: None,
        }
    }

    fn checkout(dir: PathBuf) -> Self {
        Self {
            on: ShellPlace::Checkout(dir),
            member: None,
            project: None,
        }
    }
}

/// Where `tam shell TARGET` opens: a task member's worktree (TARGET as
/// `tam run` takes it), or a chat's main checkout, in the chat's project.
async fn named_place(client: &mut Client, target: &str) -> Result<Place> {
    match client.resolve_target(target).await? {
        Target::Member(task, member) => Ok(Place::member(task, member)),
        Target::Chat(chat, _) => Ok(Place {
            project: chat.project,
            ..Place::checkout(chat.dir)
        }),
        Target::Shell(shell) => Err(misnamed(&shell, "a task member or a chat")),
    }
}

/// Where `tam shell` opens with neither TARGET nor `-r`: the member whose
/// worktree holds the current directory, else the main checkout holding
/// it. A linked worktree no task has is refused: the shell would open
/// somewhere else than where it was asked for.
async fn place_here(client: &mut Client) -> Result<Place> {
    let cwd = std::fs::canonicalize(".")?;
    match client.resolve_member(None, Some(&cwd)).await {
        Ok((task, member, _)) => return Ok(Place::member(task, member)),
        Err(e) if script::kind_of(&e) == ErrorKind::Daemon => return Err(e),
        Err(_) => {}
    }
    Ok(Place::checkout(checkout_here(&cwd)?))
}

/// The main checkout holding `cwd`, when `cwd` is in one (not in a linked
/// worktree).
fn checkout_here(cwd: &Path) -> Result<PathBuf> {
    let none = || {
        script::error(
            ErrorKind::NotFound,
            "no task or repository in the current directory: run this from a task's worktree \
             or a repository, or name one (tam shell TASK, tam shell -r REPO)",
        )
    };
    let root = crate::repos::main_checkout(cwd).map_err(|_| none())?;
    let top = tam_worktree::git::toplevel(cwd)
        .and_then(|top| Ok(top.canonicalize()?))
        .map_err(|_| none())?;
    if top != root {
        return Err(script::error(
            ErrorKind::NotFound,
            format!(
                "no task has the worktree {}: tam adopt makes it a task's, tam shell -r . \
                 opens a shell on its repository's main checkout",
                crate::shorten_home(&top.display().to_string())
            ),
        ));
    }
    Ok(root)
}

/// `tam output [SHELL]` (#122): the last `lines` lines (`None`: all) of what
/// a shell shows, for its user and for the agents that work where it runs.
pub async fn output(target: Option<&str>, lines: Option<usize>, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let shell = match target {
        Some(target) => match client.resolve_target(target).await? {
            Target::Shell(shell) => shell,
            Target::Member(task, member) => {
                return Err(not_a_shell(
                    target,
                    "a task member",
                    &task.member_label(&member),
                ))
            }
            Target::Chat(chat, _) => return Err(not_a_shell(target, "a chat", &chat.id)),
        },
        None => {
            let mut here = shells_here(&mut client).await?;
            let count = here.len();
            // The latest; of several at once, the last one opened.
            let latest = here
                .iter()
                .enumerate()
                .max_by_key(|(i, s)| (s.last_output_at, *i))
                .map_or(0, |(i, _)| i);
            let shell = here.swap_remove(latest);
            if count > 1 {
                eprintln!(
                    "{} ({}), the latest of the {} open here:",
                    describe(&mut client, &shell).await,
                    shell.id,
                    self::count(count)
                );
            }
            shell
        }
    };
    let text = client.shell_text(&shell.id).await?;
    let (shown, kept) = last_lines(&text, lines);
    crate::activity::note("lines", shown.len());
    crate::activity::note(
        "len",
        shown.iter().map(|l| l.chars().count() + 1).sum::<usize>(),
    );
    if json {
        let task = member_of(&mut client, &shell).await.map(|(task, _)| task);
        return print_json(&schema::OutputDoc::new(&shell, task, &shown, kept));
    }
    if shown.len() < kept {
        eprintln!(
            "The last {} of {kept} lines (--all prints them all):",
            shown.len()
        );
    }
    for line in shown {
        println!("{line}");
    }
    Ok(())
}

fn not_a_shell(target: &str, what: &str, name: &str) -> anyhow::Error {
    script::error(
        ErrorKind::NotFound,
        format!(
            "'{target}' is {what}, not a shell: tam output takes a shell's id (tam ps lists \
             them); tam result {name} prints its agent's last response"
        ),
    )
}

/// The last `max` lines of `text` (`None`: all) and how many it has, the
/// blank ones at its end left out.
fn last_lines(text: &str, max: Option<usize>) -> (Vec<&str>, usize) {
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let kept = lines.len();
    let cut = max.map_or(0, |max| kept.saturating_sub(max));
    (lines.split_off(cut), kept)
}

/// The shells `tam output` is about when none is named, in opening order:
/// where the calling agent works, else where the current directory is, a
/// task member's worktree or a main checkout. Never empty.
async fn shells_here(client: &mut Client) -> Result<Vec<ShellInfo>> {
    let (shells, place) = match shells_where_we_are(client).await? {
        Some(found) => found,
        None => {
            return Err(script::error(
                ErrorKind::NotFound,
                "no task or repository in the current directory: name a shell by its id \
                 (tam ps lists them)",
            ))
        }
    };
    if shells.is_empty() {
        return Err(script::error(
            ErrorKind::NotFound,
            format!("no shell is open {place} (tam ps lists those open elsewhere)"),
        ));
    }
    Ok(shells)
}

/// [`shells_here`], and where that is; `None` in no task nor repository.
async fn shells_where_we_are(client: &mut Client) -> Result<Option<(Vec<ShellInfo>, String)>> {
    let shells = client.list_shells().await?;
    let cwd = std::fs::canonicalize(".")?;
    let caller = match crate::client::caller() {
        Some(agent) => client.resolve_target(&agent).await.ok(),
        None => None,
    };
    let (member, checkout) = match caller {
        Some(Target::Member(task, member)) => (Some((task, member)), None),
        Some(Target::Chat(chat, _)) => (None, Some(chat.dir)),
        Some(Target::Shell(_)) | None => match client.resolve_member(None, Some(&cwd)).await {
            Ok((task, member, _)) => (Some((task, member)), None),
            Err(e) if script::kind_of(&e) == ErrorKind::Daemon => return Err(e),
            Err(_) => (None, checkout_here(&cwd).ok()),
        },
    };
    if let Some((task, member)) = member {
        let place = format!("in the worktree of '{}'", task.member_label(&member));
        let shells = of_member(&shells, &member.id);
        return Ok(Some((shells.into_iter().cloned().collect(), place)));
    }
    let Some(root) = checkout else {
        return Ok(None);
    };
    // A shell opened in a subdirectory counts, one in another repository inside
    // the checkout does not: git tells them apart.
    let on_checkout = |shell: &&ShellInfo| {
        shell.member.is_none()
            && shell.repo.is_some()
            && crate::repos::main_checkout(&shell.dir).is_ok_and(|r| r == root)
    };
    let place = format!(
        "on the main checkout {}",
        crate::shorten_home(&root.display().to_string())
    );
    Ok(Some((
        shells.iter().filter(on_checkout).cloned().collect(),
        place,
    )))
}

/// `tam stop SHELL`: close it (hung up, and waited for). Nothing on disk
/// changes.
pub async fn close(client: &mut Client, shell: &ShellInfo) -> Result<()> {
    let what = describe(client, shell).await;
    let closed = client.close_shell(&shell.id).await?;
    println!("Closed {what} ({})", closed.id);
    Ok(())
}

/// `tam attach SHELL`.
pub async fn attach(client: &mut Client, shell: &ShellInfo) -> Result<()> {
    let what = describe(client, shell).await;
    let client = Client::connect().await?;
    client
        .attach(&shell.id, &format!("{what} ({})", shell.id))
        .await
}

fn print_json<T: serde::Serialize>(doc: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(doc)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::Parser;

    fn shell(member: Option<&str>, number: u32) -> ShellInfo {
        ShellInfo {
            id: format!("sh-0000000{number}"),
            member: member.map(str::to_string),
            dir: "/w/api--feat".into(),
            name: None,
            repo: Some("api".into()),
            number,
            pid: 7,
            opened_at: 10,
            viewers: 0,
            command: None,
            cwd: None,
            last_output_at: 0,
            project: None,
        }
    }

    #[test]
    fn shells_are_named_by_where_they_run() {
        let on_member = shell(Some("m-1"), 3);
        assert_eq!(
            named(&on_member, &place(&on_member, Some("feat/api".into()))),
            "Shell #3 of feat/api"
        );
        let on_checkout = shell(None, 1);
        assert_eq!(
            named(&on_checkout, &place(&on_checkout, None)),
            "Shell #1 of api"
        );
    }

    #[test]
    fn the_last_lines_without_the_blank_ones_at_the_end() {
        let text = "one\n\ntwo\nthree\n  \n\n";
        assert_eq!(last_lines(text, None), (vec!["one", "", "two", "three"], 4));
        assert_eq!(last_lines(text, Some(2)), (vec!["two", "three"], 4));
        assert_eq!(last_lines(text, Some(9)).0.len(), 4);
        assert_eq!(last_lines("\n \n", Some(9)), (vec![], 0));
    }

    #[test]
    fn a_shell_is_listed_with_its_id_and_what_it_does() {
        let mut shell = shell(None, 1);
        assert_eq!(listed(&shell), "Shell #1 (sh-00000001)");
        shell.command = Some("cargo test".into());
        assert_eq!(listed(&shell), "Shell #1 (sh-00000001) · cargo test");
    }

    #[test]
    fn what_a_drop_closes() {
        assert_eq!(count(1), "1 shell");
        assert_eq!(count(2), "2 shells");
        assert_eq!(closes_with_it(0), None);
        assert_eq!(closes_with_it(1).unwrap(), "Its shell closes with it");
        assert_eq!(closes_with_it(3).unwrap(), "Its 3 shells close with it");
        let shells = [
            shell(Some("m-1"), 1),
            shell(Some("m-1"), 2),
            shell(Some("m-2"), 1),
            shell(None, 1),
        ];
        assert_eq!(of_members(&shells, &["m-1".into()]), 2);
        assert_eq!(of_members(&shells, &["m-1".into(), "m-2".into()]), 3);
        assert_eq!(of_members(&shells, &[]), 0);
    }

    #[test]
    fn a_shells_id_where_it_does_not_belong_is_not_found() {
        let err = misnamed(&shell(None, 2), "a task");
        assert_eq!(script::kind_of(&err), ErrorKind::NotFound);
        assert_eq!(
            err.to_string(),
            "'sh-00000002' is a shell (Shell #2), not a task: tam attach sh-00000002 types \
             into it, tam stop sh-00000002 closes it"
        );
    }

    #[test]
    fn ps_lists_shells_with_their_task_every_key_present() {
        let task = tam_proto::TaskInfo {
            name: "feat".into(),
            members: vec![tam_proto::MemberInfo {
                id: "m-1".into(),
                name: "api".into(),
                repo: "api".into(),
                repo_root: None,
                branch: "feat".into(),
                dir: "/w/api--feat".into(),
                health: None,
                by: None,
            }],
            created_at: 0,
            run_count: 0,
            last_activity: None,
            snooze: None,
            project: None,
        };
        let doc = serde_json::to_value(schema::Ps::new(
            vec![(task, vec![])],
            vec![],
            vec![shell(Some("m-1"), 2), shell(None, 1)],
            &[],
            &[],
        ))
        .unwrap();
        let shells = doc["shells"].as_array().unwrap();
        // In the order given (opened).
        assert_eq!(shells[0]["id"], "sh-00000002");
        assert_eq!(shells[0]["name"], "Shell #2");
        assert_eq!(shells[0]["number"], 2);
        assert_eq!(shells[0]["task"], "feat");
        assert_eq!(shells[0]["member"], "m-1");
        assert_eq!(shells[0]["dir"], "/w/api--feat");
        assert!(shells[1]["task"].is_null() && shells[1]["member"].is_null());
        let keys = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(keys(&shells[0]), keys(&shells[1]));

        let doc = serde_json::to_value(schema::ShellDoc::new(&shell(None, 1), None)).unwrap();
        assert_eq!(doc["schema_version"], 1);
        assert_eq!(doc["shell"], "sh-00000001");
        assert!(doc["task"].is_null() && doc["member"].is_null());
        assert_eq!(doc["repo"], "api");
    }

    #[test]
    fn the_shell_command_parses() {
        let parse = |args: &[&str]| Cli::try_parse_from(["tam"].iter().chain(args));
        match parse(&["shell", "feat/api", "-d", "--json"])
            .unwrap()
            .command
        {
            Some(Commands::Shell {
                target,
                repo,
                project,
                detach,
                json,
            }) => {
                assert_eq!(target.as_deref(), Some("feat/api"));
                assert!(repo.is_none() && project.is_none() && detach && json);
            }
            _ => panic!("not a shell"),
        }
        match parse(&["shell", "-r", "api"]).unwrap().command {
            Some(Commands::Shell { target, repo, .. }) => {
                assert!(target.is_none());
                assert_eq!(repo.as_deref(), Some("api"));
            }
            _ => panic!("not a shell"),
        }
        // A target or a repository, not both.
        assert!(parse(&["shell", "feat", "-r", "api"]).is_err());
    }
}
