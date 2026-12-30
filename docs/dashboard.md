# The dashboard

Running `tam` with no arguments opens the dashboard:

```
 tam  4 chats  8 tasks  6 need you                                 by repository
 STATUS          TASK                                            BRANCH CTX
 chats ──────────────────────────────────────────────────────────────────────────
▌◆ ready      7s Release checklist for v2.4                      api     41% ━━━━
 ⠸ run        7s Why are the e2e tests flaky?                    web     12% ━━━━
 ? question   7s Postgres 17 upgrade plan ∞                      infra   63% ━━━━
 ○ idle       2d Pricing page copy ◔                             web
 shells ─────────────────────────────────────────────────────────────────────────
                 Shell #1                                        api
                 Shell #1                                        web
 api ────────────────────────────────────────────────────────────────────────────
 ▲ block     34s fix-rate-limit                                  ↑2 *1   67% ━━━━
                  ├ Shell #1
                  └ Shell #2
 ⠸ run       34s perf-cache                                      =       31% ━━━━
 ◌ stale     45d spike-graphql                                   ↑5 ↓12
 api + web ──────────────────────────────────────────────────────────────────────
                 checkout-v2
 ⠸ run        8s  ├ api                                          ↑1 *3   12% ━━━━
                  │ └ Shell #1
 ? question   7s  └ web                                          ↑1      40% ━━━━
 infra ──────────────────────────────────────────────────────────────────────────
 ✗ error      7s log-retention                                   ↑1      22% ━━━━
 ◆ ready      7s terraform-upgrade                               ↑3 ↓1   55% ━━━━
 web ────────────────────────────────────────────────────────────────────────────
 ○ idle       2d dark-mode                                       =
 ∅ gone       3d old-banner
 enter:type  x:stop  d:close  p:keep  t:new task  c:new chat  ?:help  q:quit
```

## The list

