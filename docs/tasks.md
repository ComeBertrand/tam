# Tasks

A **task** is a named unit of work. tam creates a git worktree for it, on a branch named after the task, starts an agent there (Claude Code, or [pi](pi.md)), and `tam drop` cleans it up.

A **member** is a task's worktree, with at most one agent session. A task can hold several members, one per repository, for work spanning e.g. a backend and a frontend: `tam new feat -r api -r web` creates both worktrees, on branch `feat`, and starts an agent in each. Members have a stable id, which is also their agent's id (`$TAM_AGENT_ID`), and a short name within the task: the repository name. Name one as `TASK/MEMBER`; a bare task name means its only member.

## Status

**Status is always derived**, never stored. tam checks the daemon (is an agent running?), the filesystem (does the worktree exist?), git (does the branch exist?), and activity timestamps (is the task stale?) every time you look.

| Status | Meaning |
|---|---|
| `● run` | Agent producing output |
| `◆ ready` | Agent waiting for user prompt |
| `◈ ready` | Its turn is over, but something it started goes on and will give it another (see [Work in the background](#work-in-the-background)) |
| `◇ ready` | Agent waiting for user prompt, its last result [seen](#results-you-have-seen), or for the agent that [supervises its project](projects.md#what-needs-you) |
| `▲ block` | Agent, or a subagent of it, waiting for permission (or plan approval) |
| `? question` | Agent asked the user a question ([`tam ask`](collaboration.md#questions) lists them) |
| `✗ error` | Agent's last turn failed (API error, rate limit…) |
| `○ idle` | No agent running, task exists |
| `◌ stale` | No activity for 30 days |
| `∅ gone` | Worktree deleted outside tam, or no longer a worktree |

### Work in the background

An agent can end its turn and leave something going: a test run, a subagent, a monitor, a wake-up it scheduled for itself. When that ends, or comes, the agent starts another turn without you. Until then it is not done, and its `ready` is `◈`: dimmed in the dashboard, which says what goes on and does not count it among those that need you. You are not notified, `tam wait` goes on waiting, and a [chat](chats.md#autoclean) is not closed.

This lasts ten minutes at most, since a development server never ends: a command or subagent holds the agent back for ten minutes from the end of the first turn that left it running, a wake-up only if it comes within ten minutes of the turn's end, a schedule that repeats never. After that the agent is `◆ ready` like any other, and you are notified; the pane's bottom border goes on saying what still runs.

Claude Code tells tam what it leaves behind; pi does not, so a pi agent is `◆ ready` as soon as its turn ends. Claude Code says nothing when you stop such a command by hand: the agent stays `◈` until its ten minutes are up, or you prompt it.

### Results you have seen

An agent whose turn is over needs you until you have seen how it ended. After that its `ready` is `◇`: dimmed in the dashboard, below the agents at work, and no longer counted among those that need you. The end of its next turn makes it `◆` again.

You have seen it when:

- you attached to the agent, typed into its pane or scrolled it, then or while its turn ended;
- the dashboard's pane showed it for three seconds, with the focus on the dashboard's window and no dialog open;
- you ran `tam result`, or `tam msg --wait` gave you its answer.

An agent that reads another's result changes nothing, nor does `tam wait`, whose output is for a script. A question, a permission and a failed turn need you until you deal with them, seen or not.

In a [project](projects.md#what-needs-you), while the agent of the supervising chat runs, what its other agents end, ask or fail is for that agent: it is dimmed in the same way, and does not count among what needs you. A permission always does.

## Commands

```
tam new NAME                   Create task: branch NAME and its worktree, in the current repo,
                               and start its agent, attached
tam new NAME --no-start        ... without starting an agent
tam new NAME -s REF            Branch from a specific ref
tam new NAME -p TEXT           Start its agent on a prompt
tam new NAME -d                Don't attach to the agent (--json: print a receipt)
tam new NAME -r REPO -r REPO   ... in each of these repositories instead (one member each)
tam new NAME -r REPO --join    Add a worktree in another repository to the task NAME
tam new -r REPO --join         ... to the task of the agent that runs it
tam new NAME --brief REF       Give the task a brief: a URL, a ticket id or a path (tam brief)
tam new NAME --project PROJECT Create it in a project

tam run NAME                   Start the task's agent, resuming its current session
tam run NAME --new-session     Start a new session instead
tam run NAME --session ID      Resume a given agent session
tam run NAME -p TEXT -d        On a prompt, without attaching (--json: print a receipt)

tam stop NAME                  Kill the task's agents (task persists)
tam stop                       Resolve the member from the current directory

tam attach NAME                Full-screen attach to running agent
tam attach                     Resolve from current directory

tam drop NAME                  Stop agents + remove worktrees + forget task
tam drop NAME -b               Also delete the git branches
tam drop NAME -f               Drop even if work would be lost
tam drop TASK/MEMBER           Drop one member only (its agent, its worktree)

tam adopt [PATH]               Make a worktree created outside tam a task
tam adopt PATH -n NAME         ... named NAME (default: its branch)
tam adopt PATH --join TASK     ... or a new member of an existing task
tam repair NAME                Recreate a worktree deleted outside tam
tam approve [REPO]             Approve the commands REPO's .tam.toml runs in new worktrees

tam merge INTO FROM... [--name NAME]
                               Move the members of tasks FROM into task INTO (FROM tasks go),
                               named NAME from then on
tam split TASK/MEMBER [NAME]   Move one member out into a task of its own (default: its branch)

tam snooze NAME [WHEN]         Put the task (or a chat, or a project) out of the list for a time
tam wake NAME                  Bring it back

tam diff NAME --turn           Show what the task's agent changed in its last turn
tam diff NAME --turn N         ... in turn N
tam diff NAME --turn -- ARGS   ... with these options and paths for git diff (--stat)

NAME is a task name, or TASK/MEMBER for one member of the task.
```

## Creating a task

`tam new` names a repository by a path to it (or to any directory in it), or by its name as `tam ls` and `tam pick` show it (e.g. `api`, or `api (work)` when two repositories share a name). A new branch starts from the repository's default branch, as `origin` has it (tam fetches first) when your local one is only behind; when your local one has commits `origin` does not, it starts from yours, and `tam new` says so if `origin` has others too. In a [project that has a branch](projects.md#the-projects-branch), it starts from that one instead, by the same rule. `-s REF` starts it elsewhere. It is all or nothing: every repository is checked first (branch free, worktree directory free, the project's branch or `-s REF` present), and if a worktree still cannot be created, the ones created before it are removed again, with the branches created for them. What cannot be removed without losing work is kept, and the error says where. With several repositories, `tam new` starts an agent in each (`-p`: each gets the prompt) and attaches to the first one's (with `-d`, or without a terminal, it attaches to none and prints how to); `tam run`, `tam attach` and the dashboard's pane act on one member (`NAME/REPO`); `tam stop` and `tam drop` act on the whole task, or on one member given as `NAME/REPO`. Git runs in the environment of the `tam` command that asked (checkout hooks and filters such as git-lfs see your `PATH`), for `tam repair` too.

With `auto_init`, the commands of a `.tam.toml` tracked by git must be approved first, or nothing is created: see [Approving the commands](configuration.md#approving-the-commands).

### Adding a repository to a task

`tam new NAME -r REPO --join` creates one more worktree, on the branch NAME of REPO, as a new member of the task. The agents already in the task learn of it at their next prompt or tool call: who joined, where, and how to reach it. They can read its worktree at once, as the new member's agent can read theirs (see [Reading each other's worktrees](collaboration.md#reading-each-others-worktrees)).

An agent can leave NAME out: the worktree joins its own task, on the branch named after the task. You, a shell and a chat's agent have to name the task.

## Dropping a task

`tam drop` checks first: it refuses when uncommitted changes would be lost, or, with `-b`, commits that no other branch, tag or remote branch holds. That includes what your own `git status` may not show: untracked files when `status.showUntrackedFiles` is `no`, edits to files marked `assume-unchanged` or `skip-worktree`, and the work in repositories inside the worktree (submodules, and repositories in ignored directories): their uncommitted changes, their stashes, and commits on none of their remote's branches, since those go with the worktree even when its branch is kept. Other ignored files (build output) never count, nor does a dependency a build tool cloned and nothing changed. It lists what would be lost and, on a terminal, asks before going on. If a worktree cannot be removed, the task is kept. The [shells](shells.md) open in its worktrees are closed first, never a reason to refuse: `tam drop` says how many.

On Linux with systemd, a drop also ends whatever the task's agents and shells left running in the background, even detached (`setsid`, `nohup`, a `tmux` server or an application started from there): each of them runs in a systemd scope of its own (`systemctl --user list-units 'tam-*'`), and the drop kills what is left in it. Only a drop does: `tam stop` and closing a shell leave detached processes alone. What another service runs for you (a container, a `systemd-run` unit) is not included. On macOS, without systemd, or when the tam daemon was started outside your systemd user session (from an ssh session, for example), detached processes survive a drop.

## Worktrees deleted outside tam

The daemon checks every task's worktree against git (`git worktree list`) when it starts and every 10 seconds. A worktree deleted outside tam (`rm -rf`, `git worktree remove`) shows as `gone` in `tam ps` and the dashboard, with what can be done. `tam repair` recreates it on its branch: only if the branch still exists, is checked out nowhere else, and git's leftover registration of the directory (if any) has no staged changes. `tam drop` forgets the task. A worktree switched to another branch is not gone; `tam ps` notes the switch. tam only looks: nothing is recreated or removed unless you ask.

## Adopting a worktree

`tam adopt` takes over a worktree made by hand (`git worktree add`), from the worktree or any directory in it: it must be a linked worktree (not the main checkout) on a branch. From then on it is a task like any other: `tam drop` removes it.

## Merging and splitting tasks

`tam merge` and `tam split` change which task a member belongs to, and nothing else: worktrees, branches, sessions, run history, messages and running agents stay as they are. Started as two tasks, a backend and a frontend become one with `tam merge backend frontend`: the members of `frontend` join `backend` after its own, and `frontend` is gone. A member keeps its short name (its repository) unless the task has one by that name already; it is then `<repo>-<branch>`. Names through a task merged away (`frontend`, `frontend/web`) no longer resolve; member ids still do. `tam split backend/web` is the inverse: the member goes to a new task named after its branch, or NAME when a task has that name already. The only member of a task cannot be split out of it. Neither runs while one of the tasks is being dropped. Running agents of the members involved learn of it at their next prompt or tool call: what changed, then their task and peers as they are now (an idle agent is not woken for it). Other agents are not told; `tam peers` shows their peers. A task split off starts with the local `brief.md`.

The merged task has the name of INTO, or the one `--name` gives: a new one, or that of one of the tasks merged (`tam merge backend frontend --name checkout`). Another task's name is refused. The name is the task's alone: worktrees and branches keep theirs.

The merged task keeps INTO's [brief](collaboration.md#brief) and directory. The directory of each task merged into it is moved in its scratch directory, as `scratch/from-<task>/`: the `brief.md` its members wrote, their notes, and in `reference.txt` the brief you had given it, if it had one. A directory nothing was written in is removed. Under another name, the task's directory moves with it, and the agents are told the new path. A Claude agent that runs then has to ask before it reads or writes there, until its next start: Claude Code takes the directories an agent may use when it starts.

In the [dashboard](dashboard.md#merging-and-splitting), mark tasks with `space`, then `M` on the one they join; `S` splits off the member the pane shows.

## Snoozing

`tam snooze NAME WHEN`, or `z` in the [dashboard](dashboard.md#snoozing), puts a task, a [chat](chats.md) or a whole [project](projects.md#snoozing-a-project) out of the way for a time: the dashboard folds it away, and `tam ps` lists it apart, at the end. Its agents keep running, and no [notification](configuration.md#notifications) is sent about them. WHEN is one of:

- `30m`, `3h`: from now;
- `tomorrow`, `monday` (the next one), `3d`, `2w`, `2027-01-04`: that day at 9:00, or at a time that follows (`tam snooze fix monday 14:00`);
- `14:00`: today, or tomorrow when it is past;
- nothing: no end.

It comes back before that when something new needs you: one of its agents asks a question or a permission, fails its turn, or crashes. What an agent waited on already when you snoozed it does not bring it back, nor does a turn that ends: the result is there when you come back to it. It also comes back when you type a prompt or an answer to one of its agents, when you add a repository to the task, and with `tam wake NAME`. Looking at it, or `tam msg`, does not.

A snooze is for a whole task, never for one of its members. A task merged into another stays snoozed only if both were, until the earlier of the two; a member split off is awake.

## What a turn changed

`tam diff NAME --turn` shows what the task's agent changed in its last turn, as a patch in your git pager: edits, committed or not, and new files that git does not ignore, but not what was there before its prompt. `--turn 3` is for the third one. Without NAME, it is for the worktree you are in. What follows `--` goes to `git diff`: `tam diff fix --turn -- --stat`, `tam diff fix --turn -- src/`. A chat has no turns to show, since it shares its checkout with whoever else works there.

tam takes a snapshot of the worktree at each prompt, yours or another agent's, that finds the agent waiting for one. A turn's changes are what differs between its snapshot and the next turn's, or for the last turn, the worktree now. So:

- what you tell an agent while it works, or within seconds of interrupting it, belongs to the turn that runs, and so does what its [background work](#work-in-the-background) gives it to do afterwards;
- what you change in the worktree yourself after the prompt is shown with the rest, and so is what a pull, a rebase or a switch to another branch brings in;
- of a submodule, only a change of commit is shown; edits to files marked `assume-unchanged` or `skip-worktree` are not.

The snapshots are in `~/.local/share/tam/turns` (or `$XDG_DATA_HOME/tam/turns`), readable by you alone. Nothing of them is in the repository: no branch, no ref, nothing a push could send. Each holds only what the repository does not have, so a snapshot older than two weeks may lack a file you staged then changed again before you committed it (git forgets those): `tam diff` then fails. tam keeps the last 10 turns of a member ([`[turns] keep`](configuration.md#configtoml)), until it is dropped.

An agent starts on its prompt once its snapshot is taken: a few hundredths of a second in most repositories, a quarter of a second with a hundred thousand files. It never waits for more than a second: a snapshot that takes longer goes on while the agent works, and `tam diff` says that it may lack its first changes. Git takes it in the agent's environment, so filters such as git-lfs are found as they are for the agent; a file of git-lfs shows as its pointer, the hash and size of its content. tam gives up when more than 20,000 files or 50 MB are changed or new, or after 30 seconds, and `tam diff` says that too. A new file over 5 MB does not count: tam only notes its size and when it changed.

## Seeing what runs

```
tam ps                         Projects, chats, shells on main checkouts, then the task
                               table with computed status, a row per member of a task
                               with several, and its shells below it; last, what is
                               snoozed, and when it comes back (WAKES)
tam ps PROJECT                 What is in a project, which has one row above
tam ps --json                  Machine-readable output

tam ls                         Discover repositories and worktrees
tam ls PATH                    Discover under a specific directory

tam pick                       Fuzzy repository picker (prints selected path)
tam pick -F "dmenu -l 20"     Use a custom finder instead of fzf
```

## The daemon and setup

The daemon owns the agents and shells. It starts on the first command that needs it and shuts down after 30 seconds with no agent, shell or client: there is nothing to manage.

```
tam init                       Remove the Claude hooks older versions installed globally
tam shutdown                   Stop all agents and kill the daemon
tam status                     Check if the daemon is running
```
