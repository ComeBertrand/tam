# Projects

A **project** is a goal and what serves it: tasks, chats and shells, kept together. One of its chats **supervises** it. You agree on the goal with the agent of that chat; it plans the tasks, starts their agents, follows them, answers their questions, and comes to you with what only you can decide. `tam ps` shows one row for the whole project, and the rest of your work stays readable next to it.

A project can also do no more than keep your work together: put what you have in it, and leave the agent of the supervising chat stopped.

On disk, a project has [its file](#the-projects-file) and nothing else. Closing it removes no task, no chat and no branch.

## Commands

```
tam project                    List the projects
tam project new NAME           Make one, supervised by a new chat on the current repository,
                               and attach to that chat
tam project new NAME -r REPO   ... on this repository's main checkout
tam project new NAME --chat CHAT
                               ... supervised by a chat that is there
tam project new NAME -p TEXT -d
                               ... start its agent on a prompt, without attaching

tam project show [NAME]        What it is and what is in it (default: where you are)
tam project add NAME ENTRY...  Put tasks, chats and shells in it, taken out of any other project
tam project remove ENTRY...    Take them out of their project
tam project set NAME --name N  Give it another name
tam project set NAME --supervisor CHAT
                               Have another chat supervise it
tam project set NAME --agents N
                               Let its agents have at most N of them run at once (default: 4)
tam project set NAME --branch BRANCH
                               Have its tasks start from this branch (--no-branch: no longer)
tam project allow NAME RULE... Let the agents of its tasks do this without asking you
                               (--supervisor: the one that supervises it; --off: no longer)
tam project close NAME         Close it: what is in it stays, on its own

tam ps NAME                    The tasks, chats and shells in it, with their status
tam new TASK --project NAME    Create a task in it (tam chat, tam shell: the same)
tam snooze NAME [WHEN]         Put it out of the list for a time (tam wake: bring it back)

NAME is the project's name or its id (p-…). ENTRY is a task's name, a chat's id or name, or a
shell's id. Every command takes --json.
```

In the [dashboard](dashboard.md#projects), `P` puts the selected task, chat or shell in a project, a new one or one that is there. A project is one row there too: `enter` opens it, and the list is then the project's alone; `esc` comes back.

## What is in a project

A task, a chat or a shell is in one project at most, and a project is in no other. These join a project by themselves:

- a task, a chat or a shell that an agent of the project creates: the supervising chat's agent, and any agent it started;
- what you create with `--project NAME`;
- a shell opened in the worktree of one of its tasks, or with `tam shell CHAT` where one of its chats runs.

`tam project add` moves any other one in. A shell in a task's worktree goes with its task, so it cannot be moved alone. When you [merge](tasks.md#merging-and-splitting-tasks) tasks, the merged one is where the task the others join was; a task split off stays in the project.

`tam ps` shows a row per project: its name, how many tasks it has, when something last happened in it, the chat that supervises it, and a status, the most urgent of what is in it. `tam ps NAME` lists its content as `tam ps` lists the rest. `tam ps --json` always has everything, each entry with its `project`.

## The supervising chat

It is an ordinary [chat](chats.md) on the main checkout of the project's main repository. You can start from a chat you already have: `tam project new NAME --chat CHAT`, or ask its agent to run `tam project new NAME`, which makes a project of its own chat. `tam attach`, `tam msg`, `tam run` and the other commands that take a chat take the project's name for the chat that supervises it, unless a task or a chat has that name.

While its project is open, it is never closed, neither by `tam close` nor for want of turns ([autoclean](chats.md#autoclean)): close the project first, or have another chat supervise it with `tam project set NAME --supervisor CHAT`.

### What its agent decides

Its agent takes the project to its goal through the agents of the tasks, and writes no product code itself. tam tells it so, with what follows, when its session starts (again on resume, `/clear` and compaction), and at its next step when its chat comes to supervise a project.

| It decides, without waiting for you | It leaves to you |
|---|---|
| The plan, once you agreed on the goal and on what done means: which tasks, in which order, which at the same time | A change of the goal, and a contradiction in it that changes what gets built |
| Technical choices | What only you, or other people, know |
| Choices of behaviour, interface, migration or scope within the goal: it marks these for your review in the project's file | What agents ask permission for, and the plans they submit |
| The answers to the agents' [questions](collaboration.md#questions) | Merging into the default branch or a release branch, the project's own branch included |
| The fixes, reviews and rebases to ask the agents for | Dropping a task with `--force` |
| Whether the project has [a branch](#the-projects-branch), and merging the finished tasks into it | Anything outside the project |

What waits on your answer waits; the rest of the project goes on.

Some of this tam also enforces, for agents that say who they are, as those tam starts do. The supervising agent drops tasks of its project only, and never with `--force`. No agent answers a permission request or a plan. In the project itself, the supervising agent may give it another name or a branch, add what is in no project yet and take out what is in its own; closing it, choosing who supervises it, how many agents run at once, [what they do without asking](#what-its-agents-do-without-asking), and moving something from one project to another, by a merge of tasks too, are yours. An agent of a project starts nothing in another one either, not even one more worktree for a task there.

### Your own instructions

What you want of every agent that supervises (what to ask you about, how you like reviews done, how to write a pull request) goes in `~/.config/tam/supervisor.md`, next to tam's [configuration](configuration.md). tam gives it to them with their role, each time their session starts. Keep it short: when the whole note would pass 9,000 characters, the agent is told to read the file instead.

### How it follows the work

It never polls. tam tells it how every agent of the project goes, also those it did not start, in messages that wake it: a turn that ended, with the agent's last message, a turn that failed, a question, an agent gone before its work was done (see [What the starter is told](collaboration.md#what-the-starter-is-told)). When another agent of the project started a task, both are told, and either may answer its questions. It is also told what you change in the project yourself: a task added, merged, split, dropped.

Once nothing in the project runs any more, and no message is on its way, tam tells it so after a minute, once: it goes on with what is left, or tells you that the goal is reached or what it needs from you. tam does not when the last word is yours to say, because you prompted its last turn or are looking at it.

It reads the worktrees of all the project's tasks without asking, and [the shells](shells.md#showing-a-shell-to-an-agent) open in the project. The other agents are told, when their session starts and when it changes, which project they are in, who supervises it and where its file is. They and the supervising agent write to each other without the [limits of messages](collaboration.md#messages).

If its agent stops, or exits, tam does not start it again: what happens meanwhile waits for it, and it is told where the project stands when it starts.

### How many agents at once

In place of those limits, a project has a number of agents that may run at once: 4, unless you say otherwise. It counts every agent of the project that runs, one at its prompt too, but not the one that supervises it. Past it, tam refuses `tam new` and `tam run` to an agent, before anything is created, and says which agents are at their prompt and could be stopped (`tam stop` keeps their session). What you start yourself counts too, but is never refused.

`tam project set NAME --agents N` sets it for one project, `agents` in the `[project]` section of the [configuration](configuration.md#projects) for all the others. Only you can.

### What needs you

While the supervising agent runs, an agent of the project that ended its turn, failed it or asks a question waits on that agent rather than on you. Its status is then dimmed (`◇ ready`, `? question`, `✗ error`), it does not count among those that need you, `a` in the [dashboard](dashboard.md#projects) passes it over, and you are not notified. You can still answer it: the first answer counts.

These still need you:

- a permission request, or a plan, of any agent of the project;
- the supervising agent, whatever it waits on: its own turns' ends are how it reports to you;
- the end of a turn you prompted yourself: you go on with that agent on your own;
- all of them, once the supervising agent no longer runs. You are notified of what waited on it when it ended by itself, not when you stopped it.

### What its agents do without asking

To finish its work, an agent usually has to push its branch and open a pull request, and Claude Code asks you first (in auto mode, it may refuse). The supervising agent cannot say yes for you: a message from an agent never counts as your permission. Say it once for the project instead:

```bash
tam project allow checkout 'Bash(git push origin {branch})' 'Bash(git push -u origin {branch})' \
  'Bash(git push --force-with-lease origin {branch})' 'Bash(gh pr create *)'
tam project allow checkout --supervisor 'Bash(gh pr merge *)'
```

A rule is one of Claude Code's [permission rules](https://code.claude.com/docs/en/permissions), as in `permissions.allow` of its settings. Nothing is allowed until you do so, and no agent can: the supervising agent only suggests what the plan needs. `tam project show` lists the rules, `--off` takes the ones you name away.

- **`{branch}`** is the branch tam made for the agent's task, so that agents push their own task's work and nothing else. An agent on any other branch gets no such rule, and asks you: one that was there before the task, here or on a remote (the default branch, a release branch, one that a dropped task left), the one of a worktree you adopted, or of a task made by an older tam, which did not record it. When one repository of a task had a branch of that name, none of the task's agents gets the rule: they go to each other's worktrees, where the same command would push that branch. If such a repository joins the task while an agent that has the rule runs, Claude asks you before that agent reads there. A yes for the session puts that branch in reach of the rule; after `tam stop` and `tam run`, the agent reads there without the rule. `tam new` fetches before it looks; when that fails, tam goes by the last fetch. A branch whose name a command could read as something else, such as `+main` or `a;b`, gets no such rule either: only letters, digits, `.`, `_`, `/` and `-` will do.
- **From the next start.** Claude Code takes them when it starts. For an agent that runs already, `tam stop`, then `tam run`, which resumes its session. tam tells each agent which ones it has, since a rule matches the command as it is typed.
- **Your settings still hold.** tam passes the rules to the agents of the project (`claude --settings`) and writes nothing in your settings. What these deny stays denied, and what they always ask is still asked. In auto mode, Claude Code leaves out rules that would allow any command, such as `Bash(*)`.
- **`--supervisor`** rules are for the supervising agent, which has none of the others. It has no branch of its own, so `{branch}` means nothing there: write which one.
- **A rule is as wide as it reads.** `Bash(gh pr merge *)` merges any pull request, into any branch: that the supervising agent keeps to the project's branch is its instructions, not the rule. Protect your default branch on the forge if that is not enough for you. Nor does Claude Code look at which repository a command runs in: `Bash(git push origin {branch})` also holds in a clone or a submodule inside the worktree.

[pi](pi.md) asks for no permission, so these rules do nothing for its agents.

## The project's branch

When the tasks have to land together, give the project a branch: one name, in each repository the project changes. Without one, each task ends with a pull request of its own, which you merge.

```bash
tam new checkout-v2 -r api -r web --no-start         # makes the branch, with a worktree to merge in
tam project set checkout --branch checkout-v2
```

The supervising agent does this itself when the plan needs it; so can you. From then on:

- **Tasks start from it.** `tam new` in the project branches from it instead of the default branch, or from `origin`'s copy when that one is ahead; `-s REF` still starts elsewhere. If a repository has no such branch, nothing is created, and the error says how to make it.
- **Their work goes there.** The agents of the project's tasks are told so: their pull requests target it, and they rebase on it. The dashboard compares their worktrees with it (`↑`, `↓`, `merged`).
- **The supervising agent merges them**, with your forge's command, else with git in a worktree that is on the branch, never in your main checkout. Before each merge it checks three things itself, whatever the task's agent says: the pull request targets the project's branch, CI passed on its last commit, and no review thread is open. Then it asks the agents still at work in that repository to rebase.

tam merges nothing itself, and these checks are instructions to an agent, not a lock.

The project ends when all its tasks are merged there, with one pull request per repository, from the project's branch to the default one. Each lists first the decisions marked for your review. You merge them.

`tam project set checkout --no-branch` takes this back: the branch stays in git, and the next tasks start from the default branch.

## The project's file

`~/.local/share/tam/projects/<id>/project.md` (or under `$XDG_DATA_HOME/tam`; `tam project show` prints its path) holds the goal, what done means, the tasks with their state, the decisions (which ones you should review) and what happened. The supervising agent updates it after each event, and must be able to go on from it alone after a compaction, a `/clear` or a restart. Every agent of the project reads it; only that one writes it.

It is yours to read and to correct: say so to the supervising agent when you do, since it may not read it again by itself.

Closing the project keeps the file if anything was written in it, in `projects/.dropped/`: `tam project close` says where.

## Snoozing a project

`tam snooze NAME` puts the whole project out of the list, as it does [a task](tasks.md#snoozing): its agents keep running, and it comes back at the time you gave, or as soon as one of its agents has something new for you or you type a prompt to one. The tasks and worktrees added to it meanwhile, by its agents or by you, do not bring it back. What you snoozed inside a project stays snoozed when the project comes back.

## Closing a project

`tam project close NAME` ends the project, not its work: its tasks, chats and shells stay as they are, back among the others, and running agents keep running (they are told that the project is closed). Its [file](#the-projects-file) is kept. `tam drop` and `tam close` clean them up as usual. The chat that supervised it is an ordinary chat again: its days before [autoclean](chats.md#autoclean) start when the project closes.
