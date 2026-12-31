use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "tam",
    about = "Terminal agent multiplexer — manage units of work, not just processes"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum SkillCommand {
    /// Install the skill for the sessions tam does not start, or update it
    ///
    /// In Claude Code's directory ($CLAUDE_CONFIG_DIR, else ~/.claude), as a
    /// plugin among its skills: skills/tam. Run it again after an upgrade of
    /// tam. A skill you made there, or changed, is left alone, unless
    /// --replace.
    Install {
        /// Put tam's in place of a skill made or changed by hand, which is
        /// kept next to Claude Code's skills
        #[arg(long)]
        replace: bool,
    },
}

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// List the projects (the default)
    List {
        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Make a project, with the chat that supervises it
    ///
    /// Run by a chat's agent, that chat supervises it. Else a new chat does,
    /// on a repository's main checkout: its agent is started, then attached;
    /// or the one --chat names, which may be part of another project but
    /// supervise none.
    New {
        /// Its name: unique among projects, and no task's nor other chat's
        name: String,

        /// The repository of the new chat: a path to it, or its name as `tam
        /// ls` shows it (default: the current one)
        #[arg(short, long, value_name = "REPO")]
        repo: Option<String>,

        /// Have this open chat supervise it: its id or name
        #[arg(long, conflicts_with_all = ["repo", "prompt"])]
        chat: Option<String>,

        /// Start the new chat's agent on this prompt
        #[arg(short, long, value_name = "TEXT")]
        prompt: Option<String>,

        /// Don't attach to the agent (never attaches without a terminal)
        #[arg(short, long)]
        detach: bool,

        /// Print the project as JSON instead of attaching (see README,
        /// Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Show a project: the chat that supervises it, and what is in it by
    /// name (tam ps PROJECT says how it goes)
    Show {
        /// Its name or id (default: the project of the agent tam started,
        /// else of the task whose worktree is the current directory)
        name: Option<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Put tasks, chats and shells in a project
    ///
    /// Each is in one project at most: it leaves the one it was in. A shell
    /// in a task's worktree goes with its task. An agent does so for the
    /// project it supervises, with what is in no other.
    Add {
        /// The project's name or id
        name: String,

        /// A task's name, a chat's id or name, or a shell's id
        #[arg(value_name = "ENTRY", required = true)]
        entries: Vec<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Take tasks, chats and shells out of their project
    Remove {
        /// A task's name, a chat's id or name, or a shell's id
        #[arg(value_name = "ENTRY", required = true)]
        entries: Vec<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Change a project
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true)))]
    Set {
        /// The project's name or id
        project: String,

        /// Give it another name
        #[arg(long, group = "change")]
        name: Option<String>,

        /// Have another chat supervise it: its id or name (it joins the
        /// project; the one that did stays in it)
        #[arg(long, value_name = "CHAT", group = "change")]
        supervisor: Option<String>,

        /// How many of its agents may run at once, the one that supervises it
        /// apart (default: [project] agents in the config, else 4): past
        /// that, its agents start no other. What you start counts, but is
        /// never refused
        #[arg(long, value_name = "N", group = "change",
            value_parser = clap::value_parser!(u32).range(1..))]
        agents: Option<u32>,

        /// Give it a branch, the same name in each repository it changes: the
        /// tasks started in it from then on start from it, to be merged there
        #[arg(long, group = "change", conflicts_with = "no_branch")]
        branch: Option<String>,

        /// Take its branch away: its tasks start from the default branch
        #[arg(long, group = "change")]
        no_branch: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Let a project's agents do something without asking you
    ///
    /// RULE is a permission rule as Claude Code's settings take it: a tool,
    /// alone or with what it may be used for. The agents of the project's
    /// tasks get it when they start (those that run now, at their next
    /// start), and tam project show lists what they have. Your own settings
    /// still hold: what they deny stays denied. Only you allow something: no
    /// agent does.
    Allow {
        /// The project's name or id
        name: String,

        /// A rule, in quotes: 'Bash(gh pr create *)'. {branch} in it is the
        /// branch tam made for the agent's task: 'Bash(git push origin
        /// {branch})'. Not given where there was one of that name before
        #[arg(value_name = "RULE", required = true)]
        rules: Vec<String>,

        /// Give it to the agent that supervises the project instead
        #[arg(long)]
        supervisor: bool,

        /// Take these rules away again
        #[arg(long)]
        off: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Close a project: what is in it stays, on its own
    ///
    /// No task, chat or shell is closed and no agent stops. The project's file
    /// is kept if anything was written in it.
    Close {
        /// The project's name or id
        name: String,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AskCommand {
    /// List the questions agents wait on, the oldest first
    List {
        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Show a question with its options, and how to answer it
    Read {
        /// The question's id (tam ask list), or whose it is: a task name,
        /// TASK/MEMBER, a member id, or a chat's id or name
        name: String,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Answer a question
    ///
    /// The agent goes on with it, as with an answer given in its terminal.
    /// By the question's id, the answer reaches that question or none; by
    /// a name, whatever the agent asks now.
    Answer {
        /// The question's id (tam ask list), or whose it is: a task name,
        /// TASK/MEMBER, a member id, or a chat's id or name
        name: String,

        /// The answer to each question it asks, in order: an option's
        /// number or text (several separated by commas, where it takes
        /// several), or your own words
        #[arg(value_name = "ANSWER", required = true)]
        answers: Vec<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create a new task: a worktree on branch NAME in the current repository,
    /// or in each --repo, and start an agent in each
    ///
    /// All or nothing: if one worktree cannot be created, those created
    /// before it are removed again. With several repositories, the agent of
    /// the first one is attached; name the others as NAME/<repo>.
    New {
        /// Task name, also the name of its branch (with --join, an agent can
        /// leave it out: its own task)
        #[arg(required_unless_present = "join")]
        name: Option<String>,

        /// Branch from a specific ref (default: the branch of the project the
        /// task is part of, if it has one, else the repository's default
        /// branch; origin's when the local one is only behind it)
        #[arg(short, long)]
        source: Option<String>,

        /// Don't start an agent after creating the task
        #[arg(long)]
        no_start: bool,

        /// Start the agent on this prompt (each agent, with several
        /// repositories)
        #[arg(short, long, value_name = "TEXT", conflicts_with = "no_start")]
        prompt: Option<String>,

        /// Don't attach to the agent (never attaches without a terminal)
        #[arg(short, long)]
        detach: bool,

        /// Print a JSON receipt instead of attaching (see README, Scripting)
        #[arg(long)]
        json: bool,

        /// Repository to create a worktree in (repeatable; default: the
        /// current one): a path to it, or its name as `tam ls` shows it
        #[arg(short, long = "repo", value_name = "REPO")]
        repo: Vec<String>,

        /// Add the worktrees to the existing task NAME instead (the agents
        /// already in it are told who joined)
        #[arg(long)]
        join: bool,

        /// What the task's members work from: a URL, a ticket id or a path
        /// (expanded by [[brief.patterns]] in the config; default: the file
        /// brief.md in the task's directory, see tam brief)
        #[arg(long, value_name = "REF", conflicts_with = "join")]
        brief: Option<String>,

        /// Make the task part of this project: its name or id (default: the
        /// project of the agent that runs this, if any)
        #[arg(long, conflicts_with = "join")]
        project: Option<String>,
    },

    /// Start an agent in a task (or a chat), resuming its current session
    ///
    /// The current session is the last one the agent had a turn in. A chat
    /// always resumes its own: --new-session and --session are for tasks.
    Run {
        /// Task name, TASK/MEMBER, or a chat's id or name (resolved from
        /// current directory if omitted)
        name: Option<String>,

        /// Start a new session (it becomes current once you use it; not for
        /// a chat)
        #[arg(long, conflicts_with = "session")]
        new_session: bool,

        /// Resume this agent session instead of the current one (not for a
        /// chat: tam chat --session makes another chat)
        #[arg(long, value_name = "ID")]
        session: Option<String>,

        /// Initial prompt text (same as --prompt)
        prompt: Option<String>,

        /// Extra arguments passed to the agent command
        #[arg(last = true)]
        args: Vec<String>,

        /// Start the agent on this prompt
        #[arg(
            short = 'p',
            long = "prompt",
            value_name = "TEXT",
            conflicts_with = "prompt"
        )]
        prompt_option: Option<String>,

        /// Don't attach to the agent (never attaches without a terminal)
        #[arg(short, long)]
        detach: bool,

        /// Print a JSON receipt instead of attaching (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Stop the agents of a task (or of one member: TASK/MEMBER), or a
    /// chat's agent (the chat stays: tam run resumes it); or close a shell
    ///
    /// Closing a shell hangs it up: what runs in it stops. Nothing on disk
    /// changes.
    Stop {
        /// Task name, TASK/MEMBER, a chat's id or name, or a shell's id
        /// (resolved from current directory if omitted)
        name: Option<String>,
    },

    /// Attach to a running agent, or to a shell
    Attach {
        /// Task name, TASK/MEMBER, a chat's id or name, or a shell's id
        /// (resolved from current directory if omitted)
        name: Option<String>,
    },

    /// Stop a task's agents, remove its worktrees and forget it
    ///
    /// Refuses when uncommitted changes would be lost, or with -b commits no
    /// other branch holds, unless confirmed or forced. TASK/MEMBER drops one
    /// member alone (its agent, its worktree); the last one takes the task.
    Drop {
        /// Task name, or TASK/MEMBER
        name: String,

        /// Also delete the worktrees' git branches
        #[arg(short, long)]
        branch: bool,

        /// Drop even if uncommitted changes or unmerged commits are lost
        #[arg(short, long)]
        force: bool,
    },

    /// Make a worktree created outside tam a task (or a member of one)
    ///
    /// The task owns the worktree from then on: dropping it removes the
    /// worktree, as for any task.
    Adopt {
        /// The worktree, or a directory in it (default: the current directory)
        path: Option<PathBuf>,

        /// Task name (default: the worktree's branch)
        #[arg(short, long, conflicts_with = "join")]
        name: Option<String>,

        /// Add the worktree to this existing task instead
        #[arg(long)]
        join: Option<String>,
    },

    /// Approve the commands a repository's .tam.toml runs in new worktrees
    ///
    /// Needed for a .tam.toml git tracks: a pull can change it. Shows the
    /// commands and asks, once until they change. tam new, tam repair and the
    /// dashboard ask too. Without a terminal, or from an agent, tam new and
    /// tam repair refuse and create nothing.
    Approve {
        /// Repository: a path, or its name as tam ls shows it (default: the
        /// current one)
        repo: Option<String>,
    },

    /// Recreate the worktree of a task (or of one member: TASK/MEMBER) that
    /// was deleted outside tam, on its branch
    Repair {
        /// Task name, or TASK/MEMBER
        name: String,
    },

    /// List projects, chats, shells and tasks, with computed status
    ///
    /// A project has one row, with the most urgent status of what is in it:
    /// tam ps PROJECT lists that.
    Ps {
        /// List what is in this project alone: its name or id
        project: Option<String>,

        /// Output as JSON (what is in projects listed with the rest)
        #[arg(long)]
        json: bool,
    },

    /// Projects: several tasks for one goal, and a chat that supervises them
    ///
    /// A project has a name, a chat that supervises it, and the tasks, chats
    /// and shells that are part of it: in the lists it is one row. What the
    /// agents of a project start is part of it, and so is what --project
    /// names (tam new, tam chat, tam shell). tam msg, attach, run and the
    /// others that take a chat take a project's name for the chat that
    /// supervises it; tam snooze takes the whole project. Without a command,
    /// lists the projects. Exit status: 0 done, 1 refused, 3 no such project,
    /// task, chat or shell, 5 daemon unreachable.
    #[command(args_conflicts_with_subcommands = true)]
    Project {
        /// Output the list as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,

        #[command(subcommand)]
        command: Option<ProjectCommand>,
    },

    /// Discover repositories and worktrees
    Ls {
        /// Directory to search (default: discovery roots)
        path: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Output paths only, one per line
        #[arg(long)]
        raw: bool,

        /// Output pretty names only, one per line (same format as `tam pick`)
        #[arg(long)]
        porcelain: bool,
    },

    /// Fuzzy repository picker
    Pick {
        /// Finder command (overrides config finder, e.g. fzf, "dmenu -l 20")
        #[arg(short = 'F', long)]
        finder: Option<String>,
    },

    /// The Claude Code skill that delegates work to agents with tam
    ///
    /// The Claude agents tam starts have it already.
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },

    /// Remove the agent hooks older versions of tam installed globally
    /// (hooks are now injected into each agent tam spawns)
    Init {
        /// Agent to clean up
        #[arg(long, default_value = "claude")]
        agent: String,
    },

    /// Stop all agents and shut down the daemon
    Shutdown,

    /// Check if the daemon is running
    Status,

    /// Run the daemon (used internally by auto-start)
    #[command(hide = true)]
    Daemon,

    /// Forward a hook event to the daemon (run by the hooks tam injects into
    /// the agents it spawns). Reads the hook's JSON input on stdin.
    #[command(hide = true)]
    HookNotify {
        /// Agent ID (defaults to $TAM_AGENT_ID; exits quietly if absent)
        #[arg(short, long, env = "TAM_AGENT_ID")]
        agent: Option<String>,

        /// Daemon socket (defaults to $TAM_SOCKET, set by the daemon that
        /// spawned the agent)
        #[arg(long, env = "TAM_SOCKET")]
        socket: Option<std::path::PathBuf>,

        /// Legacy event name, passed by the hooks older `tam init` wrote to
        /// the global Claude settings. Such calls are ignored: hooks are
        /// injected per spawn now.
        #[arg(short, long)]
        event: Option<String>,
    },

    /// Send a message to the agent of a task member (or of a chat)
    ///
    /// The agent gets it right away: when idle it wakes up, when busy it
    /// reads it at its next step. A member with no running agent gets it
    /// when its next agent starts. Sent from an agent tam started, it comes
    /// from that agent's member (or chat); else from the user.
    Msg {
        /// Recipient: task name, TASK/MEMBER or member id; from an agent,
        /// also the short name of another member of its task (see tam
        /// peers); then a chat's id or name
        target: String,

        /// Message text (read from stdin when omitted)
        text: Vec<String>,

        /// Wait for the reply and print it: the recipient's next message back,
        /// or its response at the end of the turn that got the message
        #[arg(short, long)]
        wait: bool,

        /// How long --wait waits for the reply, in seconds
        #[arg(long, default_value_t = 90, requires = "wait")]
        timeout: u64,

        /// Agent id of the sender (set by tam in the agents it starts)
        #[arg(long, env = "TAM_AGENT_ID", hide = true)]
        from: Option<String>,
    },

    /// Show a task's (or a chat's) history: its agent runs and messages
    History {
        /// Task name, or a chat's id or name (resolved from current
        /// directory if omitted)
        task: Option<String>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Wait for the agent's messages and print them (run in the background
    /// by the hooks and extensions tam gives the agents it spawns)
    #[command(hide = true)]
    InboxWait {
        /// Agent ID (defaults to $TAM_AGENT_ID; exits quietly if absent)
        #[arg(short, long, env = "TAM_AGENT_ID")]
        agent: Option<String>,

        /// Daemon socket (defaults to $TAM_SOCKET)
        #[arg(long, env = "TAM_SOCKET")]
        socket: Option<PathBuf>,
    },

    /// List the other members of your task, with what their agents are doing
    ///
    /// Each member of a task is a worktree of one repository with its own
    /// agent. Run from an agent tam started, or from a task's worktree. NAME
    /// is how to name a member to tam msg from there.
    Peers {
        /// List the members of every task
        #[arg(short, long)]
        all: bool,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Agent id of the caller (set by tam in the agents it starts)
        #[arg(long, env = "TAM_AGENT_ID", hide = true)]
        from: Option<String>,
    },

    /// Wait until the agents of a task (or of one member, or a chat's) stop
    /// working
    ///
    /// Done once each agent is in one of the --until states (default: any
    /// but working; ready also takes idle, the state of agents without
    /// hooks). Gives up at once when an agent exits or its turn fails,
    /// unless --until takes exit or error. Exit status: 0 done, 1 gave up,
    /// 3 no such task or member, 4 timed out, 5 daemon unreachable.
    Wait {
        /// Task name (all its members), TASK/MEMBER, member id, or a chat's
        /// id or name (resolved from current directory if omitted)
        name: Option<String>,

        /// States to wait for, comma-separated
        #[arg(short, long, value_enum, value_delimiter = ',', value_name = "STATE")]
        until: Vec<Until>,

        /// Give up after this long: 90 (seconds), 90s, 15m, 2h (default: no
        /// limit)
        #[arg(short, long, value_name = "DURATION", value_parser = parse_duration)]
        timeout: Option<std::time::Duration>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Print the last response of a task's agents (or of one member's, or
    /// a chat's)
    ///
    /// The text that ended the agent's last turn, in full, kept once the
    /// agent exits. There is none while a turn runs, before the first one
    /// ends, after a failed or interrupted turn, and for agents that report
    /// none (Claude and pi report them). Exit status: 0 printed, 1 no
    /// response, 3 no such task or member, 5 daemon unreachable.
    Result {
        /// Task name (all its members), TASK/MEMBER, member id, or a chat's
        /// id or name (resolved from current directory if omitted)
        name: Option<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Show what an agent changed in a turn
    ///
    /// As a patch, from git diff: the files of its worktree at the prompt
    /// that started the turn against those at the next prompt, or now for
    /// the last turn. New files are in it, ignored ones are not, nor are
    /// the changes that were there before. Messages it got as it worked,
    /// and what its background work gave it to do afterwards, belong to
    /// the same turn. tam keeps the last 10 turns of a task's agent ([turns]
    /// keep in the config), outside the repository. Exit status: git
    /// diff's; 1 no snapshot of that turn, 3 no such task or turn, 5 daemon
    /// unreachable.
    Diff {
        /// Task name, TASK/MEMBER or member id (default: the task whose
        /// worktree is the current directory)
        name: Option<String>,

        /// The last turn, or turn N
        #[arg(long, value_name = "N", required = true, value_parser = turn_number)]
        turn: Option<Option<u32>>,

        /// For git diff: options (--stat) and paths, after --
        #[arg(last = true, value_name = "GIT_ARGS")]
        git_args: Vec<std::ffi::OsString>,
    },

    /// The questions agents wait on: list them (the default), read one,
    /// answer it
    ///
    /// Questions only: what an agent asks its user to approve, a permission
    /// or a plan, is answered in its terminal (tam attach). You answer any
    /// question; an agent only those of the agents it started, or of the
    /// project it supervises. Exit status: 0 done, 1 refused, 3 no such
    /// question or agent, 5 daemon unreachable.
    #[command(args_conflicts_with_subcommands = true)]
    Ask {
        /// Output the list as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,

        #[command(subcommand)]
        command: Option<AskCommand>,
    },

    /// Show or change a task's brief: what its members work from
    ///
    /// The brief is a reference you give (a URL, a ticket id, a path: tam
    /// neither fetches nor reads it), else the file brief.md in the task's
    /// directory, next to scratch/, a directory its members share for
    /// transient notes. The members' agents are told at session start (a
    /// change too: at their next one), and tam peers shows it. Dropping the
    /// task removes the directory; a brief.md its members wrote in is kept.
    Brief {
        /// Task name, TASK/MEMBER or member id (default: the task of the
        /// agent tam started, else of the current directory)
        name: Option<String>,

        /// Make REF the brief (expanded by [[brief.patterns]] in the config)
        #[arg(short, long, value_name = "REF", conflicts_with = "local")]
        set: Option<String>,

        /// Make the file brief.md the brief again
        #[arg(long)]
        local: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,

        /// Agent id of the caller (set by tam in the agents it starts)
        #[arg(long, env = "TAM_AGENT_ID", hide = true)]
        from: Option<String>,
    },

    /// Merge tasks: the members of each FROM task join task INTO, and the
    /// FROM tasks are gone. Worktrees, branches and running agents stay as
    /// they are; agents that have hooks learn of their new task and peers at
    /// their next prompt or tool call. Exit status: 0 merged, 1 refused, 3 no
    /// such task, 5 daemon unreachable.
    Merge {
        /// The task that stays, with its name unless --name
        into: String,

        /// The tasks merged into it
        #[arg(required = true)]
        from: Vec<String>,

        /// Name the merged task: a new name, or that of one of the tasks
        #[arg(long)]
        name: Option<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Split a member out of its task into a task of its own (the inverse
    /// of merge). Its worktree, branch and running agent stay as they are.
    /// Exit status: 0 split, 1 refused (e.g. a task's only member), 3 no
    /// such member, 5 daemon unreachable.
    Split {
        /// TASK/MEMBER or member id
        member: String,

        /// Name of the new task (default: the member's branch, unless a task
        /// has that name)
        name: Option<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Start a chat: an agent session (`[agent] program`: Claude Code, or
    /// pi) on a repository's main checkout, then attach
    ///
    /// A chat owns nothing on disk (no worktree, no branch); several can run
    /// on one repository. The commands that take a task take a chat too
    /// (attach, stop, run, msg, wait, result, history), by its id or its
    /// name: a task of that name comes first. tam ps lists chats.
    Chat {
        /// Repository: a path to it (or to any directory in it), or its name
        /// as tam ls shows it (default: the current one, from a worktree its
        /// main checkout)
        repo: Option<String>,

        /// Name the chat (unique among chats, and no task's name; default:
        /// shown by its session's name, else its id)
        #[arg(short, long)]
        name: Option<String>,

        /// Resume this existing session of the repository, of the configured
        /// agent, instead of starting a new one
        #[arg(long, value_name = "ID")]
        session: Option<String>,

        /// Make the chat part of this project: its name or id (default: the
        /// project of the agent that runs this, if any)
        #[arg(long)]
        project: Option<String>,

        /// Keep the chat: never closed for want of turns
        #[arg(long)]
        keep: bool,

        /// Start the agent on this prompt
        #[arg(short, long, value_name = "TEXT")]
        prompt: Option<String>,

        /// Don't attach to the agent (never attaches without a terminal)
        #[arg(short, long)]
        detach: bool,

        /// Print a JSON receipt instead of attaching (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Close a chat: stop its agent and forget the chat
    ///
    /// Asks first, on the terminal. Nothing on disk changes: Claude keeps
    /// the session, and tam chat REPO --session ID makes the chat again
    /// (tam close prints it). Exit status: 0 closed, 1 not confirmed or
    /// refused, 3 no such chat, 5 daemon unreachable.
    Close {
        /// The chat's id or name
        chat: String,

        /// Close without asking (needed without a terminal)
        #[arg(short, long)]
        yes: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Name a chat or a shell, or take its name away
    Rename {
        /// The chat's id or name, or a shell's id
        chat: String,

        /// Its new name; a chat's is unique among chats and no task's name
        /// (none: the chat is shown by its Claude title, else its id, again;
        /// a shell by its number)
        name: Option<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Keep a chat: never closed for want of turns
    Keep {
        /// The chat's id or name
        chat: String,

        /// Stop keeping it
        #[arg(long)]
        off: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Put a task, a chat or a project out of the list for a time
    ///
    /// The dashboard folds it away and no notification is sent about it;
    /// its agents keep running. It comes back at WHEN; before that when an
    /// agent of it asks something new, fails or crashes, or when you type
    /// a prompt to one; and with tam wake. A project goes as a whole. Exit
    /// status: 0 snoozed, 1 refused, 2 no such time, 3 no such task, chat or
    /// project, 5 daemon unreachable.
    Snooze {
        /// Task name, a project's name or id, or a chat's id or name
        name: String,

        /// When it comes back: 30m or 3h (from now); tomorrow, monday, 3d,
        /// 2w or 2027-01-04, at 9:00 or a time that follows (monday 14:00);
        /// 14:00 (today or tomorrow). Default: no end
        when: Vec<String>,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Bring a snoozed task, chat or project back to the list
    Wake {
        /// Task name, a project's name or id, or a chat's id or name
        name: String,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Print the end of what a shell shows: its last lines
    ///
    /// Without SHELL, from the shells of the worktree (or the main checkout)
    /// you are in, the one that printed something last; from an agent, those
    /// of its own worktree. An agent can read the shells of its task's
    /// worktrees (tam peers lists them), a chat's agent those on its main
    /// checkout.
    Output {
        /// A shell's id (tam ps lists them)
        #[arg(value_name = "SHELL")]
        target: Option<String>,

        /// How many lines
        #[arg(
            short = 'n',
            long,
            value_name = "LINES",
            default_value_t = 100,
            value_parser = clap::value_parser!(u32).range(1..)
        )]
        lines: u32,

        /// Every line kept (the last 1,000 or so) instead
        #[arg(long, conflicts_with = "lines")]
        all: bool,

        /// Output as JSON (see README, Scripting)
        #[arg(long)]
        json: bool,
    },

    /// Open a shell in a task's worktree or on a repository's main
    /// checkout, then attach
    ///
    /// Your $SHELL, run by the daemon in your environment, through [spawn]
    /// wrapper: it keeps running once you detach (ctrl-], or [tui]
    /// leave_key), until it exits
    /// or tam stop closes it; dropping its task closes it too. It is named
    /// by its id (tam attach ID, tam stop ID), and tam ps lists it.
    Shell {
        /// Task name, TASK/MEMBER or member id (its worktree), or a chat's
        /// id or name (its main checkout). Default: the task whose worktree
        /// holds the current directory, else the main checkout holding it
        #[arg(conflicts_with = "repo")]
        target: Option<String>,

        /// Open it on a repository's main checkout instead: a path to it (or
        /// to any directory in it), or its name as tam ls shows it
        #[arg(short, long, value_name = "REPO")]
        repo: Option<String>,

        /// Make the shell part of this project: its name or id (default: the
        /// chat's, on a chat's checkout, else the project of the agent that
        /// runs this, if any; one in a task's worktree is where its task is)
        #[arg(long)]
        project: Option<String>,

        /// Don't attach: print its id (never attaches without a terminal)
        #[arg(short, long)]
        detach: bool,

        /// Print a JSON receipt instead of attaching (see README, Scripting)
        #[arg(long)]
        json: bool,
    },
}

/// A state `tam wait` waits for: an agent state, or `exit` (no agent runs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Until {
    Working,
    Blocked,
    /// Waits for a prompt (`input` is its former name).
    #[value(alias = "input")]
    Ready,
    Idle,
    Question,
    Error,
    Exit,
}

fn turn_number(s: &str) -> Result<u32, String> {
    s.parse()
        .map_err(|_| "it takes a turn's number (a task's name goes before it)".into())
}

/// A duration: whole seconds (`90`), or a number followed by `s`, `m` or `h`.
fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let invalid = || format!("invalid duration '{s}': use e.g. 90, 90s, 15m or 2h");
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let n: u64 = number.parse().map_err(|_| invalid())?;
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(invalid()),
    };
    let secs = n.checked_mul(scale).ok_or_else(invalid)?;
    Ok(std::time::Duration::from_secs(secs))
}
