# Scripting

For agents and scripts: nothing waits on a terminal, exit statuses tell what happened, and `--json` output has a versioned shape.

```
tam new NAME -p TEXT -d --json Create a task, start its agent on a prompt, print a receipt
tam run NAME -p TEXT -d --json Start the agent on a prompt, print a receipt
tam wait NAME                  Wait until the task's agents stop working; print their states
tam wait NAME -u ready -t 30m  ... until they wait for input, for at most 30 minutes
tam result NAME                Print the last response of the task's agents
tam diff NAME --turn -- --stat What an agent changed in its last turn, by git diff
tam ps --json                  Every project, task, chat and shell, as JSON
tam chat -d --json             Start a chat, print a receipt
tam shell NAME -d --json       Open a shell, print a receipt
tam output SHELL --json        The last lines a shell shows
tam close CHAT -y --json       Close a chat; print it as it was (rename, keep: as it is)
tam project new NAME -d --json Make a project; print it (show, set, allow, close too; list, add, remove)
tam ask answer NAME ANSWER     Answer the question an agent waits on (tam ask: list them)
tam snooze NAME WHEN --json    Put a task, a chat or a project out of the list for a time (tam wake: back)
tam merge INTO FROM --json     Merge tasks (--name NAME: under that name); print who moved where
tam split TASK/MEMBER --json   Split a member out; print who moved where
```

## Waiting and results

