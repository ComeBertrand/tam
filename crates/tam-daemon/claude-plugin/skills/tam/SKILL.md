---
name: tam
description: Delegate a well-scoped piece of work to parallel agents running in their own git worktrees, using the tam terminal agent multiplexer — one repository, or several with an agent each that talk to each other. ONLY trigger when the user explicitly asks for tam or for delegation to a parallel/background agent, or when another skill says to delegate with it — phrases like "delegate this to a tam task", "spawn a tam agent for X", "hand this off to another agent", and follow-ups like "how is the tam task doing", "tell the tam agent to…", "answer the tam agent's question", "what did it change", "clean up that task". Never trigger proactively because work merely looks delegatable; if it is unclear whether the user wants delegation, ask for confirmation before creating any task. Do NOT trigger for work the current session should do itself, or for plain git worktree management without an agent.
---

# tam — Delegate work to parallel agents

Use this skill to offload a well-scoped piece of work to separate agents, each in its
own git worktree, supervised by the tam daemon. The current session stays free while
they work in parallel on their own branches.

Only delegate when the user asked for it, directly or through a skill they invoked. If
it is unclear whether the work should be delegated or done in this session, ask before
creating anything.

## What the caller decides

The user, or the skill using this one, settles these. Derive what you can (the defaults
below); ask only when the repositories or the work itself are unclear:

- **Task name** — kebab-case, like a branch name: it names the branch in every
  repository and the worktrees (`<repo>--<name>`). A new task's name must not exist yet
  (`tam ps`).
- **Repositories** — one or several, each a path or a name as `tam ls` shows it.
- **All at once, or one first** — with several repositories, start them together when
  what they share (an API, a schema, a contract) is settled. Otherwise start the one
  that owns it, and add the others to the same task later (see "Adding a repository
  later").
- **The prompt** — what the agents should do (see "Writing the prompt").
- **Base** — the remote's default branch, or the project's branch in a project that has
  one, unless the caller names another ref.

## Creating the task

Delegation **always** gets fresh worktrees: `tam new` creates one per repository —
never reuse an existing worktree or point a task at an existing directory.

```bash
tam new <name> -r <repo> [-r <repo2> ...] -d -p "$(cat <<'EOF'
<prompt>
EOF
)"
```

- **The prompt always goes through a quoted heredoc**, as above (`'EOF'`, the closing
  `EOF` alone at the start of its line), so backticks, `$` and quotes in it stay text:
  inside a plain `-p "..."`, bash would run a backticked command and paste its output
  into the prompt. The commands below write `-p "<prompt>"` for short; build them the
  same way.
- Each `-r` gets a worktree on branch `<name>` and an agent, all on the same prompt.
  Without `-r`: the repository of the current directory.
- tam fetches, then branches from the remote's default branch (in a project that has a
  branch, from that one), or from the local one when it has commits the remote does not.
  `-s <ref>` starts elsewhere; one `-s` serves every `-r`, so check that the ref exists
  in each.
- The prompt is each agent's **first message**: it starts an interactive session with
  the prompt already submitted.
- `-d` starts the agents without attaching. The exit status is reliable: 0 means the
  task was created and its agents started; anything else is a failure, reported on
  stderr. Creating the worktrees is all or nothing, but an agent that fails to start
  leaves the task and its worktrees: read stderr and check `tam ps` before retrying.
- `--brief <ref>` gives the task a brief that all its agents are told of: a URL, a
  ticket id or a path. tam records it and never reads it.
- Extra agent arguments: `tam new` takes none. Create the task with `--no-start` instead
  of `-p`, then start each member with
  `tam run <name>[/<repo>] --new-session -p "<prompt>" -d -- --model opus`.

### Several repositories: one task

One piece of work is **one tam task with a member per repository**, never a task per
repository (`x-back`, `x-front`). The agents of one task are told about each other when
they start, can read each other's worktrees, share the task's brief, and reach each
other with `tam msg`. Agents in separate tasks know nothing of each other.

