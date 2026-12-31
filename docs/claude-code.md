# How tam runs Claude Code

tam runs Claude Code: `claude` must be on your `PATH`. Nothing to set up. To run [pi](pi.md) instead, one line of config.

## Hooks

Claude Code reports state changes through hooks that tam injects into each agent it spawns (`claude --settings`, nothing is written to your Claude settings): tam knows the moment an agent finishes, asks a question, needs a permission or fails on an API error. The permission hook also waits, up to a day, for an answer from outside the terminal: a question's, given with [`tam ask answer`](collaboration.md#questions). A permission and a plan have no such command, nor a key in the dashboard: you answer Claude's own dialog, typing into the pane or attached. Claude shows its dialog in every case and takes the first answer; once the hook gives up the dialog is still there, nothing approved. One kind of request tam answers itself: to read a file in a directory it lets the agent read, but that came after the agent started (a [new member's worktree](collaboration.md#reading-each-others-worktrees), the file of the [project](projects.md) its task was put in). It is a yes for that directory and the others tam gives the agent, for the rest of the session. A subagent's permission is the agent's to tam: it is `blocked` until you answer, also once its own turn is over (the hook does not wait then: Claude shows a background subagent's dialog only after it). Claude runs no hooks until a folder is trusted, so a new worktree shows `ready` while Claude's trust prompt waits. An interrupted turn fires no hook; tam takes a working agent silent for 10s as back at the prompt. The hook that ends a turn lists what goes on after it: commands, subagents, monitors, wake-ups (see [Work in the background](tasks.md#work-in-the-background)). Context use is read from the session's transcript, against the context window Claude's hooks report (Claude Code 2.1.345 and later, from the first tool call or end of turn; 1M tokens until then). If you ran `tam init --agent claude` with an older version, run `tam init` to remove the global hooks it installed.

## Permissions

An agent asks for what your Claude settings have it ask. Through the same `--settings`, tam lets it read [the other members' worktrees](collaboration.md#reading-each-others-worktrees) and write in its task's directory, and gives the agents of a [project](projects.md#what-its-agents-do-without-asking) the permission rules you allowed there (`tam project allow`). Claude Code adds these to the rules of your own settings, where a deny always wins. tam approves nothing else in your place, but for the first file an agent asks for in a directory it came to reach after it started (a member joined its task): that opens the directory to it for the rest of its session.

## The tam skill

A Claude agent tam starts knows how to delegate with tam: ask it to "hand the frontend part to another agent" or "spawn a tam agent for this", and it creates the task, writes the prompt, follows the agents it started and reports back. It gets this from a skill, `tam:tam`, which it uses only when you ask for tam or for an agent to delegate to. tam gives it to each agent and chat at its start (`claude --plugin-dir`), and adds nothing to your Claude settings. It comes with the tam you run, so the commands it names are those you have. The files are in `~/.local/share/tam/agents/` (or under `$XDG_DATA_HOME/tam`). Should tam fail to write them (the daemon's log says so), the agent starts without the skill.

For the Claude Code sessions you start yourself, install it:

```
tam skill install              Install the skill in Claude Code's directory, or update it
tam skill install --replace    ... in place of one you made or changed by hand
```

It goes to `skills/tam` in `$CLAUDE_CONFIG_DIR`, else in `~/.claude`, for the sessions started from then on. Run it again after an upgrade of tam. A `tam` skill that is already there and that tam did not write, or that you changed since, is left alone: with `--replace`, tam moves it to `tam-skill-replaced` next to `skills` and puts its own there. An agent tam starts has the skill once, also when it is installed; next to a skill of your own named `tam`, Claude lists both (yours as `tam`).

pi agents do not get the skill.

## Environment

An agent runs in the environment of what started it: the shell you ran `tam new` or `tam run` in, or the one the dashboard was launched from (its `PATH`, tools, SSH agent and credentials), not the daemon's, which may come from another shell started long ago. A resumed session gets yours too. It is passed to the agent only, never written down or logged. Left out are what belongs to you rather than the agent: an agent's own `TAM_AGENT_ID` and `TAM_SOCKET` when an agent starts another one, the variables a Claude Code session sets for the commands it runs (a session started with them is taken as nested in it), your terminal pane (`TMUX`, `ZELLIJ`, …), size (`COLUMNS`, `LINES`) and directory (`PWD`). The agent gets `TERM=xterm-256color` when you have no `TERM`, e.g. from a script.

## The dev environment: [spawn] wrapper

Your shell is rarely the worktree's dev environment, the dashboard's least of all: set `wrapper` in `[spawn]` to a command that loads it, and every agent starts through it, in its worktree, on top of your environment. `["direnv", "exec", "."]` loads the worktree's `.envrc` (and unloads one loaded where you started). Any command that takes the agent's command as its last arguments and `exec`s it fits, such as `nix develop -c` or `mise exec --`. It runs at every start and resume, and what it prints or fails on shows on the agent's screen. direnv runs only an `.envrc` you allowed, and a new worktree's copy is not: add `direnv allow` to the `.tam.toml` init commands, or the agent stops at once. The wrapper is read at each start: no restart needed after a change.

## Sessions

Each task member has a current session, which `tam run` and `enter` in the dashboard resume: the last session the agent had a turn in, as its hooks report it (so a `/clear` followed by a prompt moves it). `tam run --new-session` starts a new one, which becomes current once you use it. A session whose transcript Claude deleted is not resumed: tam says so and you start a new one. `tam run --session ID` resumes any other session.

## Messages

Messages (`tam msg`) reach the agent through one more injected hook, which runs in the background and wakes the session (shown as `tam message` in its transcript).