`tam new` and `tam run` attach only when stdin and stdout are terminals: otherwise they start the agent and say so. `tam wait` returns once each agent is in one of the `--until` states, comma-separated: `working`, `blocked`, `ready`, `idle`, `question`, `error`, `exit` (no agent runs). The default is any state but `working`. `ready` (`input`, its former name, still works) takes in `idle`, since agents without hooks never report `ready`. An agent that is `ready` while a command, a subagent or a wake-up of its own goes on [in the background](tasks.md#work-in-the-background) is not there yet, for ten minutes at most (`background.busy` in the JSON): it is about to start another turn. It gives up at once when an agent exits or its turn fails, unless `--until` takes `exit` or `error`. `tam result` prints the response that ended the agent's last turn, in full; it is still there once the agent exited, or the daemon restarted. There is none while a turn runs, before the first turn of a run ends, after a failed or interrupted turn, and for agents other than Claude and pi. For `wait` and `result`, NAME is a task (all its members), TASK/MEMBER, a member id, or a chat. Both report what they find: right after `tam msg`, an agent that has not picked the message up yet is still `ready`, with its previous response. `tam msg --wait` waits for the reply instead (the response that ends the turn the message was in, whatever that turn left in the background), and `response_at` tells when a response came.

An agent need not wait for what it started: tam tells it [what came of it](collaboration.md#what-the-starter-is-told), and `tam new` says so. When it runs `tam wait` all the same, the reports of the agents it waits for are held until the wait is over, and a minute more, so that it can read the results itself; `tam result`, `tam wait --json` and `tam msg --wait` count as reading it, and nothing is reported twice.

Claude Code and pi both ask whether to trust a folder they do not know yet, and neither reports a turn until it is answered: a detached agent in a new worktree waits there (`tam wait` sees `ready` after 10s for Claude, `question` at once for pi, and `tam result` has nothing). Attach once to answer it.

`tam diff NAME --turn` prints [what an agent changed in its last turn](tasks.md#what-a-turn-changed) as `git diff` does, with the options given after `--`: `--numstat`, `--name-status` or `-z` for a program, `--exit-code` to have it exit 1 when there are changes. Only that goes to stdout. The turn, what it is compared with and any warning go to stderr.

## Exit statuses

| Exit status | Meaning | `error.kind` |
|---|---|---|
| 0 | Done | |
| 1 | Failed; `tam wait` gave up; `tam result` has no response; a merge, split, snooze or answer refused; `tam new` or `tam repair` with `.tam.toml` commands [not approved](configuration.md#approving-the-commands); `tam close` not confirmed; `tam diff` has no snapshot of the turn (from `git diff` on, its exit status is git's) | `failed`, `unreachable`, `no_result` |
| 2 | Invalid arguments (reported as text by the argument parser) | |
| 3 | No such task, member, chat, project, open shell, turn or question; a task name where one member is needed; a chat or a shell where the command takes none | `not_found` |
| 4 | `tam wait` timed out | `timeout` |
| 5 | The daemon cannot be reached, or broke off | `daemon` |

## JSON output

With `--json`, stdout holds one JSON document and nothing else, also when the command fails: its `error` is then `{"kind": …, "message": …}`, next to what could still be reported (a command with nothing to report prints only `schema_version` and `error`). Every document has `"schema_version": 1`, raised only when a key is removed, renamed or retyped: new keys may come. Every key is always present, `null` when it has no value.

### tam ps

`tam ps --json`, tasks most urgent first, then chats (most urgent first, else in creation order), then shells (in the order they were opened), then projects (in creation order). `tam ps PROJECT --json` has only that project and what is in it, with the same keys:

```json
{
  "schema_version": 1,
  "tasks": [
    {
      "name": "feat",
      "status": "ready",
      "dir": "/home/me/worktrees/app--feat",
      "agent": "claude",
      "context_percent": 34,
      "run_count": 2,
      "last_activity": 1763400000,
      "created_at": 1763300000,
      "snooze": null,
      "project": "checkout",
      "members": [
        {
          "id": "m-1a2b3c4d",
          "name": "app",
          "repo": "app",
          "branch": "feat",
          "dir": "/home/me/worktrees/app--feat",
          "status": "ready",
          "agent": "claude",
          "health": { "state": "ok", "branch": "feat" },
          "label": "feat",
          "repo_root": "/home/me/src/app",
          "state": "ready",
          "pid": 4242,
          "viewers": 0,
          "context_percent": 34,
          "session_id": "8c1f2a90-…",
          "pending": null,
          "turn_error": null,
          "denied": null,
          "last_message": "Fixed the bug: …",
          "background": null,
          "seen": false,
          "with_supervisor": false,
          "by": "c-1a2b3c4d",
          "last_run": {
            "provider": "claude",
            "session_id": "8c1f2a90-…",
            "started_at": 1763390000,
            "ended_at": null,
            "exit_code": null
          }
        }
      ]
    }
  ],
  "chats": [
    {
      "id": "c-1a2b3c4d",
      "name": "login-bug",
      "label": "login-bug",
      "title": "Flaky login test",
      "last_prompt": "why is CI red?",
      "repo": "app",
      "dir": "/home/me/src/app",
      "provider": "claude",
      "status": "ready",
      "keep": false,
      "closes_at": 1763659200,
      "snooze": null,
      "project": null,
      "created_at": 1763390000,
      "last_turn_at": 1763400000,
      "run_count": 1,
      "agent": "claude",
      "state": "ready",
      "pid": 4243,
      "viewers": 0,
      "context_percent": 12,
      "session_id": "3e9b7c21-…",
      "pending": null,
      "turn_error": null,
      "denied": null,
      "last_message": "The login test is flaky: …",
      "last_run": {
        "provider": "claude",
        "session_id": null,
        "started_at": 1763390000,
        "ended_at": null,
        "exit_code": null
      }
    }
  ],
  "shells": [
    {
      "id": "sh-1a2b3c4d",
      "name": "Shell #1",
      "number": 1,
      "task": "feat",
      "member": "m-1a2b3c4d",
      "project": "checkout",
      "repo": "app",
      "dir": "/home/me/worktrees/app--feat",
      "pid": 4250,
      "viewers": 0,
      "opened_at": 1763400100,
      "command": "cargo test",
      "cwd": "/home/me/worktrees/app--feat"
    }
  ],
  "projects": [
    {
      "id": "p-1a2b3c4d",
      "name": "checkout",
      "status": "ready",
      "supervisor": "c-5e6f7a8b",
      "tasks": ["feat"],
      "chats": ["c-5e6f7a8b"],
      "shells": [],
      "last_activity": 1763400000,
      "created_at": 1763300000,
      "snooze": null,
      "file": "/home/me/.local/share/tam/projects/p-1a2b3c4d/project.md",
      "max_agents": 4,
      "branch": "checkout-v2",
      "rules": {
        "tasks": ["Bash(git push origin {branch})"],
        "supervisor": []
      }
    }
  ]
}
```

- `project` (of a task, a chat and a shell) is the name of the [project](projects.md) it is in, else `null`. A project's `supervisor` is the id of the chat that supervises it, which is the first of its `chats` (ids); `tasks` are names; `shells` (ids) are those not in a worktree of its tasks. Its `status` is the most urgent of its tasks and chats that are not snoozed. `last_activity` is the latest activity of its tasks or prompt to its chats. `file` is [the project's file](projects.md#the-projects-file), `max_agents` how many of its agents, the supervising one apart, may run at once when an agent starts one, `branch` [its branch](projects.md#the-projects-branch) (`null`: none), `rules` [what you let its agents do](projects.md#what-its-agents-do-without-asking), as you typed it: those of its tasks, and the one that supervises it.
- `snooze` (of a task, of a chat and of a project) is `{"at", "until"}` while it is snoozed (`tam snooze`; `until` is `null` when it has no end), else `null`.
- `status` (of a task: its most urgent member's) is `run`, `ready`, `block`, `question`, `error`, `idle`, `stale` or `gone`. `state` is the running agent's: `working`, `blocked`, `ready`, `idle`, `question` or `error`; `null` without one. A task's `dir`, `agent` and `context_percent` are its first member's.
- `pending` (while `blocked` or `question`) is `{"tool", "summary"}`, `turn_error` (while `error`) `{"kind", "message"}`, `denied` (the last tool call auto mode refused in this turn) `{"tool", "summary", "reason"}`.
- `background` is what goes on after the agent's turn, `null` when nothing does: `{"busy", "work": [{"kind", "summary", "at"}]}`. `busy` says whether the agent is not done because of it (for ten minutes at most); `kind` is Claude's own name for it (`shell`, `subagent`, `monitor`, …), else `wakeup` or `schedule` for a prompt it scheduled, once or again and again; `at` is when that prompt comes, if known.
- `seen` says whether the user has [seen how the agent's last turn ended](tasks.md#results-you-have-seen): `false` in any state but `ready`, `null` without an agent.
- `with_supervisor` says whether the agent that supervises the project is to act on this state (`ready`, `question` or `error`) [rather than the user](projects.md#what-needs-you); `null` without an agent.
- `session_id` is the running agent's session, else the last run's. `last_message` is the start of the agent's last response: `tam result` has all of it. A run's `exit_code` is -1 when it was stopped.
- `health` is what the daemon saw in git: `{"state": "ok", "branch"}`, `{"state": "gone", "cannot_repair"}` or `{"state": "broken", "problem"}`; `null` until checked.
- `by` is the id of the member or chat whose agent started the member with `tam new`, which may be gone since; `null` when you did. `tam peers --json` has it for the caller (`self`) and its peers.
- `tam peers --json` also has the `shells` open in the worktree of each of them: `[{"id", "name", "command", "cwd"}]`, as below, and the `project` the caller's task is in: `{"id", "name", "supervisor", "file"}`, `null` for none.
- A chat's `id` is how to name it to tam; `label` is how tam shows it (its `name`, else its `title`, else its id) and may not be a name tam takes back. `title` (in Claude the user's `/rename`, else Claude's title; in pi the user's `/name`, else its first prompt) and `last_prompt` come from the files of its agent, of the session it is in; `provider` is that agent (`claude` or `pi`). `status` is its agent's (`run`, `ready`, `block`, `question`, `error`), else `idle`. `last_turn_at` is when the user last prompted its agent; `closes_at` when autoclean closes it (`null` when kept or snoozed, or autoclean is off); `session_id` the running agent's session, else the one it resumes next. The keys from `agent` on are those of a task member.
- A shell's `id` is how to name it to tam (`tam attach`, `tam stop`, `tam rename`); `name` is how tam shows it: the name it was given (`tam rename`), else `Shell #` and its `number` among the shells of its place. `task` and `member` are those of the worktree it runs in, `null` elsewhere; `repo` is `null` in a directory in neither a worktree nor a main checkout (a home); `dir` is where it opened, `cwd` where it is now (`null` when unknown); `command` what runs in its foreground (`null` at its prompt; on macOS the program's name only); `pid` its process's (the wrapper's, which `exec`s the shell); `viewers` the clients attached to it or typing into it. A shell has no status.
- Before version 1, `tam ps --json` printed the `tasks` array alone, with the keys up to `last_activity` (tasks) and `health` (members).

### tam new, tam run, tam chat

`tam new --json` and `tam run --json`: the task's members (`new`) or the one started (`run`). `agent` is `null` when none started, `resumed_session` is `null` for a new session. For a chat (`tam chat --json`, `tam run CHAT --json`, and `tam wait`/`tam result` of a chat), the document has `chat` (its id) where a task's has `task`, and the chat as the one entry of `members`: `name` is `null` when unnamed, and there is no `branch`.

```json
{
  "schema_version": 1,
  "task": "feat",
  "members": [
    {
      "id": "m-1a2b3c4d",
      "name": "app",
      "label": "feat",
      "repo": "app",
      "branch": "feat",
      "dir": "/home/me/worktrees/app--feat",
      "agent": "claude",
      "resumed_session": null
    }
  ],
  "error": null
}
```

### tam brief

`tam brief --json`: `file` is the local brief while there is no `reference`. `tam peers --json` has the same document, without `schema_version`, under `brief` (`null` outside a task).

```json
{
  "schema_version": 1,
  "task": "feat",
  "reference": "https://tickets.example.com/SHOP-42",
  "file": null,
  "scratch": "/home/me/.local/share/tam/tasks/feat/scratch"
}
```

### tam wait, tam result

`tam wait --json` and `tam result --json`: `state` is the agent's, or `exit` when none runs; `exit_code` then tells how its last run ended. `response` is the full text that ended the last turn, `response_at` when; `background` is as in `tam ps --json` (`tam result` also says so on stderr when the agent is not done).

```json
{
  "schema_version": 1,
  "task": "feat",
  "members": [
    {
      "id": "m-1a2b3c4d",
      "name": "app",
      "label": "feat",
      "state": "ready",
      "agent": "claude",
      "session_id": "8c1f2a90-…",
      "exit_code": null,
      "pending": null,
      "turn_error": null,
      "response": "Fixed the bug: …",
      "response_at": 1763400000,
      "background": null
    }
  ],
  "error": null
}
```

### tam ask

`tam ask --json` (or `tam ask list --json`): the [questions](collaboration.md#questions) agents wait on, the one that waits the longest first. `tam ask read --json` prints one: the same keys, next to `schema_version`.

```json
{
  "schema_version": 1,
  "asks": [
    {
      "ask": "ask-1a2b3c4d",
      "task": "feat",
      "id": "m-1a2b3c4d",
      "label": "feat",
      "by": "c-1a2b3c4d",
      "with_supervisor": false,
      "since": 1763400000,
      "questions": [
        {
          "question": "Which database?",
          "header": "Database",
          "multi_select": false,
          "options": [
            { "label": "Postgres", "description": "What production has" },
            { "label": "SQLite", "description": null }
          ]
        }
      ]
    }
  ]
}
```

- `ask` names the question to `tam ask answer`; `null` when only the agent's terminal takes the answer.
- `task` is the member's task; for a chat's question, `chat` (its id) comes instead. `id` is the member's or the chat's, `by` as in `tam ps --json`: the agent of that one may answer too. `with_supervisor` says whether the question waits for the agent that supervises the project, which may answer it as well.
- `header` is a label of a word or two, `null` without one. `multi_select` says whether the question takes several options.

`tam ask answer --json`: what was sent. `answer` is the text the agent gets: the options, then your own words, joined by `, `.

```json
{
  "schema_version": 1,
  "ask": "ask-1a2b3c4d",
  "task": "feat",
  "id": "m-1a2b3c4d",
  "label": "feat",
  "answers": [
    { "question": "Which database?", "answer": "Postgres" }
  ]
}
```

### tam close, tam rename, tam keep

`tam close --json`, `tam rename --json` and `tam keep --json`: the chat as it is now, or as it was for `close` (`open` is then `false`): `session_id` makes it again with `tam chat REPO --session ID`. `tam rename SHELL --json` prints the shell as `tam shell --json` does, named.

```json
{
  "schema_version": 1,
  "chat": "c-1a2b3c4d",
  "name": "login-bug",
  "label": "login-bug",
  "repo": "app",
  "dir": "/home/me/src/app",
  "keep": false,
  "session_id": "3e9b7c21-…",
  "created_at": 1763390000,
  "last_turn_at": 1763400000,
  "run_count": 1,
  "open": false
}
```

### tam snooze, tam wake

`tam snooze --json` and `tam wake --json`: the `task`, the `chat` (its id) or the `project` (its name), and its `snooze` now.

```json
{
  "schema_version": 1,
  "task": "feat",
  "snooze": {
    "at": 1763400000,
    "until": 1763456400
  }
}
```

### tam project

`tam project new --json`, `show`, `set`, `allow` and `close`: the project, with the keys it has in `tam ps --json`, and `open`, `false` once closed (`file` is then where the project's file is kept, `null` if nothing was written in it). `tam project --json` (or `list`) has them all in `projects`, without `open`.

```json
{
  "schema_version": 1,
  "id": "p-1a2b3c4d",
  "name": "checkout",
  "status": "run",
  "supervisor": "c-5e6f7a8b",
  "tasks": ["feat"],
  "chats": ["c-5e6f7a8b"],
  "shells": [],
  "last_activity": 1763400000,
  "created_at": 1763300000,
  "snooze": null,
  "file": "/home/me/.local/share/tam/projects/p-1a2b3c4d/project.md",
  "max_agents": 4,
  "open": true
}
```

`tam project add --json` and `remove`: what moved, by the label tam shows it by, and the project it was in (`from`, `null` for none). `project` is where it is now, `null` for `remove`. What was there already is left out.

```json
{
  "schema_version": 1,
  "project": "checkout",
  "moved": [
    { "label": "feat", "from": null }
  ]
}
```

### tam shell

`tam shell --json`: the shell opened, with the keys a shell has in `tam ps --json` (`shell` is its id), but `viewers` and `project`. A failure (nothing opened) is the error document alone.

```json
{
  "schema_version": 1,
  "shell": "sh-1a2b3c4d",
  "name": "Shell #1",
  "number": 1,
  "task": "feat",
  "member": "m-1a2b3c4d",
  "repo": "app",
  "dir": "/home/me/worktrees/app--feat",
  "pid": 4250,
  "opened_at": 1763400100,
  "command": null,
  "cwd": "/home/me/worktrees/app--feat"
}
```

### tam output

`tam output --json`: `text` is the last lines the shell shows, without colours, `lines` how many they are, and `kept` how many tam keeps of it: `--all`, or a larger `-n`, gives the rest. `shell` is its id; `task` and `member` are `null` for a shell not in a task's worktree. A shell the calling agent may not read is a failure, `failed` (see [Showing a shell to an agent](shells.md#showing-a-shell-to-an-agent)).

```json
{
  "schema_version": 1,
  "shell": "sh-1a2b3c4d",
  "name": "Shell #1",
  "task": "feat",
  "member": "m-1a2b3c4d",
  "repo": "app",
  "dir": "/home/me/worktrees/app--feat",
  "command": null,
  "text": "test result: FAILED. 41 passed; 1 failed\nerror: test failed",
  "lines": 2,
  "kept": 120
}
```

### tam merge, tam split

`tam merge --json` and `tam split --json`: `task` is the merged task, or the new one; `from` the tasks merged into it (gone now), or the task split from. `renamed_from` is INTO's name when `--name` gave the merged task another one, else `null`. `members` are the merged task's members, or the member split out followed by those left in its task. `previous_label` is how a member was named before (names that went with it no longer resolve), `moved` whether it changed task, `agent` its running agent (it keeps running), `notified` whether that agent is told at its next prompt or tool call.

```json
{
  "schema_version": 1,
  "task": "backend",
  "from": ["frontend"],
  "renamed_from": null,
  "members": [
    {
      "id": "m-1a2b3c4d",
      "task": "backend",
      "name": "api",
      "label": "backend/api",
      "previous_label": "backend",
      "moved": false,
      "repo": "api",
      "branch": "backend",
      "dir": "/home/me/worktrees/api--backend",
      "agent": "claude",
      "notified": true
    },
    {
      "id": "m-5e6f7a8b",
      "task": "backend",
      "name": "web",
      "label": "backend/web",
      "previous_label": "frontend",
      "moved": true,
      "repo": "web",
      "branch": "frontend",
      "dir": "/home/me/worktrees/web--frontend",
      "agent": null,
      "notified": false
    }
  ],
  "error": null
}
```
