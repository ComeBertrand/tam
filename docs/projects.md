# Projects

A **project** keeps the tasks, chats and shells of one goal together: `tam ps` shows one row for all of them, and the rest of your work stays readable next to it. One of its chats **supervises** it: that is where you say what you want, and what its agent starts becomes part of the project.

A project owns nothing on disk. Closing it removes no task, no chat and no branch.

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

It is an ordinary [chat](chats.md) on the main checkout of the project's main repository. While its project is open, it is never closed, neither by `tam close` nor for want of turns ([autoclean](chats.md#autoclean)): close the project first, or have another chat supervise it with `tam project set NAME --supervisor CHAT`.

You can start from a chat you already have: `tam project new NAME --chat CHAT`, or ask its agent to run `tam project new NAME`, which makes a project of its own chat.

`tam attach`, `tam msg`, `tam run` and the other commands that take a chat take the project's name for the chat that supervises it, unless a task or a chat has that name.

An agent can change little of a project, and only the agent of the supervising chat: it renames its project, adds what is in no project yet, and takes out what is in its own. Closing a project, giving it another supervisor and moving something from one project to another are yours. An agent of a project starts nothing in another one either, not even one more worktree for a task there.

## Snoozing a project

`tam snooze NAME` puts the whole project out of the list, as it does [a task](tasks.md#snoozing): its agents keep running, and it comes back at the time you gave, or as soon as one of its agents has something new for you or you type a prompt to one. The tasks and worktrees added to it meanwhile, by its agents or by you, do not bring it back. What you snoozed inside a project stays snoozed when the project comes back.

## Closing a project

`tam project close NAME` ends the project, not its work: its tasks, chats and shells stay as they are, back among the others, and running agents keep running. `tam drop` and `tam close` clean them up as usual. The chat that supervised it is an ordinary chat again: its days before [autoclean](chats.md#autoclean) start when the project closes.
