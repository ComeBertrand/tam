//! `tam snooze` and `tam wake` (#114): a task, a chat or a project out of the
//! list for a time. What ends a snooze before its time is the daemon's (a new
//! question, a failure, a prompt the user types…); when it ends is typed as
//! `when.rs` takes it.

use anyhow::Result;

use crate::cli::{Cli, Commands};
use crate::client::{Client, Listed, Target};
use crate::schema;
use crate::script::{self, ErrorKind};
use crate::when::{self, Clock};

/// Refuse a WHEN that names no time to come as clap refuses an argument: a
/// usage error (exit status 2). clap cannot check it itself: it takes WHEN
/// word by word, and only all the words say a time.
pub fn check(cli: Cli) -> Result<Cli, clap::Error> {
    if let Some(Commands::Snooze { when, .. }) = &cli.command {
        if let Err(message) = when::parse(&when.join(" "), Clock::system()) {
            let kind = clap::error::ErrorKind::ValueValidation;
            return Err(script::usage_error("snooze", kind, message));
        }
    }
    Ok(cli)
}

pub async fn snooze(name: &str, when: &[String], json: bool) -> Result<()> {
    let clock = Clock::system();
    let until = when::parse(&when.join(" "), clock).map_err(anyhow::Error::msg)?;
    let mut client = Client::connect().await?;
    let target = find(&mut client, name).await?;
    let snoozed = client.snooze(&target, until).await?;
    if json {
        return print_json(&snoozed);
    }
    let name = describe(&snoozed);
    match snoozed.snooze().and_then(|s| s.until) {
        Some(at) => println!("Snoozed {name} until {}.", when::show(at, clock)),
        None => {
            let named = match &snoozed {
                Listed::Project(project) => &project.name,
                _ => &target,
            };
            println!("Snoozed {name} until something new happens (tam wake {named}).")
        }
    }
    Ok(())
}

/// `tam wake NAME`: bring it back to the list.
pub async fn wake(name: &str, json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    let target = find(&mut client, name).await?;
    let woken = client.wake(&target).await?;
    if json {
        return print_json(&woken);
    }
    println!("Woke {}.", describe(&woken));
    Ok(())
}

/// The task, project or chat `name` names, as the daemon takes it: a task's
/// name, or the id of the others. A snooze is for a whole task: a member's
/// name is taken when it is alone in it.
async fn find(client: &mut Client, name: &str) -> Result<String> {
    if client.get_task(name).await.is_ok() {
        return Ok(name.into());
    }
    // `resolve_target` would take a project's name for the chat supervising it.
    if let Ok(project) = client.find_project(name).await {
        return Ok(project.id);
    }
    match client.resolve_target(name).await? {
        Target::Member(task, _) if task.members.len() == 1 => Ok(task.name),
        Target::Member(task, member) => Err(script::error(
            ErrorKind::NotFound,
            format!(
                "'{}' is one member of task '{}': a snooze is for the whole task",
                task.member_label(&member),
                task.name
            ),
        )),
        Target::Chat(chat, _) => Ok(chat.id),
        Target::Shell(shell) => Err(crate::shell::misnamed(
            &shell,
            "a task, a chat or a project",
        )),
    }
}

fn describe(entry: &Listed) -> String {
    match entry {
        Listed::Task(task) => format!("task '{}'", task.name),
        Listed::Chat(chat) => format!("chat {}", crate::chat::describe(chat)),
        Listed::Project(project) => format!("project '{}'", project.name),
    }
}

fn print_json(entry: &Listed) -> Result<()> {
    let doc = schema::SnoozeDoc::new(entry);
    println!("{}", serde_json::to_string_pretty(&doc)?);
    Ok(())
}
