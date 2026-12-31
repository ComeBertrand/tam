# CLAUDE.md

## Project

Rust workspace. Terminal agent multiplexer merging yawn (worktree management)
and zinc (agent daemon) into a task-centric tool. The design is below (Key
architecture patterns); decisions and what is left are in the GitHub issues.

User documentation: `README.md` is for a first-time user only (what tam is,
install, quick start, the dashboard's main keys, concepts, a command table,
links); keep it short. The reference is `docs/`, one page per topic
(`tasks`, `dashboard`, `projects`, `chats`, `shells`, `collaboration`,
`scripting`, `configuration`, `claude-code`, `pi`, indexed by
`docs/README.md`): a feature's
documentation goes there, and the README at most links to it. The `--help`
strings' "see README, Scripting" lands on the README's short Scripting
section, which links to `docs/scripting.md`. Screenshots, recordings and the
README's dashboard block come from `scripts/demo/` (a made-up world: three
repositories, a separate daemon under `/tmp/tam-demo`, and `bin/claude`, a
script that plays Claude's hooks through `tam hook-notify`), never from
real work: a change to the hooks tam reads may need one there too.

## Crate structure

- `tam-proto`    — wire protocol types (daemon <-> client)
- `tam-daemon`   — daemon: PTY management, agent screens, agent lifecycle, state detection, task ledger, task drop,
  worktree reconciliation (member health, repair, adopt), chats, shells
- `tam-worktree` — library: git ops, worktree CRUD, repository discovery, pretty names, init,
  where tam's config and data live (`xdg`, `config::config_path`)
- `tam-cli`      — binary `tam`: CLI, TUI, bridges worktrees and agents

Dependency graph: `tam-worktree` is standalone. `tam-daemon` depends on `tam-proto`
and `tam-worktree` (it runs git on members' worktrees: drop, reconcile, repair,
adopt). `tam-cli` depends on all three.

## Key architecture patterns

