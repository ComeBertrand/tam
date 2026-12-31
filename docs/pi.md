# pi

tam runs [pi](https://pi.dev) as well as Claude Code: install it (`pi` on your `PATH`, logged in) and say which agent you want in the config.

```toml
# ~/.config/tam/config.toml
[agent]
program = "pi"
```

`tam new`, `tam run`, `tam chat` and the dashboard start pi from then on. A running dashboard picks the change up at the next start; the agents and chats already running keep going. A chat keeps the agent it was made with: its session, its name and its history are that agent's (see [Chats](chats.md)).

After upgrading from a tam without pi, the daemon the older tam started may still be running: tam refuses to talk to it and says so. `tam shutdown` stops it (and its agents), and the next command starts the new one.

## The extension

pi has no hooks. tam writes an extension to `$XDG_DATA_HOME/tam/agents/pi-<hash>.js` (by default `~/.local/share/tam/agents/`) and loads it at every start with `pi --extension <file>`: nothing is added to your pi settings or extensions, and the file is tam's. It is named after what it holds, which includes the path of the `tam` that wrote it, so two tams (a release and a development build) never write the same file; an older tam's `pi.js` there is no longer used. It runs `tam hook-notify` for each of pi's events, which is how the daemon learns an agent's state, its session, its task and its peers, and it runs `tam inbox-wait` to hand it the messages waiting for it. Should tam fail to write the file (the daemon's log says so), that agent runs without it: nothing reports its state or session, nothing refuses its edits in the other members' worktrees, and messages to it wait for the member's next agent, as `tam msg` then says.

State comes from pi's own events, so it is exact while pi runs: `working` during a turn (also one another extension started), `ready` at its prompt (as soon as pi starts, when it was started without a prompt), `error` when a turn fails (an API error, say). An interrupted turn (escape in pi) ends `ready` with no response: `tam result` has none, as for Claude. Should an event go missing, a working agent silent for 30s is taken as back at the prompt.

Messages reach pi as soon as they come: at its prompt they start a turn, during one they are steered into it (pi shows them as `Steering:`), and they count as delivered when pi takes them. One handed to a session that ends or is replaced (`/new`, `/resume`, `/fork`, `/reload`) before pi took it goes to the next one; one pi did not take is given again once at most, then waits for the agent's next session. Those that come while pi compacts its context wait for the compaction to end. A message typed into pi while it works is a prompt like any other, also for chats' last turn.

Each report runs `tam hook-notify` in the order pi's events came, for at most 5s; a daemon that does not answer never holds pi up.

## Environment

A pi agent runs in the environment of what started it, as a Claude agent does (see [the environment](claude-code.md#environment)), and the same things are left out: your pane and terminal size, and the calling session's own variables — a calling pi session's `PI_SESSION_ID`, `PI_SESSION_FILE`, `PI_PROVIDER`, `PI_MODEL` and `PI_REASONING_LEVEL`, so the new agent reports its own session to its tools. `PI_CODING_AGENT_DIR` and `PI_CODING_AGENT_SESSION_DIR` pass, as `CLAUDE_CONFIG_DIR` does. `[spawn] wrapper` applies to pi too.

## What differs from Claude Code

- **No permission requests of its own, no plan mode, no question tool.** pi runs its tools with your user's permissions. An extension of yours may still ask (a permission gate, say): a dialog during a tool call shows the agent `blocked` on the tool, with the dialog's title; any other dialog shows it waiting on a `question`. Notifications, the dashboard and `tam ask` say so as for Claude, but tam answers nothing: attach, or type into the agent in the pane. A tool call another extension refused shows as denied, with its reason, until the next turn.
- **The other members' worktrees are read only to pi's file tools.** In a task of several repositories, tam gives its extension the other members' worktrees, those there when the agent starts (a member that joins later is covered from the agent's next start), and it refuses pi's `edit` and `write` tools there: the path as pi resolves it, through links too, also when another tool makes the call. The agent gets the refusal as the tool's result, with what to do instead (ask that member, `tam msg`); it is not shown as a denied call, as Claude's rule is not. pi's bash still writes anywhere: pi has nothing like the file commands Claude recognises in shell commands. The note the agent gets at its session start says which worktrees it can read, not edit, as for Claude. The task's directory needs nothing: pi reaches every directory your user can.
- **No tam skill.** tam gives the [skill that delegates with tam](claude-code.md#the-tam-skill) to Claude agents only. A pi agent can run the same commands when you tell it to.
- **Supervising a project.** A pi agent can [supervise](projects.md#the-supervising-chat) one, and work in one: it is told the same as a Claude agent, and gets the same messages. What a pi agent asks is the text that ends its turn, not a dialog, so it reaches the supervising agent as the end of a turn, which it answers with `tam msg`; a dialog an extension opens is yours to answer. What you [allow a project's agents](projects.md#what-its-agents-do-without-asking) means nothing to pi, which asks for no permission.
- **Nothing on work in the background.** pi does not say what a turn leaves running: an agent is `ready`, and done, as soon as its turn ends (Claude Code's may [not be](tasks.md#work-in-the-background)).
- **Context use from pi itself.** The extension reports how full the model's context is when a session starts, after each tool call and at the end of each turn; the CTX column shows it (empty until pi knows, after a compaction say).
- **No generated titles.** pi names no session of its own: a chat or a session shows what pi's own `/resume` list shows, the name you gave it (`/name`), else its first prompt (the messages tam handed it are not prompts), else its id.
- **Sessions are found where pi keeps them.** tam looks for a session as pi does when it starts in the agent's directory (its resolved path: pi works through symlinks): in `PI_CODING_AGENT_SESSION_DIR`, else the `sessionDir` of the project's `.pi/settings.json`, else of `settings.json` in pi's agent directory (`PI_CODING_AGENT_DIR`, by default `~/.pi/agent`), else in that directory's `sessions/`, with `~` and relative paths read as pi reads them. It looks with the daemon's environment (`HOME`, those variables), not the one the agent starts in, and a `--session-dir` in the agent's arguments is not read. A session is resumed by its file (`pi --session <file>`), so pi opens it as it is. When tam cannot find a member's current session there, `tam run` and the dashboard refuse to resume it and say so ("can no longer be resumed"): start a new one (`tam run --new-session`), or for a chat, close it and start another. A session you name yourself (`tam run --session ID`) that tam does not find there is handed to pi by its id, for pi to look for.
- **Regular TUI mode.** tam starts pi with `--tui-mode regular`, whatever your `tuiMode` setting says: pi then draws as Claude does, its transcript scrolling up into the terminal's history, so the dashboard's pane scrolls back through it (`v`, the wheel), nvim reads it (`scroll_mode = "nvim"`) and an attach replays it. pi's default, fullscreen, draws on the alternate screen, which keeps no history: tam would have one screen of it. pi's fullscreen keys (`pageUp`, `ctrl+home`…) and its own transcript search do not apply. Your setting still holds for pi outside tam, and `tam run TASK -- --tui-mode fullscreen` still starts pi fullscreen: arguments after `--` come after tam's.
- **One message, one process.** Each handover of messages is a `tam inbox-wait` process under pi (Claude's inbox hook is one too). It ends with pi, or when its daemon does.

Trust works as for Claude Code: pi may ask whether to trust a new worktree (one with project settings or extensions of its own, no decision saved and `defaultProjectTrust` left to `ask`), and the agent waits on that `question` (`Trust project folder?`) until you answer it in pi: attach, or type into it in the dashboard's pane. tam never answers it.

The same goes for a session you name by id that pi finds only in another directory's sessions (`tam run --session ID`, for a session tam did not find in the worktree's): pi then asks whether to fork it into the worktree, before anything reports to tam. The sessions tam resumes by itself never ask: tam hands pi their file.
