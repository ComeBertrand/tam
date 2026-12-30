# Shells

A **shell** is your `$SHELL`, run by the daemon in a task's worktree, on a repository's main checkout, or in any directory (your home, say): `tam shell`, or `s` in the [dashboard](dashboard.md#shells). It keeps running once you detach, and its screen shows in the dashboard's pane like an agent's.

## Commands

```
tam shell [NAME]               Open a shell in the task's worktree (default: where you are) and attach
tam shell -r REPO              ... on the repository's main checkout instead
tam shell --project NAME       ... in this project (not for a task's worktree: it is where the task is)
tam shell -d                   Don't attach: print its id (--json: print a receipt)

tam attach SHELL               Attach to the shell
tam output [SHELL]             Print the last 100 lines it shows (default: where you are)
tam output SHELL -n 20         ... the last 20 (--all: every line kept; --json)
tam rename SHELL [NAME]        Name it (no name: Shell #2 again)
tam stop SHELL                 Close it: what runs in it stops

SHELL is a shell's id (sh-…), as tam ps shows it.
```

## How a shell runs

A shell is your `$SHELL`, run by the daemon in a task's worktree or on a repository's main checkout: it keeps running once you detach (`ctrl-]`), until it exits (`exit`, `ctrl-d`) or `tam stop` closes it, and dropping its task (or its member) closes it too, as `tam drop` says. It runs in the environment you ran `tam shell` from, through `[spawn] wrapper` as an agent does (see [The dev environment](claude-code.md#the-dev-environment-spawn-wrapper)), without `TAM_AGENT_ID`: what you type there is yours, `tam msg` from it comes from you. A daemon restart closes every shell. Shells are numbered `Shell #1`, `Shell #2`… in each place (the number after the highest one open there), and named by their id on the command line. `tam rename SHELL NAME` (or `N` in the dashboard) gives one a name, shown wherever its number was (`tam ps`, the dashboard); it is a label only, never a name a command takes, and goes with the shell. Next to its name, tam shows what a shell is doing, looked at every second: the command running in it (`cargo test`; on macOS the program's name only), else the directory it `cd`'d to when that is not where it opened. A shell started through a wrapper that forks it instead of `exec`ing it shows the wrapper's directory, and the shell as the command running.

## Where a shell opens

NAME is what `tam run` takes (a task, `TASK/MEMBER`, a member id), or a chat (its main checkout); REPO what `tam chat` takes (a path, or a repository's name as `tam ls` shows it; from a worktree, its main checkout). With neither, the shell opens in the task worktree you are in, else on the main checkout you are in; in a worktree no task has, `tam shell` refuses (`tam adopt` makes it a task's, `tam shell -r .` opens one on its main checkout). The dashboard opens one in any directory: in a task's worktree (or a directory in it) it goes below that task, in a main checkout (or a directory in it) with that repository, anywhere else (your home, a worktree no task has) on its own, named after its directory. Without a terminal, or with `-d`, it opens the shell and prints its id alone on stdout (how to attach goes to stderr). `tam ps` lists the shells on main checkouts and other directories in a table of their own after the chats (NOW: what they are doing), and a task's shells below its row (below its member's, in a task with several), each with its id and what it is doing. The commands that act on agents or tasks (`run`, `msg`, `wait`, `result`, `history`, `drop`, `merge`, `close`) say when a name is a shell's id. The [dashboard](dashboard.md#shells) has them too.

## Showing a shell to an agent

When a command fails in your shell, the agent working next to it can read it: tell it to look, no need to paste. `tam output` prints the end of what a shell shows, as plain text: its last 100 lines, or as many as `-n` says, or with `--all` every line the daemon keeps (its screen and the last 1,000 lines above it).

Without an id, it is about where you are: for an agent, the worktree it works in (a [chat's](chats.md) agent, its main checkout); for you, the task's worktree or the main checkout you are in. With several shells there, it takes the one that printed something last and says which on stderr. An agent is told of `tam output` when its session starts, and `tam peers` lists the shells it can read, with their ids and what they are doing.

An agent reads the shells open in its task's worktrees, its own and its peers', a chat's agent those on its main checkout, and the one that supervises a [project](projects.md) all of the project's; the daemon refuses it the others, and never shows it another agent's terminal. This holds for agents that say who they are, as those tam starts do: it does not stop a program that runs as you and hides it. You can read any shell.
