<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo.svg">
    <img alt="TAM" src="assets/logo.svg" width="243">
  </picture>
  <br>
  <strong>Terminal Agent Multiplexer</strong>
  <br>
  Run Claude Code (or pi) agents in parallel, each in its own git worktree, from one terminal dashboard.
</p>

<p align="center">
  <a href="https://github.com/ComeBertrand/tam/actions/workflows/ci.yml"><img src="https://github.com/ComeBertrand/tam/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/tam-cli"><img src="https://img.shields.io/crates/v/tam-cli.svg" alt="crates.io"></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey.svg" alt="Platform: Linux | macOS">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#the-dashboard">Dashboard</a> ·
  <a href="#concepts">Concepts</a> ·
  <a href="#commands">Commands</a> ·
  <a href="docs/README.md">Documentation</a>
</p>

---

tam gives every piece of work you hand to an AI agent a name: a **task**. A task is a git branch, its worktree and a [Claude Code](https://github.com/anthropics/claude-code) (or [pi](https://pi.dev)) session, created, resumed and cleaned up together. A small daemon keeps the agents running while you come and go, and a dashboard shows at a glance which ones need you.

<p align="center">
  <img src="assets/dashboard.png" alt="The tam dashboard: chats, shells and tasks grouped by repository, each with its status, and the selected agent's screen in the pane beside them">
</p>

## Why tam

Running several coding agents at once usually means juggling tmux panes, creating worktrees by hand and remembering which session went with which branch. With tam:

- **One name per piece of work.** `tam new fix-auth` creates the branch, the worktree and the agent. `tam drop fix-auth` removes them, after checking that no work would be lost.
- **Agents outlive your terminal.** Detach, close the terminal, come back from anywhere: the daemon keeps every agent running.
- **Know who needs you.** Each agent's state (working, waiting for a prompt, blocked on a permission, asking a question, failed) comes live from the agent itself — Claude Code's hooks, pi's events — with optional desktop notifications.
- **Act without switching.** From the dashboard, watch any agent's screen and type into it: answer a permission, a plan or a question right there, or read back through its output.
- **Span repositories.** One task can hold a worktree and an agent in each of several repositories. The agents know about each other and message each other.
- **Script it.** Every command runs without a terminal, with `--json` output and meaningful exit statuses, so scripts and agents can drive tam too.
- **Nothing to set up.** No hooks to install, no configuration required, no daemon to manage: it starts on first use and exits when idle. (pi needs one line of config.)

## Install

tam runs on **Linux** and **macOS**. It needs:

- [git](https://git-scm.com/)
- [Claude Code](https://github.com/anthropics/claude-code), installed and logged in: `claude` on your `PATH` — or [pi](https://pi.dev) (`pi` on your `PATH`, and `[agent] program = "pi"` in the config, see [docs/pi.md](docs/pi.md))

Then install tam one of these ways:

| Method | |
|---|---|
| **Pre-built binary** | Download the archive for your platform (x86_64 or aarch64) from the [latest release](https://github.com/ComeBertrand/tam/releases/latest), extract it, and put `tam` on your `PATH`. |
| **Cargo** | `cargo install tam-cli` (Rust 1.88 or later) |
| **Nix** | `nix profile install github:ComeBertrand/tam`, or try it first with `nix run github:ComeBertrand/tam` |

`tam --help` lists the commands. The Nix package also installs shell completions (bash, zsh, fish) and a man page; a build from source generates them under `target/release/build/tam-cli-*/out/`.

## Quick start

**1. Start a task.** In any git repository:

```bash
cd ~/src/myapp
tam new fix-auth
```

tam creates the branch `fix-auth` from the default branch, a worktree for it in `~/worktrees/myapp--fix-auth`, and starts Claude Code there, full screen. Claude Code may first ask whether you trust the new folder: say yes, then tell it what to do. You can also give the prompt up front: `tam new fix-auth -p "Fix the login redirect loop"`.

**2. Detach.** Press `ctrl-]`. The agent keeps working in the background.

**3. Watch.** Run `tam` to open the dashboard: every agent, its status and its live screen. Select one and press `enter` to type into it, `ctrl-]` to come back to the list, `q` to quit. `tam ps` prints the same list as text.

**4. Come back.** `tam attach fix-auth` returns to a running agent. If it was stopped (or you rebooted), `tam run fix-auth` starts it again and resumes its session.

**5. Clean up.** Once the work is merged:

```bash
tam drop fix-auth       # stop the agent and remove the worktree (-b: delete the branch too)
```

`tam drop` refuses when uncommitted changes would be lost, or commits only a submodule or another repository inside the worktree holds (with `-b`, also commits no other branch holds), lists them, and asks before going on.

## The dashboard

`tam` with no arguments opens it. Chats and shells come first, then the tasks, grouped by repository, the ones that need you first. The pane, beside or below the list, shows the selected agent's screen, live.

| Key | Action |
|---|---|
| `j` / `k` | Move through the list |
| `enter` | Type into the agent shown in the pane, started first if it is not running (`ctrl-]` gives the keyboard back; [another key](docs/configuration.md#the-leave-key)) |
| `f` | Attach full screen (`ctrl-]` comes back) |
| `t` | New task, in one or several repositories |
| `c` | New chat, fresh or from the repository's Claude history |
| `s` | Open a shell: in the selected worktree (`s` `enter`), at home, anywhere |
| `x` | Stop the agent |
| `d` | Drop the task |
| `z` | Snooze: out of the list for a time, unless something new happens |
| `P` | Put it in a [project](docs/dashboard.md#projects): one row for everything that serves a goal, which `enter` opens and `esc` leaves |
| `v` | Scroll back through the agent's screen (`ctrl-b`/`ctrl-f` by page), or [read it in nvim](docs/configuration.md#scroll-mode) |
| `/` | Filter |
| `tab` | Group by repository, or most urgent first |
| `?` | Every key |
| `q` | Quit (the agents keep running) |

The mouse works too: click to select, scroll the pane, drag over it to copy. The full tour is in [docs/dashboard.md](docs/dashboard.md).

## Concepts

| | |
|---|---|
| **Task** | A named unit of work: a branch, its worktree and its agent session. `tam new NAME` makes one, `tam drop NAME` cleans it up. |
| **Member** | One worktree of a task, with at most one agent. A task has one member per repository: `tam new feat -r api -r web` makes `feat/api` and `feat/web`. |
| **Chat** | An agent session on a repository's main checkout, with no branch or worktree of its own: for questions, debugging, a deployment. `tam chat`, or `c` in the dashboard. Closed after 3 days without use, unless kept. |
| **Project** | The tasks, chats and shells of one goal, kept together: one row in the list. The agent of the chat that supervises it plans the tasks with you, starts their agents, follows them and answers their questions. `tam project new NAME`, or `P` in the dashboard. |
| **Shell** | Your `$SHELL`, kept running by the daemon in a worktree, a main checkout or any directory. `tam shell`, or `s` in the dashboard. |
| **Daemon** | Owns the agents and shells. Starts with your first command and exits 30 seconds after the last agent, shell and client are gone. |

### Status

tam never stores a status. It derives it every time from the agent, git and recent activity, so what you see cannot drift from reality.

| Status | Meaning |
|---|---|
| `● run` | Agent producing output |
| `◆ ready` | Agent waiting for your prompt |
| `◇ ready` | The same, once you have seen its result |
| `▲ block` | Agent waiting for a permission (or a plan approval) |
| `? question` | Agent asked you a question |
| `✗ error` | Agent's last turn failed (API error, rate limit…) |
| `○ idle` | No agent running |
| `◌ stale` | No activity for 30 days |
| `∅ gone` | Worktree deleted outside tam, or no longer a worktree |

## Going further

### One task, several repositories

```bash
tam new checkout-v2 -r api -r web -p "Add the checkout v2 endpoint and its page"
```

Each repository gets a worktree on branch `checkout-v2` and an agent of its own. Each agent is told about the others when it starts (their repository, their worktree, how to reach them), can read their worktrees, and can message them, so a backend agent and a frontend agent agree on an API without you relaying. `-r` takes a path, or a repository's name as `tam ls` shows it. tam attaches you to the first agent; reach the other from the dashboard or with `tam attach checkout-v2/web`. See [Tasks](docs/tasks.md) and [Agents working together](docs/collaboration.md).

### Messages

```bash
tam msg fix-auth "Also add a regression test"
tam msg fix-auth "Is the migration reversible?" --wait    # and print its reply
```

An idle agent wakes up to read it; a busy one reads it at its next step. Agents use `tam msg` to reach each other too.

### Chats and shells

```bash
tam chat              # an agent session on this repository's main checkout
tam shell fix-auth    # a shell in the task's worktree, kept running by the daemon
```

See [Chats](docs/chats.md) and [Shells](docs/shells.md).

### Scripting

Every command works without a terminal: `tam new` and `tam run` start the agent and return, exit statuses say what happened, and `--json` prints a versioned document.

```bash
tam new fix-auth -p "Fix the login redirect loop" -d --json
tam wait fix-auth      # until the agent stops working
tam result fix-auth    # its last response, in full
```

One catch: the agent may ask whether to trust a new worktree (Claude Code and pi both do), and a detached agent waits on that question (it shows as `ready`, with no result). Attach once to answer it.

Exit statuses and every JSON document are described in [docs/scripting.md](docs/scripting.md).

### Configuration

None is required. When you want some, tam reads `~/.config/tam/config.toml` (or `$XDG_CONFIG_HOME/tam/config.toml`), and a `.tam.toml` at the root of each repository:

```toml
# ~/.config/tam/config.toml
[worktree]
root = "~/worktrees"                # where worktrees are created (the default)
auto_init = true                    # run each repository's .tam.toml in its new worktrees

[spawn]
wrapper = ["direnv", "exec", "."]   # start agents in the worktree's dev environment

[notify]
command = "notify-send 'tam: {task}' '{kind}: {message}'"

[[tui.commands]]                    # your own dashboard keys
name = "open in editor"
key = "o"
command = "code {dir}"
```

```toml
# .tam.toml, at the root of a repository
[init]
include = [".env", ".claude/**"]    # untracked files copied into each new worktree
commands = ["npm install"]          # then run there
```

The commands of a `.tam.toml` tracked by git run once you [approved them](docs/configuration.md#approving-the-commands).

Every option is in [docs/configuration.md](docs/configuration.md).

## Commands

| Command | |
|---|---|
| `tam` | Open the dashboard |
| `tam new NAME [-r REPO]... [-p TEXT] [-d]` | Create a task and start its agents |
| `tam run [NAME] [--new-session]` | Start a task's agent, resuming its session |
| `tam attach [NAME]` | Attach to a running agent or shell (`ctrl-]` detaches) |
| `tam stop [NAME]` | Stop a task's agents (the task stays) |
| `tam drop NAME [-b]` | Stop the agents, remove the worktrees (`-b`: and the branches), forget the task |
| `tam ps` | List projects, chats, shells and tasks with their status |
| `tam msg NAME TEXT [--wait]` | Send a message to an agent |
| `tam ask` | List the questions agents wait on (`tam ask read`, `tam ask answer`) |
| `tam chat [REPO]` | Start a chat on a repository's main checkout |
| `tam shell [NAME]` | Open a shell in a task's worktree |
| `tam project new NAME` | Keep the tasks, chats and shells of one goal together (`tam project`: list them; `tam ps NAME`: what is in one) |
| `tam output [SHELL]` | Print the last lines a shell shows, for you or an agent |
| `tam wait NAME` / `tam result NAME` | Wait until agents stop working / print their last response |
| `tam diff NAME --turn` | Show what an agent changed in its last turn |
| `tam adopt`, `tam repair` | Make a worktree created by hand a task / recreate a deleted one |
| `tam approve` | Approve the commands a repository's `.tam.toml` runs in new worktrees |
| `tam merge`, `tam split` | Move members between tasks |
| `tam snooze NAME [WHEN]` | Put a task, a chat or a project out of the list for a time (`tam wake` brings it back) |
| `tam skill install` | Teach the Claude Code sessions you start yourself [to delegate with tam](docs/claude-code.md#the-tam-skill) (those tam starts know) |

NAME is a task, `TASK/MEMBER` for one member of a task, or a chat. Without it, `run`, `stop` and `attach` act on the task whose worktree you are in. `tam help COMMAND` gives the details.

## Documentation

| Guide | |
|---|---|
| [Tasks](docs/tasks.md) | Creating, dropping, adopting, repairing, merging, splitting and snoozing tasks, what an agent changed in a turn |
| [Dashboard](docs/dashboard.md) | Every key, the pane, scrolling or reading in nvim, the mouse |
| [Projects](docs/projects.md) | A goal, the chat that supervises it, and its tasks |
| [Chats](docs/chats.md) | Agent sessions on a repository's main checkout |
| [Shells](docs/shells.md) | Shells the daemon keeps running |
| [Agents working together](docs/collaboration.md) | Messages, peers, questions, and the task's brief |
| [Scripting](docs/scripting.md) | Running without a terminal, exit statuses, JSON output |
| [Configuration](docs/configuration.md) | Every option, notifications, per-repository setup |
| [How tam runs Claude Code](docs/claude-code.md) | Hooks, the skill that delegates with tam, environment, dev-environment wrapper, sessions |
| [Activity log](docs/activity-log.md) | What tam did, when and how long it took |
| [pi](docs/pi.md) | Running pi instead of Claude Code: what tam adds, what differs |

## Contributing

Contributions are welcome: open an issue or a pull request. The architecture is described in [CLAUDE.md](CLAUDE.md), and design decisions are recorded in the [issues](https://github.com/ComeBertrand/tam/issues). To see the dashboard full of agents without running any, [scripts/demo](scripts/demo/README.md) builds a made-up world in a few seconds. Before sending a change:

```bash
cargo fmt
cargo clippy -- -D warnings
cargo test
```

## License

[MIT](LICENSE)
