# Agents working together

The members of a task are peers: each agent knows the others (their names, repositories and worktrees), reads their worktrees, reaches them with `tam msg`, and works from the task's shared brief. You can message any agent too, without attaching.

## Messages

```
tam msg NAME TEXT              Send a message to the member's agent (TEXT or stdin)
tam msg NAME TEXT --wait       ...and print its reply (--timeout SECS, default 90)

tam history NAME               The task's agent runs and messages
tam peers                      The other members of your task, what their agents do, and the
                               shells open in their worktrees and yours
tam peers --all                ...of every task (--json: machine-readable)
```

An agent gets a message right away: when idle it wakes up, when busy it reads it at its next step (once what it waits on, a permission or a [question](#questions), is answered: `tam msg` then says so). A member with no running agent gets it when its next agent starts. Sent from inside an agent tam started, a message comes from that agent, which the recipient can answer with `tam msg`; otherwise it comes from you. The reply `--wait` prints is the recipient's next message back, or its response at the end of the turn that got the message. Two agents answering each other are stopped after 6 messages, until you prompt one of them; an agent sends at most 20 messages per 10 minutes. Neither holds between the agent that supervises a [project](projects.md#how-it-follows-the-work) and the project's others.

## What an agent knows

An agent tam starts knows its task. It is told when its session starts (again on resume, `/clear` and compaction): its task, its name, the other members with their repositories and worktrees, and the task's brief and scratch directory (see [Brief](#brief)), so a backend and a frontend session can agree on an API without you relaying. With other members in the task, it is also told how to share the work: do its own worktree's part and leave the others' to them; message a peer before it changes something the peer's part depends on (an API, a schema, a shared name), when it is blocked on that part, and when something the peer waits on is done; ask it about its side before asking you; and say what a message refers to, since a peer does not see its session. In a [project](projects.md), it is told which one, who supervises it and where its file is. When a member joins its task (`tam new --join`, `tam adopt --join`), `tam merge` or `tam split` changed the task, or the task was put in a project or taken out, it is told at its next prompt or tool call: what changed, then all of the above as it is now (an idle agent is not woken for it). It also has its member id in `$TAM_AGENT_ID`, and `tam peers` for what changed since. It can also read [the shells you open](shells.md#showing-a-shell-to-an-agent) in its task's worktrees, with `tam output`. From an agent, `tam msg`, `tam run`, `tam stop`, `tam attach` and `tam split` take the short name of another member of its task (`tam msg frontend ...`), unless a task has that name; `tam peers` prints the name that works from where you run it (`TASK/MEMBER` from outside the task).

## Who started a task

When an agent runs `tam new`, tam records it as the starter of the members it creates (also with `--join`; none when you run it, or from a shell or the dashboard). The new agent is told when its session starts who started it and how to reach it, as long as that one is still there: a chat may be closed, a task dropped. The starter is told, when its own session starts again, which of the members it started are still there. `tam peers` says who started the member you run it from; `tam ps --json` has it for every member (`by`).

### What the starter is told

tam tells the starter how the agents of the members it started go, in a [message](#messages) that wakes it, so that it can end its turn instead of polling them. It tells the agent that supervises a [project](projects.md#how-it-follows-the-work) the same of every agent of the project, whoever started it.

| When | What it is told |
|---|---|
| A turn ends | The agent's last message (past 4,000 characters, its start and the `tam result` command that prints all of it), and what still goes on: work of the agent's [in the background](tasks.md#work-in-the-background), tasks it started itself |
| A turn fails | Why: a usage limit, an API error |
| The agent asks you a question | The question and its options, once you are not looking at that agent, and the command that [answers it](#questions), for when you told the starter enough to do so. A permission request is not told: it is between you and the agent |
| The agent ends before its work does | That it exited, or that you or another agent stopped or dropped it |

For more than the agent's last message, the starter can run `tam diff NAME --turn`, which shows [what the turn changed](tasks.md#what-a-turn-changed).

The end of a turn is told two seconds after it, or once what the agent left in the background is over (ten minutes at most): when another turn starts meanwhile, only that one is told. Some of it is not told, or not in full:

- The turns you prompt yourself, once the starter has a result: you go on with that agent on your own. When you step in before that, the next result still goes to the starter; so does the next one after each message the starter sends.
- What the starter did or read itself: it stopped or dropped the agent, or ran `tam result`, `tam wait --json` or `tam msg --wait`.
- What the agent wrote to its starter itself in that turn, with `tam msg`: only that the turn ended.
- What is over before the starter reads it: a question already answered, a result a newer one follows, or that of an agent whose task it dropped since. The message is taken back.

Reports are messages from the member, marked as tam's: `tam history` lists them, they wait for the starter's next agent when it runs none, and the limits of messages hold for them too (but between the agent that supervises a project and the project's others). An agent and what it started go back and forth 6 times at most, then wait for you to prompt one of them; starting an agent on a prompt counts as a message to it. A report over a limit is kept until it may go; an agent that goes on starting others past it is told by `tam new` to wait for them itself. A [snoozed](tasks.md#snoozing) task reports like any other.

## Questions

```
tam ask                        The questions agents wait on, the oldest first
tam ask read NAME              One of them, with its options and how to answer it
tam ask answer NAME ANSWER...  Answer it
```

An agent that asks you a question stops until it has the answer. Give it in the agent's terminal (`a` in the dashboard goes there), or from any shell with `tam ask answer`: the first answer counts, and the agent goes on with either in the same way.

NAME is the question's id, as `tam ask` prints it, or whose question it is: a task, `TASK/MEMBER` or a chat. With the id, the answer reaches that question or nothing; with a name, it is for whatever that agent asks now.

Give one ANSWER per question, in order: Claude Code may ask up to four at once. An ANSWER is an option's number, its text, or your own words. Where a question takes several options, separate them with commas, your own words last: `tam ask answer fix-auth 2 "1,3, and the docs"`.

An agent can answer too, but only a question of an agent it [started](#who-started-a-task), or of its project when it [supervises](projects.md#the-supervising-chat) one. The one that asked is told whose answer it got. While you are at its terminal (attached, typing into its pane or scrolling it), the answer is yours and the other agent's is refused. An agent's answer counts as a message in the [limits above](#messages), and does not bring back a [snoozed](tasks.md#snoozing) task.

`tam ask` is for questions only. You approve a permission request or a plan in the agent's terminal: no tam command does it, and the daemon refuses it from an agent. This holds for agents that say who they are, as those tam starts do; it does not stop a program that runs as you and hides it.

A dialog of a pi extension and a question an MCP server asks are listed without an id: only the agent's terminal takes the answer.

## Brief

```
tam brief [NAME]               The task's brief and scratch directory
tam brief NAME --set REF       Make REF the brief: a URL, a ticket id, a path
tam brief NAME --local         Make the local file brief.md the brief again
```

The members of a task work from one brief: the reference you give with `tam new --brief REF` or `tam brief --set REF` (a URL, a ticket id, a path; tam neither fetches nor reads it), else the file `brief.md` in the task's directory (`~/.local/share/tam/tasks/NAME/`, or under `$XDG_DATA_HOME/tam` when it is set), which tam starts with a heading per member. Next to it, `scratch/` is a directory the members share for transient notes. An agent is told both when its session starts, and how to write in the brief: under its own heading, and what the members agree on (an API shape, a name) under `Shared`, so that two agents do not overwrite each other's part. A changed brief reaches running agents at their next session start (resume, `/clear`, compaction); `tam peers` shows the current one. A pattern in the configuration can turn a ticket id into its URL and into the agents' start prompt (see [Brief patterns](configuration.md#brief-patterns)). Dropping the task removes its directory: a `brief.md` the members wrote in is kept in `~/.local/share/tam/tasks/.dropped/`, and `tam drop` says where. [Merging tasks](tasks.md#merging-and-splitting-tasks) keeps the brief of the one the others join; theirs are in its `scratch/from-<task>/`, and a drop keeps the ones written in too.

## Reading each other's worktrees

An agent can also read the other members' worktrees without asking, but not edit them. For Claude Code, tam adds them to the session's directories with a rule denying edits there, which covers Claude's file tools and the file commands it recognises in shell commands, not every program a command may run. For [pi](pi.md), tam's extension refuses pi's `edit` and `write` tools there; its bash still writes. The agent that supervises a [project](projects.md) reads the worktrees of all its tasks in the same way.

A worktree that came after the agent started (a member joined its task, a task its project) is readable at once too: when Claude asks to read a file there, tam answers itself, for the rest of the session (it leaves the answer to you in [one case](projects.md#what-its-agents-do-without-asking): an agent allowed to push its own branch, and a repository that had a branch of that name before). Edits there are refused from then on; an agent that asks nothing (Claude in auto mode, pi) is refused them from its next start.

A rule of yours that has Claude ask before it reads some files still has it ask you, but for the first request in a worktree that came later: tam cannot tell that one from any other, and answers it.

The task's directory is open to the agent as its worktree is (for Claude, edits there follow its permission mode).

## One prompt, several repositories

With several repositories, every agent starts on the same prompt (`-p`, or the pattern's): each one is told its own repository and its peers, and takes its part of the brief. To tell one member more, `tam msg TASK/MEMBER`.