- **Task model** — a task is a name plus 1..N members; a member is one
  worktree in one repo (repo, branch, dir) with at most one agent session.
  Every task owns its worktrees (no borrowed tasks). Members have a stable id
  (`m-xxxxxxxx`) independent of task and branch names: it is the member's
  agent id in the daemon and `$TAM_AGENT_ID`. Short names (repo name, else
  `<repo>-<branch>`, assigned in join order, never containing `/`) are derived
  when the ledger is folded, not stored. Agents store only their member id
  (`Agent::owner`, or a chat's id);
  `AgentInfo.task` is looked up when asked, so moving a member to another task
  (merge, split) is one ledger event. Names typed by users (task, `task/member`,
  member id, or the cwd) are resolved by the daemon: `Ledger::resolve` /
  `member_at`, request `ResolveMember`. Chats are the other kind of object
  (see Chats).
- **`ready`** — the state of an agent waiting for a prompt (`AgentState::Ready`,
  `TaskStatus::Ready`) was `input`: that name is still read on the wire, in
  `[notify] on_states` and by `tam wait -u`, never written.
- **Task status is always derived** — computed from agent state + the
  member health the daemon observed in git + activity timestamps, never
  stored. See `task.rs` `Task::status()`: each member has its own status, the
  task shows the most urgent. Unknown health (`None`) is not gone. Staleness
  is time-based (30 days without activity), not git-merge-based.
- **Work in the background (#114)** — `ready`, but not done: a detail of the
  state, not another one (`AgentDetail::background`: `Background { busy,
  work }`, only while no turn runs). `tam-daemon/src/background.rs`
  (`AfterTurn`, kept in `HookData`) reads it from Claude's `Stop`:
  `background_tasks` and `session_crons`; pi says nothing of it. `busy` is
  the daemon's to say: each task holds the end of the turn for
  `background::HOLD` (10 minutes, `Daemon::background_hold` in tests) from
  the first turn that ended with it running, whatever turns follow (by
  Claude's id for it: a server left on would else hold every turn), a prompt
  scheduled once when it comes within `HOLD` of the turn's end, one that
  repeats never. While busy: no notification (`agent.state` has `busy`),
  `WaitAgents` goes on (`MemberOutcome::satisfies`), autoclean leaves the
  chat, and clients show `TaskStatus::Busy` (reads `ready`, mark `◈`, below
  `run`, not `needs_attention`). Once the time is up without another turn
  (`Agent::check_hold_over`, asked by the monitor each second:
  `holds_over`), `AgentUpdated` goes out and the withheld notification
  fires, as `done`. What a task ended by hand leaves is unknown: it holds to
  the end of its time. In words: `tam-cli/src/background.rs`; JSON:
  `background` (`schema::BackgroundView`). `WaitReply` does not wait for it.
- **Results seen (#114)** — how a turn ended is new to the user until they saw
  it: `AgentDetail::seen`, a detail of `ready` (false in any other state),
  kept in the daemon with the agent (`Agent::see`), never in the ledger. A
  `Stop` and a turn that runs take it back; not the idle notice after an
  interrupted turn, nor a subagent's request once the turn is over. Set by
  `DaemonState::seen_by_user` (`daemon/seen.rs`: `AgentUpdated`, `agent.seen`
  in the log) for a viewer (attached, or `WatchScreen.viewing`): as it comes,
  at each hook, and every second (`see_viewed`: a turn that ended without
  one); and for `Request::Seen` from no agent (`handle_seen`): `tam result`,
  `tam msg --wait` answered by a response, the dashboard's pane. `tam wait
  --json` sends it for agents only (a script's reader saw nothing). It counts
  while busy in the background too: then no notification once its time is up.
  Clients: `TaskStatus::Seen` (reads `ready`, mark `◇`, below `Busy`, not
  `needs_attention`), `seen` in `ps --json`. The dashboard
  (`tui/seen.rs`): `App::result_shown`, asked at each turn of the loop, tells
  once that the pane showed such an agent's screen for `LOOKED_AT` (3 s) in
  `Mode::Normal`, no filter being typed, with the terminal's focus
  (`focus_reports`: `?1004`, off while attached; a terminal that reports
  nothing has it). The selected entry keeps its place when its result is seen,
  until the selection leaves it and its shells (`App::hold_place`, in
  `sync_focus`; `Looking::place`): a row never goes from under who reads it.
- **Daemon owns the ledger** — append-only JSONL at
  `$XDG_DATA_HOME/tam/ledger.jsonl`, else `~/.local/share/tam/ledger.jsonl`, on
  macOS too (`tam-daemon/src/ledger.rs`: `default_path`, from
  `tam_worktree::xdg::data_home`; see Config). Records events
  (TaskCreated, MemberAdded, AgentRunStarted keyed by member id, etc.), never
  states. The daemon is the only writer (flock on `ledger.jsonl.lock`), records
  agent runs itself (Spawn with `member`: the daemon supplies the agent id and
  dir), compacts on start and sets malformed lines aside in
  `ledger.jsonl.rejected`, byte for byte (it reads bytes: a line cut inside a
  character is one of them, #113). An append that fails cuts the file back to
  what it was (`Ledger::write`; at the next one if that fails too), so no
  event is written on the end of a partial line. Ledgers from before members (tam <= 0.3.6:
  `task_created` with `dir`/`owned`, runs keyed by task name) are migrated on
  open, line by line (tried as `LegacyEvent` first: serde would otherwise
  accept them as current events): owned tasks become single-member tasks,
  borrowed ones are dropped, the old file is kept as `ledger.jsonl.pre-members`
  (never overwritten: `.pre-members.1`, …).
  Clients use task requests (CreateTask, ListTasks, GetTask, ResolveMember,
  ResolveTarget, DropTask) and get TaskCreated/TaskUpdated/TaskDropped events after
  `Subscribe`; `tam-cli` never touches the ledger file.
- **Git acts where tam points it** — every git tam runs is
  `tam_worktree::git::command()` (the daemon's through `tam-worktree`,
  `tui/branch.rs` too), and every git the tests run. It removes
  `git::LOCAL_ENV_VARS` (`git rev-parse --local-env-vars`: `GIT_DIR`,
  `GIT_INDEX_FILE`, `GIT_WORK_TREE`, …): git exports some of them to `git
  rebase --exec` and to hooks run from a linked worktree (every tam
  worktree), and tam always gives git the directory to act on. `repos::git_env`
  (the caller's environment, for `git::with_env`, and agents' through
  `repos::agent_env`) leaves them out too.
- **Drop is the daemon's** — `DropTask { force, delete_branch }` (`handle_drop_task`;
  git side in `tam-daemon/src/worktrees.rs`, per worktree, over
  `tam_worktree::worktree::{check, remove, delete_branch}`). Without `force` it
  replies `DropRefused` with what would be lost — uncommitted changes, commits
  only a repository inside the worktree holds (`nested`), and with
  `delete_branch` commits no other branch/tag/remote holds — or why a directory
  can't be checked, and changes nothing. `git status` is asked with the flags
  that override the user's config (`git::uncommitted_changes`); what it cannot
  say is `tam_worktree::losses::find`'s (#113): edits to `assume-unchanged` and
  `skip-worktree` files (compared by git through a temporary index of those
  files), and the repositories inside, submodules and those found walking the
  ignored directories, each checked the same way. Their commits and stashes
  are lost only when their git directory goes with the worktree (a
  submodule's is in the worktree's own), and count when on no remote-tracking
  branch, but for those HEAD was on before anything was made there
  (`losses::fetched`, from the reflog: a submodule's pin is often on no
  branch) and a shallow clone's. A dependency cloned by a build tool, a `.git`
  git does not recognise and ignored files are never a loss. A part that
  cannot be checked is a line of `uncommitted`, not `Checked::Unknown` (a
  forced drop would leave the directory). Adopting only needs
  `worktree::linked_branch`. Otherwise: stop the members' agents
  and close their shells (never a reason to refuse) and wait for them, check
  again, remove each member's worktree (`--force`:
  checked already, and git refuses clean worktrees with submodules otherwise),
  `git branch -D`, then the ledger. The task leaves the ledger only once its
  worktrees are gone; a kept branch is a warning in `Dropped`. Git runs outside the state lock; the task
  sits in `dropping` meanwhile, so Spawn into it is refused.
  What agents and shells left running, detached (`setsid`), goes with a
  drop only (#113; stop, close and autoclean leave it): `scope.rs`. A
  member's agent or shell (`Launch::member`, set by the daemon; never a
  chat's) starts in a systemd user scope `tam-<member>-<pid>-<random>.scope`
  in `app.slice`: `Gate` holds the new process between fork and exec while a
  thread has `busctl` create it (`StartTransientUnit`), and lets it go
  without one on failure (logged) or after 300 ms (moved later). `end_all` (after `stop_all`, before the
  second check, also with no agent nor shell left) writes `cgroup.kill` of
  the member's scopes, found by name, so an earlier agent's or daemon's too.
  Only where the daemon runs under `user@<uid>.service` (else it may not
  move processes, and they would end at logout before it): elsewhere, and on
  macOS, nothing changes. `tam daemon` started from such a scope leaves it
  first (`leave_member_scope`). Tests: the daemon's `drop_scope.rs`, the
  CLI's `daemon_scope.rs` (both skipped without a user manager: CI, Nix).
- **Reconciliation is the daemon's, and only observes** — each member's
  worktree is checked against `git worktree list`, one listing per repository
  (`worktrees::observe`): on start, every 10s (`RECONCILE_INTERVAL`,
  `Daemon::reconcile_every` in tests), at `CreateTask`/adopt/repair, and on
  request `Reconcile` (`tam ps` and the TUI send it first). The result is
  `MemberInfo.health`: `ok` (any branch, or detached, e.g. mid-rebase),
  `gone` (with `cannot_repair` when it cannot be recreated) or `broken` (the
  directory is not a worktree of its repository). The ledger keeps it in memory
  next to the folded tasks (`Ledger::observe`), never in the file; a change is
  pushed as `TaskUpdated`. Reconciliation never creates, removes or records
  anything; it skips tasks being dropped. Paths are compared resolved
  (`worktree::same_path`), as git reports them. The repository of a member
  migrated without `repo_root` is learned from its directory and kept in memory
  only, so after a daemon restart such a gone member can only be dropped.
- **Repair and adopt are explicit** — `RepairMember` (`tam repair`, TUI `d`
  then `r`) recreates a gone worktree on the member's branch
  (`worktree::recreate`, a plain `git worktree add`). It clears only a stale
  registration at the same path on the same branch. `worktree::plan_recreate`
  is the one place that decides whether this is possible, for both health and
  repair. It refuses a locked, detached or other-branch registration, a
  branch that is gone or checked out elsewhere, and a running agent.
  `AdoptWorktree` (`tam adopt`) makes an existing linked worktree a member:
  `worktrees::adoptable` (`worktree::linked_branch`, the start of drop's
  `worktree::check`) refuses a main checkout and a detached HEAD. The new task is named after the branch, or
  the worktree joins an existing task (`--join`, one `MemberAdded`). A lock
  (`DaemonState::worktrees`) serialises reconcile passes, repairs and drops.
- **Agent screen is the daemon's** — `tam-daemon/src/pty.rs` (`Pty`) is the
  terminal half of an agent, shared with shells: the process (leading its own
  session), the PTY master (its fds close-on-exec: no process tam starts
  holds another's terminal), the screen, the output broadcast, the viewers,
  the last output, the reader thread, and how the process is stopped (`kill`:
  SIGTERM then SIGKILL, for agents; `hang_up`, for shells; its process group
  SIGKILLed if dropped alive). `Agent` is a `Pty` plus provider, hooks and
  state. `tam-daemon/src/terminal.rs`: a `vt100`
  parser per agent at its PTY's size (80×24 until a viewer resizes it, both
  resized together in `Pty::resize`), with 1000 rows of history. The PTY
  reader feeds it under its lock, then relays the bytes to attach; it also
  stamps `last_output_at` (silence fallback). It answers the cursor
  position and status queries (`CSI 6 n`, `CSI 5 n`: `fzf --height` draws
  nothing until it has the first) where they come in the output
  (`Terminal::feed` returns the answers), written to the PTY by a thread of
  their own (`PtyReader::answer`: the reader is all that drains the
  output), unless a viewer is attached (`output_tx` has a receiver, checked
  under the terminal lock): its terminal answers what it is relayed, one
  answer each. Device attributes and colours go unanswered. `Screen { id, from }` returns
  a window as escape sequences: the live screen, or history from a line
  number (lines keep their number as they scroll into history, so a
  scrolled-back viewer stays put). `WatchScreen { id }` makes one connection
  receive `ScreenUpdated` for one agent, at most one per 100 ms (throttled in
  the connection loop, last change always sent). The TUI preview
  (`tui/peek.rs`) draws the cells itself (tui-term pins vt100 0.16), follows
  `ScreenUpdated`, and unwatches while attached (it reads nothing then).
  Attach replays from it (`Terminal::replay`, taken with the output
  subscription under the terminal lock): history as lines into the viewer's
  own scrollback, the screen row by row (erase-line only: rows below, the
  TUI's status bar, stay), cursor, attributes, input modes (focus reporting
  tracked in the parser callbacks). A viewer too slow for the relay (its
  receiver `Lagged`: 64 chunks) is brought back with `Terminal::redraw`
  (`CatchUp`: the same without the history, nothing scrolled, the modes the
  agent does not use turned off, a cut sequence cancelled), its receiver
  subscribed again under the same lock. `Scrollback` returns its plain text
  (wrapped rows joined), or with `formatted` its rows with their
  attributes, a row per line (`Terminal::formatted`; the reply says
  `formatted`: an older daemon ignores the field, sends plain text).
  Line reads on both ends of the socket use `read_until`: `read_line` loses
  a partly read line when `select!` cancels it.
- **Daemon auto-starts/auto-shuts-down** — client spawns it on first connect,
  daemon exits after 30s (`IDLE_TIMEOUT`, `Daemon::idle_timeout` in tests)
  with no agents, no shells and no clients. `run` checks the shutdown flag
  100 ms after its last accepted connection: a client connecting more often
  keeps it up (a test watches the socket file instead). Every client sends
  `Hello` first and stops at a `PROTOCOL_VERSION` mismatch (exit 5, "run
  `tam shutdown`"), but `tam shutdown`, which connects without it
  (`Client::connect_any_version`): an upgrade leaves the old daemon running.
- **Agents run in their caller's environment (#50)** — not the daemon's
  (inherited from whichever shell started it, maybe days ago).
  `RunAgent.env` (`tam_proto::AgentEnv`: its `Debug` shows a count only) is
  filled by `Client::run_agent` itself with `repos::agent_env()`, so `tam
  new`, `tam run` and the dashboard all send theirs: `git_env` without
  `repos::NOT_FOR_AGENTS` (a calling agent's `TAM_AGENT_ID`/`TAM_SOCKET`;
  the variables a Claude session sets for its commands, by name, since its
  settings such as `CLAUDE_CONFIG_DIR` must pass: a session started with
  them counts as nested and writes no transcript, and the messaging token
  is a secret; a calling pi session's `PI_SESSION_ID`/`PI_SESSION_FILE`/
  `PI_PROVIDER`/`PI_MODEL`/`PI_REASONING_LEVEL` (its settings,
  `PI_CODING_AGENT_DIR`/`PI_CODING_AGENT_SESSION_DIR`, pass); the caller's
  pane or window, `TMUX`, `ZELLIJ*`, …; `COLUMNS`/`LINES`; `PWD`/`OLDPWD`). `Agent::spawn` applies it
  (`pty::Launch`, in `Pty::spawn`; shells too): `env_clear`, the client's variables (the program is
  looked up on its `PATH`), `TERM=xterm-256color` if it has none or `dumb`,
  `PWD` the worktree, then `TAM_AGENT_ID`/`TAM_SOCKET`, whatever the client
  sent. Empty (`Spawn`, tests): the daemon's. Held until the process starts,
  never kept: not in `Agent`, the ledger, logs, events or errors. A resumed
  session takes its caller's too: nothing is remembered. An agent's own
  `tam` commands reach this daemon through the caller's `XDG_RUNTIME_DIR`
  (as the caller did); its hooks through `$TAM_SOCKET`. Known limit: the
  daemon still looks for Claude transcripts (resume check, context) under
  its own `HOME`/`CLAUDE_CONFIG_DIR`.
  The caller's environment is rarely the worktree's dev shell (a dashboard
  launched elsewhere): `[spawn] wrapper` (e.g. `["direnv", "exec", "."]`)
  is read by `Client::run_agent` at each start (a running dashboard sees a
  change) and sent as `RunAgent.wrapper`; `Launch::wrap` gives it the
  provider's command as trailing arguments, in the worktree, and it should
  `exec` the agent (same pid). Evaluated at every start and resume, in the
  worktree, on top of the caller's environment (direnv unloads an `.envrc`
  loaded elsewhere through `DIRENV_DIFF`, which is kept); its output and
  errors are on the agent's screen. A spawn error names it. Not recorded.
- **The agents are Claude Code and pi** — the only two a client starts; no
  `-a`, no `default_agent` (an old config's is ignored), no AGENT column.
  `[agent] program` in the config (`tam-cli/src/config.rs`, `claude` when
  unset, and only `claude` or `pi`: another program would get no hooks, no
  sessions and no messages, so it is a config error) is what
  `Client::run_agent` sends as `provider`, read at each start;
  `handle_run_agent` falls back to `claude` for a member, and to the chat's
  own provider (`ChatInfo::provider`) for a chat.
  `tam-daemon/src/provider.rs` keeps the `Provider` trait for what tests
  run in their place: `Spawn`/`RunAgent` with `provider` set to a
  program (`sleep`, `sh`) give a `GenericProvider`: state guessed from PTY
  silence (5s), no hooks, so no note, no access, no session, and messages
  wait for the member's next agent (nothing is typed into a PTY for them).
  Old ledgers' runs of other programs still load; `handle_run_agent`
  starts the configured agent whatever the member last ran, in that
  agent's own current session. Claude's state comes from hooks, which
  are injected per spawn (`claude --settings`) and run `tam hook-notify`, which
  forwards the hook's JSON input to the daemon (`$TAM_SOCKET`, never starting
  one); `ClaudeProvider::handle_hook` maps it to a state and per-agent
  `AgentDetail`. A working Claude agent silent for 10s falls back to ready
  (interrupted turns fire no hook). Its subagents run the same hooks, with
  their id (`agent_id`), beside it (by default Claude starts them in the
  background): once its turn is over (`HookData::turn_over`: `Stop`,
  `StopFailure`, the idle notice) their tools start no other
  (`HookData::at_rest`), and a request (`HookData::asked_by`: who asked) is
  over when who asked goes on, never with another's tool call. A subagent's
  outlives the agent's turns: over at its next tool or `SubagentStop` (a no),
  or, stopped (no hook says so), at the prompt that names it (its
  `<task-notification>`), else the first `Stop` that no longer lists it.
- **The tam skill (#122)** — `tam-daemon/claude-plugin/`: a Claude Code plugin
  named `tam` (`.claude-plugin/plugin.json`, `skills/tam/SKILL.md`), in the
  daemon's crate since each crate is published alone, embedded by `skill.rs`.
  The manifest in the repository has no version: `skill::files` gives it the
  binary's. `skill::written` writes it to `agents/claude-<hash>/` next to the
  ledger (`skill::agents_dir`; named after what it holds, as pi's extension),
  only what is missing or different, before the state lock (`Prepared::new`);
  `ClaudeProvider` passes `--plugin-dir` after `--settings` (one value: the
  prompt stays the prompt), for members and chats. A failure is logged and the
  agent starts without. Not for pi, nor a test's plain program. `tam skill
  install [--replace]` (`tam-cli/src/skill.rs`, `skill::install`; no daemon) is
  for the sessions tam does not start: the same files in `<claude
  dir>/skills/tam`, a skills-directory plugin, with a stamp (`.tam-installed`:
  the digest of what was written), so that it updates its own copy and refuses
  one that is not as it left it (edited, added to, a link, made by hand);
  `--replace` moves that one to `<claude dir>/tam-skill-replaced`. Claude takes
  the plugin of `--plugin-dir` over the installed one of its name. The skill is
  public and generic: it says what a session needs to delegate, not what the
  start note says already, and has no way around something tam lacks (fix tam).
  A command or flag it names must exist: a test walks `clap`'s commands. **A
  change to a command it names, or a new one agents should use, changes
  `SKILL.md` too.**
- **pi** — the same daemon, one provider down. pi has no hooks: tam writes
  `tam-daemon/src/pi_extension.js` (a `pi` extension, `include_str!`'d,
  with the `<exe> hook-notify` command in it) to
  `$XDG_DATA_HOME/tam/agents/pi-<hash>.js` (named after what it holds, so
  each daemon's program has its own file: `pi_extension_path`; written only
  when the file does not hold it) and passes `pi --extension <file>`, `--tui-mode regular` (pi's
  fullscreen default draws on the alternate screen, which keeps no history: the
  pane would scroll, nvim read and an attach replay one screen), then `--session <file>` (the
  session's file, found where pi keeps it, else its id: given an id, pi
  looks in every project and asks on the terminal, before any extension
  loads, whether to fork one it finds in another), the client's `args` and
  `-- <prompt>` (a prompt may begin with `-`; one that begins with `@`, which
  pi takes as a file to attach even there, gets a space before it). The extension runs `tam
  hook-notify` with Claude's payload shapes where pi has the event, so
  `PiProvider::handle_hook` falls through to `claude_handle_hook`:
  `session_start` (`SessionStart`: `source` `clear` for `/new`, `resume`
  when the session has messages, else `startup`; `idle`, so a pi started
  without a prompt is ready at once: `HookData::prompt_pending`, set at
  spawn, keeps one started with a prompt working), `before_agent_start`
  with `messageType "user"` (`UserPromptSubmit`), a user message steered or
  queued into a run (`message_end`, role user, not the run's own prompt:
  `UserPromptSubmit` too), `tool_execution_end` (not a `parentToolCallId`:
  `PostToolUse`, the input remembered by `toolCallId` from
  `tool_execution_start`/`tool_call`), `agent_settled` (`Stop` with this
  run's last assistant text, `StopFailure` when its `stopReason` is
  `error`), `session_shutdown` (`SessionEnd`; the runtime is dead after it:
  the waiter killed, every callback a no-op; the daemon then lets the
  waiter go and queues again what it handed over and pi did not take,
  `Inbox::agent_gone`, for the next session's waiter: pi awaits the
  handler before it starts that session). Pi-only events
  (`PiProvider` handles them, never `note_session`'s resumable): `PiRunStart`
  (a run no prompt started, another extension's: working), `PiAborted` (an
  aborted run: ready, no response; never `Stop`, whose empty text would
  answer `--wait`ers), `PiDialogStart`/`PiDialogEnd` (`ui_prompt_start`/
  `end`: another extension's dialog; during a tool call (one whose
  `tool_call` the extension saw), blocked with `Pending { tool, summary: the title on one
  line, else tool_summary }`, a `custom` one only then; outside, a
  question; at its end ready or working as pi's `isIdle` says), `PiTrust`
  (`project_trust` with a UI, when pi will ask: no decision in its
  `ProjectTrustStore` and `defaultProjectTrust` `ask`, read through pi's
  own package, imported by the extension; nothing when it cannot be
  loaded: a question, cleared by the next `SessionStart`; the handler
  returns `undecided`, tam never answers trust), and `PermissionDenied` for a call
  another extension blocked (past tam's `tool_call`, no `tool_result`,
  not aborted). Never `PermissionRequest`: the daemon holds no `WaitAnswer`
  for pi. `Stop`, `PostToolUse` and `SessionStart` carry pi's
  `getContextUsage()` (`context_tokens`, `context_window`):
  `HookData::context_percent`, which the agent keeps and the daemon pushes
  as `ContextUpdate` when it changes (`context_usage` stays `None`, so the
  10s monitor leaves it). Reports go out one at a time in event order (one
  promise chain), each `tam hook-notify` killed after 5s. The
  `HookContext` a `SessionStart` answers is injected as a hidden custom
  message from the next `before_agent_start`; one answered during a run (a
  merge note on `PostToolUse` or a steered prompt) goes through
  `pi.sendMessage(..., { deliverAs: "steer" })`; `session_compact` reports
  `SessionStart` again. Messages: the extension holds `tam inbox-wait` as a
  child of pi (stdin ignored, stderr captured), armed at `session_start` and
  `agent_settled`, one at a time (the daemon makes the newest waiter win);
  on exit 2 its stderr becomes `pi.sendUserMessage(..., { deliverAs:
  "steer" })`, which starts a turn when pi is idle and is steered into the
  run otherwise; its prompt shows the message ids to the daemon as
  Claude's does. Held while pi compacts (`sendUserMessage` would fail),
  sent again after `session_compact`/`session_compact_failed` and at
  `agent_settled` unless pi's `input` event showed it taken (its text
  matched trimmed), each at most twice (`MAX_SENDS`: another extension may
  change or swallow the text; one given up on stays the daemon's). The
  `SessionStart` note is held for the next run's first message, with what
  the daemon answers `UserPromptSubmit` (a merge note), in one hidden
  message; a session start while a run goes (a prompt on the command line)
  injects it instead. Sessions: `reports_sessions` and `can_resume` are
  true; `session_exists(dir, id)` (the agent's directory: pi's sessions are
  per directory) and the file `build_command` passes come from
  `sessions::pi_sessions(dir)` (the one reader of pi's directories, see
  Chats). Both the extension and the file are found before the state lock
  is taken (`provider::Prepared`: `handle_run_agent`, which also answers its
  resume check from it, else `handle_spawn` before its lock; kept in that
  agent's `PiProvider`, so `build_command` reads no file); the member's
  access is added under the lock (`Prepared::provider`: Claude's settings,
  pi's `read_only`).
  `TaskAccess` (`grants_access`): only `read_only` (pi reaches any
  directory), as `--tam-read-only=<JSON array>` after `--extension` (one
  value: pi keeps the last of a repeated flag; only with the extension,
  which registers it before it checks `TAM_AGENT_ID`: pi exits on a flag
  nothing registered), read and resolved at each `session_start` (pi has
  the value only after load). tam's `tool_call` handler, the first one,
  blocks `edit`/`write`, nested calls too, whose `path` (resolved as pi's
  `resolveToCwd` does, from `ctx.cwd`, then through links: the nearest
  existing ancestor, a dangling link followed) is in one: `{ block, reason
  }`, the reason naming the worktree and `tam msg`. Such a call is not
  `gated`: no `PermissionDenied` (Claude's deny rule shows none either).
  Bash still writes there. No answers (`answer.rs` is Claude's
  `PermissionRequest`: a pi agent waits on dialogs the user answers in pi,
  attached or typing in the pane). A pi agent silent for 30s while working
  falls back to ready (`PI_SILENT_WORKING_TIMEOUT`: pi reports its turns'
  ends, so this is only for a lost report). Chats run pi
  too, when it is the configured agent: their sessions, names and history
  are pi's files (`sessions::pi_*`), and the chat keeps its provider. The
  extension does nothing without `TAM_AGENT_ID`. It is written atomically,
  through a temporary file of the writer's own (another spawn's `pi` may
  load it meanwhile), and a write that fails is logged: that agent then
  runs without hooks, and without messages (`inbox_hook` is whether its
  extension was passed: they wait for the member's next agent).
- **One session per member, resumed by default** — clients start a member's
  agent with `RunAgent { session: current | new | id }` (`handle_run_agent`):
  the daemon picks the session, then spawns as usual. The current session
  of a member is derived, not stored: the session of its latest run of
  that agent that has one (`Ledger::current_session`). A run's session
  is the one it resumed, or the last one the agent's hooks showed a turn in
  (`HookData::resumable_session` → `Ledger::session_reported`:
  `AgentSessionIdentified`, then `AgentSessionChanged` on e.g. `/clear`). A
  session nobody typed in has no transcript, so it never counts. `current`
  resumes only if `session_exists()` (Claude deletes old transcripts); an
  explicit id is not checked. No session picker, no transcript scanning
  in `tam-cli`, for a member; a chat is made from its repository's
  history, which the daemon reads (see Chats).
- **Messages** — `tam msg` (`SendMessage`; sender = the member of the
  caller's `$TAM_AGENT_ID`, resolved by the daemon, else the user). Messages
  are ledger events kept with the recipient member (`MessageSent`,
  `MessageDelivered`): undelivered ones survive restarts and wait for the
  member's next agent. Delivery is in `inbox.rs` (daemon handlers at the end
  of `daemon.rs`). Agents get three more per-spawn hooks (`SessionStart`,
  `Stop`, and `StopFailure`: a turn that fails ends without `Stop`, and the
  message that started it used up the waiter, #113) running `tam
  inbox-wait` with `asyncRewake` (7-day timeout): it
  holds a `WaitInbox` connection (handled like Attach), the daemon hands it
  the queued messages, it prints them on stderr and exits 2, and Claude shows
  them to the model: waking it when idle, else at its next step (Claude's own
  queue, also held while a permission dialog is open). The newest waiter
  wins. Handed over is not delivered: a message is delivered when its id
  shows in the next `UserPromptSubmit` prompt, and goes back to the queue if
  the agent exits first. `WaitReply` (`--wait`): the recipient's next
  message to the sender, or its last response at the end of the turn that
  got it (a message a `--wait` returned counts as delivered in the waiting
  agent's turn, never shown again: two agents waiting on each other each
  get a reply). Loop guard: hop count (at most 6, reset when the user prompts the
  agent) and 20 messages per 10 minutes per agent.
  Who a prompt comes from is `inbox::prompt_origin`: tam's delivery, the
  agent's own work coming back (`<task-notification>`, a background
  subagent's `<agent-message …>`, a wake-up it scheduled), or the user.
  Claude submits a wake-up's prompt with nothing to tell it from the same
  text typed: it is matched against the `session_crons` of the last `Stop`
  (`HookData::scheduled`), so one Claude rewrites as it fires (a `/loop`
  sentinel) passes for the user's.
- **Answering requests from a client (#33)** — `tam-daemon/src/answer.rs`.
  Claude's `PermissionRequest` hook is `tam hook-notify` like the others,
  with a 24h timeout (`CLAUDE_PERMISSION_TIMEOUT`): after its `HookEvent`
  (unless tam answered that itself: see What an agent may reach) it
  sends `WaitAnswer` on the same connection (handled like `WaitInbox`:
  `handle_wait_answer`) and waits. Claude shows its own dialog meanwhile and
  takes the first answer. Only a request the provider took as pending is
  held, and none of a subagent's (`agent_id`): Claude (2.1.358) shows the
  dialog of a background one only once the hook is done. The daemon keeps it
  (`answer::Asks`: one per agent, a random `ask-xxxxxxxx` id) and shows it as
  `AgentDetail::ask`: the tool's whole input as text, the plan, or the
  questions with their options (16k chars
  at most, `cut`). `Answer { agent, ask, answer }` is taken only for that id
  while its hook is connected; the decision is built from the hook's own
  payload (`answer::decision`), written to that connection only (an answer
  never reaches another request), and the reply waits for the write. Allow
  is once: no rule is added, `permission_suggestions` never echoed. Plan
  approval passes the plan back (`updatedInput`, required) with `setMode
  default` (Claude would restore the mode from before plan mode, maybe
  accepting edits). Questions: `updatedInput.answers`, question text to the
  chosen labels then the typed answer joined by `, `, as Claude's own dialog
  gives them. Deny tells the agent it came from the dashboard, with the
  reason (it goes on) or without (it is asked to stop and wait); never
  `interrupt`: Claude applies it even to a request the user already said
  yes to in the terminal (the hook runs until the tool ends), stopping the
  turn. A late deny without it is ignored. A request `cut` cannot be
  allowed (what was not shown). An answered agent is `working`
  (`Agent::answered`, `DaemonState::request_answered`), also by a no in the
  terminal, of which only the hook's end tells (Claude kills it; before its
  timeout: `answer::timed_out`). A request ends without an answer
  (the hook is told `Ok` and prints nothing: the dialog stays, nothing
  approved) when its connection closes (that no; the timeout), its tool runs
  (`PostToolUse`/`PostToolUseFailure` of the same tool whose input agrees on
  the fields both have: Claude adds a question's answers and annotations,
  drops a plan's text; yes in the terminal leaves the hook running), a newer
  `PermissionRequest` or a turn
  ending or starting comes
  (`Asks::ended_by`, `handle_answer_hook`), or the agent exits (its hooks
  outlive it). MCP elicitation has nothing to
  answer from a client: attach, or `tam msg`. The CLI answers questions
  only (`tam ask`, see Questions from the command line: an approval path
  agents could call is #29's). The dashboard's dialog
  (`tui/answer.rs`, `Mode::Answer`) has no key since #98: the agent's own
  dialog is answered, in the pane. `a` goes there (#115,
  `App::next_request`): the agent `blocked` or on a `question` for the
  longest (`App::requests`: every task and chat but the snoozed ones and what
  waits for a project's supervisor, the filter emptied if it hides it) is selected, its member focused, and its pane has the keyboard
  at the live screen. Pressed again on the one it went to last, still
  waiting (`request_shown`), it goes on to the next. Never on by itself once
  answered: keys still coming would answer another agent's. The dialog is
  kept for another way in (#69): `open_answer` is
  `#[allow(dead_code)]` (its tests call it). It opens on the focused member's
  `detail.ask` as it is then and keeps it: the dialog answers that id only;
  `App::answer_stale` (the member's ask is another or none) makes any key
  close it, nothing sent; a `cut` request offers no `y`; keys before its first draw (`shown`, set in
  render: an opening key and `y` in one input batch) do nothing; `enter` never
  allows. Permission/plan: `y`, `n` then an optional reason (`TextInput`).
  Questions: one at a time, a row to type one's own answer, a review step
  with several. A refused answer opens a notice.
  The dashboard sends no message itself: attach and type, or `tam msg`.
- **Peers and discovery** — an agent knows its task from its environment:
  `$TAM_AGENT_ID` (its member id, the only stable handle) and `$TAM_SOCKET`;
  never a task name or peer list, which change (a member joins; a merge,
  #27, moves members). Agents are also told at every `SessionStart`
  (startup, resume, `/clear`, compaction): the daemon replies
  `HookContext` to that `HookEvent` with `peers::session_note` (task, own
  name and id, each peer's address, id, repo, branch and worktree, how to
  reach them; with peers, how to share the work and when to message one
  unasked: `WORKING_TOGETHER`, #122; in a project, `project::member_note`; the
  chat that supervises one gets `project::supervisor_note` instead), and
  `tam hook-notify` prints it as `additionalContext` (else its stdout has
  what answers a permission request, and nothing else ever). The note is a snapshot that says
  so; what changes by the second (what peers' agents are doing) and later
  membership changes are for `tam peers [--all] [--json]` (`peers.rs` in
  `tam-cli`: the caller is the member of `$TAM_AGENT_ID`, else of the cwd;
  JSON has `schema_version`). Short names:
  `Ledger::resolve_from` (`SendMessage`, `ResolveMember { from }`, which
  `Client::resolve_member` fills from `$TAM_AGENT_ID`) takes a member's
  short name from an agent of its task, after everything `resolve` takes,
  so no existing name changes meaning (reply hints use labels). Printed
  addresses are checked: `Ledger::address` (and `tam peers`) give the short
  name only when it resolves to that member from the reader, else the label.
- **Who started a member (#104)** — `CreateMembers.from` (`Client::from`:
  `client::caller`, `$TAM_AGENT_ID`; none from the dashboard,
  `Client::for_the_user`) is resolved as `SendMessage`'s
  sender and recorded per member (`MemberAdded.by`, `MemberInfo::by`: a
  member's or chat's id, which stays after it is gone). `Ledger::starter`
  (while it is there) and `Ledger::started` read it. The start note tells
  both sides: a member who started it and how to reach them, any agent the
  members it started that are left; a chat's (`peers::chat_note`) that it
  is a chat, and that tam tells it how what it starts goes (`REPORTS`, said to
  a member once it started some; `tam new` says it to the agent that runs it).
  `tam peers` says who started the caller; `by` in `ps --json` and `peers
  --json`.
- **Reports to the starter (#104, #114)** — `tam-daemon/src/daemon/reports.rs`,
  a child module of `daemon.rs` as `snooze.rs`: what the starter of a member is
  told of its agent, as a message from the member (`MessageInfo::report`:
  `ReportKind`, `MessageSent.report`; printed `from tam`, no reply line). The
  chat that supervises its project is told the same (#116: `told_of`, the
  starter then the supervisor, once when it is both): what follows is kept for
  each of them apart (`Followed::told`, a `Recipient` each). A turn
  that ended (`Stop`: its last message, `MAX_QUOTE` characters at most, else a
  `tam result` command; one line when it wrote to its starter in that turn) or
  failed (`StopFailure`); a question (`snooze::Need::Question`, decided in the
  hook, with its options and the command that answers it:
  `answer::{questions_text, command}`), once nobody views the agent; the agent
  gone, exited, stopped or dropped, with its work unfinished (`agent_gone`'s
  `Gone`; `farewells`, taken before the ledger forgets a dropped member, sent
  after). Never a guessed `ready`, a permission, pi's trust question, nor a
  shutdown. State in memory (`DaemonState::reports`, by member): `Due`, one at
  most, sent by the monitor (`send_reports`, every second) `SETTLE` (2 s,
  `Daemon::report_after` in tests) after the hook when `Agent::is_done` (its
  hooks' word, not busy in the background), so of several turns in a row the
  last; `Asked`. Told: every turn but those whose prompt is the user's
  (`by_user`, from `handle_inbox_hook`) unless the starter is owed a result
  (`owed`; after a restart `Ledger::owes_result`: no `finished` report since it
  last wrote to the member; a member made in a project owes its supervisor a
  first one). `Kill`, `DropTask`, `RunAgent`, `WaitAgents` and
  `Seen` have `from`: the starter is not told what it did itself; a wait of its
  holds the report of each member that is where it wants it, others or not, for
  30 × `SETTLE` after its last look (`report_waited`; the wait of a client that
  hung up is over: `hung_up`), and `Seen` (sent by `tam result`, `tam wait
  --json`, `tam msg --wait` on a response, once printed) ends it, unless the
  agent is busy. A prompt an agent starts another on (`RunAgent.from`,
  `Agent::takes_given_prompt`: the first that is no message, as one that waited
  for the agent is taken before it) is not the user's: no wake of a snooze, no chat
  turn, the hop chain goes on. Loop guard: a report has the hop of the turn it
  tells (`Inbox::report_hop`), so a round trip is one hop; it counts in the rate
  limit (neither with a project's supervisor); over either it stays due
  (`report.held` in the log; past the hops already at its start, `Running.held` has `tam new` tell the starter to wait
  itself). The user's prompt resets the chains of an agent and of all it started
  (`reset_chains`). A report nobody got yet is taken back
  (`Ledger::withdraw_message`: `MessageWithdrawn`, the message leaves the folded
  state) by a newer one (`replaced_by`), by `Seen`, once its question is over
  (`question_over`) or its recipient dropped the member (`report_dropped`); not
  one handed to an inbox hook.
- **Questions from the command line (#114)** — `tam ask` (`tam-cli/src/ask.rs`:
  `list`, the default, `read`, `answer`), over the same `Answer`: questions
  only, whoever runs it, never a permission nor a plan. A name is an open
  question's id first (`ask-…`: the answer reaches that one or none), else a
  member or chat (`resolve_target`: what its agent asks now). Listed: every
  agent in `question`, one with no `ask` (a pi dialog, an MCP elicitation)
  without an id, to read, not to answer. What is typed (`given`, `one`): an
  argument per question; an option's text in any case, or its number,
  several at commas where the question takes several, else one's own words; a
  number that names no option is refused. `answer::numbered` (no label starts
  with a digit) says whether options go by number, for that parser and for the
  text `tam ask read` and the starter's report print. `Answer.from`
  (`Client::from`) makes the answer an agent's: `daemon/ask.rs` takes it from
  those told of the asker alone (`is_told_of`: its starter, its project's
  supervisor; a `from` that names nobody is refused), for questions alone, not while the asker is viewed, within the
  loop guard and the rate limit (`agent_sends`, shared with `send_message`; the
  asker gets the hop). It is not the user's word (`user_answered` is: a snooze
  ends, a chat has a turn); who answered is owed that turn's result
  (`agent_wrote`); the asker is told whose answer it got
  (`peers::answered_by`) at the `PostToolUse` of that `AskUserQuestion`,
  unless its `tool_input.answers` are not those sent: the user's came first.
  Until then it is in memory (`DaemonState::answered`), forgotten when a turn
  starts or ends or the agent exits. The report of a question waits for the
  hook that takes the answer, which comes just after the one that tells of it
  (`Asked::since`, `SETTLE` at most). `tam msg` says what its recipient waits
  on first (`waits_first`).
- **Turns (#114)** — `tam diff NAME --turn [N]` (`tam-cli/src/diff.rs`): what
  an agent changed in a turn, as `git diff` from the snapshot of its worktree
  at the prompt that started it to the next turn's that has one, else to one
  taken now in a temporary directory. `tam_worktree::snapshot`: `take` runs
  `git add --all` on a copy of the index (its mtime kept: git's racy check)
  then `write-tree`, a line standing for a new file over 5 MB, within `Limits`
  (each git killed once the time is up). Nothing is written in the repository:
  the objects it lacks go to the snapshot's own directory
  (`GIT_OBJECT_DIRECTORY`, the repository's as alternates), so there is no ref,
  nothing for `push --mirror`, drop or gc to see. Known limit: what a snapshot
  borrows is git's to prune (a file staged, then changed again, after two
  weeks). The store is `tam-daemon/src/turns.rs` (`Turns`): `turns/<member
  id>/<number>/` next to the ledger (`turn.json`, `objects/`; 0700), taken in
  `.taking-*` then renamed under the state lock; `[turns] keep` read at each
  prompt (10; `0`/`false`, or a config that cannot be read: none;
  `Daemon::keep_turns` in tests). `daemon/turns.rs`: a turn starts at a
  `UserPromptSubmit` somebody gave (`by_user` is `Some`: not its own work
  coming back) a member's agent (a chat shares its checkout) that is at its
  prompt (`Agent::is_at_prompt`, asked before the hook changes it: what comes
  as it works is of the turn that runs, as is a prompt typed within 10 s of an
  Esc, which fires no hook). Numbered under the lock in `handle_inbox_hook`,
  taken off it, in the agent's environment (`HookEvent.env`, sent with a prompt
  by `tam hook-notify`: `repos::git_env`, as `CreateMembers`), the hook's reply
  waiting for it (`turns::HOLD`, 1 s at most) so that the agent changes nothing
  before; a later one says so in its `note`, one that failed is kept with why
  (`--turn` never shows an older turn as the last). `ListTurns` lists them. A
  drop removes its members' (`Turns::forget`), the daemon's start those of
  members gone (`Turns::sweep`); merge and split change nothing. While git and
  its pager run, Ctrl-C and SIGHUP are theirs (`activity::leave_interrupts`):
  `tam diff` then removes its copy.
- **Testing hooks by hand** — run the dev daemon with temp `XDG_RUNTIME_DIR`
  (short path: Unix socket limit), `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and
  `TAM_AGENT_ID`/`TAM_SOCKET` unset. From inside a Claude session also unset the
  `CLAUDE*` variables, or nested Claude sessions write no transcript; from
  inside pi unset `PI_SESSION_ID`/`PI_SESSION_FILE` (a pi agent started nested
  is fine: the daemon strips what it sets). A pi agent needs
  `[agent] program = "pi"` in that config, and a fake `pi` on the daemon's or
  the client's `PATH` works the same way (`crates/tam-daemon/tests/pi.rs`).
- **Config** — `$XDG_CONFIG_HOME/tam/config.toml`, else `~/.config/tam/config.toml`
  (global), `.tam.toml` (per-repo init). The same on every platform (#73):
  `tam_worktree::config::config_path` is the one place that says where, for
  every loader (`tam_worktree::config`, `tam-cli`'s `config` and `brief`,
  `tam-daemon`'s `notify` and `autoclean`). Never `dirs::config_dir()` or
  `dirs::data_local_dir()`: `~/Library/Application Support` on macOS.
  `tam_worktree::xdg` ignores an empty or relative `XDG_*` value, as the
  specification says. Tests write the config once, under `$XDG_CONFIG_HOME`.
- **The pane** — always shown (`App::peek`, `ui::render_pane`): the screen
  of the focused member's agent (or the selected chat's, or the selected
  shell: see Shells in the dashboard), on the whole pane, and nothing said twice
  (a request is answered in the agent's own dialog: `enter`). `enter` gives the pane the
  keyboard (`Mode::Terminal { agent }`, drawn as `Normal`): every key but
  the leave key is encoded as a
  terminal sends it (`tui/keys.rs`: `encode`, with the agent's cursor-key
  mode; `paste`, with its bracketed-paste mode: both come with `Screen`,
  whose contents end with `input_mode_formatted`) and typed with
  `Request::Keys { id, data }`, one write per input batch (`type_keys`).
  The leave key (`keys::LeaveKey`, `App::leave`) is `[tui] leave_key`,
  ctrl-] by default (below, "ctrl-]" means it): a control character,
  matched through `keys::control` (crossterm reads 0x1d as ctrl-5), so
  that an attach (`f`, `tam attach`: `Client::attach` reads the config,
  the dashboard passes its own) finds its byte in the raw input
  (`client::until_leave`). `LeaveKey::parse` takes a letter, space, `\`
  or `]` (unshifted: the kitty protocol reports ctrl-_ as ctrl-shift-minus)
  and refuses the bytes other keys, escape sequences, terminals' answers or
  pastes hold (esc, BEL, BS, tab, LF, CR). Outside the pane (typing, scrolling) it is esc (`handle_key_event`):
  never what its letter does there (ctrl-y is no drop's yes). The hints
  (footer, chips, help, the attach bar) name it; the log names keys
  without the config (`log::key_name`: ctrl-4..7 as `\ ] ^ _`).
  The daemon writes it to the PTY and, for 2s after, reports the screen
  that connection watches every 15 ms instead of 100 (`ScreenWatch::
  typing_until`): the daemon stays the only terminal emulator, and typing
  echoes at once. The agent's cursor is shown, the border is
  thick. Typing counts as viewing (`WatchScreen.viewing`, a `Viewer` in the
  daemon's `ScreenWatch`): no notification about that agent meanwhile.
  The mode ends on ctrl-] or a click in the list; and, unasked, when the
  pane shows another agent or none or a write fails (`App::check_typing`,
  `App::stop_typing`; not while the agent it was taken for starts:
  `App::starting`, below):
  the keys still coming are then dropped until typing pauses
  (`App::drops_key`), never run as the dashboard's. For the same reason a
  re-sort keeps the selection on its entry (`update_state`, `update_agent`,
  `remove_agent` reselect), the wheel over the list does nothing while
  typing, the keys of the batch that brought the focusing `enter` are
  dropped, and the dashboard's terminal always reports pastes as such
  (`bracketed_paste`): outside the pane a paste goes into the prompt being
  typed in, else nowhere (`paste_into_prompt`). `f` is the full-screen attach
  (`Action::Attach`, a reserved key like `enter`'s others), `shift-enter`
  too where the terminal tells it from `enter`: the dashboard asks for the
  kitty keyboard protocol's first flag when the terminal has it
  (`keyboard_protocol`, off while attached). Typed into the pane,
  `shift-enter` is `ESC CR`, a new line in Claude's prompt.
  Its bottom border keeps what the screen may no longer show: why the turn
  failed, what auto mode refused (`ui::agent_detail_line`, not a request it
  waits on), how many messages wait for the agent, and when a chat in its
  last day closes. Without an agent
  there is no screen: `tui/triage.rs` says how its last run ended (`GetTask`
  runs) or what is wrong with its worktree, its branch against the one its work
  goes to with its diff stat, and its latest messages (`ListMessages`, then
  `MessageSent`/`MessageDelivered`). `tui/branch.rs` asks git, read-only
  with `GIT_OPTIONAL_LOCKS=0`, off the UI thread, one worktree at a time
  (`App::branch_due`: the focused member every 10s, the others every 60s for
  the task list, any after its state changes). It compares with the default
  branch, or with that of the member's project where the repository has it
  (`branch::latest`). `BranchState::merged`
  (`branch::is_merged`; the BRANCH cell, the triage): every commit ahead is
  in the base by patch (`rev-list --cherry-pick`), or none is ahead and the
  branch's reflog has a commit since its last reset or `checkout -B` (a branch just created
  is an ancestor too). Squash merges are not seen; only shown, never used by
  drop. `h`/`l` like `←`/`→`.
  `v` scrolls the pane (`Mode::Scroll { agent }`, `handle_scroll_key`;
  `[tui] scroll_mode = "nvim"` reads it in nvim instead: see Reading the
  pane in nvim):
  `j`/`k` (`↓`/`↑`) a line (`Scroll::Down(1)`/`Up(1)`: `Screen { from }`
  again), ctrl-b/ctrl-f a page (`Scroll::PageUp`/`PageDown`: the pane's
  height less two lines, at least one; down stops at the live screen, in
  the mode), `g`/`G` (`home`/`end`) the oldest line kept or live; `enter`
  types (`Mode::Terminal`), at the live screen at once (`peek.from`
  cleared), not at the first key; every other key does nothing (neither
  the agent's nor the list's: `shift-enter` is no attach). It ends
  as typing does (`Mode::pane_agent` names the agent of any of them): ctrl-]
  or a click in the list (`App::leave_pane`: back to the live screen), or
  unasked through `check_typing`/`stop_typing`, the keys still coming
  dropped (a held `j` would move the selection). Thick border, a chip
  saying how to leave, both in the theme's `scrolled` colour (typing's
  are `accent`), the wheel over the list does nothing, and it
  counts as viewing too. The leave key comes first: set to ctrl-b or
  ctrl-f, it leaves, and the hints (`ui::page_keys`) name the other page
  key only. `pgup`/`pgdn` do nothing, and in the list's mode ctrl-u/d/f/b
  neither (never `d`'s drop or `f`'s attach); the wheel over
  the pane and `home`/`end` scroll in the list's mode too. Member actions
  (enter, `v`, `x`, `s`, custom commands) apply to the focused
  member, chat or shell (`App::focused`, an `app::Focused`; `focused_member` for
  task-only code): the one the pane shows: the most urgent one when
  the selection landed on the task, pinned while the task stays selected (a
  key never acts on a member the pane did not show), and `←`/`→` move it.
  `enter` is the one key that runs an agent, a member's as a chat's: none
  running, it is started in its current session (`Action::Resume`,
  `resume_agent`) and the pane has the keyboard at once
  (`App::starting`); `f` starts it too, then attaches. On a gone or broken
  worktree both open the recreate-or-drop dialog (`repair_or_drop`), and
  while the task is being set up they only say so (`still_setting_up`). A
  new session is the CLI's (`tam run --new-session`): the notice says so
  when the current one can no longer be resumed. Keys the dashboard had
  (`n`, `r`, `R`, `T`) say what replaced them (`former_key`), unless a
  custom command took them.
  The dashboard redraws every second (times in state). A frame is a
  synchronized update (`draw_frame`, `?2026`): ratatui writes it in pieces
  of 1 KB at most (stdout's buffer), the cursor, shown while typing, moving
  through every changed cell; a terminal drawing in between would show it
  there, on the rainbow border mostly.
- **Reading the pane in nvim (#98)** — `[tui] scroll_mode` (`config::
  ScrollMode`, `App::scroll_mode`; `standard` by default, `nvim`,
  `nvim-plain`, another value refuses the config): with either nvim
  value, `v` is `Action::OpenEditor { agent }` (`open_editor`: the
  daemon's `Scrollback`, then `start_editor`), `Mode::Editor { agent }`
  and `App::editor` (`tui/editor.rs`, `Editor`). The copy comes in an
  `editor::Format` (`editor::Text`): `nvim` asks `Scrollback { formatted:
  true }` (`Terminal::formatted`: a row per line, wrapped rows not joined,
  SGR and characters only, each line from and back to the default
  attributes, `write_row`'s; trailing blank rows dropped) and gets
  `Coloured` when the reply says `formatted` (`Text::from_reply`); an
  older daemon ignores the field (serde: no protocol bump) and replies
  plain text, unflagged: `Plain`, as `nvim-plain` asks. nvim runs on a PTY
  the dashboard owns (`tam_daemon::pty::Pty::spawn_sized`, at the pane's
  size from the start: nvim's terminal buffer never wraps its rows again
  on a resize; resized to the pane at each draw: `Editor::fit`), in the
  dashboard's environment, no wrapper, `TERM=xterm-256color` (vt100 draws
  it), in `editor_dir` (a member's worktree, a chat's checkout, a shell's
  cwd: `gf`). `nvim -M -n -i NONE`, the user's config otherwise, the copy
  its file (nvim started without one may show a start screen). `Plain`:
  number, relativenumber, sign and fold columns off; at the end (`+`,
  `zb`), or scrolled back at `Peek::copy_line` (`from - oldest + 1`, off
  by the wrapped rows joined above it) through `winrestview` (topline,
  cursor 'scrolloff' below it: `zt` would leave 'scrolloff' lines above).
  `Coloured` (CR LF between rows in the copy): `-c` runs `lua local start
  = N` (`nil`: the end) then `tui/editor.lua` (`TERMINAL_BUFFER`), which
  reads the copy raw, shows a scratch buffer (columns off first: the
  terminal takes the window's width), wipes the file's, `nvim_open_term`
  (no process: no `on_input`, keys in terminal mode go nowhere),
  `stopinsert` (a `TermOpen` autocmd's `startinsert`), 'scrollback'
  100000 (global before, the terminal reads it at open; local after: a
  `TermOpen` may lower it), names it after the copy, `nvim_chan_send`,
  then `vim.wait` until `changedtick` moves (the terminal parses at once
  but fills the buffer at its next refresh, ~10 ms, in one change). Then
  `winrestview`: the last non-blank line at the bottom, or `start` on
  top, counted as the terminal's lines (a row wider than the window takes
  several: `strdisplaywidth` over `getwininfo().textoff`'s width), cursor
  'scrolloff' below. A buffer-local `TermEnter` schedules `stopinsert`
  (`i`, the user's autocmds), one more is scheduled after startup. The
  user's `TermClose` (deleting the buffer) runs only as nvim exits.
  `enter` types (either format, a last `-c`: `lua local status = 75`
  then `tui/editor_enter.lua`, `ENTER_TYPES`): a buffer-local normal-mode
  `<CR>` sends `ESC ] tam;type BEL` (`nvim_ui_send`, else `chansend` to
  `v:stderr`, the terminal before 0.12), then `:cquit 75`
  (`editor::TYPE_STATUS`). `Watch::unhandled_osc` reads it
  (`TYPE_SIGNAL`): `Event::Type`, at once, `App::type_from_editor`
  (`Mode::Terminal` on that agent, `peek.from` cleared, the editor
  dropped: hung up while it quits); `check_editor` takes exit status 75
  the same (the signal missed: up to 100 ms later, keys typed meanwhile
  lost). A command line, a search, prompts, visual mode and other buffers
  keep their `enter`. The loop fetches the pane again when `check_editor`
  moved `peek.from` (`:q` from a pane scrolled back too). The
  copy (`editor::Copy`): `copy-<pid>-<id>`, 0600, in the socket's
  directory, removed on drop; copies of dead pids swept at the next open.
  Keys: every key but the leave key (`handle_editor_key`, `keys::encode`
  with nvim's cursor-key mode; pastes with its bracketed-paste mode) as
  `Action::EditorKeys`, one write per input batch, by a writer thread.
  `watch_output` (a tokio task; its vt100 parser, `watch_parser`, started
  over on a panic) holds `attach_output()`, which silences the
  `Pty`'s own answers, so it answers what nvim waits on (`CSI 5 n`: else
  100 ms before it draws; DA1: else a second to exit), passes OSC 52 sets
  on (`editor::Event::Clipboard`, written to stdout between frames by the
  event loop; well-formed only, never a query), and sends `Changed`
  (`Editor::refresh`). Exit is polled (`editor_poll`, 100 ms while open;
  `App::check_editor`): back to the list, the pane live, a status for a
  non-zero exit. `App::check_editor` also drops the editor whenever the
  mode is no longer `Editor` (the leave key, a click in the list,
  `stop_typing`…): `Running`'s drop hangs nvim up (`Pty::hang_up`), the
  copy goes. Drawn as scrolling (thick border, `scrolled`), the title
  `· a copy in nvim`, chip `nvim · ctrl-] or :q back to the list`; the
  view is the editor's own `Peek` (`editor.view`: the mouse selects and
  copies on nvim's screen, never the agent's under it); the wheel over
  the pane is nvim's mouse report when it asked (SGR, else X10), else
  ctrl-y/ctrl-e (`editor::wheel`). It counts as viewing (`pane_agent`).
- **Non-interactive CLI** (`tam-cli/src/script.rs`, `schema.rs`) — `tam new`/`run`
  attach only when stdin and stdout are terminals (`script::attaching`), else start
  the agents and print what started (`--detach`; `--json`, a receipt). Failures carry
  a `script::ErrorKind` in the anyhow chain (`CliError`; `client.rs` marks daemon and
  not-found errors): exit 1 failed, 2 usage (clap), 3 not found, 4 timeout, 5 daemon.
  `main` wraps `run` and reports the error, as a JSON document on stdout with
  `--json` unless the command printed it inside its own (`reported`). The JSON
  documents are view structs in `schema.rs`, never wire types: `schema_version` 1,
  every key present (`null`), documented in `docs/scripting.md`; a key removed
  or retyped bumps the version, `ps --json` keeps its pre-version keys. `tam wait`
  is `WaitAgents` (events plus a 1s recheck, until its client hangs up; gives
  up on `exit`/`error` not waited for; `MemberState::satisfies`: `ready`
  takes `idle`); `tam result` is `GetOutcomes`. A task name means all its members
  there. `MemberOutcome.response` is the Stop hook's `last_assistant_message` in
  full (`HookData::response`, up to 100k chars, cleared at `UserPromptSubmit`;
  `AgentDetail::last_message` stays the 2000-char excerpt every `AgentInfo`
  carries), recorded in `AgentRunEnded.response` when the run ends
  (`Ledger::last_response`): it outlives the agent and the daemon, and a new run
  starts with none (never a stale one). `.tam.toml` init commands print to
  stderr (stdout is the caller's).
- **`.tam.toml` init in the dashboard** — the terminal is the dashboard's:
  `init::run_quietly` prints nothing, gives the commands no input and keeps
  their output in a file (not a pipe: a process left in the background would
  hold it open); the error of one that fails ends with its last lines, as
  plain text. It runs on a thread (`tui/mod.rs`: `set_up`, for `t` and a
  repair), the header saying `setting up NAME…` (`App::setting_up`);
  `finish_setup` then starts the new members' agents, also where it failed,
  leaving out members dropped and agents started meanwhile. A failure is a
  notice, kept until the list has the keyboard (`App::notices`,
  `show_notice`), keys dropped until typing pauses so that a held one does
  not close it. `q` meanwhile asks for a second one (`App::may_quit`): the
  commands still to run and the agents' start go with the dashboard.
- **Approval of `.tam.toml` commands (#115)** — `tam_worktree::approval`: the
  commands of a `.tam.toml` git tracks (`ls-files`, any case; git unable to
  tell counts as tracked) run only once the user approved them; an
  untracked file is the user's own, never asked about. An approval is a file
  `$XDG_DATA_HOME/tam/approvals/<sha256 of the main checkout and the
  commands>`: once per content, no list to rewrite. Asked before anything is
  created, with `auto_init` only: `approve::ensure` in `tam new` and `tam
  repair` (`tam-cli/src/approve.rs`; also `tam approve [REPO]`), refused
  without a terminal or with `TAM_AGENT_ID` set (a guard: an agent runs as
  the user); `commands_approved` in `do_new_task`/`repair_task` opens
  `Mode::ConfirmCommands` (`y` only, once drawn and only if every command
  was shown whole: `CommandsDialog::shown`), whose `Action::Approve` records
  it and runs them again. `init::run` checks again what it is about to run.
  Commands are shown with control and invisible characters escaped
  (`Pending::lines`), and never logged by the dashboard. Clients only: the
  daemon runs no init.
- **`include` stays in the worktree (#115)** — `init.rs`:
  `load_repo_config` refuses a pattern that is absolute or has `..`
  (tracked file or not), so every caller of `approval::pending` does before
  it creates anything; `copy_include_files` skips a file that a symlink of
  the branch leads out of the worktree (`lands_inside`, dangling links too:
  `fs::copy` onto the source itself empties it). A link of the user's in the
  main checkout is still copied as the file it points to.
- **Printing** — every `tam-cli` module prints through `println!`/`eprintln!`
  redefined at the crate root (`output.rs`, #38): a closed stdout (`tam ps |
  head -1`) exits 0 quietly instead of panicking. Not `SIGPIPE`'s default: it
  would kill a client on a closed daemon socket, silently.
- **Creation is the daemon's, all or nothing** — `CreateMembers { task, members,
  source, join }` (`handle_create_members`, git side in `worktrees.rs`:
  `check_new`, `create_all`, `undo_all`) creates one worktree per member and
  records them as a new task, or with `join` as new members of an existing one
  (`Ledger::add_members`, one append). Under the worktree lock: check every
  member first (main checkout, directory free and not shared, branch not checked
  out elsewhere, start point present: `worktree::check_add`), then create them
  in order (`worktree::add`: local branch, else `origin/<branch>`, else a new
  branch from `worktrees::Base`: `source`, else the branch of the task's project
  (but for that branch itself; a repository without it is refused, saying how to
  make it), else the default one. A branch stands for `origin/<it>` when the
  local one is strictly behind that or missing, else for the local one
  (`worktree::branch_start`, #113; `--no-track`; diverged: `check_new` says so,
  in `Response::Task.notes`, which the client prints); it
  reports whether it created the branch, whether that one is new (`Added::new_branch`: none of that name
  here nor on a remote), and what git leaves when it fails: the worktree on a failing
  `post-checkout` hook, the branch alone when the directory cannot be
  created). A failure, or a ledger write that fails (a drop may
  claim a joined task meanwhile: checked again), undoes what was created
  (`worktree::undo_add`): the worktree unless it has uncommitted changes, the
  branch only if this request created it and no other ref holds its commits.
  The error names what is left behind. The daemon's environment is the shell
  that started it, maybe long ago: git runs in the client's instead
  (`CreateMembers.env` from `repos::git_env`, without `git::LOCAL_ENV_VARS`;
  `git::with_env` scopes it to the thread running that git, so
  hooks and filters such as git-lfs see the caller's `PATH`; `RepairMember`
  too). Never recorded or logged. The daemon never fetches: the client does first. `tam new NAME [-r REPO]...
  [--join]` resolves each REPO in `tam-cli/src/repos.rs`: an existing path
  (any directory in the repository), else a repository's name exactly as `tam ls
  --porcelain` prints it (discovery under `$HOME`, only then, once). Worktree
  directories come from `worktree::target_dir` (`<root>/<repo>--<name>`);
  `.tam.toml` init runs after the task is recorded. NAME may be left out with
  `--join` from a member's agent (`join.rs`: `check`, a usage error from anywhere
  else, on what clap parsed; `task_name`, the daemon's word on `$TAM_AGENT_ID`). With several members `tam
  new` starts one agent each (`-p`: the same prompt) and, when attaching
  (`script::attaching`), attaches to the first (`start_members`); else
  `script::start_detached` gets the new members only (`--json`: no text from
  `new_members`, the receipt lists them). `tam run`/`attach` of a
  multi-member task name refuse and list `TASK/MEMBER` names. The TUI's `t`
  flow does the same (`do_new_task`): `tab` picks several repositories
  (`PickerState::marked`, in order), and the name of an existing task adds
  them to it (the name popup says so). `CreateTask` (record worktrees made
  otherwise) is only for tests now. Tests: `crates/tam-daemon/tests/create.rs`,
  `crates/tam-cli/tests/new_task.rs`.
- **Dropping one member** — `DropTask` of `<task>/<member>` or a member id
  (`handle_drop` routes; plain `Ledger::resolve`, never a peer's short name)
  drops that member alone as a task drop does for all (`handle_drop_member`,
  `stop_and_remove_member`: check, stop its agent, check again, remove; the
  task is claimed in `dropping` meanwhile), then `Ledger::drop_member`
  (`MemberDropped`: the member leaves the folded state, so compaction drops
  its history; remaining members' short names are derived again). A task's
  last member takes the task (a warning says so), also when another drop took
  the others meanwhile (counted again under the claim). In the dashboard, the
  drop dialogs of a task with several members offer the focused member alone
  (`m`, `M` with its branch; `MemberChoice`), sent by member id: `<task>/<member>`
  could name another task.
- **Task list** — `tui/table.rs` draws `App::rows`, those of the view shown (the
  main one, or the open project's: see Projects in the dashboard): the projects'
  section or the supervisor's, the chats'
  (`Row::Chats`, then a `Row::Chat` each, in creation order), the section
  of the shells on main checkouts (`Row::Shells`, then a `Row::Shell`
  each), then a header row per
  repository (`app::repo_group`: the set of a task's repositories, `api +
  web`), a row per task, and below a task with several members a row per
  member (`▸` marks `App::focused_member`); such a task's own row has
  its name only, no status (an agent's, so a member's). Below a member (or
  a task of one), a row per shell in its worktree (see Shells in the
  dashboard). Last, in either order, the snoozed ones' (`Row::Snoozed`: see
  Snoozes). Task, chat and shell
  rows, and that one, are selected: `App::selected` indexes `App::visible_entries` (an
  `app::Entry` each), found again after a change by `app::Pick` (a chat's
  or shell's id, a task's name: never a label); `App::table_offset` keeps the
  scroll between draws so the selected task's member and shell rows (and its group's
  header) stay in view. `gg`/`G` select the first/last entry
  (`App::pending_g`); `j`/`k` go from the chats to the tasks, through the
  shells; the dashboard starts on the top entry (`set_projects`, `set_chats`,
  `set_shells`, then `set_tasks`). `tab`
  (`App::toggle_order`, `Order`) switches to attention first: no groups,
  chats and tasks in one list (`Entry::urgency`), a REPO column. Columns: status and time in it
  (`state_since`, else the task's `last_activity`), task, branch
  (`↑`/`↓`/`*` from `App::branches`), context, and from 100 columns
  what the member waits on; `table::fit` drops columns (`DROP_ORDER`)
  before cutting task names. `ui::split`: the pane beside the list from
  136 columns (pane >= 82: an agent's 80-column screen), else below it,
  the list as tall as its rows up to half the height (so the
  what-it-waits-on column shows only stacked, from 100 columns). The footer keeps the hints that
  fit (`ui::fit_hints`, by priority). `tam ps` (`ps.rs`) prints the same
  rows as text: a row per task, most urgent first, and below a task with
  several members a row per member (status, worktree, context), below a
  member (or a task of one) its shells with their ids; the shells on main
  checkouts in a table after the chats' (see Shells).
- **Chats in the dashboard (#67, #68)** — `App::chats` (`chat::Chat`: the info
  and its running agent), from `ListChats` at start, then `ChatCreated`/
  `ChatUpdated` (`App::upsert_chat`, keeping the agent) and `ChatClosed`;
  agent events find a chat's agent as a member's (`App::agent_slot`,
  `find_agent`). A chat's row (`table::chat_cell`): its agent's status,
  else idle; time in state, else since its last turn (`Chat::last`); its
  label (dimmed when neither named nor titled: its id); its repository
  (dim) where a task has its branch, `chat` there attention first (the
  repository in REPO); context; what it waits on, else its last prompt
  (`Chat::last_prompt`: none when its label is that text, an unnamed pi
  session's title being its first prompt; the pane's triage too).
  After the name, one cell: `◔` (warn, the name dimmed) in its last day
  (`chat::Closes::last_day`: less than a day before autoclean, or due), `∞`
  (dim) when kept; `table::chat_name` cuts the name before it, never the
  mark. The filter takes its name, title, id and repository. The header
  counts chats, and "need you" and the spinner take them. The pane: its
  screen; without an agent, `triage::chat` (how its last run ended,
  `GetChat` runs; what enter does; its last prompt; its main checkout;
  messages, `ListMessages` with its id); in its last day, the bottom border
  says `closes in 5h · p keeps it` (`ui::closing`; `closes when idle` once
  due). Keys on a chat: `enter` types into it, starting its agent first
  when none runs (`Action::Resume`: the pane takes the keyboard at once,
  `App::starting` keeps it until `AgentSpawned`; a failure gives it back
  with a notice, the way out when its session is gone:
  `chat::session_gone`); `f`/`shift-enter` start it too, then attach
  (a chat is its session: never `SessionChoice::New`);
  `d` asks (`Mode::ConfirmCloseChat`, `y`/`enter`) then `CloseChat`; `p`
  keeps or unkeeps (`KeepChat`; the status line says when it closes then);
  `N` names it (`Mode::RenameChat`, empty: Claude's title again; a refusal
  opens a notice); `x`, `v` and custom commands as on a task. `c` (#68)
  makes one: the repository picker (`Purpose::Chat`: the highlighted
  repository, a worktree standing for its main checkout; `tab` does
  nothing), then `ChatHistory` (`Action::ChatHistory`, `open_chat_history`)
  opens `Mode::PickSession` (`app::SessionPicker`: `+ new chat` first, id
  `NEW_SESSION`, then the sessions as the daemon lists them, newest first,
  those a chat holds left out; an item's display, what the filter matches,
  is the title then the last prompt, `SessionPicker::TITLE_GAP` apart,
  drawn as columns with the age by `ui::render_session_popup`; `+ new chat`
  drops out when the filter does not match it, so enter never makes a new
  chat for a filter typed to find a session). `enter` is
  `Action::CreateChat`: `create_chat` sends `CreateChat` (no name: Claude's
  title shows until the user names it), takes the chat at once
  (`upsert_chat`, the filter emptied if it would hide it), selects it,
  starts its agent (`RunAgent`, `Current`) and gives it the keyboard
  (`Mode::Terminal`, `App::starting`); an agent that cannot start closes
  the chat again, as `tam chat` does. A session picked that is still open
  in a plain terminal is not detected (two processes would write it):
  sessions are to be opened from tam. Custom
  commands (`config::CommandValues`): `{task}` the task's name or the
  chat's label, `{id}` the member's or chat's id, `{dir}` the worktree or
  the main checkout, `{provider}`. `c`, `p`, `N`, `v`, `x`, `z`, `space`, `M`, `S` and `P` came
  after custom commands could bind them (`config::YIELDING_KEYS`): a config that binds
  one still loads (every command reads it but the agents' hooks and
  inbox, run before it), the key runs the
  custom command (`App::key_taken`, checked first in `handle_normal_key`),
  the footer leaves the dashboard's action out and the help marks it
  taken. The other reserved keys still refuse the config
  (`RESERVED_KEYS`).
- **Shells in the dashboard (#82)** — `App::shells` (`ShellInfo`s, in
  opening order), from `ListShells` at start (none from a daemon older than
  shells), then `ShellOpened` and `ShellUpdated` (`App::upsert_shell`: the
  reply to `OpenShell` and its event are one shell) and `ShellClosed`
  (`App::remove_shell`). A shell's row (`table::shell_cell`) is its label
  alone (`ShellInfo::label`: its name, else `Shell #N`): no status, time or
  context (a shell has none, so never "need you", the spinner or the
  attention sort), and no mark (its name, its branch or its section tell it
  apart); after it, dim, what it is doing (`table::shell_name`,
  `shell::doing`: its `command`, else its `cwd` when not its `dir`). A
  shell in a worktree is a `Row::Shell { tree: Some(app::Branch) }`
  below its member (`App::member_shells`, by number): below the task's own
  row for a task of one (` ├`/` └`), below the member's row in a task with
  several (` │ └` under a member that is not the last, `   └` under the
  last). It shows with its task, wherever the task sorts or the filter
  takes it (the filter takes a task by its shells' names and what they
  are doing too). The others
  (main checkouts, any directory) have the section after the chats, in
  opening order, their repository, else their directory (`shell::where_`:
  `~`), dim where a task has its branch; attention first, they come last,
  that in REPO and `shell` in BRANCH. The filter matches that, their
  name and what they are doing. Each is an `Entry::Shell`
  (`Pick::Shell(id)`): `visible_entries` puts a worktree's after its task's
  entry and the others after the chats (last, attention first), so
  `table::render` maps a member's row to its task's entry past the shells
  between members. On a shell `App::focused` is `Focused::Shell(shell, its
  member)`; `Focused::terminal` (an agent's id, else the shell's) is what
  the pane shows (`peek_agent`, so `WatchScreen`, `Screen`, `Resize` by the
  shell's id), what `enter` types into (`Mode::Terminal { agent }` then
  holds the shell's id), what `f`/`shift-enter` attach to (no provider in
  the status bar) and `v` scrolls. The pane's title is `Shell #3 · fix-api`
  (its label, then its member's label, else its repository, else its
  directory: `shell::place`; then what it is doing). `focused_member` is `None` on a shell:
  `←`/`→` and the drop do nothing there, and `p` neither. `N`
  names it (`Mode::RenameShell`, `RenameShell`; empty: its number again; a
  refusal opens a notice). `s` is the one key that opens a shell (`!`
  was the other, gone: the owner wanted one): the picker
  (`Mode::PickRepo(_, Purpose::Shell)`, `start_pick_repo`) whose first
  item (`app::HERE`, kept first whenever it matches, and kept by
  `set_repos` as `__` items are) is `shell_here`: the focused member's
  worktree (`Member(id)`), a chat's main checkout (`Checkout`), where the
  selected shell runs (its member, else `Dir` of its directory); its
  label (`fix-api`, `api`, `~`) is in the filter, `PickerState::prefill`ed:
  drawn in the selection's style, the first character typed or pasted
  replaces it, backspace or `delete` clears it, a cursor key keeps it to
  edit (`PickerState::edit`, `prefilled`), so `s` `enter` opens one there
  and `s` then typing is one key from anywhere else. Then `~ (home)`, `.`
  (the dashboard's cwd, unless it is home), `enter path...` (any
  directory, `~/` expanded: `expand_home`), the repositories. Every other pick
  is `ShellPlace::Dir(path)` (`shell_picked`): the daemon decides where it
  belongs. All are `Action::OpenShell`: `open_shell` sends
  `OpenShell` (`Client::open_shell`: `repos::agent_env` and `[spawn]
  wrapper`, as `run_agent`), then `App::take_shell` lists it, selects it
  (the filter emptied if it would hide it) and gives it the keyboard, the
  keys queued behind dropped; a refusal opens a notice. Stop moved from `s`
  to `x`; on a shell `x` and `d` ask (`Mode::ConfirmCloseShell`: `Shell #3
  of fix-api`, `y`/`enter`), then `CloseShell`. A shell that closes while
  selected gives the selection to its task, its member focused (one on a
  main checkout: the entry now in its place, as a closed chat does); typed
  into or scrolled, the pane gives the keyboard back first
  (`stop_typing("the shell closed")`, the keys still coming dropped).
  Custom commands on a shell in a worktree get its member's `{task}`, `{id}`
  and `{dir}`; on another, its label, its id and its directory
  (`Focused::command_values`). The drop dialogs say how many shells a drop
  closes (`ui::drop_closes`). Footer: `s:shell`, `N:rename` on a chat or a
  shell. `x` and `N` are in `config::YIELDING_KEYS`, `s` stays reserved;
  `!` is no dashboard key (a custom command's like any).
- **Dashboard colours** — `tui/theme.rs`: colours by role (`theme::get()`),
  never a `Color::` in the drawing code. `DARK` (24-bit) when `COLORTERM`
  says truecolor or `[tui] theme = "dark"`, else `ANSI` (the terminal's 16
  colours; what tests draw with). `UNICORN` (`theme = "unicorn"`, Dracula's
  colours) has `Theme::rainbow`: `theme::rainbow(cell, tick)` gives the
  hues; the logo, the selection's bar, the spinners, the group rules
  (along them) and the pane's border move with `App::spin` (the loop then
  ticks all the time: `theme::animated`, off with `[tui] animate =
  false`). The border (`ui::rainbow_border`, over the drawn block) goes
  clockwise round `ui::border_path` with `theme::rainbow_around`: a
  whole number of turns of the hues round it, so no seam. The
  theme is the config's alone (no key), read when the dashboard starts.
  Scrolling the pane (`v`, in either
  scroll mode: its thick border, its chip, its title) is `scrolled` (orange, `ANSI`'s yellow:
  `warn`'s), never typing's `accent`, nor `warn` where the palette has
  another. Tests draw in another theme on their own thread only
  (`theme::in_theme`: tests run side by side). Backgrounds only on the
  header and footer bars, the selected row, marked ones, chips and dialogs: never
  behind the agent's screen (`peek.rs` keeps the agent's colours). Dialogs draw over a dimmed dashboard
  (`ui::render`, not the footer: it has their keys). A working agent's mark
  is a spinner (`App::spin`, `None` in tests; the loop ticks every 120 ms
  only while one works). What needs the user (block, question, error, ready) is in
  bold. The agent the pane
  shows is given a terminal of the pane's size (`fit_agent`,
  `Peek::wanted_size`: asked once per agent and size, again after an
  attach). `ui::tests::dump_the_dashboard_in_colour` (ignored)
  writes the fixture dashboard as ANSI text to `$TAM_UI_DUMP`.
- **Dashboard input** — prompts (the filter, the picker's filter, the task
  name, a chat's name, the path) are `tui/input.rs` `TextInput`: cursor movement and
  editing, drawn with the terminal's cursor. `tui/fuzzy.rs` matches the
  filter (task, member names, repositories, branches; the list's order
  kept) and ranks the picker, with positions to highlight. `?` is
  `Mode::Help` (custom commands included; any key or click closes). The
  mouse: `mouse_capture` turns on click, wheel and drag reports (`?1002`:
  motion only while a button is down; SGR `?1006`), off before attaching
  (before the input reader pauses: a report must never reach the agent)
  and back after. `handle_mouse` uses `App::hits`, where the last draw put
  the list's rows (entry index, member), the pane and the picker's items,
  and `Peek::area`, where the agent's screen was drawn. Selecting text in
  the pane is the dashboard's (`select_text`, `peek::Selection`): a
  terminal's own selection (shift-drag) dies at the next redraw (kitty
  drops it when anything is drawn on a line it spans: a spinner, the
  agent's status line). The left button dragged over the screen selects
  (in `Normal`, `Terminal`, `Scroll` and `Editor`, on nvim's screen
  there, through the list too, clamped to
  the screen), cells from the one it went down on to the one it is on,
  both included, kept as `peek::Spot`s (line numbers, so the selection
  stays on its text as the output scrolls; a resize drops it); drawn in
  reverse video (`Peek::draw_selection`: a modifier, no colour behind the
  agent's screen). Letting go is `Action::Copy` (`Peek::selected_text`:
  vt100's `contents_between`, wrapped rows joined, a wide character
  whole, blanks copy nothing; what the window has: `Peek::selection_cut`
  when part of it scrolled out, said after the count): `copy` writes OSC
  52 to the clipboard and the primary selection (`osc52`, its own
  `base64`) and says `Copied 3 lines` (the terminal never says whether it
  did). A click alone copies nothing; the next click
  or key (`handle_key_event`) takes the selection away. Input events are
  handled in batches (all those queued, then one draw); the screen is
  fetched again once per batch (`screen_moved`). `t` opens the picker at
  once (`start_pick_repo`, with `App::repos` from last time);
  `discover_repos` runs on a thread, `App::set_repos` merges its
  result, keeping the filter, picks and highlighted item. The picker is
  `Mode::PickRepo(picker, Purpose)` (and the path prompt
  `SpawnEnterPath(_, Purpose)`): `t`'s for a task, `c`'s for a chat (see
  Chats in the dashboard), `s`'s for a shell (see Shells in the
  dashboard), one mode so that pastes, the mouse and the repositories found
  reach all three.
- **Brief and task directory (#25)** — one brief per task: a reference the
  user gave (URL, ticket id, path; tam never fetches or reads it), recorded
  as `BriefSet` (kept with the task's events, latest only: a re-created
  name starts without one), else the local `brief.md`. Each task has a
  directory `tasks/<name>` next to the ledger (`tam-daemon/src/brief.rs`;
  the name percent-encoded, a leading `.` too, so `tasks/.dropped` is no
  task's) holding `brief.md` and `scratch/`. It is made when first needed
  (`brief::ensure`: member spawn, `GetBrief`, `SetBrief`), so older tasks
  get one; its `.task` marker holds the task's `created_at`, and a directory
  an earlier task of that name left is moved to `.dropped/`. The template
  has `## Shared` and `## <name> (<member id>)` per member (ids: short names
  can change). `handle_drop_task` retires it once the ledger has the drop
  (`brief::retire`): scratch goes, a `brief.md` with more than the template
  (`is_written`) moves to `.dropped/<dir>-<date>.md`, said in `Dropped`
  warnings. `GetBrief`/`SetBrief` take a task name, else a member target,
  and reply `Brief { task, brief: TaskBrief }`; `TaskInfo` does not carry
  it. The `SessionStart` note (`peers::session_note`) adds the brief, the
  heading to write under, the scratch directory, and the peers' worktrees
  the agent can read (see What an agent may reach).
  CLI (`tam-cli/src/brief.rs`): `tam new --brief REF` (set after
  `CreateMembers`, before the agents start), `tam brief [NAME] [--set REF |
  --local] [--json]`, and `tam peers` shows it. `[[brief.patterns]]`
  (`match`, `reference`, `prompt`; `{0}`…`{9}`, `{brief}`), read by that
  module only, expand a typed brief and give `tam new` its start prompt
  unless `-p`; a typed path that exists is made absolute. Every member gets
  the same start prompt: its own part comes from the note (its repo, its
  peers) and the brief, or `tam msg`. Merging tasks (`brief::merged`, #122):
  the target keeps its brief; the directory of each source goes, whole, to the
  target's `scratch/from-<source>/` (without its marker; its reference, if it
  had one, as `reference.txt`; one that holds only what tam put there is
  removed), then the target's own follows the merged task's name. A drop keeps
  the `brief.md`s written in there too (`retire`, at any depth: `from-*` in
  `from-*`). A directory without a marker was made by hand before the task first
  needed it: the task's.
- **What an agent may reach (#25, #116)** — `provider::TaskAccess { dirs,
  writable, read_only, rules }`, by `DaemonState::access` (`daemon/access.rs`): a
  member, its task's directory and its peers' worktrees (read only); in a
  project, the project's directory (read only, but for a chat: a rule holds for
  a whole session, in which it may come to supervise); the chat that supervises
  it, that directory (writable), the tasks' own and worktrees and the other
  chats' checkouts (read only). Given at every spawn, Claude's `--settings` JSON
  (`claude_access_settings`): `additionalDirectories`, `allow` and `deny` of
  `Edit(//<dir>/**)`, and the `rules` of its project in `allow` (see The
  project's branch and rules). Not `--add-dir`: variadic, it would take the prompt as a
  directory. Claude restores none of it on `--resume` (`provider::grants_access`:
  Claude and pi, not a test's plain program). pi agents get the read only ones
  in tam's extension's flag, which refuses pi's `edit` and `write` there (see
  pi).
  What comes later (a peer joins, a task its project) is not asked of the user
  either: `access::granted` answers a `PermissionRequest` at its `HookEvent`
  (`Response::HookOutput`, printed by `tam hook-notify`) before the agent shows
  as blocked, when it asks for nothing but a file there (`answer::granted`:
  Claude's file tools, never a command; the path resolved, links followed)
  for want of a permission (`lacks_permission`: Claude then offers to give it, in
  `permission_suggestions`; a request that an `ask` rule raises for a file in a
  directory of the session comes without an offer, and is the user's), with all
  of the access for the rest of the session (`updatedPermissions`:
  `addDirectories`, the rules). In the log: `access.given`. Known limits: in a
  directory the session has not, the offer is there also when an `ask` rule of
  the user's matches the file, so that first request is answered all the same;
  in auto mode Claude asks nothing, so it reads there at once, and the rule
  against edits comes at its next start, as pi's does.
- **Merge and split** — `MergeTasks { into, from, name, by }` (`tam merge INTO FROM...
  [--name NAME]`; `name` is #122's, protocol 8)
  and `SplitMember { member, name, by }` (`tam split TASK/MEMBER [NAME]`, by default
  named after the member's branch) move members between tasks: one ledger
  append (`Ledger::merge_tasks`: a `MemberMoved` per member of each `from` task,
  then its `TaskDropped`, then `TaskRenamed` for another name than INTO's: a new
  one, or a `from` task's, free by then; `State::rename_task` rewrites the kept
  events, so compaction writes the new name only and no rename;
  `Ledger::split_member`: `TaskCreated`, `MemberMoved`),
  no git, agents keep running. A merge into another project moves tasks there:
  for an agent, the rule of `PlaceInProject` (`may_not_merge`). A moved member
  joins last: no member already in the task is renamed. Compaction must fold a
  member whose first task is gone:
  `State::move_member` rewrites its kept `MemberAdded` to name its current task,
  keeps only its latest `MemberMoved` (a move into its own task, as a compacted
  ledger has, puts it last again: join order, so short names), and lowers the
  order of the target's `TaskCreated` to the member's `MemberAdded` (task events
  sort first at equal order). The handlers (end of `daemon.rs`) refuse an
  unknown task, a task in `dropping` (at once, then again under the worktree
  lock, taken so that a creation or drop under way ends first), a task's only
  member, a taken or empty name. Events: the target's `TaskUpdated` (split, or a new name:
  `TaskCreated`), `AgentUpdated` for each moved running agent (under another name,
  for all), then the `TaskDropped` of each name that is gone (split: the source's
  `TaskUpdated`): to clients a name is the task. In that order, so that the
  dashboard finds a member where it went before its old task goes
  (`App::take_moved`: it leaves the other task and takes its agent along), and
  the selection, the pane and the keyboard follow the member shown
  (`App::follow`).
  Reply `Moved` (tasks, moved ids, labels before, members told; JSON
  `schema::Moved`). Running Claude agents of the members involved are told
  without being woken: `DaemonState::peer_changes` keeps what changed
  (`Change`s, `note_change`; `peers::Merge`: `here`, `away`; `split_away`,
  `split_off`), and their next `UserPromptSubmit` or `PostToolUse` (not a
  subagent's: payload `agent_id`) gets `HookContext` with it and the note of a
  session start as it is then (`DaemonState::session_note`, unless none of the
  changes calls for it: `Change::with_note`); a `SessionStart` or the agent's
  exit forgets it. A member that joins
  (`CreateMembers { join }`, `AdoptWorktree { join }`) is told of the same way to
  the agents of the members before it (#122: `note_joined`, `peers::joined`). Names through a merged task stop resolving; member ids do not. Briefs
  (#25): the target keeps its brief, a source's `BriefSet` goes with its task,
  and a task split off starts with the local brief. The directories move at once
  (`merge_task_dirs`: see Brief and task directory), the new task's is made
  (`ensure_moved_dirs`): the note names it, and where a source's went. What an
  agent may read follows it (see What an agent may reach); known limit: Claude
  asks before it writes in the directory of the task it moved to, or its own
  task's under another name, until its next start. A drop
  of one member checks under its claim that the member is still in the task it
  claimed.
- **Chats (#63, tracking #70)** — an agent session on a repository's main
  checkout, started from tam: it owns nothing on disk (no worktree, no
  branch), several run on one repository at once. Its own kind of object,
  not a task with a flag, and it keeps the agent it was made with: the
  client sends `CreateChat.provider` from `[agent] program` (Claude when it
  names none, and for chats from before pi) and `ChatInfo.provider` is what
  `RunAgent` sends for it, so its sessions, title and history stay one
  agent's (`sessions::read/history/session_file` take the agent). Protocol
  6 (`provider` in `CreateChat`, `ChatHistory` and `ChatInfo`, and `pi` in
  `RunAgent`: an older daemon would run pi as a plain program and record
  its chats as Claude's). Ledger:
  `ChatCreated { chat, dir, name, session, provider }` (`serde(default)`:
  Claude's),
  `ChatRenamed`, `ChatKept`, `ChatTurn`, `ChatClosed`; the id (`c-xxxxxxxx`) is
  its agent's id and `$TAM_AGENT_ID`. Its agent's runs, sessions and messages
  are the member events with the chat id in `member`/`to`/`from`:
  `ledger::History` (runs, response, messages, events) is shared by
  `MemberRecord` and `ChatRecord`, `State::history(id)` finds either, so
  `run_started`, `session_reported`, `current_session`, `send_message`… take
  either id; `run_started`/`run_ended` return an `Owner` (`Member(task,
  member)` or `Chat`) whose `updated()` is `TaskUpdated` or `ChatUpdated`.
  Compaction drops a closed chat's events, keeps only the latest rename, keep
  and turn. Listed in creation order (`ChatRecord::order`). Requests (handlers
  at the end of `daemon.rs`): `CreateChat { dir, name, session, provider }`
  records only (`worktrees::check_main_checkout`, the same check as
  `check_new`; the dir resolved; a session is refused unless the files of
  that agent have it run in that checkout (`session_of`: the error names
  where it looked; not looked for when that is unknown, no `HOME`), and when another
  chat holds it; checked again at the first start); `RunAgent { member:
  <chat id> }` starts its agent in the checkout, that chat's provider when
  the request names none, `Current` being the latest session it had a turn
  in, else the one it was made from (`ChatInfo::session`); `ListChats`, `GetChat`,
  `RenameChat`, `KeepChat`, `CloseChat` (agent taken out, `ChatClosed`, then
  killed and waited for outside the lock; replies the chat as it was, with
  its session, to make it again; never touches the checkout, its branch or
  Claude's transcript). Chat targets: an id or a name (`resolve_chat`; names
  unique among chats, trimmed, never id-shaped). Events `ChatCreated`,
  `ChatUpdated`, `ChatClosed`. `ChatInfo::label()`: the name, else the
  title, else the id (only the name and the id resolve). Last turn (#65):
  `ChatTurn` at a `UserPromptSubmit` the user typed (`handle_inbox_hook`,
  `inbox::prompt_origin`), `ChatInfo::last_turn_at`.
  What does not apply: worktree creation, reconciliation and health, repair,
  adopt, drop, brief and task directory, merge and split; nor `TaskAccess`, but
  in a project. Its start note is its own
  (`peers::chat_note`). Answers, screen, keys, attach and the inbox go by agent id:
  unchanged. Messages: `SendMessage.to` takes a chat's id or name after every
  other kind of target (`Ledger::resolve_recipient`: a target naming a task
  never reaches a chat); messages label a chat by its id (`message_label`:
  reply hints must resolve back); `ListMessages` takes a chat. A chat's
  agent is a caller like any shell: `sender_member` is the chat,
  `ResolveMember { from: <chat> }` resolves as from no task. `resolve` says
  a chat (id or name) is no task member, and the cwd never names a chat
  (`member_at` stays members only): `tam run`/`attach` with no name in a
  main checkout find no task, `tam peers` says "not in a task". Notify:
  `{task}` is a chat's label, `{id}` its id; custom commands give the same, `{dir}`
  being the main checkout (see Chats in the dashboard). Titles and history (#64): the daemon's
  `sessions.rs` is the only reader of the agents' session files, both
  undocumented formats: a file it cannot read gives nothing. Claude's are
  `<claude dir>/projects/<project>/<session>.jsonl` (`project_name`: every
  UTF-16 unit but ASCII letters and digits a `-`, past 200 cut and hashed);
  from the last 64 KiB, then the first (`WINDOW`: what Claude reads for its
  own list, and Claude writes these lines again every 32 KiB): the latest
  `custom-title` (the user's `/rename`; an empty one takes it back), else
  the latest `ai-title`; the latest `last-prompt`; the file's mtime. pi's
  are `<timestamp>_<id>.jsonl` where pi decides at its start for the
  directory it runs in, resolved (`process.cwd()`): `PiEnv::sessions`
  (`sessions::pi_sessions` with the daemon's environment) takes
  `$PI_CODING_AGENT_SESSION_DIR`, else `sessionDir` in
  `<dir>/.pi/settings.json`, else in `<agent dir>/settings.json`, else
  `<agent dir>/sessions/<project>` (`pi_project_name`: one leading separator
  dropped, `/`, `\` and `:` a `-`, between `--`); the agent dir is
  `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`; `~` expanded, a relative path
  joined to the directory, `..` lexically, as pi does. A custom directory
  is every project's: a session is one whose header (the first line: `id`,
  `cwd`) says it ran in that directory, wherever it is
  (`PiSessions::file`, `history`). The lines read the
  latest `{"type":"session_info","name":…}` (the user's `/name`) and the
  first and last user `message` (a string or text blocks joined) but tam's
  deliveries (`inbox::is_delivery`, the shape `format_message` writes), in
  the same `WINDOW` from the end, then the start, the first further
  (`FIRST_PROMPT_SCAN`); the title is pi's own label, the name else the
  first prompt (pi generates no title). `read`,
  `history`, `session_file`, `sessions_dir` (where it looks, for errors)
  take the agent; `claude_session`, `claude_history`,
  `claude_session_file` and `pi_session`, `PiSessions` are the readers.
  `ChatInfo::title`/`last_prompt` are those of the session the chat is in:
  `DaemonState::chat_in_session` says which, from memory (its agent's hooks'
  transcript, and its open run's session, its hooks' session, else the
  chat's), and the file is found off the state lock
  (`chat_session_file`, `sessions::session_file` for the chat's provider);
  none for a new session nobody typed in. They are kept in the ledger's
  memory
  (`Ledger::set_chat_session`, never written), read off the lock on start
  before the socket is bound, then every 10s (`CHAT_SESSION_INTERVAL`,
  `Daemon::chat_sessions_every` in tests), `ChatUpdated` when they change;
  a file whose mtime and size are those of the last pass is not read
  again (`sessions::Reads`, the loop's own: a pass keeps the files it
  read).
  `ChatHistory { dir, provider }` (a main checkout; the configured agent's
  sessions, Claude's when a client names none) replies `Sessions`
  (`SessionInfo`: id, title, last prompt, `modified_at`), newest first,
  without the sessions with neither title nor prompt and those a chat holds
  (its `session`, and the one its agent is in). Context use (the last
  message with a usage; Claude's own, `<synthetic>`, have zeros; against the
  window its hooks report, `HookData::context_window`, else 1M) reads the
  transcript of the session a chat is in (`chat_in_session`, then
  `chat_session_file`: the chat's provider's files), never guesses it
  (several sessions share its directory). Known limit: under the
  daemon's `HOME`/`CLAUDE_CONFIG_DIR`/`PI_CODING_AGENT_DIR`.
  The dashboard: see Chats in the dashboard.
  CLI (#66, `tam-cli/src/chat.rs`): `tam chat [REPO]` (`repos::resolve`,
  as `new -r`: from a worktree, its main checkout) is `CreateChat`, then
  `KeepChat` with `--keep`, then `RunAgent` (`Current`); a failure after
  the create closes the chat again (never ran, and it would hold
  `--session`). `tam close CHAT [-y]` (confirms on a terminal: refused,
  exit 1, without one and without `-y`; "n" keeps it; prints the `tam chat
  REPO --session S` that makes it again, with the agent to configure first
  when the config names another one), `tam rename CHAT [NAME]` (a
  shell's id too: `shell::rename`), `tam keep CHAT [--off]` take chats only (`GetChat` first: 3 not found, then 1
  refused); a task's name gets a hint. The commands that take a member
  take a chat through `ResolveTarget` (`Client::resolve_target`,
  `main::resolve_target`): `Ledger::resolve_recipient`, the rule of `tam
  msg`, so a task (name, `TASK/MEMBER`, member id, a peer's short name)
  always comes before a chat's id, then its name; `stop`, `wait`, `result`,
  `history` try a task name first (all its members). `check_chat_name`
  refuses a task's name and `<task>/…`; a task made later takes the name,
  the chat stays reachable by id. `GetOutcomes`/`WaitAgents` take chats
  (`resolve_members`, `outcome`: `MemberOutcome.task` empty). `tam run
  CHAT` refuses `--new-session`/`--session` (the daemon would not check
  another chat holds it); a session that can no longer be resumed gets
  the way out (`chat::cannot_resume`: `tam close`, then `tam chat`).
  `drop` and `merge` say a name is a chat's (`chat::not_a_task`; the
  others through `Ledger::resolve`, which says so for a chat's id or
  name). `tam history TASK/MEMBER` (or a member id) shows its task's.
  Shown by `ChatInfo::label()` (name, else its session's title, else id),
  named by id in every hint (`chat::describe`, `tam attach c-…`): a title
  does not resolve. `tam ps`: a chats table above the tasks (`ps::chat_lines`,
  an ID column, its own header), status the agent's else idle, LAST the
  last turn else creation, CLOSES `closes_at` as time left rounded up
  (`ps::closes`: `in 3d`, `due`, `kept`, `-` off); `ps --json` a new
  `chats` key (`schema::PsChat`: `id`, `name`, `label`, `title`,
  `last_prompt`, `provider`, `keep`, `closes_at`, …, then a member's agent
  keys).
  Documents for a chat (`schema::Subject`, flattened): `chat` where a
  task's have `task`, the chat the one entry of `members` (`name` null when
  unnamed, no `branch`); `close`/`rename`/`keep --json` print
  `schema::ChatDoc`. Schema version stays 1.
- **Chat autoclean (#65)** — `tam-daemon/src/autoclean.rs`, passes at the
  end of `daemon.rs`. A chat is closed by itself after `[chat] autoclean`
  days without a turn (3 by default, fractions allowed; `0`/`false` off,
  `true` 3; a config or value that cannot be read: off, warned in the
  daemon's log, so a typo never starts closing chats). Elapsed time from
  the latest of its creation (also for one made from an existing session),
  its last `ChatTurn`, its last un-keep (`ChatRecord::unkept_at`, from
  the `ChatKept` compaction keeps) and its last wake from a snooze. A `ChatTurn` is also recorded when the
  user answers what a chat's agent waited on (`DaemonState::user_answered`:
  a hook takes it out of `blocked`/`question`, or `Answer`): only the user
  ends that. A kept chat is exempt; starting its agent is no turn.
  `clean_chats` runs at start, before the socket listens (no agent runs
  then: every chat past its time goes), then every `autoclean::INTERVAL`
  (60s; `Daemon::autoclean_every` in tests), reading the config again each
  time (`autoclean::Source`; `Daemon::close_chats_after` gives the limit
  instead, for tests). In one hold of the lock it closes the chats past
  `closes_at` whose agent is not running, or is `ready`/`idle`/`error`, not
  busy in the background, with no viewer (attached, or typing in a pane:
  `autoclean::may_close`), through
  `DaemonState::close_chat` as `CloseChat` does (`AgentExited`, `ChatClosed`,
  the agent killed outside the lock); only the log says it was autoclean.
  Clients get `ChatInfo::closes_at` (from when it is closed, once at the
  prompt; `None`: kept or off), computed in `State::chat_info` from the
  limit the daemon gives the ledger (`Ledger::set_chat_limit`, in memory; a
  change pushes `ChatUpdated` for every chat): #67's last day and time left.
- **Snoozes (#114)** — a task or a chat out of the list for a time, a whole
  one, never one member: `TaskInfo::snooze`/`ChatInfo::snooze` (`Snooze { at,
  until }`, `None` awake). Ledger events `TaskSnoozed`/`TaskWoken` and
  `ChatSnoozed`/`ChatWoken`, by `ledger::Entry` (a task's name or a chat's id;
  `Ledger::{snooze, wake, snoozed, snoozes_over}`), the latest snooze kept, a
  task's wake keeping nothing, a chat's its time (`woken_at`). Requests
  `Snooze { target, until }` and `Wake` (`daemon/snooze.rs`, a child module of
  `daemon.rs`, as what #114 adds): a task's name, a chat's id or name, or the
  member of a task of one; protocol 7. What ends one is the daemon's
  (`DaemonState::wake`, which pushes `TaskUpdated`/`ChatUpdated`): its time
  (`wake_due`, every second, and at start before `clean_chats`), what an
  agent newly needs the user for (`snooze::newly_needs`, told from the hook in
  `handle_hook_event`, never from the states the monitor samples: two
  questions within a second are two, and one Claude reports twice, by
  `PreToolUse` then `PermissionRequest`, is one), a crash (an exit by itself
  with a code other than 0: `reap_exited`), a prompt or an answer the user
  types. Not a turn that ends, a message, someone looking. No notification
  about a snoozed one's agents (the wake comes before the monitor's look, so
  what woke it does notify; its time being up notifies of nothing). A member
  joining wakes the task; a merge keeps the target snoozed only if every
  task merged was, until the earliest end; a task split off is awake.
  Autoclean leaves a snoozed chat (`closes_at` `None`), whose time starts
  again when it wakes. CLI (`tam-cli/src/snooze.rs`): `tam snooze NAME
  [WHEN...]`, `tam wake NAME`; WHEN is `when.rs`'s, a pure function of the
  text, the time now and the zone's offset (`when::Clock`: tests give both;
  `tam_daemon::clock` has the calendar, no date library), days starting at
  9:00. One that names no time to come is a usage error (`snooze::check`,
  run on what clap parsed: exit 2). `tam ps` (`ps::text`, all its tables)
  lists the snoozed ones last, in a table with WAKES for RUNS; `ps --json`
  leaves them in place, with a `snooze` key.
  Dashboard: `App::visible_entries` leaves them out of the list (`Entry::
  snooze`), then adds one entry, the last in either order, for them all
  (`Entry::Snoozed`, `Pick::Snoozed`, `Row::Snoozed`: how many, when the next
  wakes), followed by them (`App::snoozed_entries`: the next to wake first,
  no groups, a task's members and shells below it) when `snoozed_open` or the
  filter is not empty (`snoozed_shown`). That entry has no `App::focused`: the
  keys on a task or agent do nothing there, `enter`, `h`/`l` and a click fold
  and unfold it, the pane lists them (`tui/snooze.rs`, `pane`). Their rows
  are dim but for the characters the filter matched (`table::dimmed`), with
  `until …` after the name; neither the header's counts nor "need you" nor
  the spinner nor `a` takes them, and git is not asked about those folded away
  (`branch_due`). `z` (`snooze_or_wake`): awake, `Mode::Snooze`
  (`SnoozeDialog`: `choices` are 3 hours, tomorrow, Monday, no end, as what
  is typed matches them, before them the time typed when `when::parse` takes
  it), then `Action::Snooze`; snoozed, `Action::Wake`. Snoozed from here, the
  selection goes to the entry now in its place (`take_snoozed`), not along
  with it. `App::reveal` unfolds them for an entry that must show (a shell
  opened there, the one selected when the filter is emptied).
- **Projects (#116)** — a goal: a name, the chat that supervises it, and the
  tasks, chats and shells that are part of it (`ProjectInfo { id, name,
  supervisor, created_at, snooze, file, max_agents }`; `project`, its id, on
  `TaskInfo`, `ChatInfo` and `ShellInfo`). Protocol 9, 10 for what its
  supervisor does. In the ledger
  (`ledger/projects.rs`, a child module as `daemon/projects.rs` is):
  `ProjectCreated`, `ProjectChanged` (both with all of `ProjectSettings`, so
  compaction keeps the latest), `ProjectClosed`, `ProjectSnoozed`/
  `ProjectWoken`, and where a task or a chat is: `TaskInProject`,
  `ChatInProject` (the latest kept; `None` for none). A shell's is with the
  shell, in memory (`Shell::project`; `None` for one in a worktree: it is where
  its task is). The id (`p-xxxxxxxx`) never changes: everything on the wire and
  on disk is by it, the name is what is shown and typed (unique, no `/` nor
  `:`: #117 writes `MACHINE:NAME`; never a task's, another chat's or an id;
  kept when a task made later takes it).
  What joins by itself (`DaemonState::project_for`): what an agent of the
  project creates (`from` of `CreateMembers`, `AdoptWorktree`, `CreateChat`,
  `OpenShell`), what is asked for with `project` (`--project`; the dashboard's
  open one), a shell on a chat's checkout from `tam shell CHAT`. An agent of a
  project makes nothing in another, nor joins a worktree to a task there. A merge
  keeps the target's project, a split the source's. The supervisor cannot be closed,
  taken out or snoozed by itself, and autoclean leaves it
  (`Ledger::supervised_by`); a chat's autoclean clock starts again when it
  joins or leaves a project or no longer supervises one (`placed_at`). Closing
  forgets the project alone. What agents may do: `daemon/projects.rs`'s head;
  a guard as `tam ask`'s, on `from` (in `DropTask` too: the one that supervises
  drops its project's tasks, never with `--force`). A project is an `Entry` like a task and a
  chat, so a snooze is `daemon/snooze.rs`'s: asleep, so are all its agents
  (`is_snoozed`), and any of them wakes it; not what joins it, which its own
  agents add meanwhile.
  A project's name reaches its supervisor after every other name
  (`Ledger::resolve_recipient`): `tam msg`, `attach`, `run`… CLI
  (`project.rs`): `tam project [list] | new | show | add | remove | set |
  close`, resolved by the client (`Client::find_project`: an id, then a name);
  `new` is from a chat's agent (its own chat), `--chat`, else a new chat whose
  agent is started, undone with the project when it cannot be. `Listing` puts
  what the daemon lists with its projects: `ps::ps` prints a row per project
  and the rest, `tam ps PROJECT` its content alone; `ps --json` keeps
  everything, with `project` (its name) on each entry and `projects`.
- **The project's supervisor (#116)** — the agent of the chat that supervises:
  tam tells it what it decides and what it leaves to the user, wakes it with
  what happens, and bounds what it starts. `tam-daemon/src/project.rs`: the
  project's file, `projects/<id>/project.md` next to the ledger (by the id: a
  name changes), its memory: made with the project or when first needed
  (`ensure`; a template nobody wrote in follows the name), kept in
  `projects/.dropped/<name>-<date>/` when the project closes if anything was
  written in it (`retire`, the reply's `kept`); the notes: `supervisor_note`
  (role, what is in the project now, the user's own `supervisor.md` next to the
  config, whole or as a path to read: `Instructions`) under `MAX_NOTE`
  characters, since Claude replaces an `additionalContext` over 10,000 by a file
  it does not say to read; `member_note`; `quiet_text`. Told at a
  `SessionStart`, and as a `Change` when a chat comes to supervise, a task or
  chat is put in or taken out (`daemon/projects.rs`: `tell_entry`), and to the
  supervisor what others do in it (`tell_supervisor`: never what it did itself,
  nor what a report tells). Changes told with a note stay under Claude's limit
  too (`peers::told`, `MAX_CONTEXT`): the oldest make room.
  `daemon/supervisor.rs`: it and the project's agents write to each other
  without the hop limit nor the rate (`unlimited`), and its word resets the
  chains as the user's does (`reached`); not the user's word otherwise. What an
  agent ends, fails or asks is with it rather than with the user
  (`AgentDetail::with_supervisor`, `waits_with`) as long as its agent runs with
  tam's hooks and is told of it, or about to be (`reports::is_supervisors`):
  never a permission, a turn the user prompted, a guessed `ready`, nor a
  question `tam ask` cannot answer. Then no notification and no wake of a
  snooze, nor for a crash it is told of (`crash_is_supervisors`); clients show
  `TaskStatus::WithSupervisor` (dim, not `needs_attention`). `watch_waits`, each
  second, tells clients when it comes back to the user, and notifies if the
  supervisor ended by itself (`Supervision::lost`); what then ends the snooze is
  kept meanwhile (`slept_through`, `wake_returned`, before the notifications).
  Woken, never polling: the reports of every agent of the project, then once
  nothing runs any more (`watch_quiet`, `ReportKind::Quiet`, from the project's
  id): no other agent at work or with messages coming, itself at its prompt,
  unseen, its last turn not the user's, for `QUIET` (60 s, `Daemon::quiet_after`
  in tests); once, until another of its agents has work (`has_work`).
  How many agents run at once (`max_agents`: `ProjectSettings::agents`, else
  `[project] agents`, 4, read again every 10 s and at each start by an agent,
  before the lock: `read_agent_limit`; `AgentLimit`, `Daemon::project_agents` in
  tests): `no_room` refuses an agent's
  `CreateMembers { starts }` and `RunAgent` before anything is made; the user's
  starts count, and are never refused; the supervisor's own does not count.
- **The project's branch and rules (#116)** — `ProjectSettings::{branch, rules}`,
  changed with `ChangeProject` (`ProjectChange::{Branch, Rules}`).
  The branch (`tam project set --branch`, which the supervising agent may run
  too) is a name, the same in each repository: checked for shape alone
  (`project::branch`), looked for where a task starts from it
  (`worktrees::Base::missing`). tam neither makes nor merges it: the supervisor
  does, from `project::branch_note` (where to merge, the three checks before
  each merge, the pull requests at the end), told with its role and at its next
  step when the branch changes, by its own doing too; the agents of the tasks get
  `target_note`, unless they are on that branch.
  The rules (`tam project allow`, refused to every agent) are Claude's permission
  rules, `ProjectRules { tasks, supervisor }`, two lists that share nothing:
  other chats, and pi, get none. `project::rule` takes what Claude reads as one
  (it skips any other by itself, and says so on that agent's screen alone; the
  hooks of the same `--settings` stay). `{branch}` is the member's recorded
  branch (`rules_on`). An agent may make a task on a branch it names, a release
  one too, so a rule with it is only given for a branch that tam made with the
  worktree (`MemberAdded.new_branch`, `Ledger::has_new_branch`: the daemon's word,
  never in a request; absent, so no, for a worktree adopted or recorded by an
  older tam). It has to hold in each repository of the task
  (`access::another_branch`): its agents have each other's worktrees in their
  sessions, and Claude (2.1.358) takes an allowed command after a `cd` there in an
  earlier call (a `cd` out of the session's directories is refused, in auto mode
  undone). So when a repository that has a branch of that name from before joins the
  task of an agent started with such a rule, `access::granted` leaves it to the user
  whether that agent goes there. Known limits: a clone or a submodule inside a
  worktree, and that user's yes for the session, to a question that names the file
  alone.
  It is left out too for the default branch, which one tam made may be by now, and
  for one whose name could mean something else in a command (`is_plain`: `+main`,
  `heads/main`, `a;b`); in a supervisor's list it is refused: that agent sets the
  project's branch, so it would widen what it may do. Given at a start
  (`access::rules`, before the lock: git says which branch is the default one) and
  kept with the agent (`Agent::rules`): what a note says it may do is what it was
  started with, never what changed since.
- **Projects in the dashboard (#116)** — `tui/projects.rs`. `App::projects`, from
  `ListProjects` at start, then the events. The list shows one view at a time:
  `App::project` is the open one's id, `None` the main view.
  `App::visible_entries` and `rows` take what is in it (`in_view`): the main
  view has a row per project (`Row::Projects`, `Entry::Project`,
  `Pick::Project(id)`), then what is in none; an open one its supervisor
  (`Row::Supervisor`, first in either order until attention sorts it), then its
  tasks, chats and shells. An entry whose project the list does not have (yet, or
  any more) is in the main view, so nothing is ever in neither. A project's row
  has no agent (`App::focused` is `None`): its status is the most urgent inside
  (`project_status`, not a snoozed one's), the time in it, the pane a list
  (`pane`). `enter`, a click on the selected row, and whatever must show an entry
  (`App::reveal`, `follow`, `a`) go through `show_view`, which keeps how each view
  was left (`App::left`: selection and scroll); `open_project` goes back there,
  the supervisor the first time. `esc` in the list, so the leave key too, is
  `step_back`: the filter, then the marks, then `leave_project`. An open project
  that closes leaves for the main view (`remove_project`). The filter finds a
  project by what is inside (`finds_inside`) and stays on opening it when it does.
  Counts, "need you" and the spinner are the view's (`heads`); `a` takes every
  view's (`requests`).
  Marks (`App::marked`: `Pick`s, in marking order) are on tasks, chats and shells
  in no worktree, for `P` and `M`, those of the view alone (`marks`); a chat
  that comes to supervise loses its mark (`prune_marks`). `P` (`ask`):
  `Mode::PickProject` lists `+ new project`, the projects, `take out of …`; a new
  one is made of the chat among them (`Supervisor::Chat`), else of a new chat on a
  repository to pick (`Purpose::Project`), then named (`Mode::NameProject`, `N`'s
  too, which stays open on what the daemon refuses). `create` starts that chat's
  agent, undoing both when it cannot; `d` is `Mode::ConfirmCloseProject`. What is
  made in an open project has its id in the request: the dashboard's client is
  the user, with no agent to join by.
- **Merge and split in the dashboard (#122)** — `tui/moves.rs`. `space` marks
  the selected entry (see Projects in the dashboard; `mark`); `esc` takes the
  marks off, `prune_marks` those of what is gone. A marked row has `✓`
  before its name and the theme's `marked` style (`table::render`: the
  entry's own row only). `M` (`ask_merge`: the marked tasks but the selected one,
  into it; a marked chat or shell is refused) and `S` (`ask_split`: `App::focused_member`) open `Mode::Move`
  (`MoveDialog { what: Move::Merge | Split, name, refused }`), the name
  prefilled with the task's the key was pressed on (the owner's choice: a split
  has to change it), or say in the status line why not: nothing marked, an
  only member, a task in `App::setting_up`. `enter` refuses an empty name or
  another task's there (`handle_key`), else `Action::Move` (`run`); what the
  daemon refuses is said in the dialog too, which stays open. Done, the marks
  go (a merge) and the task it made is selected: `App::await_task` waits for
  the list to have it with those members (`take_arrived`, at each task event;
  no longer once the user moves the selection),
  since the reply may come before the events, while a task merged away still
  has the name. In the log: `merge`, `split`, as actions and modes.
- **Shells (#81, tracking #80)** — the user's `$SHELL` on a PTY the daemon
  owns, in a task member's worktree, a repository's main checkout or any
  directory (`tam-daemon/src/shell.rs`, handlers at the end of
  `daemon.rs`): a `Pty` plus where it runs, its number and its name. Not an agent: `DaemonState::shells`,
  apart from `agents`, under ids of their own (`sh-xxxxxxxx`), so hooks,
  state, notify, ledger runs, the inbox, wait/result, autoclean and `List`
  never see one; nothing in the ledger (a daemon restart closes them, none
  is resumed). `DaemonState::pty` finds an agent's or a shell's PTY for
  `Attach`, `Screen`, `WatchScreen`, `Keys`, `Resize` and `Scrollback`
  (`not_found` says shell or agent by the id's shape); `Kill` refuses a
  shell's id, `Spawn` an id a shell has. Requests: `OpenShell { on:
  ShellPlace::Member(target) | Checkout(dir) | Dir(dir), env, wrapper }` (a
  member as `Ledger::resolve` takes it, refused while its task is in
  `dropping` or its health is gone or broken, checked, numbered and
  inserted in one hold of the lock; a checkout through `main_checkout`, as
  `CreateChat`, git before the lock; a directory (absolute, there,
  resolved: `shell_dir`, git before the lock) goes to the member whose
  worktree holds it (`Ledger::member_at`, then refused as a member is),
  else to the main checkout holding it (git's toplevel is its main
  checkout: not a linked worktree), else to itself (`Place::Dir`, `repo`
  `None`): `DaemonState::dir_place`; it opens in that directory, not the
  place's root), `ListShells` (in opening order, `Shell::seq`), `CloseShell
  { id }` (replies the shell as it was, once it is gone), `RenameShell {
  id, name }` (`shell::name`: trimmed, blank for none, no control
  characters; a label only, never resolved, so neither unique nor checked
  against tasks; kept in memory as the shell); events `ShellOpened`,
  `ShellUpdated` (renamed, or what it is doing changed), `ShellClosed`;
  what it is doing: `Shell::observe`, from `state_monitor` every second
  (`DaemonState::watch_shells`, under the lock: a few system calls each):
  the foreground process group of its PTY (`tcgetpgrp` on the master) when
  it is not the shell's own (its pid: it leads its session), its command
  line (`shell::command_line`: the program's file name, then its
  arguments, control characters as spaces, 200 characters at most; Linux
  `/proc/<pgrp>/cmdline`, else `comm`; macOS `proc_name`, the name only),
  and the shell's current directory (`/proc/<pid>/cwd`; macOS
  `proc_pidinfo` `PROC_PIDVNODEPATHINFO`; elsewhere neither). Never
  logged (`activity::reply` says `shell` only). `ResolveTarget` replies `Shell`
  for an open shell's id, after every other kind. `ShellInfo`: id, member
  (`None` elsewhere than a worktree), name, dir, repo (`None` in a
  directory of no worktree nor checkout), number, pid, opened_at, viewers,
  command, cwd; `label()` is its name, else `Shell #3`. Protocol 5 (the `Dir` place,
  `RenameShell`, `ShellUpdated`). The number counts per place
  (`shell::Place`: a member by id, so a merge or split keeps its shells and
  their numbers; a checkout or directory resolved): the highest open there
  plus one, 1 when none
  (`shell::next_number`; exited shells reaped first). Program: `$SHELL` of
  the client's env (the daemon's when it sent none), else `/bin/sh`, no
  arguments (no login shell: it would redo the caller's environment),
  through `[spawn] wrapper` (`Launch`, as `RunAgent`); `TAM_AGENT_ID` and
  `TAM_SOCKET` removed whatever the env (`NOT_FOR_SHELLS`): what is typed
  there is the user's (`tam msg` from a shell is from the user). Closing
  (`Pty::hang_up`): SIGHUP, which bash and zsh pass to their jobs (each in
  a process group of its own: the group SIGKILL alone, `Pty::kill`'s
  fallback, orphans them); SIGKILL of its process group if it is still
  there after 1s; then, for at most 1s, until nothing holds the PTY
  (`Pty::released`: the reader ended), so the shell a forking wrapper
  started and its jobs are gone too. Known limits: dash (`sh` on Debian)
  does not hang up its background jobs, they stay; a wrapper that forks the
  shell instead of `exec`ing it leaves the shell while it runs a
  foreground job (the kernel hangs up that job only). Exit: polled with the
  agents (`reap_exited` → `reap_shells`), also before `ListShells` and a
  number is given. Drop: `stop_and_remove`/`stop_and_remove_member` take
  the members' shells with their agents (`take_shells_of`, `ShellClosed`)
  and `stop_all` waits for them all before any worktree goes; never a
  `DropRefused` reason, and `Dropped` does not count them (a client counts
  its `ShellInfo`s). Lifetime: an open shell keeps the daemon up;
  `Shutdown` closes them. Clients: the dashboard (#82, see Shells in the
  dashboard) and the CLI (#83, `tam-cli/src/shell.rs`). `tam shell
  [TARGET] [-r REPO] [-d] [--json]` (`shell::open`) opens one through
  `Client::open_shell` (as the dashboard: `repos::agent_env`, `[spawn]
  wrapper` read at each open), on: TARGET resolved by the client
  (`resolve_target`, as `tam run`: a member, then opened by its id; a
  chat's main checkout; a shell's id refused); `-r` a main checkout
  (`repos::named`, shared with `tam chat REPO`); else the member at the
  cwd, else the main checkout holding it, never a linked worktree no task
  has (refused, exit 3, naming `tam adopt` and `tam shell -r .`: it would
  open elsewhere than asked). It attaches when `script::attaching`; else
  its id alone on stdout, how to attach on stderr; `--json`
  `schema::ShellDoc` (`shell`: its id). `Target::Shell` (`ResolveTarget`'s
  `Shell`): `tam attach`, `tam stop` (`CloseShell`, no confirmation: an
  id is typed on purpose, as `tam stop` of an agent) and `tam rename`
  (`RenameShell`; text, or `--json` the `ShellDoc`) take it; `run`,
  `msg` (after `SendMessage` fails), `wait`, `result`, `history`, `drop`,
  `merge`, `close`, `shell` say it is one (`shell::misnamed`, exit 3, as
  "is a chat"); a shell-shaped id no longer open is "no open shell". A
  shell is named by its id in every hint; `shell::named`/`place` (`Shell
  #3 of fix-api`, its label, then the member's label, else the repository,
  else the directory) and the drop
  wording (`count`, `closes_with_it`) are the dashboard's too. `tam ps`:
  main-checkout shells in a table after the chats (`ps::shell_lines`:
  SHELL, ID, DIR, and NOW, `shell::doing`, when one does something), a
  worktree's below its member by number (`ps::lines`, `└─ Shell #2 (sh-…)`,
  then ` · cargo test` when it does something); `ps --json` a `shells`
  key (`schema::PsShell`, in opening order, `task`/`member` null on a
  checkout). `tam drop` counts the shells of the members it drops
  (`ListShells` first) and says so: before `Drop anyway?`, and `Dropped
  task 'x' and closed its 2 shells`.
- **Shells read by agents (#122)** — `tam output [SHELL] [-n N | --all]`
  (`shell::output`): the end of `Scrollback { formatted: false }`. Without an id,
  `shells_here`: the calling agent's member's (a chat's: its checkout's), else
  those of the worktree or main checkout at the cwd, the one with the latest
  `ShellInfo::last_output_at` (milliseconds, from its `Pty`, as of the reply: no
  event is sent for it). `Scrollback.from` (`Client::from`) makes it an agent's:
  `DaemonState::refuse_reading` gives it shells alone, those of its task's members,
  or a chat's checkout's, or its project's when it supervises one; the dashboard
  sends none. A guard, like `tam ask`'s. The
  start notes name the command (`peers::MEMBER_SHELLS`, `CHAT_SHELLS`), `tam
  peers` lists the shells (`shell::listed`, `ps`'s wording). The log's `cli` line
  gets counts only (`activity::note`).

- **Activity log** — what tam did, when, how long it took, to read
  afterwards (`docs/activity-log.md` documents every `kind`). JSONL, a
  file per local day in `log/` next to the ledger
  (`tam_daemon::activity::dir_next_to`: whatever keeps a ledger apart, a
  test, keeps its log apart), each line one `write` on a file opened for
  appending (per line: a removed log is made again), from every process:
  `src` `daemon`, `cli`, `tui`; header `ts` (ms), `time` (local, offset
  from `localtime_r`), `src`, `pid`, `kind`, then the fields, nulls left
  out, durations `ms`. `[log] enabled`/`keep_days` (`activity::settings`;
  pruned at start and hourly). `Activity` is a handle, never a static in
  the daemon (several run in one test process): `Daemon::activity`, else
  next to the ledger; `DaemonState::activity`; `Conn` per connection
  (number, client pid from `peer_cred`, `ConnStats` of its quiet requests,
  written when it lasted `Daemon::conn_stats_after`). What may be written
  is chosen field by field in one place per side, exhaustive matches so a
  new request, command or action is a decision: `activity::describe`
  (requests) and `reply`, `tam-cli/src/activity.rs` (commands: `start`,
  `end`, `exit`, which every early `process::exit` goes through, and
  SIGINT/SIGTERM/SIGHUP, `signal`, exit 128+n; `hook-notify`,
  `inbox-wait`, `daemon` log nothing as commands),
  `tui/log.rs` (`Recorder`: inputs, modes, actions, slow frames). Never a
  serialised request, response or hook payload; prompts, messages, keys,
  answers' text and briefs as lengths; an invalid request as serde's
  category only (its message can quote the request). A request is logged
  before its reply is written (an interrupted client fails the write).
  `wait: true` marks an `ms` that is mostly waiting (attach, `tam wait`,
  asks, a dashboard session). The daemon's
  `tracing` warnings and errors go in too (`WarningLayer`, installed by
  `tam daemon`: a started daemon's stderr is null). Daemon kinds:
  `request` (non-quiet, or slow ≥ `SLOW`), `conn.stats`, `attach`,
  `*.steps` (`Phases`), `agent.spawn`/`state`/`done`/`exit` (`Agent::run_summary`:
  states' times, hook counts), `ask.open`/`end`, `message.*`,
  `member.health`, `reconcile.slow`, `chat.autoclean`, `shell.exit`.
  Clients: `cli`, `cli.usage`, `daemon.autostart`, `tui.*`. The dashboard
  logs a key with the mode it came in and left for (`editor` while nvim
  reads the pane: `v` is action `editor`), never a key typed into
  the pane or nvim (counted: `typed_bytes`, `writes`), a character into a prompt
  (`chars`), or a key dropped after the pane gave the keyboard back
  (`dropped_keys`: `Recorder::before` reads `dropping_keys_until`, never
  `drops_key`, which pushes the pause back).

## Build & check

```bash
cargo fmt
cargo clippy -- -D warnings
cargo test
```

## Testing

- Unit tests are inline in each module (~340 across all crates)
- Integration tests in `crates/tam-daemon/tests/` (~60 async tests, real
  sockets/PTYs/git repos; `pi.rs`: a fake `pi` started with the extension tam
  writes and the peer's worktree in its flag (the start note saying it can
  read it), and the events that extension forwards driving a member's state,
  session and run: a gate dialog blocked then released, context use pushed
  as `ContextUpdate`, an aborted run without response, a message handed over then
  queued again at `SessionEnd`; `merge.rs`: merge/split replies, events and what
  fake Claude agents are told at their next prompt or tool call; `answer.rs`:
  a fake Claude's waiting permission hook answered, refused when stale,
  released when the request ends otherwise) and `crates/tam-cli/tests/` (`tam hook-notify`
  against a daemon, a permission request's hook printing the decision or
  nothing, session resume with a fake `claude`; one test per file:
  they set process environment; `tam msg`/`inbox-wait`/`history` against a
  daemon, child processes with temp XDG dirs and no
  `TAM_AGENT_ID`/`TAM_SOCKET`; `tam peers` and the start note on real git
  worktrees, with a fake `claude` and an `sh` agent running `tam peers`;
  `pi_e2e.rs`: the real `tam`, its daemon and a real pi 1.9.1 with tam's
  extension, a fake model and a permission gate in a temporary
  `PI_CODING_AGENT_DIR` (skipped without `pi` on the `PATH` unless
  `TAM_PI_E2E=1`, CI's `pi` job): a tool call to ready with its response
  and context use, ready at start without a prompt, a message steered
  into a run and delivered, an interrupt with no response, a gate dialog
  blocked on its title and answered by `Keys`, a denied call, `/new`, a
  task of two repositories: `write`/`edit` refused in the peer's worktree
  (a relative path, a link, a tool's own call) with tam's reason and no
  denial, also after `/new`, a `write` in its own, a
  delivered message's turn ending ready with no other after it (the
  scrollback), a new project's trust question answered in pi, not asked
  again, its first prompt in the history once off its screen, once after a
  resize (pi drew everything again);
  `merge_split.rs`: `tam merge`/`tam split` text, `--json` and exit statuses;
  `merge_note.rs`: after a merge, the real `tam hook-notify` prints the note
  once, at the next tool call or prompt;
  `noninteractive.rs`:
  new/wait/result/ps --json with no terminal and a fake `claude`;
  `exit_status.rs`: exit statuses and a closed stdout, a daemon of another
  protocol shut down; `hooks_without_config.rs`: with a config tam refuses,
  `tam hook-notify` and `tam inbox-wait` still reach a pi agent's daemon; `brief.rs`: `tam new
  --brief` with a pattern, `tam brief`, a written brief kept on drop;
  `chat_cli.rs`: `tam msg` from a chat's agent and the reply back, `tam
  result` from it, `tam attach`/`run`/`peers` in a main checkout). The
  daemon's `tests/brief.rs` checks the settings a fake `claude` gets and
  the start note. Chats: the daemon's `chats.rs` (sleep agents on real
  repositories: create, list order, rename, keep, close and its events,
  refusals, two chats at once, a restart, close leaving a dirty checkout as
  it was, messages with a member) and `chat_claude.rs` (one test, a fake
  `claude` on the `PATH` sent with `RunAgent`, `CLAUDE_CONFIG_DIR` set:
  resume from a session of its repository, its title from the transcript
  its hooks report, its start note and no task access,
  which prompts are turns, inbox delivery, an answer, a restart, close
  keeping the transcript and making the chat again) and `chat_history.rs`
  (one test, `CLAUDE_CONFIG_DIR` set, session files written by hand: the
  history, a chat made from a session of its repository only, its title
  read again as Claude rewrites it, gone while its agent runs a new
  session, there at once after a restart) and `chat_pi.rs` (one test,
  `PI_CODING_AGENT_DIR` set and `CLAUDE_CONFIG_DIR` empty, pi's session
  files written by hand: the history of one agent or the other, a chat made
  from a pi session with its name and last prompt, pi resuming it by its
  file,
  closed and made again, neither agent taking the other's sessions) and
  `pi_sessions.rs` (one test, the same environment: a member's worktree
  through a symlink resumed by its file, by id or current, an id not found
  passed on, a current session whose file is gone refused; a repository
  whose project settings name a relative `sessionDir`: its history, a
  chat's title from its first prompt, its resume);
  `sessions.rs` unit tests write fixture lines by hand (never copied from
  real files), window and all, for Claude and pi.
  The CLI's `chat_commands.rs` (one test, the real `tam` with a fake
  `claude` on its `PATH`, hooks played by the test, the process's
  HOME/XDG/`CLAUDE_CONFIG_DIR` temporary): `tam chat -d --json`, `ps` and
  `ps --json`, rename (refused like a task), wait, result and history on a
  chat, `tam msg` both ways, stop and `tam run` resuming its session, a
  response after its agent exited, a session gone, `--session`/
  `--new-session` refused, the task commands saying it is a chat, keep, a
  task named later winning, close refused without `-y` then done, made
  again from its session (its file at `sessions::session_file`), a
  session of no file refused, a missing wrapper closing the chat again.
- What a drop loses that `git status` hides (#113): `losses.rs` unit tests
  (real submodules and repositories: a pin on no branch, a missing reflog, a
  pushed commit, a build tool's clones, a worktree inside, a sparse
  checkout) and the daemon's `drop_losses.rs` (each case for a task and for a
  member, refused then forced).
- A failed ledger append: the daemon's `ledger_full.rs` (one test: it limits
  the size of the files its process writes, `RLIMIT_FSIZE`).
- A viewer too slow for the attach relay: `integration.rs`
  (`a_viewer_that_missed_output…`: one that reads nothing while the agent
  draws once, then floods), `terminal.rs` (`redraw`: what the viewer was left
  in undone, its scrollback and the status bar kept).
- `tests/common/mod.rs` in the daemon: what the tests of #114 share (`World`:
  a daemon with its own files, tasks and chats on a fake `claude`, the hooks
  played by `Conn`, the notifications sent). It sets the process environment
  once per binary, so those files may hold several tests.
- Who started a member: `ledger.rs` (kept across compaction, a split, its
  starter gone), `peers.rs` (the notes), the daemon's and the CLI's
  `starter.rs` (`tam new` from a chat's agent and from a member's).
- A member that joins (#122): `peers.rs`, the daemon's `tests/join.rs` (`World`: at
  the next tool call or prompt, not a subagent's, forgotten at a `SessionStart`;
  adopted too), the CLI's `new_task.rs` (an `sh` agent joining its own task
  without a name; refused without one elsewhere).
- Reports to the starter: `daemon/reports.rs` (what they say), `ledger.rs` (one
  taken back, what is owed), the daemon's `reports.rs` (`World`, fake
  `claude`s: a turn told once it is over and its background work too, the
  user's turns, a failure, an exit, a stop and a drop by whom, questions a
  second apart, viewed or answered, what the starter read itself, a wait for
  several, then stopped, the hops and the rate limit, a prompt given by an
  agent), the CLI's `reports.rs` (the real `tam` as the starter's agent: `new`,
  also past the hops, `result`, `msg --wait`, `stop`, `drop`).
- Work in the background: `background.rs` (what a `Stop` says, for how long
  each thing holds), `provider.rs` (a subagent's tools after the turn, whose
  request is pending and until when), the daemon's `tests/background.rs` (a
  wait, the notification and a chat's autoclean held, then the time up; a
  server left on holding no later turn; a subagent's permission across the
  turns of its agent); the CLI's `background.rs` (in words) and
  `tests/background.rs` (`ps`, `wait`, `result`, `peers`), `ui.rs` (its
  row, its note, the pane's border, the count).
- Results seen: the daemon's `tests/seen.rs` (shown to the user or to an
  agent, another response, a viewer before, during and after the turn's end,
  the idle notice, a failure, the notification of background work read
  meanwhile), the CLI's `tests/seen.rs` (`result`, `wait`, `msg --wait`, by
  whom; `ps`), `mod.rs` (`result_shown` and what starts its time again, the
  place kept in either order), `ui.rs` (its row, the count, two members). That
  the terminal's focus counts: by hand.
- Questions from the command line: `answer.rs` (options by number or not, the
  text, the command, an answer to another question), the CLI's `ask.rs` (what a
  typed answer means), the daemon's `tests/ask.rs` (the starter answers: its
  report, the decision, the note once, the hop, the result it is owed; who and
  what is refused, a permission and a plan always; the user's answer stays
  theirs; what `tam msg` says), the CLI's `tests/ask.rs` (list, read and answer
  as text and JSON, by whom, exit statuses). That a real Claude shows the
  note, and gives `tool_input.answers` as sent: by hand in the sandbox.
- Turns: `snapshot.rs` (real repositories: what a tree has and has not, an
  edit within the second of the index, conflicts, links, large files, the
  limits, the repository's files compared before and after), the daemon's
  `turns.rs` (the config, the last ones kept, one late or without a snapshot,
  what a daemon left) and `tests/turns.rs` (which prompts start one, what each
  compares with, a `drop -b` still refused, a drop, a merge, a restart), the
  CLI's `tests/diff.rs` (the patch, a filter only on the agent's `PATH`, paths
  from the current directory, exit statuses, refusals, SIGINT and SIGHUP while
  git runs). The pager on a
  terminal: by hand.
- Merge under a name, merge and split in the dashboard (#122): `ledger.rs`
  (the name across compaction, one taken, one of the tasks merged),
  `brief.rs` (what goes to `from-<task>`, what a drop keeps, a brief written by
  hand first), the daemon's `merge_name.rs` (`World`: the reply, the
  events in order, the snooze, agent, session, brief and shells that follow,
  the note, a restart), the CLI's `merge_split.rs`; `tui/moves.rs` (marks, both
  dialogs, their refusals, the selection before and after the events, a member
  typed into followed through a merge or a split, keys taken), `ui.rs` (a marked row, its hints, the dialogs, every mode). The
  dashboard against a live daemon: by hand in the sandbox.
- Snoozes: `ledger.rs` (folding, compaction, merge, split, join, a chat's
  autoclean clock), `daemon/snooze.rs` (`newly_needs`), the daemon's
  `snooze.rs` (what ends one and what does not, no notification meanwhile,
  its time up, also while the daemon is down, refusals); the CLI's `when.rs`
  (what a text means at a given time and zone, a clock change), `ps.rs` and
  `tests/snooze.rs` (the commands, their JSON and exit statuses). The
  dashboard's: `tui/snooze.rs` (the choices as one types, the keys, what the
  pane lists), `ui.rs` on `snoozed_dashboard()` (one row in either order, the
  rows below it and their colour, the counts, the filter, the pane, the
  footer and help, `z` taken, every mode), `mod.rs` on `shell_app()` (`z` on
  each kind of row, the dialog typed, pasted and clicked in, folding, the
  selection as one leaves or comes back, git left alone, `reveal`), `log.rs`
  (the time typed counted, never named). The CLI's
  tests of #114 share `tests/common` too: the real `tam`, one test per file.
- Projects in the dashboard: `tui/projects.rs` (opening and leaving, what `esc` and
  the filter do level by level, events moving entries from one view to the other,
  a close, `P` on each kind of row and on marks, who supervises a new one, the
  keys of a project's row, `a` and the mouse across views), `ui.rs` on
  `project_dashboard()` (both views in either order, the header, the pane, the
  dialogs, the footer and help, every mode), `log.rs`. Making one, with a chat of
  its own or not, what is created inside, an agent that cannot start: by hand in
  the sandbox, against a live daemon and `scripts/demo/bin/claude`.
- The project's supervisor: `project.rs` (the file made, kept and retired, the
  config, the user's instructions, the note under Claude's limit in the worst
  case), `peers.rs` (the changes told with one, the oldest left out),
  `answer.rs` (what tam answers for and what it does not: links, `..`,
  commands, a file in reach), `daemon/supervisor.rs` (what a refusal
  says), the daemon's `tests/supervisor.rs` (`World`: what it is told of agents
  it did not start, both told of what an agent started, no limits, the wake-up
  once, how many agents at once, what is the user's again without it, a snoozed
  task (what ends the snooze and what does not), what it may drop, what others do in the project, the notes of agents
  that run, its shells, its file and what it reads; its branch: whose tasks start
  from it and where, a repository without it, the remote's copy ahead or
  diverged, who is told; its rules: refused, given at the next start, to whom,
  on which branches, in each repository of the task and one that joins later, what
  the notes say meanwhile), `ledger.rs` (a branch tam made: kept across
  compaction, a merge and a split), the CLI's `peers.rs`,
  `ask.rs` and `tests/supervisor.rs` (the real `tam` as its agent), `ui.rs` and
  `task.rs` (what waits for it), `tests/project_branch.rs` (`set --branch`,
  `allow`, what `show` and `ps` say of them), `tui/branch.rs` and
  `tui/projects.rs` (compared with the project's branch). A real Claude
  supervising, and one in auto mode that a rule lets push: by hand in the
  sandbox.
- Projects: `ledger/projects.rs` (folding and compaction, a chat made with its
  project in one write, close, the supervisor and its clock, a snooze, merge
  and split, names, a lost line), the daemon's `tests/projects.rs` (`World`:
  made, filled and closed with its events; what an agent may change; snoozed
  as a whole), `tam-proto` (requests, events and replies told apart); the
  CLI's `project.rs` (what it prints, the commands parsed), `ps.rs` (a row,
  its content on demand) and `tests/projects.rs` (the real `tam`, as the user
  and as agents: every command, `--project`, `ps` and its JSON, names taken
  for something else, exit statuses, an agent that cannot start).
- Chat autoclean: the daemon's `chat_autoclean.rs` (one test: it sets
  `HOME`, `XDG_CONFIG_HOME` and `CLAUDE_CONFIG_DIR`, so `[chat] autoclean`
  is read from the test's config and no one's `[notify]` runs): pre-dated ledger lines
  closed at start or not, a change of the setting reaching clients; on the
  timer, a fake `claude` with played hooks kept open while blocked,
  working, asking or typed in, an answer recorded as a turn, then closed.
- The dashboard's chats (synchronous, no daemon): `ui.rs` render tests on
  `chat_dashboard()` (the day's `dashboard()` fixture, left as it is, plus
  four chats): the section first and its order, the marks and their
  colours, a cut name keeping its mark, attention first mixing chats and
  tasks, the filter, the pane (screen, `triage::chat`, the closing border,
  `p` taken), the footer and help, the dialogs; `mod.rs` key and event
  tests on `chat_app()`: selection across the sections, enter resuming then
  typing (`App::check_typing` while starting), `f`, close with its
  confirmation, keep, rename, custom commands and the keys they took, an
  answer, chat and agent events; `c`: the picker for one repository (a
  worktree standing for its repository, a path typed), the session list
  from a `Sessions` reply (`+ new chat` first, the filter, enter's
  `CreateChat`), its drawing, and `c` taken by a custom command. Resuming
  or creating against a live daemon (the dashboard always starts Claude) is
  not covered by a test: run the dev dashboard by hand in a sandbox (see
  Testing hooks by hand) with a fake `claude` on its `PATH`.
- The dashboard's shells (synchronous, no daemon): `ui.rs` render tests on
  `shell_dashboard()` (`chat_dashboard()` plus two shells below a task of
  one, one below each member of a task with two, three on main checkouts):
  the rows and their branches, the section, attention first, the filter,
  the pane's title and screen, the close dialog and what a drop closes, the
  footer and help (`x` and `N` taken), every mode at any size on a shell, a
  shell at home, a named one, the rename dialog, the picker's prefill;
  `mod.rs` tests on `shell_app()`: the entries' order, `j`/`k`, the mouse,
  events, `s` `enter` on each kind of row and `App::take_shell`, `s` and its
  picker (home, a worktree, typing replacing the prefill, backspace
  clearing it, a cursor key keeping it, a paste, a path typed), `N`,
  `x` stopping or closing, `d`, the keys that do nothing, `enter`/`f`/`v`, a
  shell closing while selected and while typed in, custom commands and the
  keys they took. Opening, typing into and closing one against a live
  daemon: by hand in a sandbox (see Testing hooks by hand).
- The leave key: `keys.rs` (parsed, named, refused, matched as the kitty
  protocol and the legacy bytes report it), `config.rs`, `client.rs`
  (`until_leave`), `mod.rs` (`ctrl-x` leaving the pane and scrolling,
  `ctrl-]` then the agent's, esc elsewhere: no stop, no drop's yes, no
  answer, a prompt closed; the attach bar), `ui.rs` (chips, footer, help).
  `tam attach` detaching on it: by hand in the sandbox, through `script
  -qfc` (a shell's `cat -v` shows `^]`).
- Selecting text in the pane: `peek.rs` (a drag, up or down, its text,
  its reverse video following the output as it scrolls, cut once a
  line left the window, a resize dropping it; a click or blanks selecting nothing, a drag past the
  edges, a wrapped line joined, half a wide character), `mod.rs`
  (`handle_mouse` down, drag through the list, up: `Action::Copy`; the
  next key or click taking it away; while typing; `base64`, `osc52`).
  The bytes: in the sandbox (Testing hooks by hand), the dashboard
  spawned through `script -qfc tam LOG`, SGR drag reports typed with
  `Keys`, then `]52;c;` in the log; what the terminal does: by hand.
- `.tam.toml` init in the dashboard: `init.rs` (the quiet run: a failed
  command's output, no input, a process left in the background not waited
  for), `mod.rs` (`set_up` off the thread, the notice waiting for the list,
  `q` asked twice). That nothing reaches the terminal, a drop during the
  set-up and a repair: by hand in the sandbox, the dashboard under `script
  -qfc`, commands echoing a marker on both streams, the marker not in the
  log.
- `include`: `init.rs` (patterns refused, symlinks out of the worktree, a
  dangling one and a loop skipped, one inside followed), the CLI's
  `approve.rs` (`tam new` refused, nothing created).
- Approval: `approval.rs` (tracked or not, once per content, git unable to
  tell, escapes shown), `init.rs` (the guard), the CLI's `approve.rs` (one
  test, the real `tam` without a terminal: `new` and `repair` refused with
  nothing created, then approved, a change asked again, an untracked file
  not), `mod.rs`/`ui.rs` (the dialog's keys, commands too long to show).
  The question on a terminal: by hand in the sandbox, under `script -qfc`.
- Scrolling and nvim (#98): `peek.rs` (pages: the pane less two lines,
  stopping at the oldest line and live), `config.rs` (`scroll_mode`,
  `nvim-plain`), `editor.rs` (stand-ins for nvim, `sh -c SCRIPT nvim
  ARGS...`, on real PTYs: the arguments and start line, plain and
  coloured (written to a file: the script is longer than the screen), the
  copy 0600 (CR LF when coloured) and gone with the editor, the pane's
  size at start (`stty size`), keys, a resize, an exit status, a missing
  program, copies of dead pids swept, a reply coloured only when flagged;
  a tokio test: an OSC 52 set passed on, a query and a malformed set not,
  `CSI 5 n` and DA1 answered; the wheel's bytes; enter's OSC read and no
  other, and told at once from a stand-in; the real nvim, skipped
  without one on the `PATH` (CI, the Nix build): its own `XDG_*` dirs and
  a `TermOpen` `startinsert` through `env` in `Program::argv`, queried
  with `--listen`/`--remote-expr`: the row on top below a row wider than
  the window, its 24-bit colour on the editor's screen, normal mode, `i`
  harmless, `:q`, the end, every row kept, enter ending a search kept,
  enter in normal mode signalled and status 75), `terminal.rs` (`formatted`: a
  row per line with the history, attributes reset by each line's end,
  trailing blank rows, the alternate screen), the daemon's `shells.rs`
  (`Scrollback` plain and formatted from a real shell), `tam-proto`
  (both flags off the wire when false, an unknown field ignored),
  `mod.rs` (`a` going to what waits, oldest first, the answer dialog through `open_answer`;
  ctrl-b/ctrl-f in scroll mode and not in the list, a leave key of ctrl-f;
  `v` in each mode, every key but the leave key nvim's, the wheel and a
  drag on nvim's screen, the leave key, a click, the agent exiting;
  `start_editor` with stand-ins: the start line and size, `:q`, a non-zero
  exit, exit 75 typing, a missing program's notice; `type_from_editor`),
  `ui.rs` (`a` only while one waits, the page keys in the
  hints, nvim's chip, title, footer, help and colour, every mode),
  `log.rs` (keys into nvim counted, never named). The whole chain (the
  daemon's formatted reply, `v`, nvim's colours on the dashboard's
  screen; enter after a search kept, in normal mode typing, the keys
  typed 20 ms after it reaching the shell): in the sandbox, a shell
  printing colours, the dashboard as an agent, its `Screen` read; a yank (the dashboard under `script -qfc`, an
  `init.lua` with `vim.g.clipboard = "osc52"`, `DISPLAY` unset: the
  yank's `]52;c;` in the log); in kitty, by hand.
- Shells: the daemon's `shells.rs` (real repositories; `sh`, or scripts
  standing for a shell, on the caller's `PATH`): open on a member and a
  checkout, list order, numbers (#1 closed with #2 open: #3; all closed:
  #1; one that exits frees its number), not agents (no agent, no run),
  `ResolveTarget`, `Kill` refused; screen, keys, scrollback, resize (`stty
  size`), a viewing watch, attach by id; the cursor position answered
  (bash `read -d R`) by the daemon, by an attached terminal alone while
  one is, by the daemon again after; closing leaves no job (bash, which
  both CI runners have: a background and a foreground job, then through a
  forking wrapper the daemon knows only by pid); a refused drop leaving the
  shell, a task drop, a member drop and its last member, each closing the
  shells before the worktree goes (`hup-shell`: its HUP trap waits, then
  records whether its worktree is still there; a drop that does not wait
  fails it); the caller's environment (a sentinel, no `TAM_*`, the shell and
  the wrapper only on its `PATH`) in no reply, event, error or file, and no
  shell id in the ledger; a merge keeping a shell and its numbering; the
  daemon kept up by a shell, then shutting down; refusals (gone, broken,
  being dropped, not a main checkout, no member, a chat); a directory
  (home: its own place and numbers; a worktree or a directory in it: the
  member's, opened in that directory; a main checkout or a directory in it:
  the checkout's; a linked worktree no task has: its own; relative or
  missing refused) and names (trimmed, pushed as `ShellUpdated`, blank
  taking it back, control characters and a closed shell refused); what one
  is doing (bash: `cd`, a foreground `sleep`, ctrl-c, each a
  `ShellUpdated`, in `ListShells` too). The CLI's
  `shells.rs` (one test, the real `tam` with `SHELL=/bin/sh`, a worktree
  `tam new` made): `tam shell -d --json` from a worktree, on a task, with
  `-r` (a repository's name), from a directory in a main checkout (the id on
  stdout); refused in a worktree no task has, outside any repository, for
  an unknown task or repository; `ps` (the table, the rows below the
  task) and `ps --json`; `run`, `msg`, `wait`, `result`, `history`,
  `drop`, `merge`, `close`, `shell` refusing a shell's id (exit 3, JSON
  `not_found`); `attach` taking it; `rename` naming it (text, `--json`,
  `ps`) and taking the name back; `stop` by id, then not found; the
  wrapper run in the worktree; `tam drop` saying it closed two.
- Shells read by agents: the daemon's `shells.rs`
  (`an_agent_reads_the_shells_where_it_works`: which, for a member, a chat, an
  unknown id and the user; an agent's terminal refused), the CLI's
  `shell_output.rs` (by id, `-n`, `--all`, `--json`, without an id from an agent, a
  worktree and a chat, refusals, `tam peers`, the log's counts).
- Activity log: `activity.rs` unit tests (a line's header, files per
  day, dates, prune, settings, requests saying lengths never text,
  `ConnStats`); the daemon's `tests/activity.rs` (a daemon logging to its
  tempdir: a request with the client's pid, creation and drop steps, an
  agent's spawn and exit, a message's length, a connection's stats, an
  invalid request, start and stop; no message text in any file); the
  CLI's `tests/activity_log.rs` (the real `tam`: `cli` lines, a usage
  error, the daemon it starts, `TAM_AGENT_ID` as `agent`, a SIGINT;
  `[log] enabled = false` writes nothing); `tui/log.rs` (the `Recorder` on
  an `App`: modes, typing counted, keys dropped after `stop_typing` never
  named, prompt text counted, an action). The tests that
  set `HOME` for `tam` children set `XDG_DATA_HOME` too: else their lines
  would go to the user's log. `shells.rs` checks shell ids are in no file
  but the log.
- The daemon's `xdg.rs`: the worktree config, the notify and autoclean
  settings and the ledger's path follow `$XDG_CONFIG_HOME`/`$XDG_DATA_HOME`, else `~/.config` and
  `~/.local/share`, an empty or relative value ignored, a config in
  `~/Library/Application Support` never read (it tells on macOS CI only).
- The tam skill: `skill.rs` (written once, again when changed; installed,
  updated, refused, replaced, a link), `provider.rs` (`--plugin-dir`, without
  it when it cannot be written), the daemon's `brief.rs` and `chat_claude.rs`
  (what a fake `claude` gets), the CLI's `skill.rs` (every `tam` command and
  flag `SKILL.md` names, against `clap`) and `tests/skill_install.rs`. That
  Claude Code loads it, given or installed: by hand, with a temporary
  `CLAUDE_CONFIG_DIR` (`claude plugin validate DIR`, `claude [--plugin-dir DIR]
  plugin list`).
- `agent_env.rs`, in both crates: the daemon's runs an agent found only on
  the `PATH` sent with `RunAgent` and looks for a sentinel variable (name and
  value) in replies, events, errors and every file next to the ledger,
  before and after a restart, and runs one through a wrapper; the CLI's has
  `tam new` and `tam run` from shells other than the daemon's (a fake
  `claude` only on theirs), then a wrapper configured meanwhile.
- Tests that shell out to git need a real git repo (use tempdir fixtures).
  They build git with `tam_worktree::git::command()`, never
  `Command::new("git")`, and their `tam()` helpers start `tam` without the
  same variables (`git::without_local_env`): run from `git rebase --exec` or a hook in a
  linked worktree, they would otherwise act on this repository (#57).
  `crates/tam-cli/tests/git_dir.rs` sets `GIT_DIR`/`GIT_INDEX_FILE` to a
  sentinel repository for its process, runs the tests' git, the real `tam`
  and the daemon (`new`, `ps`, `drop -b`), and checks the sentinel's files are
  unchanged.

## Commits

Feature-consistent commits. Avoid small fragmented changes — group related
work into coherent commits.

## Releasing

1. Bump `version` in root `Cargo.toml` (workspace.package) and `flake.nix`
2. `cargo check` to regenerate `Cargo.lock`
3. Commit all three files
4. Tag `v<version>`, push commit + tag

## GitHub CLI

`gh` is installed and authenticated.
