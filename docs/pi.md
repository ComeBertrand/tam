# pi

tam runs [pi](https://pi.dev) as well as Claude Code: install it (`pi` on your `PATH`, logged in) and say which agent you want in the config.

```toml
# ~/.config/tam/config.toml
[agent]
program = "pi"
```

`tam new`, `tam run`, `tam chat` and the dashboard start pi from then on. A running dashboard picks the change up at the next start; the agents and chats already running keep going. A chat keeps the agent it was made with: its session, its name and its history are that agent's (see [Chats](chats.md)).

## The extension

pi has no hooks. tam writes an extension to `$XDG_DATA_HOME/tam/agents/pi-<hash>.js` (by default `~/.local/share/tam/agents/`) and loads it at every start with `pi --extension <file>`: nothing is added to your pi settings or extensions, and the file is tam's. It is named after what it holds, which includes the path of the `tam` that wrote it, so two tams (a release and a development build) never write the same file; an older tam's `pi.js` there is no longer used. It runs `tam hook-notify` for each of pi's events, which is how the daemon learns an agent's state, its session, its task and its peers, and it runs `tam inbox-wait` to hand it the messages waiting for it.

State comes from pi's own events, so it is exact while pi runs: `working` during a turn, `ready` at its prompt, `error` when a turn fails (an API error, say). A turn that ends without an event (an interrupt from the terminal) is covered the way Claude's are: a working agent silent for 10s is taken as back at the prompt.

## Environment

A pi agent runs in the environment of what started it, as a Claude agent does (see [the environment](claude-code.md#environment)), and the same things are left out: your pane and terminal size, and the calling session's own variables — a calling pi session's `PI_SESSION_ID`, `PI_SESSION_FILE`, `PI_PROVIDER`, `PI_MODEL` and `PI_REASONING_LEVEL`, so the new agent reports its own session to its tools. `PI_CODING_AGENT_DIR` and `PI_CODING_AGENT_SESSION_DIR` pass, as `CLAUDE_CONFIG_DIR` does. `[spawn] wrapper` applies to pi too.

## What differs from Claude Code

- **No permission requests, no plan mode, no question tool.** pi runs its tools with your user's permissions and asks nothing, so an agent never shows as blocked or asking, and there is never anything to answer: type into the agent, or `tam msg` it.
- **No extra directories, no edit deny.** Claude's `TaskAccess` (the task's directory and the peers' worktrees, read only) has no pi equivalent: the agent can already reach everything your user can, so the note it gets at its session start claims no more.
- **No context use.** pi's session file has the tokens but not the model's limit, so the CTX column stays empty.
- **No generated titles.** pi names no session of its own: a chat or a session shows what pi's own `/resume` list shows, the name you gave it (`/name`), else its first prompt (the messages tam handed it are not prompts), else its id.
- **Sessions are found where pi keeps them.** tam looks for a session as pi does when it starts in the agent's directory (its resolved path: pi works through symlinks): in `PI_CODING_AGENT_SESSION_DIR`, else the `sessionDir` of the project's `.pi/settings.json`, else of `settings.json` in pi's agent directory (`PI_CODING_AGENT_DIR`, by default `~/.pi/agent`), else in that directory's `sessions/`, with `~` and relative paths read as pi reads them. It looks with the daemon's environment (`HOME`, those variables), not the one the agent starts in, and a `--session-dir` in the agent's arguments is not read. A session is resumed by its file (`pi --session <file>`), so pi opens it as it is. When tam cannot find a member's current session there, `tam run` and the dashboard refuse to resume it and say so ("can no longer be resumed"): start a new one (`R`, `tam run --new-session`), or for a chat, close it and start another. A session you name yourself (`tam run --session ID`) that tam does not find there is handed to pi by its id, for pi to look for.
- **Regular TUI mode.** tam starts pi with `--tui-mode regular`, whatever your `tuiMode` setting says: pi then draws as Claude does, its transcript scrolling up into the terminal's history, so the dashboard's pane scrolls back through it (`v`, the wheel), nvim reads it (`scroll_mode = "nvim"`) and an attach replays it. pi's default, fullscreen, draws on the alternate screen, which keeps no history: tam would have one screen of it. pi's fullscreen keys (`pageUp`, `ctrl+home`…) and its own transcript search do not apply. Your setting still holds for pi outside tam, and `tam run TASK -- --tui-mode fullscreen` still starts pi fullscreen: arguments after `--` come after tam's.
- **One message, one process.** Each handover of messages is a `tam inbox-wait` process under pi (Claude's inbox hook is one too). It ends with pi, or when its daemon does.

Trust works as for Claude Code: pi may ask whether to trust a new worktree, and a detached agent waits on that question (`ready`, with no result). Attach once to answer it — or return here with `tam run` again after answering.

The same goes for a session you name by id that pi finds only in another directory's sessions (`tam run --session ID`, for a session tam did not find in the worktree's): pi then asks whether to fork it into the worktree, before anything reports to tam. The sessions tam resumes by itself never ask: tam hands pi their file.