Members are named after their repository: `<name>/<repo>` from outside the task, the
bare repository name between its agents (`tam peers` prints the names that work).
`tam attach`, `tam run` and `tam msg` need `<name>/<repo>` for one member of a task with
several.

### A goal of several tasks: a project

When the user asks for a project, or a goal needs several tasks that they want to follow
as one, a project keeps them together, and the agent of one chat supervises it: it takes
the goal to its end through the agents of the tasks.

```bash
tam project new <name>                  # with $TAM_AGENT_ID set, from a chat: this chat supervises it
tam project new <name> -r <repo> -d -p "<prompt>"   # a new chat on <repo> does
tam project add <name> <task> ...       # tasks, chats and shells that are there already
tam ps <name>                           # what is in it, with its status
tam project show <name>                 # its supervisor, its file, how many agents may run
```

Making one from this chat gives this session that role: tam then tells it what it decides,
what it leaves to the user, and where the project's file is. Follow that note. What this
chat starts from then on joins the project by itself, and so does what those agents start.
`tam new <task> --project <name>` puts a task in one from anywhere else.

Only so many agents of a project run at once. `tam new` and `tam run` past that are
refused, and name the agents at their prompt: `tam stop <task>` one that is done (its
session is kept), or wait for one to end.

When its tasks have to land together, a project has a branch, the same name in each
repository: they start from it, and are merged there rather than into the default branch.

```bash
tam new <branch> -r <repo> [-r <repo2> ...] --no-start   # makes it, with a worktree to merge in
tam project set <name> --branch <branch>
```

What its agents may do without asking (push their branch, open a pull request) is the
user's to allow, once for the project. No agent can: suggest the command to the user.
`{branch}` is the branch tam made for the task: when one of its repositories had a branch
of that name before, its agents do not get that rule, and ask the user.

```bash
tam project allow <name> 'Bash(git push origin {branch})' 'Bash(gh pr create *)'
```

Closing a project (`tam project close`) removes nothing, and is the user's to do, as is
saying who supervises it and how many of its agents run at once.

### Adding a repository later

```bash
tam new <name> --join -r <repo2> -d -p "<prompt>"
```

`<name>` is the existing task's exact name as `tam ps` shows it; an agent adding to its
own task leaves it out. Only the new member's agent starts. tam tells the agents already
there who joined and how to reach it, at their next step.

### Merging and splitting tasks

Two running tasks that turn out to be one piece of work become one, and a member that
turns out to be separate work gets a task of its own:

```bash
tam merge <into> <from>                # the members of <from> join <into>
tam merge <into> <from> --name <name>  # ...and the task has another name
tam split <name>/<repo> <new-name>
```

Worktrees and branches stay as they are; the agents keep running and are told at their
next step.

## Writing the prompt

The agents share none of this session's context. The prompt must be self-contained:

- State the goal and the acceptance criteria, not just the topic.
- Include the context that this session already has and the agents won't: relevant
  file paths, findings, error messages, links, decisions already made.
- Say what "done" looks like: run the tests, commit with the project's conventions,
  open a PR/MR, or just leave the diff — be explicit.
