//! `tam new --join` without NAME (#122): an agent adds a repository to its
//! own task, without knowing its name (it may have changed since the agent
//! was told it: a merge, a split).

use anyhow::Result;

use crate::cli::{Cli, Commands};
use crate::client::{self, Client};
use crate::script;

/// Refuse a missing NAME, as clap does, unless the caller is the agent of a
/// task's member: the user, their shells and the agents of chats are in no
/// task.
pub fn check(cli: Cli) -> Result<Cli, clap::Error> {
    if let Some(Commands::New {
        name: None,
        join: true,
        ..
    }) = &cli.command
    {
        let in_a_task = client::caller().is_some_and(|id| !tam_daemon::ledger::is_chat_id(&id));
        if !in_a_task {
            return Err(script::usage_error(
                "new",
                clap::error::ErrorKind::MissingRequiredArgument,
                "--join needs the NAME of the task to join (only an agent working in a task can \
                 leave it out: its own)",
            ));
        }
    }
    Ok(cli)
}

/// The name of the task to create or join: `name`, else that of the task
/// the calling agent is in now.
pub async fn task_name(client: &mut Client, name: Option<String>) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => {
            let caller = client::caller();
            let (task, ..) = client.resolve_member(caller.as_deref(), None).await?;
            Ok(task.name)
        }
    }
}