Tasks are grouped by repository (a task in several under one header naming them, e.g. `api + web`), the most urgent first in each (blocked/question → error → ready → running → ready with work in the background, or waiting for the agent that [supervises its project](projects.md#what-needs-you) → ready, its result seen → idle → stale → gone), then by name. `tab` lists chats and tasks together, most urgent first across repositories, with a REPO column (a chat's BRANCH says `chat`); a task's shells stay below it, and those on main checkouts come last (their BRANCH says `shell`). A task with several members has a row per member below its own, which shows its name alone: each member's row has its status. A working agent's mark is a spinner; `◈`, dimmed, is an agent whose turn is over while [something it started goes on](tasks.md#work-in-the-background), which the last column and the pane's bottom border name. `◇`, dimmed too, is an agent whose [result you have seen](tasks.md#results-you-have-seen), in the pane for three seconds or otherwise: its row goes down the list once you leave it. CTX is how full its context is; `▸` marks the member the keys act on. Next to the status, how long it has been in it (without an agent: since the task's last activity). BRANCH compares each worktree with the default branch, or with its [project's](projects.md#the-projects-branch) if that has one: `↑` commits ahead, `↓` behind, `*` paths with uncommitted changes, `=` none of them (`…` until git was asked), and `merged` once all its commits are in that branch, as they are or rebased (as of the last fetch; the counts stay, since a rebased commit still counts as ahead). A squash merge is not detected, so no `merged` does not mean the work is not in; dropping a task never relies on it. Git is asked, read-only and one worktree at a time, about every worktree once a minute and after its agent's state changes, and every 10 seconds about the one the pane shows. When the list is above the pane and at least 100 columns wide, a last column says what each member waits on. Columns the width cannot hold go first (what members wait on, then CTX, BRANCH, REPO and the time in a status), task names last.

### Projects in the list

A [project](projects.md) is one row, in the first section of the list: its name, and the most urgent status of what is in it, so its mark says when something inside needs you or is working. None of its tasks, chats and shells show there. `enter` opens it, and `esc` comes back: see [Projects](#projects).

### Chats in the list

Chats come next, in a section of their own, in the order they were made, whatever their repository: the same row as a task's (status, time in it, name, context), the chat's repository where a task has its branch. A chat shows the name you gave it, else the name of its session (Claude's title, or in pi the `/name` you gave it, else its first prompt; its id until it has one). `◔` after the name (the name dimmed) means its last day before autoclean closes it, `∞` that it is kept.

### Shells in the list

Shells (your `$SHELL`, run by the daemon) have rows too, named `Shell #1`, `Shell #2`… in each place, with no status, time or context: a shell in a task's worktree hangs below its task (below its member in a task with several), and the others (on repositories' main checkouts, or in any directory) have a section of their own after the chats, in the order they were opened, with their repository (else their directory, `~`) where a task has its branch. A shell you named (`N`) shows its name instead of its number; after it, dim, what the shell is doing: the command running in it, else the directory it went to (`Shell #2  cargo test`, `Shell #1  ~/src/dotfiles`).

## Keys

| Key | Action |
|---|---|
| `j` / `k` | Move (from the projects and chats down to the tasks, through the shells) |
| `gg` / `G` | Go to the first / last entry |
| `enter` | Give the pane the keyboard: what you type goes to the agent, started first in its current session if it is not running; `ctrl-]` comes back to the list (see [The pane](#the-pane)). On a `gone` task, asks whether to recreate its worktree. On a project, opens it |
| `esc` | Back one level: empties the filter if there is one, else takes the marks off, else leaves the open [project](#projects) |
| `a` | Answer: go to the agent (of any task or chat, one the filter hides or in a project too) that has waited the longest on a question or a permission, and give its pane the keyboard. Once answered, `ctrl-]` then `a` goes to the next one, or past one you leave unanswered |
| `f`, `shift-enter` | Open the agent's terminal on the whole screen, starting it as `enter` does; `ctrl-]` detaches and returns to the dashboard. `shift-enter` works in terminals that tell it from `enter`: kitty, and others with its keyboard protocol |
| `h` / `l`, `←` / `→` | Show another member of the task in the pane |
| `v` | Scroll through the agent's history (see [Scrolling](#scrolling)), or read it in nvim (see [Reading in nvim](#reading-in-nvim)) |
| `t` | Create a task: `tab` picks several repositories, `ctrl-n` / `ctrl-p` move in the list; an existing task's name adds them to it |
| `c` | Create a chat (see [Chats](#chats)) |
| `x` | Stop the agent |
| `s` | Open a shell: where the selection is (`s` `enter`), or anywhere (see [Shells](#shells)) |
| `N` | Name the selected project, chat or shell |
| `d` | Drop: then `y` keeps the branch, `b` deletes it; in a task with several members, `m` drops the focused member only, `M` with its branch. Work that would be lost is shown for a second confirmation. On a `gone` task, `r` recreates the worktree instead. On a project, a chat or a shell, close it |
| `z` | Snooze the project, task or chat, or wake it (see [Snoozing](#snoozing)) |
| `P` | Put the selected task, chat or shell, or the marked ones, in a project: a new one, or one that is there (see [Projects](#projects)) |
| `space` | Mark the task, chat or shell for `M` and `P`, or take its mark off; `esc` takes them all off |
| `M` | Merge the marked tasks into the selected one (see [Merging and splitting](#merging-and-splitting)) |
| `S` | Split the member the pane shows off its task |
| `/` | Filter (see [Filter and prompts](#filter-and-prompts)) |
| `tab` | Switch between grouped by repository and attention first |
| `?` | List every key, custom commands included |
| `q` | Quit (asked twice while a new worktree is being set up) |

The footer shows the keys that fit. The theme is set in the config (`[tui] theme`, see [Configuration](configuration.md)).

An agent starts from the dashboard in its task's current session. For a new session, use `tam run NAME --new-session`, or `/clear` in the agent. While a new worktree is being set up, `enter` waits: the agent starts by itself after.

## The pane

The pane, always shown, is the selected agent's screen, which takes the pane's size.

The pane is the terminal of the selected task's (or chat's) agent, or of the selected shell, as it is right now. `enter` gives it the keyboard: every key goes to the agent, the dashboard's own keys too (`q`, `d`…), a paste arrives as one paste, `shift-enter` or `alt-enter` is a new line in the agent's prompt, and the pane's border says so until `ctrl-]` (or a click in the list) gives the keyboard back. What an agent asks (a permission, a plan to approve, a question) is its own dialog on its screen: `enter`, and answer it there as in its terminal. `ctrl-]` is the leave key: `[tui] leave_key` sets another one, for an AZERTY keyboard or a program that needs `ctrl-]` (see [Configuration](configuration.md#the-leave-key)); the hints name the one set. While you type to an agent, tam sends no notification about it. If the agent exits meanwhile, the keys you were still typing are dropped, not run as dashboard keys. `f` attaches on the whole screen instead, as `tam attach` does. Its bottom border keeps what the terminal may no longer show: why its turn failed, what auto mode refused, and messages still waiting for the agent. Without an agent there is no terminal, and the pane says instead how the last run ended or what is wrong with the worktree, the branch against the one its work goes to with its diff stat, and the latest messages. In a task with several members it shows the one that needs you; `←`/`→` show another, and the member keys (`enter`, `f`, `v`, `x`, `s`) act on the member shown. From 136 columns the pane is beside the list (wide enough for an agent's 80-column screen), else below it.

### Scrolling

`v` scrolls through the history of the agent in the pane (unless it [reads it in nvim](#reading-in-nvim)). The pane's border turns orange (yellow in a 16-colour terminal), where typing's is the accent colour.

| Key | Action |
|---|---|
| `j` / `k` | A line at a time |
| `ctrl-b` / `ctrl-f` | A page at a time (the pane's height less two lines), as in vim: `ctrl-f` stops at the live screen |
| `g` / `G` | To the oldest line, and back to live |
| `enter` | Type into the agent, at the live screen |
| `ctrl-]` | Back to the list, on the live screen (or the [leave key](configuration.md#the-leave-key) set) |

The wheel over the pane scrolls too, `Home` goes to the oldest line, `End` back to live. A [leave key](configuration.md#the-leave-key) set to `ctrl-b` or `ctrl-f` leaves: the other one still pages.

### Reading in nvim

With `scroll_mode = "nvim"` under `[tui]` (see [Configuration](configuration.md#scroll-mode)), `v` opens the text of the agent (or shell) the pane shows in nvim, inside the pane: its history then its screen (the 1000 lines of history tam keeps), with the colours the agent printed, at the line on the pane's top row when you had scrolled back, else at the end. Motions, search, visual mode and yanks are nvim's: every key goes to nvim but `ctrl-]`, which closes it and gives the keyboard back to the list, as `:q` or a click in the list do. `enter` in normal mode types into the agent, as it does from scrolling: nvim closes, and the pane, live again, has the keyboard. The border and the chip are scrolling's colour. Without nvim, `v` says why it did not open and the list keeps the keyboard.

It is a copy: what the agent writes meanwhile is not in it (`v` again for that). `enter` types only in normal mode on the copy: ending a command line (`:q`) or a search, answering a prompt, in visual mode or in a file `gf` opened, it is nvim's; on the copy it no longer moves down a line (`j` or `+` do). nvim draws it in a terminal buffer, as the pane draws the agent: a line per row of the agent's terminal, so a line the agent's terminal wrapped is several lines there, for search and yanks too. It opens in normal mode and stays there: terminal mode, which `i` or a `TermOpen` autocmd of your config would start, ends at once (there is nothing behind the terminal to type into). The colours are the agent's, but for the 16 basic ones (red, bright green…), which are your colorscheme's terminal colours (`g:terminal_color_0` to `15`) when it sets them, not your terminal's. nvim opens it read-only, without a swap file or shada (the copy never shows among its recent files), with line numbers and the sign and fold columns off (the terminal is as wide as the pane), and with your config otherwise: a yank goes where your `clipboard` option says (with `unnamedplus`, the system clipboard, through `xsel`, `xclip` or `wl-copy`); when nvim copies through the terminal instead (OSC 52, its fallback without such a tool, over ssh), the dashboard passes that on to its own terminal. The wheel over the pane scrolls nvim's window, and dragging over it selects and copies as in the pane.

nvim runs in the directory of what the pane shows (a member's worktree, a chat's main checkout, the shell's directory: `gf` opens a file the agent names), in the dashboard's environment (not through `[spawn] wrapper`), and never outlives the dashboard. The copy is a file only you can read, in tam's runtime directory (`$XDG_RUNTIME_DIR/tam`), removed when nvim closes. Its lines keep the pane's width of when nvim opened: resized meanwhile, nvim does not wrap them again.

`scroll_mode = "nvim-plain"` opens the copy as plain text instead, a file in a normal buffer: no colours, and a line the agent's terminal wrapped is one line again (a long command or URL is searched and yanked whole). The line it opens at is then the pane's when no line above it was too long for the agent's terminal: such a line is one line in the copy and several rows on the screen, and nvim opens that many lines further down. A daemon started by a tam older than the colours (still running after an upgrade, until `tam shutdown`) sends plain text, which nvim then opens the same way.

## Projects

With the selection on a [project](projects.md)'s row, the pane lists what is in it, each with its status, and `enter` opens it. The whole list is then that project's: the chat that supervises it first and selected, then its tasks, chats and shells. The header starts with the project's name, and its counts are the project's. Everything works as in the main view, and what you create there (`t`, `c`, `s`) is part of the project. While the supervising chat's agent runs, what the project's other agents end, ask or fail [waits for that agent](projects.md#what-needs-you): their status is dimmed, the last column says `supervisor · …`, and neither "need you" nor `a` takes them.

`esc` goes back to the main view, on the project's row. It undoes one thing at a time: an applied filter first, then the marks, then it leaves the project. The [leave key](configuration.md#the-leave-key) (`ctrl-]`) is `esc` outside the pane, so it goes out one level at a time as well: the pane, the project. When you open the project again, the selection is where you left it.

`P` puts the selected task, chat or shell in a project; mark several with `space` first to move them together. It lists the projects, with `+ new project` on top and, inside a project, `take out of …`. A new project asks for a name, then opens. On a chat, `+ new project` makes that chat its supervisor. Anywhere else it gets a new chat, on a repository you pick first (that of what you selected is on top): its agent starts and has the keyboard, so you can tell it what you want. A shell in a task's worktree goes with its task, and the chat that supervises a project stays with it.

On a project's row: `N` renames it, `z` snoozes it as a whole, `P` makes another one, and `d` closes it after you confirm. Closing stops no agent and removes nothing: what was in it is back in the main view, and the status line says where [the project's file](projects.md#the-projects-file) is kept.

In the main view the filter looks inside projects too: a project shows when its name or something in it matches, and `enter` opens it with the filter still there, on what it found. `a` also goes to agents inside a project, and opens it.

## Chats

`c` makes a chat: pick its repository in the picker `t` uses (one repository), then what it starts from: `+ new chat`, or one of the repository's past sessions of the configured agent (its name, its last prompt, how long ago), newest first, those a chat already holds left out; the filter matches names and prompts. `enter` starts it and gives it the keyboard. No name is asked: the chat shows its session's name until you name it. A session still open in a plain terminal would be written by two processes at once: open sessions from tam.

On a chat: `enter` types into it, starting its agent first when none runs (in the chat's own session: resuming is never a step of its own), `f` and `shift-enter` start it too and attach, `d` closes it after you confirm (its agent stops and tam forgets it; nothing on disk changes and the agent keeps the session, so the chat can be made again from the repository's history), `p` keeps it (never closed for want of turns) or stops keeping it, `N` names it (an empty name goes back to its session's name), and `x`, `v`, `s` and custom commands work as on a task. The pane of a chat in its last day says on its bottom border when it closes and that `p` keeps it; without an agent, the pane says how its last run ended, what `enter` will do and what it was last asked.

## Shells

`s` opens a picker of where a shell can go. Its first item is where the selection is: the worktree of the member the pane shows, a chat's main checkout, or where the selected shell runs (another one there); its name is in the filter already, so `s` `enter` opens a shell there. The name is shown selected: the first character you type (or paste) replaces it, the first backspace clears it, and `←`/`→` keep it to edit. Then come your home (`~`), the directory the dashboard was started in, a path to type (`~/` is home), and the repositories and worktrees `t` lists. A shell opens in exactly the directory picked: in a task's worktree it goes below that task, in a main checkout with its repository, anywhere else on its own, named after its directory; from there, `cd` where you like. The new shell is selected and has the keyboard at once. It runs in the environment the dashboard was started from, through `[spawn] wrapper` as an agent does, without `TAM_AGENT_ID`: what you type there is yours. It keeps running when you quit the dashboard, until it exits (`exit`, ctrl-d) or you close it; dropping its task or member closes it, and the drop dialog says how many shells go with it. A daemon restart closes every shell. On a shell: `enter` types into it (`ctrl-]` comes back to the list), `f` and `shift-enter` attach, `v` scrolls its history, `s` `enter` opens another one in the same place, `N` names it (an empty name: its number again; the name is the dashboard's and `tam ps`'s label, kept while the shell runs), `x` and `d` close it after you confirm (what runs in it stops; nothing on disk changes); `p` does nothing. The pane is its screen, titled with its name, where it runs and what it is doing (`Shell #2 · fix-rate-limit · cargo test`, `logs · ~`). A shell that closes while selected leaves the selection on its task.

## Snoozing

`z` puts the selected task, chat or project out of the list for a time. It asks until when: 3 hours, tomorrow, Monday, no end, or a time you type as `tam snooze` takes it (`2d`, `friday 14:00`). It is back earlier when something new happens: [Snoozing](tasks.md#snoozing) says what does.

What is snoozed is one row, the last of the list in either order: how many, and when the next one comes back (what you snooze inside a project is in that project's own list). With the selection on it the pane lists them, and `enter` (or `→`, or a click) shows them below it, dimmed, the next to come back first; `enter` or `←` folds them away again. They are not in the header's counts, nor in "need you", and `a` does not go to them. Otherwise a snoozed task or chat is one like any other: `enter` types into its agent (a prompt you type wakes it), its shells are below it, and the filter finds it, folded away or not. `z` on it wakes it.

## Merging and splitting

Mark tasks with `space`: a marked one has a `✓` and its row another colour. Then `M` on another task merges the marked ones into it (marked chats and shells are for `P`: `M` says so). A dialog lists the tasks that become one and asks for a name, that of the task you pressed `M` on unless you type another; `enter` merges, `esc` changes nothing and keeps the marks. The merged task is then selected.

`S` splits the member the pane shows (`▸`) off a task with several. The dialog has the current task's name to start from, and since that task keeps it, you change it: `enter` on a name another task has says so, and the dialog stays.

A merge or a split made elsewhere (`tam merge`, an agent) does not take you away from the member the pane shows: the selection, and the keyboard if you were typing, go with it to its new task.

Worktrees, branches and running agents stay as they are: [Merging and splitting tasks](tasks.md#merging-and-splitting-tasks) says what changes. Neither works on a task still being set up.

## Filter and prompts

The filter and the repository picker match fuzzily: the letters typed, in order, not necessarily together (`frl` finds `fix-rate-limit`), the matched letters highlighted. The filter looks at task names and at each member's name, repository and branch, at a chat's name, title, id and repository, and at a shell's name and what it is doing, and the repository (or directory) of one not in a worktree (a shell in a worktree shows with its task, which its name finds). A project is found by its name and by what is in it. `enter` keeps the filter, `esc` empties it with what it found still selected, while you type it or later; the picker ranks the best matches first. In the filter, the picker and the name and path prompts, `←`/`→`, `home`/`end` and `ctrl-a`/`ctrl-e` move the cursor, `ctrl-←`/`ctrl-→` by word, `ctrl-w` deletes a word, `ctrl-u`/`ctrl-k` to the start/end. `t` opens the picker at once: the repositories under `$HOME` are looked for in the background (those found last time show meanwhile). With `auto_init`, the new worktrees are set up in the background (the header says `setting up NAME…`), then their agents start: see [Per-repository setup](configuration.md#per-repository-setup-tamtoml).

## Mouse and copying

The mouse: a click selects a project, a task, a chat or a shell (with the pane open, a member's row shows that member) or a repository in the picker, and a click on the selected project opens it; the wheel moves the selection over the list and in the picker, and scrolls the agent's screen over the pane (nvim's window while nvim [reads it](#reading-in-nvim)). Dragging over the pane selects the agent's text (nvim's screen while it is open), and letting go copies it, to the clipboard and the primary selection: the dashboard asks the terminal to (OSC 52, which kitty, WezTerm, Alacritty, foot and others do; in tmux, with `set-clipboard on`; a terminal that does not still shows "Copied"). The selection stays on its text while the agent writes; if the output scrolls part of it out of the pane before you let go, the rest is copied and the footer says so. The next click or key takes it away. The dashboard takes the mouse while it is shown, and lets go of it while attached to an agent. Most terminals still select their own way with `shift` held, but the dashboard redraws while an agent works, and a terminal drops its selection when anything is drawn on its lines.