- Mention constraints (don't touch X, follow CLAUDE.md, etc.) — the agents see their
  repository's CLAUDE.md but not this conversation.
- With several repositories the prompt is the same for all: say what each one's part is,
  and what they have to agree on. If a part starts later, say so.

Leave out what tam tells the agents itself: their task and peers, to do their own
repository's part, when to message a peer, who started them. They need no instruction to
report back either (see "Following the work").

## Reporting what was created

Give back the task name, its members (`<name>/<repo>`), and how the user picks each
agent up: `tam attach <name>` for a task of one member, `tam attach <name>/<repo>` for
each of several. Never run `tam attach` yourself — it is interactive and takes over the
terminal.

## Following the work

**With `$TAM_AGENT_ID` set**, tam started this session (a chat, or a task's agent), and
tells it how the agents it started go: a turn that ended, with the agent's last message;
a turn that failed; a question; an agent gone before its work was done. The message wakes
this session, so end your turn once the work is handed over: no polling, no `tam wait`.
A session that supervises a project is told the same of all of the project's agents.

**Without it**, no message can reach this session. Wait, then read:

```bash
tam wait <name> -t 30m   # until its agents stop working: exit 0; 4 timed out; 1 an agent exited or failed
tam result <name>        # the text that ended each agent's last turn (kept after it exits)
```

Either way:

```bash
tam ps                             # every task: status, last activity, context %
tam ps --json                      # prefer when parsing
tam diff <name> --turn -- --stat   # what its agent changed in its last turn (--turn 3: the third)
tam history <name>                 # its runs and messages
```

`tam diff` takes `<name>/<repo>` for one member of a task with several; what follows `--`
goes to `git diff`.

Statuses:

- `● run` — the agent is working; leave it alone.
- `◆ ready` — its turn is over and it waits for a prompt (`◇ ready`: its result was read
  already). Read `tam result`.
- `◈ ready` — its turn is over, but something it started goes on (a command, a
  subagent): it will likely take another turn by itself.
- `▲ block` — it waits on a permission; tell the user to attach. Only the user approves
  one, and a message waits until then.
- `? question` — it asks a question (see "Answering a question").
- `✗ error` — its last turn failed (a usage limit, an API error); tell the user.
- `○ idle` — no agent running. `tam result` still has its last response, and
  `tam run <name> -p "<prompt>" -d` starts it again in the same session.
- `∅ gone` — the worktree was deleted outside tam; tell the user.

### Talking to an agent

```bash
tam msg <name> "<text>"          # wakes it if idle, else read at its next step
tam msg <name> "<text>" --wait   # ...and print its reply (--timeout SECS, default 90)
```

A message to a member with no running agent waits for its next start: use `tam run`
there. Long or multi-line text: pipe it to `tam msg <name>` on stdin rather than quoting
it. Two agents answering each other are stopped after 6 messages, until the user prompts
one of them: put what you have to say in one message. The agent that supervises a project
and the project's others have no such limit.

### Answering a question

```bash
tam ask                          # the questions agents wait on
tam ask read <name>              # one agent's, with the options
tam ask answer <name> <answer>   # an option's number, its text, or other words; an <answer> per question
```

Answer only what this conversation already settles (a path, a finding, an agreed
contract). A decision is the user's: give them the question and its options, then answer
with what they say, or tell them to attach. An agent can answer only the agents it
started itself, or those of the project it supervises (where it decides more by itself:
its note says what). Permissions and plans are never answered this way.

### Putting a task aside

When the user wants a task (or a whole project) out of the way for a time, not stopped:
`tam snooze <name> <when>` (`3h`, `tomorrow`, `monday 14:00`; nothing: no end). Its
agents keep running, and it comes back by itself when one of them needs the user, or with
`tam wake <name>`.

## The user's shells

The user can open shells next to an agent, in its worktree or in a chat's checkout. When
they mention what one shows ("look at the error in my shell"), read it rather than run
the command again:

```bash
tam output                  # the last lines of the shell here that wrote last
tam output <shell> -n 200   # of that one, by its id (tam peers lists them)
```

An agent can read the shells of its own task, a chat those of its checkout, and the one
that supervises a project all of the project's.

## Cleanup

Once the work is merged or abandoned:

```bash
tam drop <name>          # stop its agents, remove the task and its worktrees
tam drop <name> -b       # also delete the branches
tam drop <name>/<repo>   # one member only (its task goes with its last member)
```

`tam drop` checks first: it refuses (exit 1, nothing changed) when uncommitted changes
would be lost, or with `-b` commits that no other branch, tag or remote branch holds,
and lists them. Report what it listed and ask the user; never pass `-f` (drop anyway)
without their explicit confirmation.

Never run `tam shutdown` — it kills every agent and the daemon.
