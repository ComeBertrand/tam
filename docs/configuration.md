# Configuration

tam reads `$XDG_CONFIG_HOME/tam/config.toml`, by default `~/.config/tam/config.toml`, on every platform (macOS too). It keeps its data (the task ledger, the tasks' directories, the snapshots of [`tam diff --turn`](tasks.md#what-a-turn-changed), the [activity log](activity-log.md)) in `$XDG_DATA_HOME/tam`, by default `~/.local/share/tam`, the same way.

## config.toml

Every key is optional. An example with all of them:

```toml
[spawn]
wrapper = ["direnv", "exec", "."]   # run every agent through it, in its worktree (see claude-code.md)

[agent]
program = "claude"            # the agent tam new, tam run and the dashboard start: claude (default) or pi (see pi.md)

[worktree]
root = "~/worktrees"          # where worktrees are created (default)
auto_init = true              # run .tam.toml after worktree creation (default: false)

[discovery]
max_depth = 5
ignore = [".*", "node_modules", "target"]

[notify]
command = "notify-send 'tam: {task}' '{kind}: {message}'"
on_states = ["ready", "blocked", "question", "error"]   # default

[session]
finder = "fzf"                          # tam pick's finder

[chat]
autoclean = 3                           # days without a turn before a chat is closed (fractions too); 0 or false: never

[project]
agents = 4                              # agents of a project that may run at once when an agent starts one (default 4)

[turns]
keep = 10                               # turns of each task's agent that tam diff --turn can show (default 10); 0 or false: none

[log]
enabled = true                          # the activity log (default); false: nothing written
keep_days = 30                          # its files older than this are removed (default 30)

[tui]
theme = "dark"                          # 24-bit palette; "unicorn": brighter, with rainbows; "ansi": the terminal's 16 colours. Default: dark when COLORTERM says truecolor
animate = true                          # unicorn: the rainbows move (the logo, the selection's bar, the spinners, the rules, the pane's border)
leave_key = "ctrl-]"                    # gives the keyboard back: from the pane to the list, out of an attach (default)
scroll_mode = "standard"                # v scrolls the pane (default); "nvim": v opens the agent's text in nvim, in the pane, with its colours; "nvim-plain": the same as plain text

[[tui.commands]]                        # on the selected task's focused member, or the selected chat
name = "open in editor"
key = "o"
command = "code {dir}"                  # also {task}, {id}, {provider}: as for notify; {dir} is the worktree, or a chat's or shell's main checkout

[[brief.patterns]]                      # tam new --brief SHOP-42, tam brief --set SHOP-42
match = '^SHOP-(\d+)$'                    # a regular expression: the first one that matches applies
reference = "https://tickets.example.com/SHOP-{1}"
prompt = "/start-ticket {brief}"        # the agents' start prompt for tam new without -p
```

### The agent

`program` in `[agent]` is the agent `tam new`, `tam run`, `tam chat` and the dashboard start: `claude` (the default, see [How tam runs Claude Code](claude-code.md)) or `pi` (see [pi](pi.md)). A chat keeps the agent it was made with; new ones follow this. `tam run`, `tam chat` and the dashboard read it at each start; a change needs no restart. Any other value (a path, another program) refuses the config: tam's commands then stop with the error until it is fixed, but the agents already running keep reporting their state and getting their messages (their hooks read no config).

### Custom commands

A custom command's key is a single character the dashboard does not use: a config binding one of its keys does not load. `c`, `p`, `N`, `v`, `x`, `z`, `space`, `M`, `S` and `P` are the exception, being newer than custom commands: a command bound to one of them keeps it, and the dashboard's action (new chat, keep, rename a project, a chat or a shell, scroll the pane, stop or close a shell, snooze, mark, merge, split, put in a project) then has no key (the help says so; `d` still closes a shell). On a shell in a worktree, a custom command gets its member's `{task}`, `{id}` and `{dir}`; on another shell, `{task}` is its label (its name, else `Shell #1`), `{id}` its id and `{dir}` its directory.

It runs in the background, without a terminal. One that needs a terminal opens its own: `command = "kitty --hold tam diff {id} --turn"` shows [what the agent's last turn changed](tasks.md#what-a-turn-changed) in a new kitty window.

### The leave key

`leave_key` is the key that gives the keyboard back: from the dashboard's pane to its list, and out of an attach (`f`, `tam attach`, `tam new`…). It is `ctrl-]` unless set; set another one when `]` is hard to type (on an AZERTY keyboard) or when a program you type into needs `ctrl-]` (vim's jump to a tag). It is `ctrl-` and a letter, `space`, `\` or `]` (keys typed without shift): an attach finds it among the bytes the terminal sends, so `ctrl-[` (esc, which begins the arrows' bytes), `ctrl-g`, `ctrl-h`, `ctrl-i` (tab), `ctrl-j` and `ctrl-m` (line ends, which pastes hold) are refused. The pane never gets it; anywhere else in the dashboard it is `esc` (it closes a dialog or a prompt, and in the list goes back one level: the filter, the marks, the open project).

### Scroll mode

`scroll_mode` says what `v` does in the dashboard. `"standard"` (the default) scrolls the pane through the agent's history: `j`/`k` a line, `ctrl-b`/`ctrl-f` a page, `g`/`G` to the oldest line and back to live, the mouse dragged over it to copy. `"nvim"` opens a copy of the agent's text (its history, then its screen) in nvim, inside the pane, with its colours, read-only and with your nvim config: motions, search, visual mode, yanks through your `clipboard` option; `:q` or the leave key come back to the list, and `enter` in normal mode types into the agent. It is drawn in a terminal buffer, a line per row of the agent's terminal: a line the agent's terminal wrapped stays several lines, for search and yanks too. `"nvim-plain"` opens the same copy as plain text instead, a file: no colours, a wrapped line one line again (a long command or URL searched or yanked whole). nvim must be on the `PATH` the dashboard runs with. Any other value refuses the config, as an unknown `theme` does. See [Reading in nvim](dashboard.md#reading-in-nvim).

### Brief patterns

A brief pattern turns what you type into the task's brief (`reference`: `{0}` is the match, `{1}`… its groups, `{brief}` what you typed; without `reference`, the brief stays as typed), and gives the agents of `tam new` their start prompt (`prompt`, where `{brief}` is the brief). A brief that matches no pattern and names an existing file is recorded as its absolute path.

### Chat autoclean

`autoclean` in `[chat]` is how many days a chat may go without a turn before it is closed: see [Chats](chats.md#autoclean).

### Projects

`agents` in `[project]` is how many agents of a [project](projects.md#how-many-agents-at-once) may run at once, the one that supervises it apart, when an agent starts one; `tam project set NAME --agents N` sets it for one project. It is read again each time. A value that cannot be read counts as 4 (the daemon's log says so).

`supervisor.md`, in the same directory as `config.toml`, holds your instructions for the agents that supervise projects, in your own words: see [Your own instructions](projects.md#your-own-instructions).

What a project's agents do without asking you is set for each project with [`tam project allow`](projects.md#what-its-agents-do-without-asking), not here.

### Activity log

`[log]` turns the activity log off (`enabled = false`) or keeps it longer or shorter (`keep_days`): see [Activity log](activity-log.md).

### Notifications

The notify command runs with `sh -c` on state changes, except while you are attached to the agent, while its task or chat is [snoozed](tasks.md#snoozing) (what brings it back is notified), and when it waits for the agent that [supervises its project](projects.md#what-needs-you) rather than for you. An agent that ends its turn with [work in the background](tasks.md#work-in-the-background) is notified as `done` once that has given it its last turn, or after ten minutes (not if you have [seen its result](tasks.md#results-you-have-seen) meanwhile). Placeholders are escaped for the quoting they sit in:

| Placeholder | Value |
|---|---|
| `{task}`, `{id}` | Task name, agent id (the member id); for a chat, its name (else the name of its session, else its id) and its id |
| `{state}` (alias `{status}`), `{old_state}` | New and previous agent state |
| `{kind}` | `question`, `permission`, `done` or `error` |
| `{message}` | The question or permission asked, the agent's last response, or the error |
| `{tool}` | Tool waiting for permission (e.g. `Bash`) |
| `{error}` | Error kind (e.g. `rate_limit`) |

## Per-repository setup: .tam.toml

Per-repo worktree initialization is configured via `.tam.toml` at the repository's root. With `auto_init = true` in `[worktree]` (it is off by default), when `tam new NAME` creates a worktree (or `tam repair` recreates one), it copies files matching `include` globs from the main checkout (useful for untracked secrets or editor config) and runs `commands` inside the new worktree:

```toml
[init]
include = [".env", ".claude/**"]
commands = ["npm install"]
```

An `include` is a path or glob relative to the repository's root: with an absolute one, or one with `..`, `tam new` and `tam repair` create nothing and say why. A file that a symlink committed to the branch leads outside the worktree is skipped (`tam new` says so), never written there.

`tam new` and `tam repair` print what the commands print. The dashboard runs them in the background: its header says `setting up NAME…`, the agents start once they are done, and if a command fails, a notice shows the end of its output (the agents start all the same). The commands have no input there. If you quit the dashboard meanwhile, the command running finishes on its own, but the next ones and the agents do not start, so `q` asks you to press it again.

### Approving the commands

A `.tam.toml` tracked by git comes with the repository, so a pull can add a command to it. Its commands run only once you approved them:

- `tam new`, `tam repair` and the dashboard show the commands and ask, before they create anything. A no creates nothing.
- You are asked once per repository and content: again when a command changes, not when only `include` does.
- Without a terminal, or from an agent, `tam new` and `tam repair` create nothing, exit 1 and print the commands. Run `tam approve [REPO]` in a terminal of your own (a tam shell will do), then again what failed. `tam approve` refuses to run for an agent.

A `.tam.toml` git does not track (ignored, or never added) is your own file: no approval is asked. Without `auto_init`, nothing runs, so nothing is asked either.

The approvals are files in `~/.local/share/tam/approvals` (or `$XDG_DATA_HOME/tam/approvals`), each with the repository and the commands approved; delete one to be asked again. They cover the text of the commands only: a script a command runs (`./setup.sh`, `make`) can change without a new question. Nor do they protect you from a program running as you, which could write them.
