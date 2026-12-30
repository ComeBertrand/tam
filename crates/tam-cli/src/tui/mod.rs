mod answer;
mod app;
mod branch;
mod editor;
mod fuzzy;
mod input;
pub(crate) mod keys;
mod log;
mod moves;
mod peek;
mod projects;
mod seen;
mod snooze;
mod table;
mod theme;
mod triage;
mod ui;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::terminal::{
    self, BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tam_proto::{ProjectInfo, ServerMessage, ShellInfo, ShellPlace};
use tam_worktree::approval::{self, Pending};

use crate::chat::{self as chats, Chat, Closes};
use crate::client::{self, Client, DropOutcome};
use crate::config::{self, CommandValues, Config, CustomCommand, ScrollMode};
use crate::repos;
use crate::script::{self, ErrorKind};
use crate::task::Task;
use crate::when::{self, Clock};
use tam_proto::SessionChoice;

use self::answer::{AnswerDialog, Outcome};
use self::app::{
    App, Approved, CommandsDialog, Entry, Focused, MemberChoice, Mode, Pick, PickerItem,
    PickerState, Purpose, SessionPicker, TaskDetail, HERE, NEW_SESSION,
};
use self::input::TextInput;
use self::keys::LeaveKey;
use self::peek::{Peek, Scroll};
use self::projects::ProjectPicker;
use self::snooze::SnoozeDialog;

/// Actions returned from the event loop.
enum Action {
    None,
    Quit,
    SelectNext,
    SelectPrev,
    /// Put text selected in the pane on the clipboard (`cut`: part of it
    /// had scrolled out of reach, see `Peek::selection_cut`).
    Copy {
        text: String,
        cut: bool,
    },
    /// Attach to a member's or chat's agent (`id`: the member's or chat's).
    Attach {
        id: String,
        label: String,
    },
    /// Start a chat's agent, in its session (resuming is never a step of
    /// its own for a chat: the key that types or attaches does it), then
    /// attach with `attach`, else type into it (the pane has the keyboard
    /// already: see `App::starting`).
    Resume {
        id: String,
        label: String,
        attach: bool,
    },
    /// Close a chat.
    CloseChat {
        id: String,
        label: String,
    },
    /// Open a shell there, select it and type into it.
    OpenShell {
        on: ShellPlace,
    },
    /// Close a shell (`label`: `Shell #3 of <where it runs>`).
    CloseShell {
        id: String,
        label: String,
    },
    /// Keep a chat, or stop keeping it.
    KeepChat {
        id: String,
        label: String,
        keep: bool,
    },
    /// Name a chat (`None`: its session's title again).
    RenameChat {
        id: String,
        label: String,
        name: Option<String>,
    },
    /// Put a task (by name), a chat or a project (by id) out of the list,
    /// until then or without an end.
    Snooze {
        target: String,
        label: String,
        until: Option<u64>,
    },
    /// Bring it back.
    Wake {
        target: String,
        label: String,
    },
    /// Merge tasks, or split a member off its task: `name` is what it makes.
    Move {
        what: moves::Move,
        name: String,
    },
    /// Put these entries in a project (its id), or take them out of the open
    /// one.
    PlaceInProject {
        into: Option<String>,
        entries: Vec<Pick>,
    },
    /// Make a project, or give one another name.
    NameProject {
        what: projects::Naming,
        name: String,
    },
    CloseProject {
        id: String,
        name: String,
    },
    /// Name a shell (`None`: its number again).
    RenameShell {
        id: String,
        label: String,
        name: Option<String>,
    },
    StopAgent {
        id: String,
        label: String,
    },
    /// Drop a task, or one member of it (`name`: the member's id).
    DropTask {
        name: String,
        /// How to name what is dropped: the task name, or the member label.
        label: String,
        force: bool,
        delete_branch: bool,
    },
    PickRepo(Purpose),
    /// The sessions a new chat in this repository (its main checkout) can
    /// start from.
    ChatHistory {
        dir: PathBuf,
    },
    /// Make a chat in this repository, resuming `session` (else a new
    /// one), start its agent and type into it.
    CreateChat {
        dir: PathBuf,
        session: Option<String>,
    },
    /// Worktrees on branch `name` in the repositories `dirs` (main
    /// checkouts): a new task, or more members of the task `name` if it
    /// exists.
    DoNewTask {
        name: String,
        dirs: Vec<PathBuf>,
    },
    /// A custom command, on the focused member or chat: `task` and `dir`
    /// are its task's name and worktree, or the chat's label and main
    /// checkout; `id` its agent's id.
    CustomCommand {
        name: String,
        command: String,
        task: String,
        id: String,
        dir: PathBuf,
        provider: String,
    },
    /// Record the user's approval of these `.tam.toml` commands, then do
    /// what waited for it.
    Approve {
        pending: Vec<Pending>,
        then: Approved,
    },
    /// Recreate the task's gone worktrees that can be.
    RepairTask {
        name: String,
    },
    ScrollPeek(Scroll),
    /// Bytes to type into the agent the pane shows (see `keys`).
    Keys(Vec<u8>),
    /// Open a copy of the agent's (or shell's) text in nvim, in the pane
    /// (`[tui] scroll_mode = "nvim"`, see `editor`).
    OpenEditor {
        agent: String,
    },
    /// Bytes to type into the editor open in the pane.
    EditorKeys(Vec<u8>),
    /// Answer the request `ask` of agent `agent` (see `answer`).
    Answer {
        agent: String,
        ask: String,
        answer: tam_proto::AskAnswer,
        /// The member, and what the answer says: for the status line.
        label: String,
        what: String,
    },
}

pub async fn run() -> Result<()> {
    let started = std::time::Instant::now();
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "TUI requires an interactive terminal"
    );

    let config = config::load_config()?;
    let mut client = Client::connect().await?.for_the_user();
    // Subscribe before the snapshot: a change racing it is applied after.
    client.subscribe().await?;

    let (projects, tasks, chats, shells) = build_lists(&mut client).await?;

    let mut stdout = std::io::stdout();
    terminal::enable_raw_mode().context("failed to enable raw mode")?;
    stdout
        .execute(EnterAlternateScreen)
        .context("failed to enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    mouse_capture(true);
    bracketed_paste(true);
    focus_reports(true);
    // Asked before the input reader starts: the answer comes on the tty.
    KEYBOARD_PROTOCOL.store(
        terminal::supports_keyboard_enhancement().unwrap_or(false),
        std::sync::atomic::Ordering::Relaxed,
    );
    keyboard_protocol(true);

    theme::set(config.theme.as_deref(), config.animate);
    let mut app = App::new();
    app.commands = config.commands.clone();
    app.leave = config.leave_key;
    app.scroll_mode = config.scroll_mode;
    // In the list's order: the selection starts on its top entry.
    app.set_projects(projects);
    app.set_chats(chats);
    app.set_shells(shells);
    app.set_tasks(tasks);

    let mut rec = log::Recorder::new(crate::activity::log());
    let size = terminal
        .size()
        .map(|s| (s.width, s.height))
        .unwrap_or_default();
    rec.start(&app, size, tam_daemon::activity::ms_since(started));
    let result = run_loop(&mut terminal, &mut app, &mut client, &config, &mut rec).await;
    rec.stop(result.as_ref().err());

    mouse_capture(false);
    bracketed_paste(false);
    focus_reports(false);
    keyboard_protocol(false);
    terminal::disable_raw_mode()?;
    std::io::stdout().execute(LeaveAlternateScreen)?;

    result
}

/// Have the terminal send pastes between markers (crossterm then reports
/// them as one event), or stop. On while the dashboard has the terminal: a
/// paste is typed into the agent as one paste, goes into a prompt as text,
/// and is never read as the dashboard's keys.
fn bracketed_paste(on: bool) {
    use std::io::Write;
    let seq = if on { "\x1b[?2004h" } else { "\x1b[?2004l" };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Have the terminal say when it gets the focus or loses it to another
/// window (`?1004`), or stop: what the pane shows is only seen with it (see
/// [`App::result_shown`]). Off while attached, as the mouse reports are.
fn focus_reports(on: bool) {
    use std::io::Write;
    let seq = if on { "\x1b[?1004h" } else { "\x1b[?1004l" };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// The terminal has the kitty keyboard protocol.
static KEYBOARD_PROTOCOL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Have the terminal tell keys apart that send the same bytes otherwise
/// (shift-enter from enter), where it can (the kitty keyboard protocol,
/// its first flag), or stop. Off while attached: the agent's terminal is
/// the user's then, with the agent's own modes.
fn keyboard_protocol(on: bool) {
    use std::io::Write;
    if !KEYBOARD_PROTOCOL.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let seq = if on { "\x1b[>1u" } else { "\x1b[<1u" };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Have the terminal report mouse clicks, the wheel and drags (`?1002`:
/// motion only while a button is down, to select text in the pane), with
/// SGR coordinates (`?1006`), or stop. Off while attached: the agent would
/// get the reports as typed text.
fn mouse_capture(on: bool) {
    use std::io::Write;
    let seq = if on {
        "\x1b[?1002h\x1b[?1006h"
    } else {
        "\x1b[?1006l\x1b[?1002l"
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

enum ReaderCtl {
    /// Stop touching the tty; ack once the thread is out of poll/read.
    Pause(tokio::sync::oneshot::Sender<()>),
    Resume,
}

/// Crossterm event reader on a dedicated thread, pausable while attached.
///
/// Pausing is a handshake: a plain flag would only be checked between polls,
/// so the thread could still be inside crossterm's (blocking) tty read when
/// the attach relay starts reading too — and then swallow the user's keys.
struct InputReader {
    events: tokio::sync::mpsc::UnboundedReceiver<Event>,
    ctl: std::sync::mpsc::Sender<ReaderCtl>,
}

impl InputReader {
    fn spawn() -> Self {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        let (ctl, ctl_rx) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let mut paused = false;
            loop {
                // Block on the control channel while paused, never on the tty.
                let ctl = if paused {
                    ctl_rx
                        .recv()
                        .map_err(|_| std::sync::mpsc::TryRecvError::Disconnected)
                } else {
                    ctl_rx.try_recv()
                };
                match ctl {
                    Ok(ReaderCtl::Pause(ack)) => {
                        paused = true;
                        let _ = ack.send(());
                        continue;
                    }
                    Ok(ReaderCtl::Resume) => paused = false,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
                match event::poll(Duration::from_millis(50)) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx.send(ev).is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    },
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
        });

        Self { events, ctl }
    }

    /// Returns once the reader thread no longer reads the tty.
    async fn pause(&self) {
        let (ack, acked) = tokio::sync::oneshot::channel();
        if self.ctl.send(ReaderCtl::Pause(ack)).is_ok() {
            // Err means the thread exited — it isn't reading either.
            let _ = acked.await;
        }
    }

    /// Resume reading, dropping any events queued before the pause.
    fn resume(&mut self) {
        while self.events.try_recv().is_ok() {}
        let _ = self.ctl.send(ReaderCtl::Resume);
    }
}

/// Draw a frame, shown by the terminal once it is whole (a synchronized
/// update, `?2026`; a terminal without it ignores the markers). A frame
/// leaves in several writes, the cursor moving through every cell that
/// changed: while one types it is shown, and a terminal drawing between two
/// writes would have it on the pane's border, or anywhere else.
fn draw_frame<W: std::io::Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    app: &mut App,
) -> std::io::Result<()> {
    crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let drawn = terminal.draw(|frame| ui::render(frame, app)).map(|_| ());
    // Also when it failed: the terminal would show nothing until it gives up.
    let ended = terminal
        .backend_mut()
        .execute(EndSynchronizedUpdate)
        .map(|_| ());
    drawn.and(ended)
}

/// What the event loop does after an input's action.
enum Flow {
    Next,
    /// Drop the rest of the batch.
    Break,
    Quit,
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    client: &mut Client,
    config: &Config,
    rec: &mut log::Recorder,
) -> Result<()> {
    let mut input = InputReader::spawn();
    // Redraw at least every second: times in state move on.
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Faster while an agent works: its spinner.
    let mut spin = tokio::time::interval(Duration::from_millis(120));
    spin.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    app.spin = Some(0);
    // What git said of a member's worktree (looked at off this thread).
    let (branch_tx, mut branch_rx) = tokio::sync::mpsc::unbounded_channel();
    // The repositories found under $HOME (looked for off this thread).
    let (repos_tx, mut repos_rx) = tokio::sync::mpsc::unbounded_channel();
    // New worktrees set up (`.tam.toml`, run off this thread).
    let (setup_tx, mut setup_rx) = tokio::sync::mpsc::unbounded_channel();
    // The agent's screen changed, or the pane scrolled: fetch it again.
    let mut screen_moved = true;
    // What the editor open in the pane tells (its screen, the clipboard).
    let (editor_tx, mut editor_rx) = tokio::sync::mpsc::unbounded_channel();
    // nvim exiting (`:q`) is seen this soon: its PTY says nothing of it.
    let mut editor_poll = tokio::time::interval(Duration::from_millis(100));
    editor_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        app.sync_focus();
        // The pane keeps the keyboard only for the agent it took it for.
        app.check_typing();
        app.show_notice();
        // nvim gone (`:q`, `enter`): the pane, live again, is fetched.
        let scrolled = app.peek.from;
        app.check_editor();
        screen_moved |= app.peek.from != scrolled;
        rec.sync(app);
        let mut phases = tam_daemon::activity::Phases::start();
        // Typing into it or scrolling it is looking at it: the daemon is
        // told with the watch (see `refresh_peek`).
        if app.peek.viewing != app.mode.pane_agent().is_some() {
            screen_moved = true;
        }
        // Whatever moved the selection (a key, a re-sort, an agent starting
        // or exiting), the preview follows.
        if app.peek_stale() || std::mem::take(&mut screen_moved) {
            refresh_peek(client, app).await;
            phases.mark("peek");
        }
        if app.detail_stale() {
            refresh_detail(client, app).await;
            phases.mark("detail");
        }
        fit_agent(client, app).await;
        phases.mark("fit");
        if let Some(id) = app.result_shown(std::time::Instant::now()) {
            // `None`: the last response there is. The daemon ignores it if the
            // agent works again.
            let shown = tam_proto::SeenResponse { id, at: None };
            client.seen(vec![shown]).await;
            phases.mark("seen");
        }
        if let Some((id, dir)) = app.branch_due() {
            let tx = branch_tx.clone();
            // A thread of its own: quitting never waits for a slow git (the
            // runtime would, for a blocking task).
            std::thread::spawn(move || {
                let _ = tx.send((id, branch::observe(&dir)));
            });
        }
        draw_frame(terminal, app)?;
        phases.mark("draw");
        rec.frame(&phases);
        // The editor takes the pane's size (its screen follows).
        if let Some(editor) = &mut app.editor {
            editor.fit();
        }

        let events = tokio::select! {
            Some(ev) = input.events.recv() => {
                // And whatever came meanwhile (a wheel spun fast, a paste):
                // handled before the next draw.
                let mut events = vec![ev];
                while let Ok(ev) = input.events.try_recv() {
                    events.push(ev);
                }
                events
            }
            msg = client.read_message() => {
                match msg? {
                    ServerMessage::Event(tam_proto::Event::ScreenUpdated { id }) => {
                        let watched = app.peek.watching.as_ref();
                        screen_moved |= watched == Some(&id);
                    }
                    ServerMessage::Event(event) => apply_event(app, event),
                    ServerMessage::Response(_) => {}
                }
                Vec::new()
            }
            Some((id, state)) = branch_rx.recv() => {
                app.set_branch(id, state);
                Vec::new()
            }
            Some(repos) = repos_rx.recv() => {
                app.set_repos(repos);
                Vec::new()
            }
            Some(setup) = setup_rx.recv() => {
                finish_setup(client, app, setup).await;
                Vec::new()
            }
            Some(event) = editor_rx.recv() => {
                match event {
                    editor::Event::Changed => {
                        if let Some(editor) = &mut app.editor {
                            editor.refresh();
                        }
                    }
                    editor::Event::Clipboard(set) => clipboard(&set),
                    editor::Event::Type => {
                        app.type_from_editor();
                        screen_moved = true;
                    }
                }
                Vec::new()
            }
            _ = editor_poll.tick(), if app.editor.is_some() => Vec::new(),
            _ = tick.tick() => Vec::new(),
            _ = spin.tick(), if app.any_running() || theme::animated() => {
                app.spin = app.spin.map(|n| n.wrapping_add(1));
                Vec::new()
            }
        };

        // Typed into the pane in this batch: one write, in order.
        let mut typed: Option<(String, Vec<u8>)> = None;
        // Typed into the editor in this batch: the same.
        let mut edited: Vec<u8> = Vec::new();
        // Whatever scrolled the pane (leaving scroll mode, too): fetched again.
        let from = app.peek.from;
        for ev in events {
            // As if drawn between them: keys act on the member the pane
            // would show.
            app.sync_focus();
            let typing = match &app.mode {
                Mode::Terminal { agent } => Some(agent.clone()),
                _ => None,
            };
            let before = rec.before(app);
            let (action, came) = match &ev {
                Event::Key(key) if key.kind == KeyEventKind::Press => (
                    handle_key_event(*key, app, config),
                    Some(log::Input::Key(key)),
                ),
                Event::Paste(text) if typing.is_some() => {
                    let bracketed = app
                        .peek
                        .screen
                        .as_ref()
                        .is_some_and(|s| s.bracketed_paste());
                    let input = log::Input::Paste(text.chars().count());
                    (Action::Keys(keys::paste(text, bracketed)), Some(input))
                }
                Event::Paste(text) if matches!(app.mode, Mode::Editor { .. }) => {
                    let bracketed = app
                        .editor
                        .as_ref()
                        .and_then(|e| e.view.screen.as_ref())
                        .is_some_and(|s| s.bracketed_paste());
                    let input = log::Input::Paste(text.chars().count());
                    (
                        Action::EditorKeys(keys::paste(text, bracketed)),
                        Some(input),
                    )
                }
                Event::Paste(text) => {
                    paste_into_prompt(text, app, config);
                    (Action::None, Some(log::Input::Paste(text.chars().count())))
                }
                Event::Mouse(mouse) => (handle_mouse(*mouse, app), mouse_input(mouse)),
                Event::FocusGained | Event::FocusLost => {
                    app.focus_changed(matches!(ev, Event::FocusGained));
                    (Action::None, None)
                }
                _ => (Action::None, None),
            };
            let described = log::describe(&action);
            let acting = std::time::Instant::now();
            // The pane just took the keyboard: what follows in this batch
            // was typed before any frame said so, and is dropped.
            let focused = typing.is_none() && matches!(app.mode, Mode::Terminal { .. });
            let flow = 'act: {
                match action {
                    Action::Quit => {
                        if app.may_quit() {
                            break 'act Flow::Quit;
                        }
                    }
                    Action::SelectNext => app.select_next(),
                    Action::SelectPrev => app.select_prev(),
                    Action::Copy { text, cut } => copy(app, &text, cut),
                    Action::Attach { id, label } => {
                        attach(terminal, app, client, &mut input, &id, &label).await?;
                        screen_moved = true;
                        // What came before attaching is not for the dashboard.
                        break 'act Flow::Break;
                    }
                    Action::Resume {
                        id,
                        label,
                        attach: full,
                    } => {
                        if resume_agent(client, app, &id, &label).await && full {
                            attach(terminal, app, client, &mut input, &id, &label).await?;
                        }
                        screen_moved = true;
                        // The keys queued behind are not for the dashboard: for
                        // the agent, or typed before a notice said why not.
                        break 'act Flow::Break;
                    }
                    Action::CloseChat { id, label } => {
                        close_chat(client, app, &id, &label).await;
                        screen_moved = true;
                    }
                    Action::OpenShell { on } => {
                        open_shell(client, app, on).await;
                        screen_moved = true;
                        // As for the enter that gives the pane the keyboard:
                        // the keys queued behind it are dropped.
                        break 'act Flow::Break;
                    }
                    Action::CloseShell { id, label } => {
                        close_shell(client, app, &id, &label).await;
                        screen_moved = true;
                    }
                    Action::KeepChat { id, label, keep } => {
                        keep_chat(client, app, &id, &label, keep).await;
                    }
                    Action::RenameChat { id, label, name } => {
                        rename_chat(client, app, &id, &label, name).await;
                    }
                    Action::RenameShell { id, label, name } => {
                        rename_shell(client, app, &id, &label, name).await;
                    }
                    Action::Snooze {
                        target,
                        label,
                        until,
                    } => {
                        snooze_entry(client, app, &target, &label, until).await;
                        screen_moved = true;
                    }
                    Action::Wake { target, label } => {
                        wake_entry(client, app, &target, &label).await;
                    }
                    Action::Move { what, name } => {
                        moves::run(client, app, &what, &name).await;
                        screen_moved = true;
                    }
                    Action::PlaceInProject { into, entries } => {
                        projects::place(client, app, into.as_deref(), &entries).await;
                    }
                    Action::NameProject { what, name } => {
                        projects::name(client, app, &what, &name).await;
                        screen_moved = true;
                        // As for the enter that gives the pane the keyboard:
                        // the keys queued behind it are dropped.
                        if matches!(app.mode, Mode::Terminal { .. }) {
                            break 'act Flow::Break;
                        }
                    }
                    Action::CloseProject { id, name } => {
                        projects::close(client, app, &id, &name).await;
                    }
                    Action::StopAgent { id, label } => {
                        stop_agent(client, app, &id, &label).await?;
                        screen_moved = true;
                    }
                    Action::DropTask {
                        name,
                        label,
                        force,
                        delete_branch,
                    } => {
                        drop_task(client, app, &name, &label, force, delete_branch).await;
                        screen_moved = true;
                    }
                    Action::PickRepo(purpose) => {
                        start_pick_repo(app, purpose);
                        if !app.discovering {
                            app.discovering = true;
                            let tx = repos_tx.clone();
                            std::thread::spawn(move || {
                                let _ = tx.send(discover_repos());
                            });
                        }
                    }
                    Action::ChatHistory { dir } => {
                        open_chat_history(client, app, dir).await;
                    }
                    Action::CreateChat { dir, session } => {
                        create_chat(client, app, &dir, session).await;
                        screen_moved = true;
                        // As for the enter that gives the pane the keyboard:
                        // the keys queued behind it are dropped.
                        break 'act Flow::Break;
                    }
                    Action::DoNewTask { name, dirs } => {
                        do_new_task(client, app, &name, &dirs, &setup_tx).await?;
                    }
                    Action::CustomCommand {
                        name,
                        command,
                        task,
                        id,
                        dir,
                        provider,
                    } => match config::run_custom_command(
                        &command,
                        &CommandValues {
                            task: &task,
                            id: &id,
                            dir: &dir,
                            provider: &provider,
                        },
                    ) {
                        Ok(()) => app.set_status(format!("{name}: {task}"), Duration::from_secs(3)),
                        Err(e) => {
                            app.set_status(format!("{name} failed: {e}"), Duration::from_secs(5))
                        }
                    },
                    Action::RepairTask { name } => {
                        repair_task(client, app, &name, &setup_tx).await;
                        screen_moved = true;
                    }
                    Action::Approve { pending, then } => {
                        if approve_commands(app, &pending) {
                            match then {
                                Approved::NewTask { name, dirs } => {
                                    do_new_task(client, app, &name, &dirs, &setup_tx).await?;
                                }
                                Approved::Repair { name } => {
                                    repair_task(client, app, &name, &setup_tx).await;
                                }
                            }
                        }
                    }
                    Action::ScrollPeek(scroll) => {
                        app.peek.scroll(scroll);
                        screen_moved = true;
                    }
                    Action::Keys(bytes) => {
                        rec.typed(bytes.len());
                        if let Some(agent) = typing {
                            typed.get_or_insert((agent, Vec::new())).1.extend(bytes);
                        }
                        // Typing shows the live screen again.
                        if app.peek.from.take().is_some() {
                            screen_moved = true;
                        }
                    }
                    Action::OpenEditor { agent } => {
                        open_editor(client, app, &agent, &editor_tx).await;
                        // The keys queued behind `v` were typed before nvim
                        // showed: not for it.
                        break 'act Flow::Break;
                    }
                    Action::EditorKeys(bytes) => {
                        rec.typed(bytes.len());
                        edited.extend(bytes);
                    }
                    Action::Answer {
                        agent,
                        ask,
                        answer,
                        label,
                        what,
                    } => {
                        let request = tam_proto::Request::Answer {
                            agent,
                            ask,
                            answer,
                            from: None,
                        };
                        answer_request(client, app, request, &label, &what).await?;
                    }
                    Action::None => {}
                }
                Flow::Next
            };
            if let Some(came) = came {
                rec.input(app, before, came, described, acting.elapsed());
            }
            match flow {
                Flow::Quit => return Ok(()),
                Flow::Break => break,
                Flow::Next if focused => break,
                Flow::Next => {}
            }
        }
        screen_moved |= app.peek.from != from;
        if let Some((agent, bytes)) = typed {
            rec.wrote();
            type_keys(client, app, agent, &bytes).await;
        }
        if let (false, Some(editor)) = (edited.is_empty(), &app.editor) {
            rec.wrote();
            editor.keys(edited);
        }
    }
}

/// How the log names a mouse event (`None`: a move, not logged).
fn mouse_input(mouse: &MouseEvent) -> Option<log::Input<'static>> {
    Some(log::Input::Mouse(match mouse.kind {
        MouseEventKind::Down(_) => "click",
        MouseEventKind::Up(_) => "release",
        MouseEventKind::Drag(_) => "drag",
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => "wheel",
        _ => return None,
    }))
}

/// Type `bytes` into `agent`'s terminal; the pane gives the keyboard back
/// when it cannot (the agent is gone).
async fn type_keys(client: &mut Client, app: &mut App, id: String, bytes: &[u8]) {
    let data = String::from_utf8_lossy(bytes).into_owned();
    let failed = match client.send(tam_proto::Request::Keys { id, data }).await {
        Ok(tam_proto::Response::Error { message }) => Some(message),
        Ok(_) => None,
        Err(e) => Some(format!("{e:#}")),
    };
    if let Some(why) = failed {
        app.stop_typing(&format!("not typed ({why})"));
    }
}

// ---------------------------------------------------------------------------
// Key dispatch
// ---------------------------------------------------------------------------

fn handle_key_event(key: KeyEvent, app: &mut App, config: &Config) -> Action {
    // Copied already: the next key takes it away, as the next click does.
    app.peek.selection = None;
    if let Some(editor) = &mut app.editor {
        editor.view.selection = None;
    }
    // Typed for an agent the pane no longer has the keyboard for.
    if !matches!(app.mode, Mode::Terminal { .. } | Mode::Editor { .. }) && app.drops_key() {
        return Action::None;
    }
    // Outside the pane the leave key is esc: it closes what is open (a
    // dialog, a prompt, the help), and in the list goes out one level at a
    // time (`App::step_back`). Never what its letter does: ctrl-x is no stop,
    // ctrl-y no drop's yes, in a prompt no editing key.
    let key = match app.mode {
        Mode::Terminal { .. } | Mode::Scroll { .. } | Mode::Editor { .. } => key,
        _ if app.leave.matches(key) => KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        _ => key,
    };
    if app.filter_active {
        return handle_filter_key(key, app);
    }
    match &app.mode {
        Mode::Normal => handle_normal_key(key, app, config),
        Mode::NewTaskEnterName { .. } => handle_new_task_name_key(key, app),
        Mode::SpawnEnterPath(..) => handle_enter_path_key(key, app),
        Mode::ConfirmDropTask { .. } => handle_confirm_drop_key(key, app),
        Mode::ConfirmForceDrop { .. } => handle_confirm_force_drop_key(key, app),
        Mode::ConfirmRepairOrDrop { .. } => handle_repair_or_drop_key(key, app),
        Mode::ConfirmCommands(_) => handle_commands_key(key, app),
        Mode::Notice { .. } | Mode::Help => {
            app.mode = Mode::Normal;
            Action::None
        }
        Mode::PickRepo(..) => handle_picker_key(key, app),
        Mode::PickSession(_) => handle_session_key(key, app),
        Mode::Snooze(_) => handle_snooze_key(key, app),
        Mode::Move(_) => moves::handle_key(key, app),
        Mode::PickProject(_) => projects::handle_pick_key(key, app),
        Mode::NameProject(_) => projects::handle_name_key(key, app),
        Mode::ConfirmCloseProject { .. } => projects::handle_close_key(key, app),
        Mode::Answer(_) => handle_answer_key(key, app),
        Mode::Terminal { .. } => handle_terminal_key(key, app),
        Mode::Scroll { .. } => handle_scroll_key(key, app),
        Mode::Editor { .. } => handle_editor_key(key, app),
        Mode::ConfirmCloseChat { .. } => handle_close_chat_key(key, app),
        Mode::ConfirmCloseShell { .. } => handle_close_shell_key(key, app),
        Mode::RenameChat { .. } => handle_rename_chat_key(key, app),
        Mode::RenameShell { .. } => handle_rename_shell_key(key, app),
    }
}

/// A paste outside the pane: text for the prompt being typed in (the
/// filter, a picker's, a snooze's time, a name, a path), its line ends and
/// other control characters left out. Anywhere else it is dropped: read as
/// keys, it would run the dashboard's commands.
fn paste_into_prompt(text: &str, app: &mut App, config: &Config) {
    let prompt = app.filter_active
        || matches!(
            app.mode,
            Mode::PickRepo(..)
                | Mode::PickSession(_)
                | Mode::Snooze(_)
                | Mode::Move(_)
                | Mode::PickProject(_)
                | Mode::NameProject(_)
                | Mode::NewTaskEnterName { .. }
                | Mode::SpawnEnterPath(..)
                | Mode::RenameChat { .. }
                | Mode::RenameShell { .. }
        );
    if !prompt {
        return;
    }
    for c in text.chars().filter(|c| !c.is_control()) {
        let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        handle_key_event(key, app, config);
    }
}

/// The pane has the keyboard: the leave key gives it back to the list,
/// every other key goes to the agent as its bytes (ctrl-] too, when it is
/// not the leave key).
fn handle_terminal_key(key: KeyEvent, app: &mut App) -> Action {
    if app.leave.matches(key) {
        app.leave_pane();
        return Action::None;
    }
    let app_cursor = app
        .peek
        .screen
        .as_ref()
        .is_some_and(|s| s.application_cursor());
    keys::encode(key, app_cursor).map_or(Action::None, Action::Keys)
}

/// The pane scrolls: `j`/`k` (`↓`/`↑`) a line, ctrl-b/ctrl-f a page (as in
/// vim), `g`/`G` (`home`/`end`) to the oldest line kept or the live screen;
/// `enter` types into the agent, at the live screen; the leave key gives
/// the keyboard back to the list, on the live screen (first: set to ctrl-b
/// or ctrl-f, it leaves). Any other key does nothing: neither the agent's
/// nor the list's (`shift-enter` is no attach).
fn handle_scroll_key(key: KeyEvent, app: &mut App) -> Action {
    if app.leave.matches(key) {
        app.leave_pane();
        return Action::None;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    // Typing, at the live screen at once (the event loop fetches it when
    // `peek.from` changed), not at the first key.
    if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
        if let Mode::Scroll { agent } = &app.mode {
            let agent = agent.clone();
            app.mode = Mode::Terminal { agent };
            app.peek.from = None;
        }
        return Action::None;
    }
    match key.code {
        KeyCode::Char('b') if ctrl => Action::ScrollPeek(Scroll::PageUp),
        KeyCode::Char('f') if ctrl => Action::ScrollPeek(Scroll::PageDown),
        KeyCode::Char('j') | KeyCode::Down => Action::ScrollPeek(Scroll::Down(1)),
        KeyCode::Char('k') | KeyCode::Up => Action::ScrollPeek(Scroll::Up(1)),
        KeyCode::Char('g') | KeyCode::Home => Action::ScrollPeek(Scroll::Oldest),
        KeyCode::Char('G') | KeyCode::End => Action::ScrollPeek(Scroll::Live),
        _ => Action::None,
    }
}

/// nvim has the keyboard (`Mode::Editor`): the leave key gives it back to
/// the list (nvim is hung up), every other key is nvim's, as a terminal
/// sends it (ctrl-b/ctrl-f page there, esc is its own).
fn handle_editor_key(key: KeyEvent, app: &mut App) -> Action {
    if app.leave.matches(key) {
        app.leave_pane();
        return Action::None;
    }
    let app_cursor = app
        .editor
        .as_ref()
        .and_then(|e| e.view.screen.as_ref())
        .is_some_and(|s| s.application_cursor());
    keys::encode(key, app_cursor).map_or(Action::None, Action::EditorKeys)
}

fn handle_normal_key(key: KeyEvent, app: &mut App, config: &Config) -> Action {
    // `gg`: only two `g` in a row.
    let after_g = std::mem::take(&mut app.pending_g);
    // A key of the dashboard's that a custom command took is the command's.
    if let (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) = (key.code, key.modifiers)
    {
        if let Some(cmd) = app.key_taken(c) {
            return custom_command(app, cmd);
        }
    }
    let chat = app
        .selected_chat()
        .map(|c| (c.info.clone(), c.agent.is_some()));
    // On a shell, `x` and `d` ask to close it.
    let close_shell = app.selected_shell().map(|s| close_shell_dialog(app, s));
    let project = app.selected_project().cloned();
    let supervises = app.selected_chat().and_then(|c| app.supervised(&c.info.id));
    let supervises = supervises.map(|p| p.name.clone());
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => Action::Quit,
        // Keys typed by habit (ctrl-u/d/b/f scroll in vim or a pager, ctrl-z
        // suspends a program): never read as the letters' own (ctrl-d is not
        // drop, ctrl-f not full screen).
        (KeyCode::Char('u' | 'b' | 'd' | 'f' | 'z'), KeyModifiers::CONTROL) => Action::None,
        (KeyCode::Char('j') | KeyCode::Down, _) => Action::SelectNext,
        (KeyCode::Char('k') | KeyCode::Up, _) => Action::SelectPrev,
        (KeyCode::Enter | KeyCode::Left | KeyCode::Right | KeyCode::Char('h' | 'l'), _)
            if app.pick() == Some(Pick::Snoozed) =>
        {
            app.fold_snoozed(match key.code {
                KeyCode::Enter => !app.snoozed_open,
                code => matches!(code, KeyCode::Right | KeyCode::Char('l')),
            });
            Action::None
        }
        (KeyCode::Char('z'), _) => snooze_or_wake(app),
        (KeyCode::Char(' '), _) => {
            moves::mark(app);
            Action::None
        }
        (KeyCode::Char('M'), _) => {
            moves::ask_merge(app);
            Action::None
        }
        (KeyCode::Char('S'), _) => {
            moves::ask_split(app);
            Action::None
        }
        (KeyCode::Char('P'), _) => projects::ask(app),
        (KeyCode::Esc, _) => {
            app.step_back();
            Action::None
        }
        (KeyCode::Enter, _) if project.is_some() => {
            app.open_project(&project.expect("a project").id);
            Action::None
        }
        // The agent's (or shell's) terminal on the whole screen; a chat's
        // agent started first. (shift-enter where the terminal tells it
        // from enter: see `keyboard_protocol`.)
        (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) => full_screen(app),
        (KeyCode::Char('f'), _) => full_screen(app),
        (KeyCode::Enter, _) => match app.focused() {
            // The pane takes the keyboard: an agent's, or a shell's.
            Some(focused) if focused.terminal().is_some() => {
                app.mode = Mode::Terminal {
                    agent: focused.terminal().unwrap_or_default().to_string(),
                };
                Action::None
            }
            Some(Focused::Member(_, member)) if member.is_unhealthy() => {
                repair_or_drop(app);
                Action::None
            }
            Some(Focused::Member(task, _)) if app.setting_up.contains(&task.name) => {
                still_setting_up(app)
            }
            // Its agent is started for it (see `App::starting`).
            Some(focused) => {
                let (id, label) = (focused.id().to_string(), focused.label());
                app.mode = Mode::Terminal { agent: id.clone() };
                if app.starting.as_ref() == Some(&id) {
                    return Action::None;
                }
                app.starting = Some(id.clone());
                Action::Resume {
                    id,
                    label,
                    attach: false,
                }
            }
            None => Action::None,
        },
        (KeyCode::Char('/'), _) => {
            app.filter_active = true;
            Action::None
        }
        // The pane scrolls (see `handle_scroll_key`), or nvim reads its
        // text (`[tui] scroll_mode`, see `editor`).
        (KeyCode::Char('v'), _) => match (app.peek_agent(), app.scroll_mode) {
            (Some(agent), ScrollMode::Standard) => {
                app.mode = Mode::Scroll { agent };
                Action::None
            }
            (Some(agent), ScrollMode::Nvim | ScrollMode::NvimPlain) => Action::OpenEditor { agent },
            (None, _) => Action::None,
        },
        (KeyCode::Char('t'), _) => Action::PickRepo(Purpose::Task),
        (KeyCode::Char('c'), _) => Action::PickRepo(Purpose::Chat),
        // A shell: where the selection is (the picker's first item, its
        // name in the filter: `s` `enter`), or anywhere else.
        (KeyCode::Char('s'), _) => Action::PickRepo(Purpose::Shell),
        (KeyCode::Char('x' | 'd'), _) if close_shell.is_some() => {
            app.mode = close_shell.expect("a shell");
            Action::None
        }
        (KeyCode::Char('x'), _) => match app.focused() {
            Some(focused) if focused.agent().is_some() => Action::StopAgent {
                id: focused.id().to_string(),
                label: focused.label(),
            },
            _ => Action::None,
        },
        // Only on this key, never by itself once a request is answered: the
        // keys still coming would answer another agent's.
        (KeyCode::Char('a'), KeyModifiers::NONE) => {
            if !app.next_request() {
                app.set_status("No agent waits on an answer".into(), Duration::from_secs(3));
            }
            Action::None
        }
        (KeyCode::Char('?'), _) => {
            app.mode = Mode::Help;
            Action::None
        }
        (KeyCode::Char('g'), _) => {
            if after_g {
                app.select_first();
            } else {
                app.pending_g = true;
            }
            Action::None
        }
        (KeyCode::Char('G'), _) => {
            app.select_last();
            Action::None
        }
        (KeyCode::Tab, _) => {
            app.toggle_order();
            Action::None
        }
        // The pane (and the member keys) move to another member of the task.
        (KeyCode::Right | KeyCode::Char('l'), _) => {
            app.cycle_member(1);
            Action::None
        }
        (KeyCode::Left | KeyCode::Char('h'), _) => {
            app.cycle_member(-1);
            Action::None
        }
        (KeyCode::Char('d'), _) if project.is_some() => {
            let ProjectInfo { id, name, .. } = project.expect("a project");
            app.mode = Mode::ConfirmCloseProject { id, name };
            Action::None
        }
        (KeyCode::Char('d' | 'p'), _) if supervises.is_some() => {
            let name = supervises.unwrap_or_default();
            let why = match key.code {
                KeyCode::Char('d') => {
                    format!("It supervises '{name}': esc, then d on the project closes that first")
                }
                _ => format!("It supervises '{name}': never closed by itself"),
            };
            app.set_status(why, Duration::from_secs(4));
            Action::None
        }
        // A chat: close it, once confirmed.
        (KeyCode::Char('d'), _) if chat.is_some() => {
            let (info, _) = chat.expect("a chat");
            app.mode = Mode::ConfirmCloseChat {
                label: info.label(),
                id: info.id,
            };
            Action::None
        }
        (KeyCode::Char('p'), _) => match chat {
            Some((info, _)) => Action::KeepChat {
                label: info.label(),
                keep: !info.keep,
                id: info.id,
            },
            None => Action::None,
        },
        (KeyCode::Char('N'), _) => {
            if let Some(project) = project {
                projects::ask_rename(app, &project);
            } else if let Some((info, _)) = chat {
                app.mode = Mode::RenameChat {
                    label: info.label(),
                    name: TextInput::from(info.name.as_deref().unwrap_or("")),
                    title: info.title,
                    id: info.id,
                };
            } else if let Some(shell) = app.selected_shell() {
                app.mode = Mode::RenameShell {
                    id: shell.id.clone(),
                    label: crate::shell::named(shell, &app.shell_place(shell)),
                    number: shell.number,
                    name: TextInput::from(shell.name.as_deref().unwrap_or("")),
                };
            }
            Action::None
        }
        // A gone worktree: recreate it, or drop the task.
        (KeyCode::Char('d'), _)
            if app
                .selected_task()
                .is_some_and(|t| t.unhealthy_members().next().is_some()) =>
        {
            repair_or_drop(app);
            Action::None
        }
        (KeyCode::Char('d'), _) => {
            let member = member_choice(app);
            if let Some(task) = app.selected_task() {
                app.mode = Mode::ConfirmDropTask {
                    name: task.name.clone(),
                    member,
                };
            }
            Action::None
        }
        (KeyCode::Char(c), _) => match config.commands.iter().find(|cmd| cmd.key_char() == c) {
            Some(cmd) => custom_command(app, cmd),
            None => {
                if let Some(hint) = former_key(c) {
                    app.set_status(hint.into(), Duration::from_secs(3));
                }
                Action::None
            }
        },
        (KeyCode::Home, _) => Action::ScrollPeek(Scroll::Oldest),
        (KeyCode::End, _) => Action::ScrollPeek(Scroll::Live),
        _ => Action::None,
    }
}

/// `f` (or shift-enter): attach to the focused agent (or the selected
/// shell) on the whole screen, starting a chat's first.
fn full_screen(app: &mut App) -> Action {
    match app.focused() {
        Some(focused) if focused.terminal().is_some() => Action::Attach {
            id: focused.terminal().unwrap_or_default().to_string(),
            label: focused.label(),
        },
        Some(Focused::Member(_, member)) if member.is_unhealthy() => {
            repair_or_drop(app);
            Action::None
        }
        Some(Focused::Member(task, _)) if app.setting_up.contains(&task.name) => {
            still_setting_up(app)
        }
        Some(focused) => Action::Resume {
            id: focused.id().to_string(),
            label: focused.label(),
            attach: true,
        },
        None => Action::None,
    }
}

/// `z`: ask until when to snooze the selected task, chat or project, or wake
/// it. A shell has no snooze: its task has; nor has the chat that supervises
/// a project: the project has.
fn snooze_or_wake(app: &mut App) -> Action {
    let Some(entry) = app.selected_entry() else {
        return Action::None;
    };
    let (label, snoozed) = (entry.label(), entry.snooze().is_some());
    let target = match entry {
        Entry::Project(project, _) => project.id.clone(),
        Entry::Task(task) => task.name.clone(),
        Entry::Chat(chat) => {
            if let Some(project) = app.supervised(&chat.info.id) {
                let name = &project.name;
                let why = format!("It supervises '{name}': esc, then z on the project");
                app.set_status(why, Duration::from_secs(4));
                return Action::None;
            }
            chat.info.id.clone()
        }
        Entry::Shell(_) | Entry::Snoozed { .. } => return Action::None,
    };
    if snoozed {
        return Action::Wake { target, label };
    }
    app.mode = Mode::Snooze(SnoozeDialog::new(target, label));
    Action::None
}

fn handle_snooze_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::Snooze(dialog) = &mut app.mode else {
        return Action::None;
    };
    let action = match dialog.handle(key, Clock::system()) {
        snooze::Outcome::Stay => return Action::None,
        snooze::Outcome::Cancel => Action::None,
        snooze::Outcome::Until(until) => Action::Snooze {
            target: dialog.target.clone(),
            label: dialog.label.clone(),
            until,
        },
    };
    app.mode = Mode::Normal;
    action
}

/// The selected task's worktrees are being set up: no agent is started in
/// one before its dependencies are there (a new one starts by itself then).
fn still_setting_up(app: &mut App) -> Action {
    app.set_status(
        "Still setting up its worktree: its agent can start after".into(),
        Duration::from_secs(3),
    );
    Action::None
}

/// What to press instead of a key the dashboard had until 0.8 (free for
/// custom commands since).
fn former_key(key: char) -> Option<&'static str> {
    match key {
        'n' => Some("New task: t"),
        'r' | 'R' => Some("Run the agent: enter"),
        'T' => Some("The theme is in the config: [tui] theme"),
        _ => None,
    }
}

/// Ask whether to recreate the selected task's gone worktrees, or drop it.
fn repair_or_drop(app: &mut App) {
    let member = member_choice(app);
    if let Some(task) = app.selected_task() {
        app.mode = repair_or_drop_dialog(task, member);
    }
}

/// A custom command on the focused member, chat or shell (nothing without
/// one; see `Focused::command_values`).
fn custom_command(app: &App, cmd: &CustomCommand) -> Action {
    let Some(focused) = app.focused() else {
        return Action::None;
    };
    let (task, id, dir, provider) = focused.command_values();
    Action::CustomCommand {
        name: cmd.name.clone(),
        command: cmd.command.clone(),
        task,
        id: id.to_string(),
        dir: dir.to_path_buf(),
        provider,
    }
}

/// Where the selection is, for a new shell (the shell picker's first item),
/// and how to name it (what the picker's filter starts with): the focused
/// member's worktree (the member's label); on a chat, its main checkout
/// (the repository); on a shell, where it runs (another one there).
fn shell_here(app: &App) -> Option<(ShellPlace, String)> {
    Some(match app.focused()? {
        Focused::Member(task, member) => (
            ShellPlace::Member(member.id().to_string()),
            task.member_label(member),
        ),
        Focused::Chat(chat) => (
            ShellPlace::Checkout(chat.info.dir.clone()),
            chat.info.repo.clone(),
        ),
        Focused::Shell(shell, member) => {
            let on = match &shell.member {
                Some(member) => ShellPlace::Member(member.clone()),
                None => ShellPlace::Dir(shell.dir.clone()),
            };
            (on, app::shell_place(shell, member))
        }
    })
}

/// Asks to close `shell`, naming where it runs.
fn close_shell_dialog(app: &App, shell: &ShellInfo) -> Mode {
    Mode::ConfirmCloseShell {
        id: shell.id.clone(),
        label: crate::shell::named(shell, &app.shell_place(shell)),
    }
}

/// `y`/enter: close the shell; anything else cancels.
fn handle_close_shell_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmCloseShell { id, label } = std::mem::replace(&mut app.mode, Mode::Normal)
    else {
        return Action::None;
    };
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => Action::CloseShell { id, label },
        _ => Action::None,
    }
}

/// `y`/enter: close the chat; anything else cancels.
fn handle_close_chat_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmCloseChat { id, label } = std::mem::replace(&mut app.mode, Mode::Normal)
    else {
        return Action::None;
    };
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => Action::CloseChat { id, label },
        _ => Action::None,
    }
}

/// The shell's name: enter names it (empty: its number again), esc
/// cancels.
fn handle_rename_shell_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::RenameShell { name, .. } = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let typed = name.value().trim().to_string();
            let Mode::RenameShell { id, label, .. } =
                std::mem::replace(&mut app.mode, Mode::Normal)
            else {
                unreachable!("renaming a shell");
            };
            return Action::RenameShell {
                id,
                label,
                name: (!typed.is_empty()).then_some(typed),
            };
        }
        _ => {
            name.handle(key);
        }
    }
    Action::None
}

/// The chat's name: enter names it (empty: Claude's title again), esc
/// cancels.
fn handle_rename_chat_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::RenameChat { name, .. } = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let typed = name.value().trim().to_string();
            let Mode::RenameChat { id, label, .. } = std::mem::replace(&mut app.mode, Mode::Normal)
            else {
                unreachable!("renaming a chat");
            };
            return Action::RenameChat {
                id,
                label,
                name: (!typed.is_empty()).then_some(typed),
            };
        }
        _ => {
            name.handle(key);
        }
    }
    Action::None
}

fn handle_filter_key(key: KeyEvent, app: &mut App) -> Action {
    match key.code {
        KeyCode::Esc if app.filter.is_empty() => app.filter_active = false,
        KeyCode::Esc => app.clear_filter(),
        KeyCode::Enter => app.filter_active = false,
        KeyCode::Down => return Action::SelectNext,
        KeyCode::Up => return Action::SelectPrev,
        _ => {
            let before = app.filter.value().to_string();
            if app.filter.handle(key) && app.filter.value() != before {
                app.selected = 0;
            }
        }
    }
    Action::None
}

fn handle_picker_key(key: KeyEvent, app: &mut App) -> Action {
    match key.code {
        KeyCode::Enter => return handle_picker_enter(app),
        // Several repositories make one task; a chat is in one.
        KeyCode::Tab if matches!(app.mode, Mode::PickRepo(_, Purpose::Task)) => {
            picker_mut(app, PickerState::toggle_mark)
        }
        _ => picker_key(key, app),
    }
    Action::None
}

/// The keys all pickers share; `enter` is each one's own.
fn picker_key(key: KeyEvent, app: &mut App) {
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Down => picker_mut(app, PickerState::select_next),
        KeyCode::Up => picker_mut(app, PickerState::select_prev),
        // j/k type into the filter here: ctrl-n/ctrl-p move, as in vim's menus.
        KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
            picker_mut(app, PickerState::select_next)
        }
        KeyCode::Char('p') if key.modifiers == KeyModifiers::CONTROL => {
            picker_mut(app, PickerState::select_prev)
        }
        KeyCode::Tab => {}
        _ => picker_mut(app, |p| {
            p.edit(key);
        }),
    }
}

fn handle_new_task_name_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::NewTaskEnterName { name, repo_dirs } = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter if !name.is_empty() => {
            let action = Action::DoNewTask {
                name: name.value().to_string(),
                dirs: std::mem::take(repo_dirs),
            };
            app.mode = Mode::Normal;
            return action;
        }
        _ => {
            name.handle(key);
        }
    }
    Action::None
}

fn handle_enter_path_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::SpawnEnterPath(input, purpose) = &mut app.mode else {
        return Action::None;
    };
    let purpose = purpose.clone();
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let path = input.value().to_string();
            app.mode = Mode::Normal;
            let dir = expand_home(&path);
            if !dir.is_dir() {
                app.set_status(format!("Not a directory: {path}"), Duration::from_secs(3));
                return Action::None;
            }
            // A shell opens in any directory.
            if purpose == Purpose::Shell {
                return match std::fs::canonicalize(&dir) {
                    Ok(dir) => Action::OpenShell {
                        on: ShellPlace::Dir(dir),
                    },
                    Err(_) => {
                        app.set_status(format!("Not a directory: {path}"), Duration::from_secs(3));
                        Action::None
                    }
                };
            }
            match (repository(&dir), purpose) {
                (Ok(root), Purpose::Task) => {
                    app.mode = Mode::NewTaskEnterName {
                        repo_dirs: vec![root],
                        name: TextInput::default(),
                    }
                }
                (Ok(root), Purpose::Chat) => return Action::ChatHistory { dir: root },
                (Ok(root), Purpose::Project(entries)) => projects::picked(app, root, entries),
                (Ok(_), Purpose::Shell) => unreachable!("a shell opens in any directory"),
                (Err(e), _) => app.set_status(e, Duration::from_secs(5)),
            }
        }
        _ => {
            input.handle(key);
        }
    }
    Action::None
}

/// A click or the wheel: in the task list, select (a member's row focuses
/// that member, the snoozed ones' head folds or unfolds them, the project
/// already selected opens) or move the selection; over the pane, scroll the
/// agent's screen (nvim's window, when it reads it); in a picker or the snooze
/// dialog, highlight or move. A click closes the help.
fn handle_mouse(mouse: MouseEvent, app: &mut App) -> Action {
    let at = ratatui::layout::Position::new(mouse.column, mouse.row);
    let click = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
    if matches!(
        app.mode,
        Mode::Normal | Mode::Terminal { .. } | Mode::Scroll { .. } | Mode::Editor { .. }
    ) {
        // On what the pane shows: nvim's screen when it is open.
        let peek = match (&app.mode, &mut app.editor) {
            (Mode::Editor { .. }, Some(editor)) => &mut editor.view,
            _ => &mut app.peek,
        };
        if let Some(action) = select_text(mouse, peek) {
            return action;
        }
    }
    match &mut app.mode {
        Mode::Normal => {}
        // A click in the list gives it the keyboard back; the wheel scrolls
        // the pane as in the list.
        Mode::Terminal { .. } | Mode::Scroll { .. } | Mode::Editor { .. } => {
            let in_list = app.hits.list.contains(at);
            if click && in_list {
                app.leave_pane();
            } else if in_list {
                // The wheel there would move the selection, and the
                // keyboard with it.
                return Action::None;
            }
        }
        Mode::Help if click => {
            app.mode = Mode::Normal;
            return Action::None;
        }
        Mode::PickRepo(picker, _)
        | Mode::PickSession(SessionPicker { picker, .. })
        | Mode::PickProject(ProjectPicker { picker, .. }) => {
            match (mouse.kind, app.hits.picker) {
                (MouseEventKind::ScrollDown, _) => picker.select_next(),
                (MouseEventKind::ScrollUp, _) => picker.select_prev(),
                (MouseEventKind::Down(MouseButton::Left), Some((area, first)))
                    if area.contains(at) =>
                {
                    let index = first + usize::from(at.y - area.y);
                    if index < picker.filtered_items().len() {
                        picker.selected = index;
                    }
                }
                _ => {}
            }
            return Action::None;
        }
        Mode::Snooze(dialog) => {
            let clock = Clock::system();
            match (mouse.kind, app.hits.picker) {
                (MouseEventKind::ScrollDown, _) => dialog.move_by(1, clock),
                (MouseEventKind::ScrollUp, _) => dialog.move_by(-1, clock),
                (MouseEventKind::Down(MouseButton::Left), Some((area, _))) if area.contains(at) => {
                    dialog.selected = usize::from(at.y - area.y);
                }
                _ => {}
            }
            return Action::None;
        }
        _ => return Action::None,
    }
    let in_list = app.hits.list.contains(at);
    let in_pane = app.hits.pane.is_some_and(|pane| pane.contains(at));
    let wheel = |up: bool| match (&app.mode, &app.editor) {
        // nvim scrolls its window.
        (Mode::Editor { .. }, editor) => editor
            .as_ref()
            .and_then(|e| e.wheel(up, mouse.column, mouse.row))
            .map_or(Action::None, Action::EditorKeys),
        _ if up => Action::ScrollPeek(Scroll::Up(3)),
        _ => Action::ScrollPeek(Scroll::Down(3)),
    };
    match mouse.kind {
        MouseEventKind::ScrollDown if in_list => Action::SelectNext,
        MouseEventKind::ScrollUp if in_list => Action::SelectPrev,
        MouseEventKind::ScrollDown if in_pane => wheel(false),
        MouseEventKind::ScrollUp if in_pane => wheel(true),
        MouseEventKind::Down(MouseButton::Left) if in_list => {
            let row = usize::from(at.y - app.hits.list.y);
            if let Some(Some((index, member))) = app.hits.rows.get(row).cloned() {
                let before = app.pick();
                app.select_at(index, member);
                match app.pick() {
                    Some(Pick::Snoozed) => app.fold_snoozed(!app.snoozed_open),
                    Some(Pick::Project(id)) if before == app.pick() => app.open_project(&id),
                    _ => {}
                }
            }
            Action::None
        }
        _ => Action::None,
    }
}

/// Text selected in the pane (`peek::Selection`): the left button drags
/// over the agent's screen, letting go copies. A click anywhere takes the
/// last selection away; in the pane, nothing else. `None`: the event is
/// not the selection's.
fn select_text(mouse: MouseEvent, peek: &mut Peek) -> Option<Action> {
    let (x, y) = (mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            peek.selection = None;
            peek.select_from(x, y).then_some(Action::None)
        }
        MouseEventKind::Drag(MouseButton::Left) => peek.select_to(x, y).then_some(Action::None),
        MouseEventKind::Up(MouseButton::Left) if peek.selection.is_some_and(|s| s.dragging) => {
            Some(match peek.select_end(x, y) {
                Some(text) => Action::Copy {
                    cut: peek.selection_cut(),
                    text,
                },
                None => Action::None,
            })
        }
        _ => None,
    }
}

/// Put `text` on the clipboard and in the primary selection, through the
/// terminal: OSC 52, which kitty, WezTerm, Alacritty, foot and others take
/// (tmux with `set-clipboard on`), over ssh too. Whether it did, the
/// terminal does not say.
fn copy(app: &mut App, text: &str, cut: bool) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(osc52(text).as_bytes());
    let _ = out.flush();
    let mut status = copied(text);
    if cut {
        status.push_str(" (the rest had scrolled out of reach)");
    }
    app.set_status(status, Duration::from_secs(3));
}

/// Pass a clipboard set the editor made (OSC 52, see `editor::Watch`) on to
/// the dashboard's terminal, which does it: tam's emulator would drop it.
fn clipboard(set: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(set.as_bytes());
    let _ = out.flush();
}

/// `v` with `[tui] scroll_mode = "nvim"`: a copy of `agent`'s text (the
/// daemon's `Scrollback`: its history, then its screen) open in nvim, in
/// the pane, with its colours (plain text with `nvim-plain`, or from a
/// daemon that does not say it sent them); or a notice saying why not, the
/// list keeping the keyboard.
async fn open_editor(
    client: &mut Client,
    app: &mut App,
    agent: &str,
    events: &tokio::sync::mpsc::UnboundedSender<editor::Event>,
) {
    let request = tam_proto::Request::Scrollback {
        id: agent.to_string(),
        formatted: app.scroll_mode == ScrollMode::Nvim,
        from: None,
    };
    let text = match client.send(request).await {
        Ok(tam_proto::Response::Scrollback { data, formatted }) => {
            editor::Text::from_reply(data, formatted)
        }
        Ok(tam_proto::Response::Error { message }) => {
            return editor_not_opened(app, vec![format!("Its text: {message}.")]);
        }
        Ok(_) => return editor_not_opened(app, vec!["Its text: no reply.".into()]),
        Err(e) => return editor_not_opened(app, vec![format!("Its text: {e:#}.")]),
    };
    start_editor(app, &editor::Program::nvim(), agent, &text, events.clone());
}

/// Open `program` on `agent`'s `text` (see `open_editor`), the size of the
/// pane, at the line on its first row when it is scrolled back, else at the
/// end; in the directory of what the pane shows (`editor_dir`).
fn start_editor(
    app: &mut App,
    program: &editor::Program,
    agent: &str,
    text: &editor::Text,
    events: tokio::sync::mpsc::UnboundedSender<editor::Event>,
) {
    let start = (app.peek.agent.as_deref() == Some(agent))
        .then(|| app.peek.copy_line())
        .flatten()
        .map_or(editor::Start::End, editor::Start::Line);
    let size = match app.peek.room {
        (0, _) | (_, 0) => (80, 24),
        room => room,
    };
    let dir = editor_dir(app)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| program.copies.clone());
    match editor::Editor::open(program, agent, text, start, size, &dir, events) {
        Ok(editor) => {
            app.editor = Some(editor);
            app.mode = Mode::Editor {
                agent: agent.to_string(),
            };
        }
        Err(e) => editor_not_opened(
            app,
            vec![
                format!("{} did not start: {e:#}.", program.name()),
                format!(
                    "v opens the agent's text in {} ([tui] scroll_mode); \
                     scroll_mode = \"standard\" scrolls the pane instead.",
                    program.name()
                ),
            ],
        ),
    }
}

/// Where the editor runs: the directory of what the pane shows (a member's
/// worktree, a chat's main checkout, where a shell is), so that `gf` opens
/// the files the agent names.
fn editor_dir(app: &App) -> Option<PathBuf> {
    let dir = match app.focused()? {
        Focused::Shell(shell, _) => shell.cwd.clone().unwrap_or_else(|| shell.dir.clone()),
        focused => focused.command_values().2.to_path_buf(),
    };
    dir.is_dir().then_some(dir)
}

/// The editor did not open (`lines` say why): a notice; the list keeps the
/// keyboard.
fn editor_not_opened(app: &mut App, lines: Vec<String>) {
    app.mode = Mode::Notice {
        title: "Not Opened".into(),
        lines,
    };
}

fn osc52(text: &str) -> String {
    let data = base64(text.as_bytes());
    format!("\x1b]52;c;{data}\x1b\\\x1b]52;p;{data}\x1b\\")
}

/// What the status line says once `text` is copied.
fn copied(text: &str) -> String {
    match text.lines().count() {
        0 | 1 => match text.chars().count() {
            1 => "Copied 1 character".into(),
            n => format!("Copied {n} characters"),
        },
        n => format!("Copied {n} lines"),
    }
}

/// Standard base64, padded (RFC 4648), as OSC 52 wants it.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 0x3f) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// `y`/enter: drop, keeping the branch; `b`: drop and delete the branch;
/// anything else cancels.
fn handle_confirm_drop_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmDropTask { name, member } = std::mem::replace(&mut app.mode, Mode::Normal)
    else {
        return Action::None;
    };
    let (target, label, delete_branch) = match (key.code, member) {
        (KeyCode::Char('y') | KeyCode::Enter, _) => (name.clone(), name, false),
        (KeyCode::Char('b'), _) => (name.clone(), name, true),
        // The focused member alone.
        (KeyCode::Char('m'), Some(m)) => (m.id, m.label, false),
        (KeyCode::Char('M'), Some(m)) => (m.id, m.label, true),
        _ => return Action::None,
    };
    Action::DropTask {
        name: target,
        label,
        force: false,
        delete_branch,
    }
}

/// The member a drop dialog offers to drop alone: the focused one (the one
/// the pane shows, else the one the task's status is about), when its task
/// has others.
fn member_choice(app: &App) -> Option<MemberChoice> {
    let (task, member) = app.focused_member()?;
    (task.members.len() > 1).then(|| MemberChoice {
        id: member.id().to_string(),
        label: task.member_label(member),
    })
}

/// `y`: drop anyway, losing the reported work; anything else cancels.
fn handle_confirm_force_drop_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmForceDrop {
        name,
        target,
        delete_branch,
        ..
    } = std::mem::replace(&mut app.mode, Mode::Normal)
    else {
        return Action::None;
    };
    if key.code != KeyCode::Char('y') {
        app.set_status(format!("Kept '{name}'"), Duration::from_secs(3));
        return Action::None;
    }
    Action::DropTask {
        name: target,
        label: name,
        force: true,
        delete_branch,
    }
}

/// The dialog for a task with gone or unusable worktrees: what is wrong with
/// each, and whether any can be recreated.
fn repair_or_drop_dialog(task: &Task, member: Option<MemberChoice>) -> Mode {
    let lines = task
        .unhealthy_members()
        .filter_map(|m| {
            let problem = crate::health::problem(&m.info)?;
            Some(if task.members.len() == 1 {
                problem
            } else {
                format!("{}: {problem}", m.info.name)
            })
        })
        .collect();
    Mode::ConfirmRepairOrDrop {
        name: task.name.clone(),
        lines,
        repairable: task
            .unhealthy_members()
            .any(|m| crate::health::repairable(&m.info)),
        in_place: task.members.iter().any(|m| !m.is_unhealthy()),
        member,
    }
}

/// `y`: approve the commands and go on; anything else cancels. Not before
/// they were drawn (keys typed ahead), nor `y` when they did not all fit.
fn handle_commands_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmCommands(dialog) = &app.mode else {
        return Action::None;
    };
    let yes = key.code == KeyCode::Char('y');
    match dialog.shown {
        None => return Action::None,
        Some(false) if yes => return Action::None,
        Some(_) => {}
    }
    let Mode::ConfirmCommands(dialog) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        unreachable!("in the commands' dialog");
    };
    if !yes {
        app.set_status(
            "Not approved: nothing was created".into(),
            Duration::from_secs(3),
        );
        return Action::None;
    }
    Action::Approve {
        pending: dialog.pending,
        then: dialog.then,
    }
}

/// Record the approval; a failure opens a notice, and nothing goes on.
fn approve_commands(app: &mut App, pending: &[Pending]) -> bool {
    match pending.iter().try_for_each(approval::approve) {
        Ok(()) => true,
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Approval Failed".into(),
                lines: vec![format!("{e:#}")],
            };
            false
        }
    }
}

/// Whether the `.tam.toml` commands of these repositories may run in new
/// worktrees; else the dialog that asks is open (or a notice says why they
/// cannot be read), and the caller creates nothing: `then` does, once they
/// are approved.
fn commands_approved<'a>(
    app: &mut App,
    repos: impl IntoIterator<Item = &'a Path>,
    then: Approved,
) -> bool {
    app.mode = match crate::approve::pending(repos) {
        Ok(pending) if pending.is_empty() => return true,
        Ok(pending) => Mode::ConfirmCommands(CommandsDialog {
            pending,
            then,
            shown: None,
        }),
        Err(e) => Mode::Notice {
            title: "Set-up Failed".into(),
            lines: format!("{e:#}").lines().map(str::to_string).collect(),
        },
    };
    false
}

/// `r`: recreate the worktrees that can be; `y`: drop, keeping the branches;
/// `b` (with a worktree in place): drop and delete the branches; `m` (in a
/// task with several members): drop the focused member alone, keeping its
/// branch; anything else, enter included, cancels.
fn handle_repair_or_drop_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::ConfirmRepairOrDrop {
        name,
        repairable,
        in_place,
        member,
        ..
    } = std::mem::replace(&mut app.mode, Mode::Normal)
    else {
        return Action::None;
    };
    let (target, label, delete_branch) = match (key.code, member) {
        (KeyCode::Char('r'), _) if repairable => return Action::RepairTask { name },
        (KeyCode::Char('y'), _) => (name.clone(), name, false),
        (KeyCode::Char('b'), _) if in_place => (name.clone(), name, true),
        (KeyCode::Char('m'), Some(m)) => (m.id, m.label, false),
        _ => return Action::None,
    };
    Action::DropTask {
        name: target,
        label,
        force: false,
        delete_branch,
    }
}

/// The answer dialog, on the request the member's agent waits on as shown
/// now (the dialog keeps it: the one it answers), or why there is none to
/// answer from here.
///
/// No key opens it: `a` goes to the agent's own dialog (`App::next_request`).
/// Kept, with the daemon's answer path, for another way in (#69: a chat
/// answering for a task); the tests open it.
#[allow(dead_code)]
fn open_answer(app: &mut App) {
    // A shell asks nothing.
    let Some(focused) = app.focused().filter(|f| !matches!(f, Focused::Shell(..))) else {
        return;
    };
    let label = focused.label();
    let why = match focused.agent() {
        Some(agent) => match &agent.detail.ask {
            Some(ask) => {
                let dialog = AnswerDialog::new(agent.id.clone(), label, ask.clone());
                app.mode = Mode::Answer(dialog);
                return;
            }
            None if matches!(
                agent.state,
                tam_proto::AgentState::Blocked | tam_proto::AgentState::Question
            ) =>
            {
                format!("'{label}' waits on what the dashboard cannot answer: enter attaches")
            }
            None => format!("'{label}' waits on no answer"),
        },
        None => format!("No agent runs for '{label}'"),
    };
    app.set_status(why, Duration::from_secs(4));
}

/// The answer dialog: the request's keys (see `answer::AnswerDialog::key`).
fn handle_answer_key(key: KeyEvent, app: &mut App) -> Action {
    let stale = app.answer_stale();
    let Mode::Answer(dialog) = &mut app.mode else {
        return Action::None;
    };
    match dialog.key(key, stale) {
        Outcome::Stay => Action::None,
        Outcome::Close => {
            app.mode = Mode::Normal;
            Action::None
        }
        Outcome::Send(answer) => {
            let Mode::Answer(dialog) = std::mem::replace(&mut app.mode, Mode::Normal) else {
                unreachable!("in the answer dialog");
            };
            Action::Answer {
                what: answer::describe(&dialog.ask, &answer),
                agent: dialog.agent,
                ask: dialog.ask.id,
                answer,
                label: dialog.label,
            }
        }
    }
}

fn picker_mut(app: &mut App, f: impl FnOnce(&mut PickerState)) {
    if let Mode::PickRepo(p, _)
    | Mode::PickSession(SessionPicker { picker: p, .. })
    | Mode::PickProject(ProjectPicker { picker: p, .. }) = &mut app.mode
    {
        f(p)
    }
}

/// The sessions a new chat can start from: enter starts it (a new session
/// for the first item, else resuming the one picked), esc cancels; the
/// filter and moves as in the repository picker (tab picks nothing).
fn handle_session_key(key: KeyEvent, app: &mut App) -> Action {
    match key.code {
        KeyCode::Enter => {
            let Mode::PickSession(sessions) = &app.mode else {
                return Action::None;
            };
            let Some(id) = sessions.picker.selected_item().map(|i| i.id.clone()) else {
                return Action::None;
            };
            let Mode::PickSession(sessions) = std::mem::replace(&mut app.mode, Mode::Normal) else {
                unreachable!("picking a session");
            };
            return Action::CreateChat {
                dir: sessions.dir,
                session: (id != NEW_SESSION).then_some(id),
            };
        }
        _ => picker_key(key, app),
    }
    Action::None
}

// ---------------------------------------------------------------------------
// New task flow
// ---------------------------------------------------------------------------

/// Open the repository picker at once, with the repositories found last time
/// while they are looked for again. For a shell, the first item is where the
/// selection is, then home; for a new project, the repository of the first
/// entry that goes in it. That item's name is in the filter (see
/// [`PickerState::prefill`]): `s` `enter` opens a shell there.
fn start_pick_repo(app: &mut App, purpose: Purpose) {
    let cwd = std::env::current_dir().ok();
    let cwd_display = cwd
        .as_ref()
        .map(|p| ui::shorten_home(&p.display().to_string()))
        .unwrap_or_else(|| ".".into());
    let home = dirs::home_dir();
    let here = match &purpose {
        Purpose::Shell => shell_here(app),
        Purpose::Project(entries) => projects::here(app, entries),
        Purpose::Task | Purpose::Chat => None,
    };

    let mut items = Vec::new();
    if let Some((_, label)) = &here {
        items.push(PickerItem {
            display: format!("{label} (here)"),
            id: HERE.into(),
        });
    }
    // Its id starts with `__`, so `App::set_repos` keeps it.
    if purpose == Purpose::Shell && home.is_some() {
        items.push(PickerItem {
            display: "~ (home)".into(),
            id: "__home__".into(),
        });
    }
    // For a shell, home is not listed twice.
    if purpose != Purpose::Shell || cwd.is_none() || cwd != home {
        items.push(PickerItem {
            display: format!(". ({cwd_display})"),
            id: "__cwd__".into(),
        });
    }
    items.push(PickerItem {
        display: "enter path...".into(),
        id: "__enter_path__".into(),
    });
    // Those found last time, while they are looked for again.
    items.extend(app.repos.iter().flatten().cloned());
    let title = match purpose {
        Purpose::Task => "Pick repository",
        Purpose::Chat => "New chat · pick a repository",
        Purpose::Shell => "New shell · where",
        Purpose::Project(_) => "New project · its chat's repository",
    };
    let mut picker = PickerState::new(title, items);
    picker.loading = true;
    if let Some((on, label)) = here {
        picker.here = Some(on);
        picker.prefill(&label);
    }
    app.mode = Mode::PickRepo(picker, purpose);
}

/// The repositories under `$HOME` (`tam ls`'s discovery): it walks the
/// directories, so not on the UI thread.
fn discover_repos() -> Vec<PickerItem> {
    let Ok(wt_config) = tam_worktree::config::load_config() else {
        return Vec::new();
    };
    let Ok(ignore) = tam_worktree::discovery::build_ignore_set(&wt_config.ignore) else {
        return Vec::new();
    };
    let root = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let Ok(paths) = tam_worktree::discovery::discover(&root, &ignore, wt_config.max_depth) else {
        return Vec::new();
    };
    tam_worktree::pretty::build_pretty_names(&paths)
        .into_iter()
        .map(|entry| PickerItem {
            display: entry.display_name,
            id: entry.path.to_string_lossy().into_owned(),
        })
        .collect()
}

/// Enter in the repository picker: the repositories picked with tab, else the
/// highlighted one (or the path entry).
fn handle_picker_enter(app: &mut App) -> Action {
    let Mode::PickRepo(picker, purpose) = &app.mode else {
        return Action::None;
    };
    let purpose = purpose.clone();
    if purpose == Purpose::Shell {
        return shell_picked(app);
    }
    let here = match &picker.here {
        Some(ShellPlace::Checkout(dir) | ShellPlace::Dir(dir)) => dir.clone(),
        _ => PathBuf::new(),
    };
    // Several are for a task only: otherwise the highlighted one.
    let ids = if picker.marked.is_empty() || purpose != Purpose::Task {
        match picker.selected_item() {
            Some(item) => vec![item.id.clone()],
            None => return Action::None,
        }
    } else {
        picker.marked.clone()
    };
    app.mode = Mode::Normal;
    if ids == ["__enter_path__"] {
        app.mode = Mode::SpawnEnterPath(TextInput::default(), purpose);
        return Action::None;
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    for id in ids {
        let dir = match id.as_str() {
            "__cwd__" => std::env::current_dir().unwrap_or_default(),
            HERE => here.clone(),
            path => PathBuf::from(path),
        };
        match repository(&dir) {
            // A repository and one of its worktrees: one member.
            Ok(root) if roots.contains(&root) => {}
            Ok(root) => roots.push(root),
            Err(e) => {
                app.set_status(e, Duration::from_secs(5));
                return Action::None;
            }
        }
    }
    match purpose {
        Purpose::Chat => {
            return roots
                .pop()
                .map_or(Action::None, |dir| Action::ChatHistory { dir })
        }
        Purpose::Project(entries) => {
            if let Some(dir) = roots.pop() {
                projects::picked(app, dir, entries);
            }
            return Action::None;
        }
        Purpose::Shell => unreachable!("see shell_picked"),
        Purpose::Task => {}
    }
    app.mode = Mode::NewTaskEnterName {
        repo_dirs: roots,
        name: TextInput::default(),
    };
    Action::None
}

/// Enter in the shell picker: a shell where the selection was, else in the
/// directory picked (the daemon puts it below the member whose worktree it
/// is, else with its repository's main checkout, else on its own), or the
/// path to type.
fn shell_picked(app: &mut App) -> Action {
    let Mode::PickRepo(picker, _) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return Action::None;
    };
    let Some(id) = picker.selected_item().map(|item| item.id.clone()) else {
        app.mode = Mode::PickRepo(picker, Purpose::Shell);
        return Action::None;
    };
    let on = match id.as_str() {
        HERE => match picker.here {
            Some(on) => on,
            None => return Action::None,
        },
        "__enter_path__" => {
            app.mode = Mode::SpawnEnterPath(TextInput::default(), Purpose::Shell);
            return Action::None;
        }
        "__cwd__" => ShellPlace::Dir(std::env::current_dir().unwrap_or_default()),
        "__home__" => ShellPlace::Dir(dirs::home_dir().unwrap_or_default()),
        path => ShellPlace::Dir(PathBuf::from(path)),
    };
    Action::OpenShell { on }
}

/// A path as typed: a leading `~` is home.
fn expand_home(path: &str) -> PathBuf {
    let rest = match path {
        "~" => "",
        _ => match path.strip_prefix("~/") {
            Some(rest) => rest,
            None => return PathBuf::from(path),
        },
    };
    match dirs::home_dir() {
        Some(home) => home.join(rest),
        None => PathBuf::from(path),
    }
}

/// The main checkout of the repository a picked directory is in (a worktree
/// stands for its repository); `Err` says why there is none.
fn repository(dir: &std::path::Path) -> Result<PathBuf, String> {
    let dir = std::fs::canonicalize(dir)
        .map_err(|_| format!("Directory not found: {}", dir.display()))?;
    repos::main_checkout(&dir).map_err(|_| format!("Not in a git repository: {}", dir.display()))
}

// ---------------------------------------------------------------------------
// Peek
// ---------------------------------------------------------------------------

/// Show the selected task's agent screen in the preview pane (live, or the
/// lines scrolled back to), and have the daemon tell when it changes.
async fn refresh_peek(client: &mut Client, app: &mut App) {
    let wanted = app.peek_agent();
    let viewing = app.mode.pane_agent().is_some();
    let peek = &mut app.peek;
    if peek.agent != wanted {
        // Another agent: from its live screen.
        *peek = Peek {
            agent: wanted.clone(),
            watching: peek.watching.take(),
            viewing: peek.viewing,
            height: peek.height,
            room: peek.room,
            ..Peek::default()
        };
    }
    if peek.watching != wanted || peek.viewing != viewing {
        // An error is an agent already gone: its exit event follows.
        let _ = client.watch_screen(wanted.as_deref(), viewing).await;
        peek.watching = wanted.clone();
        peek.viewing = viewing;
    }
    let Some(id) = wanted else {
        return;
    };
    match client.screen(&id, peek.from).await {
        Ok(screen) => peek.set_screen(&screen),
        Err(e) => {
            peek.screen = None;
            peek.error = Some(format!("{e:#}"));
        }
    }
}

/// Give the agent the pane shows a terminal of the pane's size, so that
/// its screen fills it: asked once per agent and size (see `Peek::asked`).
/// Its screen follows (`ScreenUpdated`).
async fn fit_agent(client: &mut Client, app: &mut App) {
    let (Some(id), Some((cols, rows))) = (app.peek.agent.clone(), app.peek.wanted_size()) else {
        return;
    };
    app.peek.asked = Some((cols, rows));
    // An error is an agent already gone: its exit event follows.
    let _ = client
        .send(tam_proto::Request::Resize { id, cols, rows })
        .await;
}

/// Fetch the selected task's (or chat's) runs and messages for the detail
/// pane (it follows the daemon's events from then on).
async fn refresh_detail(client: &mut Client, app: &mut App) {
    let Some(pick) = app.pick() else {
        app.detail = None;
        return;
    };
    // Shown without them when they cannot be had: no retry until it changes.
    let (runs, of) = match &pick {
        Pick::Task(name) => (client.get_task(name).await.map(|(_, runs)| runs), name),
        Pick::Chat(id) => (client.get_chat(id).await.map(|(_, runs)| runs), id),
        // None of these has runs or messages.
        Pick::Project(_) | Pick::Shell(_) | Pick::Snoozed => {
            app.detail = Some(TaskDetail::of(pick));
            return;
        }
    };
    let messages = match client
        .send(tam_proto::Request::ListMessages {
            task: Some(of.clone()),
        })
        .await
    {
        Ok(tam_proto::Response::Messages { messages }) => messages,
        _ => Vec::new(),
    };
    app.detail = Some(TaskDetail {
        runs: runs.unwrap_or_default(),
        messages,
        ..TaskDetail::of(pick)
    });
}

/// Stop the daemon's screen updates (the pane is closed, or the dashboard
/// stops reading for a while).
async fn unwatch_screen(client: &mut Client, app: &mut App) {
    if app.peek.watching.take().is_some() {
        let _ = client.watch_screen(None, false).await;
        app.peek.viewing = false;
    }
}

// ---------------------------------------------------------------------------
// Task actions
// ---------------------------------------------------------------------------

/// Create worktrees on branch `name` in the repositories `dirs` (main
/// checkouts; the daemon does it, all or nothing): a new task, part of the
/// open project if one is, or more members of the task `name` if it exists.
/// Then start an agent in each new member, once its worktree is set up
/// (`.tam.toml`, when configured).
async fn do_new_task(
    client: &mut Client,
    app: &mut App,
    name: &str,
    dirs: &[PathBuf],
    setups: &SetupSender,
) -> Result<()> {
    let join = app.tasks.iter().any(|t| t.name == name);
    // The picker gave main checkouts, each once.
    let roots = dirs;

    // The task shows up (or changes) through the daemon's events.
    let wt_config = tam_worktree::config::load_config()?;
    let then = || Approved::NewTask {
        name: name.to_string(),
        dirs: dirs.to_vec(),
    };
    if wt_config.auto_init && !commands_approved(app, roots.iter().map(PathBuf::as_path), then()) {
        return Ok(());
    }
    let mut notes = Vec::new();
    let created = match repos::new_members(roots, name, &wt_config) {
        Ok(members) => {
            notes = repos::diverged_notes(&members);
            // One that is there stays in the project it is in.
            let project = app.project.clone().filter(|_| !join);
            let project = project.as_deref();
            let created = client.create_members(name, members, None, join, project, true);
            created.await
        }
        Err(e) => Err(e),
    };
    let task = match created {
        Ok(task) => task,
        // E.g. what a failed worktree left behind: the whole message.
        Err(e) => {
            app.mode = Mode::Notice {
                title: if join { "Add Failed" } else { "Create Failed" }.into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
            return Ok(());
        }
    };
    let new = &task.members[task.members.len().saturating_sub(roots.len())..];
    let members: Vec<NewWorktree> = new.iter().map(|m| NewWorktree::of(&task, m)).collect();
    let what = match (join, new) {
        (false, [_]) => format!("Created+started '{name}'"),
        (false, _) => format!("Created+started '{name}' in {} repositories", new.len()),
        (true, _) => {
            let labels: Vec<String> = new.iter().map(|m| task.member_label(m)).collect();
            format!("Added+started {}", labels.join(", "))
        }
    };
    let what = [vec![what], notes].concat().join("; ");
    if wt_config.auto_init {
        set_up(app, name, members, Some(what), setups);
    } else {
        start_agents(client, app, &members, what).await;
    }
    Ok(())
}

/// A worktree just created or recreated, to set up.
struct NewWorktree {
    /// Its member's id.
    member: String,
    label: String,
    dir: PathBuf,
}

impl NewWorktree {
    fn of(task: &tam_proto::TaskInfo, member: &tam_proto::MemberInfo) -> Self {
        Self {
            member: member.id.clone(),
            label: task.member_label(member),
            dir: member.dir.clone(),
        }
    }
}

/// Worktrees whose `.tam.toml` init ran (see [`set_up`]).
struct Setup {
    task: String,
    members: Vec<NewWorktree>,
    /// Those it failed for: the member's id, and why.
    failed: Vec<(String, String)>,
    /// Start the members' agents, then say this.
    start: Option<String>,
}

type SetupSender = tokio::sync::mpsc::UnboundedSender<Setup>;

/// Run `.tam.toml` init in the worktrees `members` of `task`, on a thread of
/// its own: `uv sync` or `npm install` may take minutes. It prints nothing:
/// the terminal is the dashboard's. [`finish_setup`] does the rest.
fn set_up(
    app: &mut App,
    task: &str,
    members: Vec<NewWorktree>,
    start: Option<String>,
    setups: &SetupSender,
) {
    app.setting_up.push(task.to_string());
    app.quit_asked = false;
    let (task, setups) = (task.to_string(), setups.clone());
    std::thread::spawn(move || {
        let failed = members
            .iter()
            .filter_map(|m| {
                let error = tam_worktree::init::run_quietly(&m.dir).err()?;
                Some((m.member.clone(), format!("{}: {error:#}", m.label)))
            })
            .collect();
        let _ = setups.send(Setup {
            task,
            members,
            failed,
            start,
        });
    });
}

/// The worktrees are set up: start their agents (for a new task's, also
/// where the set-up failed: the agent can look into it), and say what
/// failed. A member dropped meanwhile is left out, as is an agent the user
/// started meanwhile.
async fn finish_setup(client: &mut Client, app: &mut App, setup: Setup) {
    if let Some(i) = app.setting_up.iter().position(|t| *t == setup.task) {
        app.setting_up.remove(i);
    }
    let mut members = Vec::new();
    for member in setup.members {
        match client.resolve_member(Some(&member.member), None).await {
            Err(e) if crate::script::kind_of(&e) == crate::script::ErrorKind::NotFound => {}
            // Any other error shows when its agent starts.
            _ => members.push(member),
        }
    }
    let lines: Vec<String> = setup
        .failed
        .iter()
        .filter(|(id, _)| members.iter().any(|m| m.member == *id))
        .flat_map(|(_, error)| error.lines())
        .map(str::to_string)
        .collect();
    if !lines.is_empty() {
        app.notices.push(("Set-up Failed".into(), lines));
    }
    if let (Some(what), false) = (setup.start, members.is_empty()) {
        members.retain(|m| app.find_agent(&m.member).is_none());
        start_agents(client, app, &members, what).await;
    }
}

/// Start an agent in each of the new `members`, then say `what` was done.
async fn start_agents(client: &mut Client, app: &mut App, members: &[NewWorktree], what: String) {
    let mut failed = Vec::new();
    for member in members {
        let started = client
            .run_agent(&member.member, SessionChoice::New, None, vec![])
            .await;
        if let Err(e) = started {
            failed.push(format!("{}: {e:#}", member.label));
        }
    }
    if failed.is_empty() {
        app.set_status(what, Duration::from_secs(3));
    } else {
        app.set_status(
            format!("{what}; spawn error: {}", failed.join("; ")),
            Duration::from_secs(5),
        );
    }
}

/// Attach to the agent `id` on the whole screen (named `label` in its status
/// bar), the dashboard reading nothing meanwhile.
async fn attach(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    client: &mut Client,
    input: &mut InputReader,
    id: &str,
    label: &str,
) -> Result<()> {
    // Before the reader stops: no report may reach the agent.
    mouse_capture(false);
    bracketed_paste(false);
    focus_reports(false);
    keyboard_protocol(false);
    // The dashboard reads nothing while attached.
    unwatch_screen(client, app).await;
    input.pause().await;
    let provider = attached_provider(app, id, || {
        // Read as `Client::run_agent` read it to start the agent.
        config::load_config().map_or_else(|_| tam_proto::default_provider(), |c| c.agent)
    });
    let attached = attach_agent(terminal, app, id, label, &provider).await;
    mouse_capture(true);
    bracketed_paste(true);
    focus_reports(true);
    keyboard_protocol(true);
    input.resume();
    app.back_from_attach();
    attached?;
    // Attached, the agent took the terminal's size.
    app.peek.asked = None;
    Ok(())
}

/// The agent named in the status bar of an attach to `id`. One just started
/// may not be in the list yet: a chat's own agent, else the agent the
/// config names (`configured`), which a member's start ran. A shell has
/// none.
fn attached_provider(app: &App, id: &str, configured: impl FnOnce() -> String) -> String {
    if app.shells.iter().any(|s| s.id == id) {
        return String::new();
    }
    app.find_agent(id)
        .map(|agent| agent.provider.clone())
        .or_else(|| app.find_chat(id).map(|chat| chat.info.provider.clone()))
        .unwrap_or_else(configured)
}

/// Start a member's or chat's agent in its current session (the daemon
/// resolves it; a new one when it has none). `false` when it did not start: a
/// notice says why (with the way out when its session is gone), and the
/// pane gives the keyboard back.
async fn resume_agent(client: &mut Client, app: &mut App, id: &str, label: &str) -> bool {
    let current = SessionChoice::Current;
    let chat = app.find_chat(id).map(|chat| chat.info.clone());
    let started = match &chat {
        // Its own agent (`ChatInfo::provider`): the one it was made with.
        Some(chat) => client.run_chat_agent(chat, current, None, vec![]).await,
        None => client.run_agent(id, current, None, vec![]).await,
    };
    match started {
        Ok(running) => {
            let what = match running.resumed {
                Some(_) => format!("Resumed '{label}'"),
                None => format!("Started a new session in '{label}'"),
            };
            app.set_status(what, Duration::from_secs(3));
            true
        }
        Err(e) => {
            if app.starting.as_deref() == Some(id) {
                app.starting = None;
            }
            let lines = match chats::session_gone(&e) {
                Some(why) => vec![
                    format!("{why}."),
                    match chat {
                        Some(_) => {
                            "A chat is its session: d closes this one, c starts another.".into()
                        }
                        None => format!("Start a new one: tam run {label} --new-session"),
                    },
                ],
                None => format!("{e:#}").lines().map(str::to_string).collect(),
            };
            app.mode = Mode::Notice {
                title: "Resume Failed".into(),
                lines,
            };
            false
        }
    }
}

/// The sessions a new chat in the repository `dir` (a main checkout) can
/// start from, to pick from (a notice when the daemon cannot list them).
async fn open_chat_history(client: &mut Client, app: &mut App, dir: PathBuf) {
    match client.chat_history(&dir).await {
        Ok(sessions) => app.mode = Mode::PickSession(SessionPicker::new(dir, sessions)),
        Err(e) => {
            app.mode = Mode::Notice {
                title: "No Chat".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

/// Make a chat in the repository `dir`, resuming `session` (else a new
/// one), start its agent and give it the keyboard (see `App::starting`). It
/// is part of the open project, if one is.
/// A chat whose agent cannot start is closed again: it never ran, and it
/// would hold the session. Shown without the filter when it would hide it.
async fn create_chat(client: &mut Client, app: &mut App, dir: &Path, session: Option<String>) {
    let failed = |app: &mut App, e: anyhow::Error| {
        app.mode = Mode::Notice {
            title: "Create Failed".into(),
            lines: format!("{e:#}").lines().map(str::to_string).collect(),
        };
    };
    let project = app.project.clone();
    let created = client.create_chat(dir, None, session.as_deref(), project.as_deref());
    let chat = match created.await {
        Ok(chat) => chat,
        Err(e) => return failed(app, e),
    };
    let id = chat.id.clone();
    app.upsert_chat(chat.clone());
    let pick = Pick::Chat(id.clone());
    app.reveal(&pick);
    app.select(&pick);
    match client
        .run_chat_agent(&chat, SessionChoice::Current, None, vec![])
        .await
    {
        Ok(_) => {
            app.mode = Mode::Terminal { agent: id.clone() };
            app.starting = Some(id);
            let what = match &session {
                Some(_) => "Resumed a session in a new chat",
                None => "Started a new chat",
            };
            app.set_status(format!("{what}: typing into it"), Duration::from_secs(3));
        }
        Err(e) => {
            let closed = match client.close_chat(&id).await {
                Ok(_) => "the chat is closed again".to_string(),
                Err(close) => format!("closing the chat failed too: {close:#}"),
            };
            app.remove_chat(&id);
            failed(
                app,
                e.context(format!("its agent did not start ({closed})")),
            );
        }
    }
}

/// Close a chat (the daemon stops its agent); the list follows its events.
async fn close_chat(client: &mut Client, app: &mut App, id: &str, label: &str) {
    match client.close_chat(id).await {
        Ok(_) => app.set_status(
            format!("Closed '{label}': c makes it again from its repository's history"),
            Duration::from_secs(5),
        ),
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Close Failed".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

/// Open a shell `on` a member's worktree, a main checkout or a directory,
/// and type into it (see `App::take_shell`); a notice says why it did not
/// open. It is part of the open project, if one is; in a worktree, of its
/// task's.
async fn open_shell(client: &mut Client, app: &mut App, on: ShellPlace) {
    let project = app.project.clone();
    match client.open_shell(on, project.as_deref()).await {
        Ok(shell) => {
            let what = format!(
                "Opened {} in {}: typing into it",
                shell.label(),
                app.shell_place(&shell)
            );
            app.take_shell(shell);
            app.set_status(what, Duration::from_secs(3));
        }
        Err(e) => {
            app.mode = Mode::Notice {
                title: "No Shell".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

/// Close a shell (the daemon hangs it up and waits for it to go).
async fn close_shell(client: &mut Client, app: &mut App, id: &str, label: &str) {
    match client.close_shell(id).await {
        Ok(_) => {
            app.remove_shell(id);
            app.set_status(format!("Closed {label}"), Duration::from_secs(3));
        }
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Close Failed".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

/// Keep a chat, or stop keeping it: the status line says when it closes
/// then.
async fn keep_chat(client: &mut Client, app: &mut App, id: &str, label: &str, keep: bool) {
    let chat = match client.keep_chat(id, keep).await {
        Ok(chat) => chat,
        Err(e) => {
            app.set_status(format!("Error: {e:#}"), Duration::from_secs(5));
            return;
        }
    };
    let what = match Closes::of(&chat, crate::task::now()) {
        Closes::Kept => format!("Kept '{label}': never closed for want of turns"),
        Closes::Off if chat.snooze.is_some() => {
            format!("'{label}' is no longer kept: not closed while it is snoozed")
        }
        Closes::Off => format!("'{label}' is no longer kept (autoclean is off)"),
        Closes::Due => format!("'{label}' is no longer kept: closes when idle"),
        Closes::In(left) => format!(
            "'{label}' is no longer kept: closes in {}",
            chats::time_left(left)
        ),
    };
    app.upsert_chat(chat);
    app.set_status(what, Duration::from_secs(4));
}

/// Put an entry out of the list, until then or without an end.
async fn snooze_entry(
    client: &mut Client,
    app: &mut App,
    target: &str,
    label: &str,
    until: Option<u64>,
) {
    match client.snooze(target, until).await {
        Ok(entry) => {
            app.take_snoozed(entry);
            let until = match until {
                Some(at) => when::show(at, Clock::system()),
                None => "something new happens".into(),
            };
            let what = format!("Snoozed '{label}' until {until}");
            app.set_status(what, Duration::from_secs(4));
        }
        Err(e) => app.set_status(format!("Error: {e:#}"), Duration::from_secs(5)),
    }
}

/// Bring an entry back to the list, still selected.
async fn wake_entry(client: &mut Client, app: &mut App, target: &str, label: &str) {
    match client.wake(target).await {
        Ok(entry) => {
            app.update_listed(entry);
            app.set_status(format!("Woke '{label}'"), Duration::from_secs(4));
        }
        Err(e) => app.set_status(format!("Error: {e:#}"), Duration::from_secs(5)),
    }
}

/// Name a chat (`None`: its session's title again); a refusal (a name already
/// taken) opens a notice.
async fn rename_chat(
    client: &mut Client,
    app: &mut App,
    id: &str,
    label: &str,
    name: Option<String>,
) {
    match client.rename_chat(id, name.as_deref()).await {
        Ok(chat) => {
            let what = match &name {
                Some(name) => format!("Renamed '{label}' to '{name}'"),
                None => format!("'{label}' is unnamed: it shows '{}'", chat.label()),
            };
            app.upsert_chat(chat);
            app.set_status(what, Duration::from_secs(4));
        }
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Rename Refused".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

async fn rename_shell(
    client: &mut Client,
    app: &mut App,
    id: &str,
    label: &str,
    name: Option<String>,
) {
    match client.rename_shell(id, name.as_deref()).await {
        Ok(shell) => {
            let what = match &name {
                Some(name) => format!("Renamed {label} to '{name}'"),
                None => format!("{label} is unnamed: it is {} again", shell.label()),
            };
            app.upsert_shell(shell);
            app.set_status(what, Duration::from_secs(4));
        }
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Rename Refused".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

/// Attach to the agent `id`, named `name` in the status bar.
async fn attach_agent(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    id: &str,
    name: &str,
    provider: &str,
) -> Result<()> {
    terminal.backend_mut().execute(LeaveAlternateScreen)?;

    let (cols, rows) = client::terminal_size();
    let leave = app.leave;

    if rows > 2 {
        draw_status_bar(name, provider, leave, cols, rows);
    }

    let agent_rows = if rows > 2 { rows - 1 } else { rows };

    // On resize, redraw the status bar at the new bottom row (keeping the
    // agent's cursor) and give the agent everything above it.
    let mut bar_row = (rows > 2).then_some(rows);
    let on_resize = move || {
        let (cols, rows) = client::terminal_size();
        let new_bar_row = (rows > 2).then_some(rows);
        redraw_status_bar(name, provider, leave, cols, bar_row, new_bar_row);
        bar_row = new_bar_row;
        match new_bar_row {
            Some(rows) => (cols, rows - 1),
            None => (cols, rows),
        }
    };

    let attach_client = Client::connect().await?;
    let result = attach_client
        .attach_relay(id, cols, agent_rows, leave, on_resize)
        .await;

    client::reset_terminal_state();

    terminal.backend_mut().execute(EnterAlternateScreen)?;
    terminal.clear()?;

    if let Err(e) = result {
        app.set_status(format!("attach failed: {e:#}"), Duration::from_secs(5));
    }
    Ok(())
}

/// Draw the status bar on the bottom row and confine scrolling above it,
/// leaving the cursor at the top-left for the agent.
fn draw_status_bar(name: &str, provider: &str, leave: LeaveKey, cols: u16, rows: u16) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(status_bar_seq(name, provider, leave, cols, rows).as_bytes());
    let _ = write!(out, "\x1b[1;1H");
    let _ = out.flush();
}

/// Move the status bar after a resize without moving the agent's cursor.
///
/// `old_row`/`new_row` are the bar's bottom row before and after the resize,
/// `None` when the terminal is too short to show it.
fn redraw_status_bar(
    name: &str,
    provider: &str,
    leave: LeaveKey,
    cols: u16,
    old_row: Option<u16>,
    new_row: Option<u16>,
) {
    use std::io::Write;
    let mut seq = String::new();
    // Growing leaves the old bar inside the agent's area; the agent has not
    // drawn there yet, so it is ours to clear. (Shrinking pushes it off-screen.)
    if let Some(old) = old_row {
        if new_row.is_none_or(|new| old < new) {
            seq.push_str(&format!("\x1b[{old};1H\x1b[2K"));
        }
    }
    match new_row {
        Some(rows) => seq.push_str(&status_bar_seq(name, provider, leave, cols, rows)),
        // No room for a bar: give the agent the whole screen back.
        None => seq.push_str("\x1b[r"),
    }
    let mut out = std::io::stdout();
    // DECSC/DECRC around the redraw: setting the scroll region homes the cursor.
    let _ = write!(out, "\x1b7{seq}\x1b8");
    let _ = out.flush();
}

/// Scroll region above the bottom row, then the bar itself on the bottom row
/// (a shell's names no provider), and the key that detaches.
fn status_bar_seq(name: &str, provider: &str, leave: LeaveKey, cols: u16, rows: u16) -> String {
    let bar = match provider {
        "" => format!(" tam > {name}"),
        _ => format!(" tam > {name} ({provider})"),
    };
    let hint = format!("{}: detach ", leave.name());
    let cols = cols as usize;
    let padding = cols.saturating_sub(bar.chars().count() + hint.len());
    // Cut to the row width so a narrow terminal doesn't wrap the bar.
    let line: String = format!("{bar}{:padding$}{hint}", "")
        .chars()
        .take(cols)
        .collect();
    format!(
        "\x1b[1;{}r\x1b[{rows};1H\x1b[2K\x1b[7m{line}\x1b[m",
        rows - 1
    )
}

/// Send an answer: the status line says it went, a notice why it did not
/// (the request was answered or changed meanwhile: nothing was sent).
async fn answer_request(
    client: &mut Client,
    app: &mut App,
    request: tam_proto::Request,
    label: &str,
    what: &str,
) -> Result<()> {
    match client.send(request).await? {
        tam_proto::Response::Ok => {
            app.set_status(format!("Sent to '{label}': {what}"), Duration::from_secs(4));
        }
        tam_proto::Response::Error { message } => {
            app.mode = Mode::Notice {
                title: "Not Sent".into(),
                lines: vec![format!("Your answer to '{label}': {message}.")],
            };
        }
        _ => {}
    }
    Ok(())
}

async fn stop_agent(client: &mut Client, app: &mut App, id: &str, label: &str) -> Result<()> {
    match client.stop_agent(id).await {
        Ok(()) => app.set_status(format!("Stopped '{label}'"), Duration::from_secs(3)),
        Err(e) if script::kind_of(&e) == ErrorKind::Daemon => return Err(e),
        Err(e) => app.set_status(format!("Error: {e:#}"), Duration::from_secs(5)),
    }
    Ok(())
}

/// Ask the daemon to drop a task, or one member of it (`target`: the
/// member's id; `name` says what is dropped). A refusal opens the force
/// dialog with what would be lost, a failure or warnings a notice; the task
/// list follows the daemon's events.
async fn drop_task(
    client: &mut Client,
    app: &mut App,
    target: &str,
    name: &str,
    force: bool,
    delete_branch: bool,
) {
    match client.drop_task(target, force, delete_branch).await {
        Ok(DropOutcome::Dropped { warnings }) if warnings.is_empty() => {
            app.set_status(format!("Dropped '{name}'"), Duration::from_secs(3));
        }
        Ok(DropOutcome::Dropped { warnings }) => {
            let mut lines = vec![format!("Dropped '{name}', but:")];
            lines.extend(warnings.iter().map(|w| format!("- {w}")));
            app.mode = Mode::Notice {
                title: "Dropped".into(),
                lines,
            };
        }
        Ok(DropOutcome::Refused { worktrees }) => {
            app.mode = Mode::ConfirmForceDrop {
                name: name.into(),
                target: target.into(),
                delete_branch,
                report: crate::drop_report::lines(&worktrees),
            };
        }
        Err(e) => {
            app.mode = Mode::Notice {
                title: "Drop Failed".into(),
                lines: format!("{e:#}").lines().map(str::to_string).collect(),
            };
        }
    }
}

fn apply_event(app: &mut App, event: tam_proto::Event) {
    match event {
        tam_proto::Event::AgentSpawned { info, .. }
        | tam_proto::Event::AgentUpdated { info, .. } => {
            app.update_agent(info);
        }
        tam_proto::Event::StateChange { id, new, .. } => {
            app.update_state(&id, new);
        }
        tam_proto::Event::AgentExited { id, .. } => {
            app.remove_agent(&id);
        }
        tam_proto::Event::ContextUpdate {
            id,
            context_percent,
        } => {
            app.update_context(&id, context_percent);
        }
        tam_proto::Event::TaskCreated { task } => {
            app.upsert_task(task);
        }
        tam_proto::Event::TaskUpdated { task } => {
            app.update_task_info(task);
        }
        tam_proto::Event::TaskDropped { name } => {
            app.remove_task(&name);
        }
        // Followed by the event loop (see `refresh_peek`).
        tam_proto::Event::ScreenUpdated { .. } => {}
        tam_proto::Event::MessageSent { message } => {
            app.note_message(message);
        }
        tam_proto::Event::MessageDelivered { message } => {
            let (id, from, to) = (&message.id, &message.from_label, &message.to_label);
            let delivered = match message.report {
                None => format!("Message {id} from {from} delivered to {to}"),
                Some(_) => format!("Told {to} how {from} goes ({id})"),
            };
            app.set_status(delivered, Duration::from_secs(5));
            app.note_message(message);
        }
        tam_proto::Event::MessageWithdrawn { id, .. } => {
            app.forget_message(&id);
        }
        tam_proto::Event::ChatCreated { chat } | tam_proto::Event::ChatUpdated { chat } => {
            app.upsert_chat(chat);
        }
        tam_proto::Event::ChatClosed { id } => {
            app.remove_chat(&id);
        }
        tam_proto::Event::ShellOpened { shell } | tam_proto::Event::ShellUpdated { shell } => {
            app.upsert_shell(shell);
        }
        tam_proto::Event::ShellClosed { id } => {
            app.remove_shell(&id);
        }
        tam_proto::Event::ProjectCreated { project }
        | tam_proto::Event::ProjectUpdated { project } => {
            app.upsert_project(project);
        }
        tam_proto::Event::ProjectClosed { id } => {
            app.remove_project(&id);
        }
    }
}

type Lists = (Vec<ProjectInfo>, Vec<Task>, Vec<Chat>, Vec<ShellInfo>);

async fn build_lists(client: &mut Client) -> Result<Lists> {
    let projects = client.list_projects().await?;
    // Fresh worktree health; the daemon pushes its changes from then on.
    let infos = client.reconcile().await?;
    let chats = client.list_chats().await?;
    let agents = client.list_agents().await.unwrap_or_default();
    // A daemon older than shells has none.
    let shells = client.list_shells().await.unwrap_or_default();

    let tasks = infos
        .into_iter()
        .map(|info| Task::from_info(info, &agents))
        .collect();
    let chats = chats
        .into_iter()
        .map(|info| Chat::new(info, &agents))
        .collect();
    Ok((projects, tasks, chats, shells))
}

/// Recreate the task's gone worktrees that can be (running the repository's
/// worktree init when configured, as for a new task). The task list follows
/// the daemon's events.
async fn repair_task(client: &mut Client, app: &mut App, name: &str, setups: &SetupSender) {
    let Some(task) = app.tasks.iter().find(|t| t.name == name) else {
        return;
    };
    let repairable = || {
        task.unhealthy_members()
            .filter(|m| crate::health::repairable(&m.info))
    };
    let members: Vec<(String, String)> = repairable()
        .map(|m| (m.id().to_string(), task.member_label(m)))
        .collect();
    let repos: Vec<PathBuf> = repairable()
        .filter_map(|m| m.info.repo_root.clone())
        .collect();
    let auto_init = tam_worktree::config::load_config().is_ok_and(|c| c.auto_init);
    let then = Approved::Repair { name: name.into() };
    if auto_init && !commands_approved(app, repos.iter().map(PathBuf::as_path), then) {
        return;
    }
    let mut failures = Vec::new();
    let mut recreated = Vec::new();
    for (id, label) in &members {
        match client.repair_member(id).await {
            Ok((task, member)) => recreated.push(NewWorktree::of(&task, &member)),
            Err(e) => failures.push(format!("{label}: {e:#}")),
        }
    }
    if auto_init && !recreated.is_empty() {
        set_up(app, name, recreated, None, setups);
    }
    if failures.is_empty() {
        app.set_status(
            format!("Recreated the worktree of '{name}'"),
            Duration::from_secs(3),
        );
    } else {
        app.mode = Mode::Notice {
            title: "Repair Failed".into(),
            lines: failures,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Listed;
    use crate::task;

    fn press(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    #[test]
    fn commands_are_approved_only_once_shown_and_only_by_y() {
        let config = Config::default();
        let pending = vec![Pending {
            repo: "/src/api".into(),
            commands: vec!["make".into()],
        }];
        let then = Approved::NewTask {
            name: "feat".into(),
            dirs: vec!["/src/api".into()],
        };
        let asking = |shown| {
            let mut app = App::new();
            app.mode = Mode::ConfirmCommands(CommandsDialog {
                pending: pending.clone(),
                then: then.clone(),
                shown,
            });
            app
        };
        // Typed ahead of its first draw, or not all shown: still asking.
        for shown in [None, Some(false)] {
            let mut app = asking(shown);
            let action = handle_key_event(press('y'), &mut app, &config);
            assert!(matches!(action, Action::None));
            assert!(matches!(app.mode, Mode::ConfirmCommands(_)));
        }
        let mut app = asking(Some(true));
        let action = handle_key_event(press('y'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        let Action::Approve {
            pending: approved,
            then: next,
        } = action
        else {
            panic!("y approves");
        };
        assert_eq!((approved, next), (pending.clone(), then.clone()));
        // Anything else cancels, enter too.
        for key in [
            press('n'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        ] {
            let mut app = asking(Some(true));
            let action = handle_key_event(key, &mut app, &config);
            assert!(matches!(action, Action::None));
            assert!(matches!(app.mode, Mode::Normal));
        }
    }

    fn confirming(name: &str) -> App {
        let mut app = App::new();
        app.mode = Mode::ConfirmDropTask {
            name: name.into(),
            member: None,
        };
        app
    }

    #[test]
    fn a_notice_waits_for_the_list() {
        let mut app = App::new();
        app.notices.push(("Set-up Failed".into(), vec!["a".into()]));
        app.mode = Mode::Terminal { agent: "a".into() };
        app.show_notice();
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        app.mode = Mode::Normal;
        app.filter_active = true;
        app.show_notice();
        assert!(matches!(app.mode, Mode::Normal));
        app.filter_active = false;
        app.show_notice();
        assert!(matches!(&app.mode, Mode::Notice { lines, .. } if lines == &["a"]));
        assert!(app.notices.is_empty());
        // A key held in the list does not close it unread.
        handle_key_event(press('j'), &mut app, &Config::default());
        assert!(matches!(app.mode, Mode::Notice { .. }));
        app.dropping_keys_until = None;
        handle_key_event(press('j'), &mut app, &Config::default());
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn quitting_during_a_set_up_is_asked_twice() {
        let mut app = App::new();
        assert!(app.may_quit());
        app.setting_up.push("fix-api".into());
        assert!(!app.may_quit());
        assert!(app.status_message().unwrap().contains("fix-api"));
        assert!(app.may_quit());
    }

    #[test]
    fn set_up_runs_off_the_thread_and_tells_what_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = App::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let member = NewWorktree {
            member: "m-1".into(),
            label: "fix-api".into(),
            // No repository: init fails.
            dir: tmp.path().join("gone"),
        };
        set_up(&mut app, "fix-api", vec![member], None, &tx);
        assert_eq!(app.setting_up, ["fix-api"]);
        let setup = rx.blocking_recv().unwrap();
        assert_eq!(setup.failed.len(), 1);
        assert_eq!(setup.failed[0].0, "m-1");
        assert!(setup.failed[0].1.starts_with("fix-api: "));
    }

    #[test]
    fn drop_dialog_keys() {
        let mut app = confirming("feat");
        let action = handle_confirm_drop_key(press('y'), &mut app);
        assert!(matches!(
            action,
            Action::DropTask { ref name, force: false, delete_branch: false, .. } if name == "feat"
        ));
        assert!(matches!(app.mode, Mode::Normal));

        let mut app = confirming("feat");
        let action = handle_confirm_drop_key(press('b'), &mut app);
        assert!(matches!(
            action,
            Action::DropTask {
                force: false,
                delete_branch: true,
                ..
            }
        ));

        let mut app = confirming("feat");
        assert!(matches!(
            handle_confirm_drop_key(press('n'), &mut app),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn force_drop_dialog_keeps_the_branch_choice() {
        let force_dialog = || {
            let mut app = App::new();
            app.mode = Mode::ConfirmForceDrop {
                name: "feat".into(),
                target: "feat".into(),
                delete_branch: true,
                report: vec![],
            };
            app
        };
        let mut app = force_dialog();
        assert!(matches!(
            handle_confirm_force_drop_key(press('y'), &mut app),
            Action::DropTask {
                force: true,
                delete_branch: true,
                ..
            }
        ));

        // Enter does not force: only an explicit `y` loses work.
        let mut app = force_dialog();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            handle_confirm_force_drop_key(enter, &mut app),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.status_message(), Some("Kept 'feat'"));
    }

    #[test]
    fn enter_starts_the_agent_of_an_idle_task_and_types_into_it() {
        let info: tam_proto::TaskInfo = serde_json::from_value(serde_json::json!({
            "name": "feat",
            "members": [{
                "id": "m-1", "name": "app", "repo": "app",
                "branch": "feat", "dir": "/w/app--feat",
            }],
            "created_at": 0,
        }))
        .unwrap();
        let mut app = App::new();
        app.set_tasks(vec![Task::from_info(info, &[])]);
        let config = Config::default();

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        // Not while its worktree is being set up.
        app.setting_up.push("feat".into());
        for key in [enter, press('f')] {
            assert!(matches!(
                handle_key_event(key, &mut app, &config),
                Action::None
            ));
            assert!(matches!(app.mode, Mode::Normal));
            assert!(app.status_message().unwrap().contains("setting up"));
        }
        app.setting_up.clear();

        // `f` starts it, then attaches.
        assert!(matches!(
            handle_key_event(press('f'), &mut app, &config),
            Action::Resume { ref id, attach: true, .. } if id == "m-1"
        ));

        // The pane has the keyboard at once, kept while the agent starts.
        let action = handle_key_event(enter, &mut app, &config);
        assert!(matches!(
            action,
            Action::Resume { ref id, ref label, attach: false } if id == "m-1" && label == "feat"
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));
        app.check_typing();
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        apply_event(
            &mut app,
            tam_proto::Event::AgentSpawned {
                id: "m-1".into(),
                info: agent_info("m-1", tam_proto::AgentState::Working),
            },
        );
        assert_eq!(app.starting, None);
        app.check_typing();
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));
    }

    #[test]
    fn former_keys_say_what_to_press_and_custom_commands_can_take_them() {
        let mut app = app_with(None);
        let config = Config::default();
        for (key, says) in [('n', ": t"), ('r', "enter"), ('R', "enter"), ('T', "[tui]")] {
            assert!(matches!(
                handle_key_event(press(key), &mut app, &config),
                Action::None
            ));
            assert!(matches!(app.mode, Mode::Normal));
            let status = app.status_message().unwrap().to_string();
            assert!(status.contains(says), "{status}");
        }
        for key in ['n', 'r', 'R', 'T'] {
            let config = config::parse_config(&format!(
                "[[tui.commands]]\nname = \"mine\"\nkey = \"{key}\"\ncommand = \"true\"\n"
            ))
            .unwrap();
            assert!(matches!(
                handle_key_event(press(key), &mut app, &config),
                Action::CustomCommand { .. }
            ));
        }
    }

    /// An app showing one task, `feat`, whose only member has `health`.
    fn app_with(health: Option<tam_proto::MemberHealth>) -> App {
        let info = tam_proto::TaskInfo {
            name: "feat".into(),
            members: vec![tam_proto::MemberInfo {
                id: "m-1".into(),
                name: "app".into(),
                repo: "app".into(),
                repo_root: None,
                branch: "feat".into(),
                dir: PathBuf::from("/w/app--feat"),
                health,
                by: None,
            }],
            created_at: 0,
            run_count: 0,
            last_activity: Some(task::now()),
            snooze: None,
            project: None,
        };
        let mut app = App::new();
        app.set_tasks(vec![Task::from_info(info, &[])]);
        app
    }

    #[test]
    fn drop_key_on_a_gone_worktree_offers_to_recreate_it() {
        let config = Config::default();
        let gone = tam_proto::MemberHealth::Gone {
            cannot_repair: None,
        };
        let mut app = app_with(Some(gone));
        assert!(matches!(
            handle_normal_key(press('d'), &mut app, &config),
            Action::None
        ));
        match &app.mode {
            Mode::ConfirmRepairOrDrop {
                name,
                lines,
                repairable,
                in_place,
                member,
            } => {
                assert_eq!(name, "feat");
                // A single member: nothing to drop alone.
                assert!(member.is_none());
                assert!(*repairable);
                assert!(!*in_place);
                assert_eq!(
                    lines,
                    &["worktree /w/app--feat is gone, branch 'feat' is still there"]
                );
            }
            _ => panic!("expected the repair-or-drop dialog"),
        }
        assert!(matches!(
            handle_key_event(press('r'), &mut app, &config),
            Action::RepairTask { ref name } if name == "feat"
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // It drops too, on an explicit `y` only. With every worktree gone
        // there is no branch to delete: `b` cancels, like enter.
        for key in [
            press('b'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ] {
            app.mode = repair_or_drop_dialog(&app.tasks[0], None);
            assert!(matches!(
                handle_key_event(key, &mut app, &config),
                Action::None
            ));
        }
        app.mode = repair_or_drop_dialog(&app.tasks[0], None);
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::DropTask {
                force: false,
                delete_branch: false,
                ..
            }
        ));
    }

    #[test]
    fn repair_or_drop_offers_branch_deletion_with_a_worktree_in_place() {
        let config = Config::default();
        let mut app = app_with(Some(tam_proto::MemberHealth::Gone {
            cannot_repair: None,
        }));
        let mut info = tam_proto::TaskInfo {
            name: "feat".into(),
            members: vec![app.tasks[0].members[0].info.clone()],
            created_at: 0,
            run_count: 0,
            last_activity: Some(task::now()),
            snooze: None,
            project: None,
        };
        let mut web = info.members[0].clone();
        web.id = "m-2".into();
        web.name = "web".into();
        web.health = Some(tam_proto::MemberHealth::Ok {
            branch: Some("feat".into()),
        });
        info.members.push(web);
        app.set_tasks(vec![Task::from_info(info, &[])]);

        handle_normal_key(press('d'), &mut app, &config);
        match &app.mode {
            Mode::ConfirmRepairOrDrop {
                lines, in_place, ..
            } => {
                assert!(*in_place);
                // Only the gone member is described, by its name.
                assert_eq!(lines.len(), 1);
                assert!(lines[0].starts_with("app: worktree "), "{lines:?}");
            }
            _ => panic!("expected the repair-or-drop dialog"),
        }
        assert!(matches!(
            handle_key_event(press('b'), &mut app, &config),
            Action::DropTask {
                delete_branch: true,
                ..
            }
        ));
    }

    #[test]
    fn drop_key_on_a_lost_worktree_only_drops() {
        let config = Config::default();
        let lost = tam_proto::MemberHealth::Gone {
            cannot_repair: Some("branch 'feat' no longer exists".into()),
        };
        let mut app = app_with(Some(lost));
        handle_normal_key(press('d'), &mut app, &config);
        assert!(matches!(
            app.mode,
            Mode::ConfirmRepairOrDrop {
                repairable: false,
                ..
            }
        ));
        // `enter` and `f` ask the same.
        for key in [KeyCode::Enter, KeyCode::Char('f')] {
            app.mode = Mode::Normal;
            let key = KeyEvent::new(key, KeyModifiers::NONE);
            handle_normal_key(key, &mut app, &config);
            assert!(matches!(app.mode, Mode::ConfirmRepairOrDrop { .. }));
        }
        // No recreate: `r` cancels.
        assert!(matches!(
            handle_key_event(press('r'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // A healthy (or unchecked) worktree: the plain drop dialog.
        for health in [None, Some(tam_proto::MemberHealth::Ok { branch: None })] {
            let mut app = app_with(health);
            handle_normal_key(press('d'), &mut app, &config);
            assert!(matches!(app.mode, Mode::ConfirmDropTask { .. }));
        }
    }

    #[test]
    fn home_and_end_scroll_the_preview_page_keys_do_not() {
        let config = Config::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = App::new();
        for (code, scroll) in [
            (KeyCode::Home, Scroll::Oldest),
            (KeyCode::End, Scroll::Live),
        ] {
            assert!(matches!(
                handle_normal_key(key(code), &mut app, &config),
                Action::ScrollPeek(s) if s == scroll
            ));
        }
        // In the list, never the letters' keys either: ctrl-f is no full
        // screen, ctrl-d no drop (ctrl-b/ctrl-f page in scroll mode).
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for key in [
            key(KeyCode::PageUp),
            key(KeyCode::PageDown),
            ctrl('b'),
            ctrl('f'),
            ctrl('u'),
            ctrl('d'),
        ] {
            assert!(matches!(
                handle_key_event(key, &mut app, &config),
                Action::None
            ));
            assert!(matches!(app.mode, Mode::Normal));
        }
    }

    #[test]
    fn v_scrolls_the_pane_a_line_at_a_time_until_ctrl_bracket() {
        use tam_proto::AgentState::{Blocked, Ready, Working};
        let config = Config::default();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "m-2"));

        let scrolls = |app: &mut App, code, modifiers| match handle_key_event(
            key(code, modifiers),
            app,
            &Config::default(),
        ) {
            Action::ScrollPeek(scroll) => Some(scroll),
            _ => None,
        };
        let none = KeyModifiers::NONE;
        for (code, scroll) in [
            (KeyCode::Char('j'), Scroll::Down(1)),
            (KeyCode::Down, Scroll::Down(1)),
            (KeyCode::Char('k'), Scroll::Up(1)),
            (KeyCode::Up, Scroll::Up(1)),
            (KeyCode::Char('g'), Scroll::Oldest),
            (KeyCode::Home, Scroll::Oldest),
            (KeyCode::End, Scroll::Live),
        ] {
            assert_eq!(scrolls(&mut app, code, none), Some(scroll), "{code:?}");
        }
        let shift = KeyModifiers::SHIFT;
        assert_eq!(
            scrolls(&mut app, KeyCode::Char('G'), shift),
            Some(Scroll::Live)
        );
        // A page, as in vim (without the kitty protocol too: the bytes 2
        // and 6 come as ctrl-b and ctrl-f).
        let ctrl = KeyModifiers::CONTROL;
        assert_eq!(
            scrolls(&mut app, KeyCode::Char('b'), ctrl),
            Some(Scroll::PageUp)
        );
        assert_eq!(
            scrolls(&mut app, KeyCode::Char('f'), ctrl),
            Some(Scroll::PageDown)
        );
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "m-2"));
        // Every other key does nothing: neither the agent's (nothing typed)
        // nor the list's (`d` would drop, `q` quit, shift-enter attach).
        for (code, modifiers) in [
            (KeyCode::Char('q'), none),
            (KeyCode::Char('d'), none),
            (KeyCode::Char('s'), none),
            (KeyCode::Char('l'), none),
            (KeyCode::Char('v'), none),
            (KeyCode::Char('b'), none),
            (KeyCode::Char('f'), none),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
            (KeyCode::Char('d'), KeyModifiers::CONTROL),
            (KeyCode::PageUp, none),
            (KeyCode::Enter, shift),
            (KeyCode::Esc, none),
        ] {
            assert!(
                matches!(
                    handle_key_event(key(code, modifiers), &mut app, &config),
                    Action::None
                ),
                "{code:?}"
            );
            assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "m-2"));
        }
        // A re-sort keeps it on its agent.
        app.update_state("m-1", Blocked);
        app.update_state("m-2", Ready);
        app.sync_focus();
        app.check_typing();
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "m-2"));

        // The wheel scrolls the pane, never the list (the selection, and
        // the pane with it, would move).
        draw(&mut app, 80, 24);
        let pane = app.hits.pane.unwrap();
        assert!(matches!(
            handle_mouse(
                mouse(MouseEventKind::ScrollUp, pane.x + 2, pane.y + 2),
                &mut app
            ),
            Action::ScrollPeek(Scroll::Up(3))
        ));
        let list = app.hits.list;
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::ScrollDown, 3, list.y + 1), &mut app),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Scroll { .. }));

        // ctrl-] (read as ctrl-5 without the kitty protocol): back to the
        // list, on the live screen.
        app.peek.from = Some(4);
        let leave = key(KeyCode::Char('5'), KeyModifiers::CONTROL);
        assert!(matches!(
            handle_key_event(leave, &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.peek.from, None);
        assert!(matches!(
            handle_key_event(press('j'), &mut app, &config),
            Action::SelectNext
        ));

        // A click in the list leaves too.
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Scroll { .. }));
        app.peek.from = Some(4);
        let click = MouseEventKind::Down(MouseButton::Left);
        handle_mouse(mouse(click, 3, list.y + 1), &mut app);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.peek.from, None);

        // Its agent exits: back to the list, and the keys still coming
        // (a held `j`) are dropped, not run.
        handle_key_event(press('v'), &mut app, &config);
        let Mode::Scroll { agent } = &app.mode else {
            panic!("not scrolling");
        };
        let agent = agent.clone();
        app.remove_agent(&agent);
        app.sync_focus();
        app.check_typing();
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.status_message().unwrap().contains("the agent exited"));
        let selected = app.selected;
        assert!(matches!(
            handle_key_event(press('j'), &mut app, &config),
            Action::None
        ));
        assert_eq!(app.selected, selected);

        // No agent: nothing to scroll.
        app.dropping_keys_until = None;
        app.remove_agent("m-1");
        app.remove_agent("m-2");
        app.sync_focus();
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn v_scrolls_a_chat_s_pane_and_never_starts_its_agent() {
        let config = Config::default();
        let mut app = chat_app();
        select(&mut app, Pick::Chat("c-1".into()));
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "c-1"));
        let leave = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        handle_key_event(leave, &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        // Without an agent: nothing to scroll, and nothing resumed (as
        // enter does).
        select(&mut app, Pick::Chat("c-2".into()));
        assert!(matches!(
            handle_key_event(press('v'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.starting, None);
    }

    #[test]
    fn enter_while_scrolling_types_at_the_live_screen() {
        use tam_proto::AgentState::Working;
        let config = Config::default();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut app = two_member_app(&[("m-1", Working)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        // Scrolling (`v`), scrolled back: enter types into the agent, at
        // the live screen, in one key.
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "m-1"));
        app.peek.from = Some(4);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::None
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));
        assert_eq!(app.peek.from, None);

        // Typing, scrolled back with the wheel: enter is the agent's, as
        // every key is (the event loop brings the live screen back).
        app.peek.from = Some(4);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::Keys(ref bytes) if bytes == b"\r"
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));
    }

    #[test]
    fn v_is_a_custom_command_s_when_one_took_it() {
        use tam_proto::AgentState::Working;
        let config = Config {
            commands: vec![CustomCommand {
                name: "view".into(),
                key: "v".into(),
                command: "true".into(),
            }],
            ..Config::default()
        };
        let mut app = two_member_app(&[("m-1", Working)]);
        app.commands = config.commands.clone();
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        assert!(matches!(
            handle_key_event(press('v'), &mut app, &config),
            Action::CustomCommand { ref name, .. } if name == "view"
        ));
        assert!(matches!(app.mode, Mode::Normal));
    }

    /// Tasks `feat` (members app and web) and `other`, with the agents
    /// `agents` (`(member id, state)`).
    /// nvim's screen as an editor opened in the pane would show it,
    /// mouse reports asked for (as nvim does).
    fn nvim_screen() -> tam_proto::ScreenInfo {
        let size = |n| std::num::NonZeroU16::new(n).unwrap();
        let mut vt = vt100::Parser::new(size(24), size(80), 0);
        vt.process(b"\x1b[?1049h\x1b[?1002h\x1b[?1006hline 1\r\nline 2\r\n~");
        tam_proto::ScreenInfo {
            cols: 80,
            rows: 24,
            contents: vt.screen().contents_formatted() + &vt.screen().input_mode_formatted(),
            top: 0,
            oldest: 0,
            live: 0,
        }
    }

    /// An editor open in the pane on `agent`, running nothing.
    fn reading(app: &mut App, agent: &str) {
        app.editor = Some(editor::Editor::drawn(agent, &nvim_screen()));
        app.mode = Mode::Editor {
            agent: agent.into(),
        };
    }

    #[test]
    fn v_in_nvim_mode_opens_the_text_and_gives_nvim_every_key_but_the_leave_key() {
        use tam_proto::AgentState::{Blocked, Working};
        let config = Config::default();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        app.scroll_mode = ScrollMode::Nvim;

        // `v`: the agent's text is asked of the daemon, then opened
        // (`open_editor`): the list keeps the keyboard until it is.
        assert!(matches!(
            handle_key_event(press('v'), &mut app, &config),
            Action::OpenEditor { agent } if agent == "m-2"
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // `nvim-plain` too (the daemon is then asked for plain text).
        app.scroll_mode = ScrollMode::NvimPlain;
        assert!(matches!(
            handle_key_event(press('v'), &mut app, &config),
            Action::OpenEditor { agent } if agent == "m-2"
        ));
        app.scroll_mode = ScrollMode::Nvim;

        // Open: every key but the leave key is nvim's, as a terminal sends
        // it, the page keys and esc too.
        reading(&mut app, "m-2");
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        for (key, bytes) in [
            (ctrl('b'), vec![0x02]),
            (ctrl('f'), vec![0x06]),
            (ctrl('c'), vec![0x03]),
            (press('q'), b"q".to_vec()),
            (press('d'), b"d".to_vec()),
            (press('v'), b"v".to_vec()),
            (press('/'), b"/".to_vec()),
            (key(KeyCode::Esc), vec![0x1b]),
            (key(KeyCode::Enter), b"\r".to_vec()),
            (shift_enter, b"\x1b\r".to_vec()),
            (key(KeyCode::Up), b"\x1b[A".to_vec()),
        ] {
            match handle_key_event(key, &mut app, &config) {
                Action::EditorKeys(typed) => assert_eq!(typed, bytes, "{key:?}"),
                _ => panic!("{key:?} not nvim's"),
            }
            assert!(matches!(&app.mode, Mode::Editor { agent } if agent == "m-2"));
        }
        // It counts as viewing, as scrolling does.
        assert_eq!(app.mode.pane_agent(), Some("m-2"));

        // The wheel over the pane scrolls nvim's window (it asked for the
        // mouse: a report at the cell under the pointer); over the list
        // nothing (the selection would move). A drag selects on nvim's
        // screen, never on the agent's under it.
        draw(&mut app, 100, 30);
        let pane = app.hits.pane.unwrap();
        let wheel = mouse(MouseEventKind::ScrollUp, pane.x + 2, pane.y + 3);
        assert!(matches!(
            handle_mouse(wheel, &mut app),
            Action::EditorKeys(bytes) if bytes == b"\x1b[<64;2;3M"
        ));
        let list = app.hits.list;
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::ScrollDown, 3, list.y + 1), &mut app),
            Action::None
        ));
        let left = MouseButton::Left;
        let (x, y) = (pane.x + 1, pane.y + 1);
        handle_mouse(mouse(MouseEventKind::Down(left), x, y), &mut app);
        handle_mouse(mouse(MouseEventKind::Drag(left), x + 5, y), &mut app);
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::Up(left), x + 5, y), &mut app),
            Action::Copy { text, .. } if text == "line 1"
        ));
        assert!(app.peek.selection.is_none());
        assert!(matches!(app.mode, Mode::Editor { .. }));

        // The leave key: back to the list, nvim hung up, the pane live.
        app.peek.from = Some(4);
        assert!(matches!(
            handle_key_event(ctrl(']'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        app.check_editor();
        assert!(app.editor.is_none());
        assert_eq!(app.peek.from, None);
        // ... where it is the list's again.
        assert!(matches!(
            handle_key_event(press('j'), &mut app, &config),
            Action::SelectNext
        ));
        app.select_prev();

        // A click in the list leaves too.
        reading(&mut app, "m-2");
        let click = MouseEventKind::Down(MouseButton::Left);
        handle_mouse(mouse(click, 3, list.y + 1), &mut app);
        assert!(matches!(app.mode, Mode::Normal));
        app.check_editor();
        assert!(app.editor.is_none());

        // Its agent exits: back to the list, nvim with it.
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        reading(&mut app, "m-2");
        app.remove_agent("m-2");
        app.sync_focus();
        app.check_typing();
        app.check_editor();
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.editor.is_none());
    }

    #[test]
    fn enter_in_nvim_types_into_the_agent_it_read() {
        use tam_proto::AgentState::{Blocked, Working};
        let config = Config::default();
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        app.scroll_mode = ScrollMode::Nvim;
        reading(&mut app, "m-2");
        app.peek.from = Some(4);
        // nvim's signal (`editor::Event::Type`): typing, at the live
        // screen, nvim gone.
        app.type_from_editor();
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-2"));
        assert!(app.editor.is_none());
        assert_eq!(app.peek.from, None);
        // The keys are the agent's.
        assert!(matches!(
            handle_key_event(press('x'), &mut app, &config),
            Action::Keys(bytes) if bytes == b"x"
        ));
        // Anywhere but nvim's mode, nothing.
        app.leave_pane();
        app.type_from_editor();
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn nvim_opens_where_the_pane_was_and_its_exit_ends_the_mode() {
        use tam_proto::AgentState::{Blocked, Working};
        let dir = tempfile::tempdir().unwrap();
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        // Stand-ins for nvim: one printing its arguments, one exiting.
        let program = |script: &str| editor::Program {
            argv: vec!["sh".into(), "-c".into(), script.into(), "nvim".into()],
            copies: dir.path().to_path_buf(),
        };
        let wait = |app: &mut App, done: &dyn Fn(&mut App) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done(app) {
                assert!(std::time::Instant::now() < deadline, "timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let text = |data: &str, format| editor::Text {
            data: data.into(),
            format,
        };
        let plain = text("the text", editor::Format::Plain);

        // The pane scrolled back to line 14 of a history kept from line 10:
        // the copy's fifth line on top.
        app.peek.agent = Some("m-2".into());
        app.peek.set_screen(&tam_proto::ScreenInfo {
            top: 14,
            oldest: 10,
            live: 30,
            ..nvim_screen()
        });
        app.peek.from = Some(14);
        app.peek.room = (90, 25);
        let args = program("printf '<%s>\\n' \"$@\"; exec cat");
        start_editor(&mut app, &args, "m-2", &plain, tx.clone());
        assert!(matches!(&app.mode, Mode::Editor { agent } if agent == "m-2"));
        wait(&mut app, &|app| {
            let editor = app.editor.as_mut().unwrap();
            editor.refresh();
            let screen = editor.view.screen.as_ref().unwrap().screen();
            screen.contents().contains("'topline': min([5,")
        });
        let screen = app.editor.as_ref().unwrap().view.screen.as_ref().unwrap();
        assert_eq!(
            screen.screen().size(),
            (25.try_into().unwrap(), 90.try_into().unwrap())
        );
        // With its colours: the row on top, its fifth too.
        app.leave_pane();
        app.check_editor();
        let out = tempfile::tempdir().unwrap();
        let written = out.path().join("args");
        let script = format!(
            "printf '<%s>\\n' \"$@\" > '{}'; exec cat",
            written.display()
        );
        app.peek.from = Some(14);
        let coloured = text("the text", editor::Format::Coloured);
        start_editor(&mut app, &program(&script), "m-2", &coloured, tx.clone());
        assert!(matches!(&app.mode, Mode::Editor { agent } if agent == "m-2"));
        wait(&mut app, &|_| {
            std::fs::read_to_string(&written).is_ok_and(|a| a.contains("<lua local start = 5\n"))
        });
        // Live: at its end.
        app.leave_pane();
        app.check_editor();
        assert!(app.editor.is_none());
        start_editor(&mut app, &args, "m-2", &plain, tx.clone());
        wait(&mut app, &|app| {
            let editor = app.editor.as_mut().unwrap();
            editor.refresh();
            let screen = editor.view.screen.as_ref().unwrap().screen();
            screen.contents().contains("<normal! zb>")
        });
        app.leave_pane();
        app.check_editor();

        // `:q`: back to the list, the pane live again, the copy gone.
        start_editor(&mut app, &program("sleep 0.2"), "m-2", &plain, tx.clone());
        assert!(app.editor.is_some());
        app.peek.from = Some(14);
        wait(&mut app, &|app| {
            app.check_editor();
            matches!(app.mode, Mode::Normal)
        });
        assert!(app.editor.is_none());
        assert_eq!(app.peek.from, None);
        assert_eq!(app.status_message(), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        // `:cq`: said.
        start_editor(&mut app, &program("exit 3"), "m-2", &plain, tx.clone());
        wait(&mut app, &|app| {
            app.check_editor();
            matches!(app.mode, Mode::Normal)
        });
        assert_eq!(app.status_message(), Some("nvim exited with status 3"));
        // Its exit status for enter (the signal missed): typing into the
        // agent it read, at its live screen.
        app.peek.from = Some(14);
        start_editor(&mut app, &program("exit 75"), "m-2", &plain, tx.clone());
        wait(&mut app, &|app| {
            app.check_editor();
            !matches!(app.mode, Mode::Editor { .. })
        });
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-2"));
        assert!(app.editor.is_none());
        assert_eq!(app.peek.from, None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        app.leave_pane();

        // No such program: a notice, the list keeps the keyboard.
        let missing = editor::Program {
            argv: vec!["/nonexistent/nvim".into()],
            copies: dir.path().to_path_buf(),
        };
        start_editor(&mut app, &missing, "m-2", &plain, tx);
        let Mode::Notice { title, lines } = &app.mode else {
            panic!("no notice");
        };
        assert_eq!(title, "Not Opened");
        assert!(
            lines[0].starts_with("/nonexistent/nvim did not start"),
            "{lines:?}"
        );
        assert!(lines[1].contains("scroll_mode"), "{lines:?}");
        assert!(app.editor.is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn two_member_app(agents: &[(&str, tam_proto::AgentState)]) -> App {
        let member = |id: &str, name: &str| tam_proto::MemberInfo {
            id: id.into(),
            name: name.into(),
            repo: name.into(),
            repo_root: None,
            branch: "feat".into(),
            dir: PathBuf::from(format!("/w/{name}--feat")),
            health: None,
            by: None,
        };
        let task = |name: &str, members| tam_proto::TaskInfo {
            name: name.into(),
            members,
            created_at: 0,
            run_count: 0,
            last_activity: Some(task::now()),
            snooze: None,
            project: None,
        };
        let agents: Vec<tam_proto::AgentInfo> = agents
            .iter()
            .map(|(id, state)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "provider": "claude", "dir": "/w", "state": state,
                    "pid": 1, "uptime_secs": 1,
                }))
                .unwrap()
            })
            .collect();
        let mut app = App::new();
        app.set_tasks(vec![
            Task::from_info(
                task("feat", vec![member("m-1", "app"), member("m-2", "web")]),
                &agents,
            ),
            Task::from_info(task("other", vec![member("m-3", "lib")]), &agents),
        ]);
        app
    }

    /// The member `f` (and so every member key) acts on.
    fn attach_target(app: &mut App) -> Option<String> {
        match handle_normal_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
            app,
            &Config::default(),
        ) {
            Action::Attach { id, .. } => Some(id),
            _ => None,
        }
    }

    #[test]
    fn keys_for_the_agent_never_run_as_the_dashboard_s() {
        use tam_proto::AgentState::{Blocked, Ready, Working};
        let config = Config::default();
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut app = two_member_app(&[("m-1", Working), ("m-3", Working)]);
        // Most urgent first: both tasks in one list, ordered by status.
        app.toggle_order();
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        handle_key_event(enter, &mut app, &config);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));

        // The other task comes to need the user, then this one ends its
        // turn: the list is ordered again each time, the selection stays on
        // its task and the pane on its agent.
        app.update_state("m-3", Blocked);
        app.update_state("m-1", Ready);
        app.sync_focus();
        assert_eq!(app.selected_task().unwrap().name, "feat");
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));

        // The wheel over the list would move the selection: not while typing.
        app.hits.list = ratatui::layout::Rect::new(0, 1, 40, 10);
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 3,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(handle_mouse(wheel, &mut app), Action::None));
        assert!(matches!(app.mode, Mode::Terminal { .. }));

        // Its agent exits mid-word: the keys still coming are dropped, not
        // run (`d` then `y` would drop the task).
        app.remove_agent("m-1");
        app.stop_typing("the agent exited");
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.status_message().unwrap().contains("the agent exited"));
        for c in ['d', 'y', 'q'] {
            assert!(matches!(
                handle_key_event(key(c), &mut app, &config),
                Action::None
            ));
            assert!(matches!(app.mode, Mode::Normal), "{c}");
        }
        // Once typing paused, keys are the dashboard's again.
        app.dropping_keys_until = Some(std::time::Instant::now());
        assert!(matches!(
            handle_key_event(key('q'), &mut app, &config),
            Action::Quit
        ));

        // The user's own ctrl-] drops nothing.
        app.update_agent(
            serde_json::from_value(serde_json::json!({
                "id": "m-1", "provider": "claude", "dir": "/w", "state": "working",
                "pid": 1, "uptime_secs": 1,
            }))
            .unwrap(),
        );
        app.sync_focus();
        handle_key_event(enter, &mut app, &config);
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        let leave = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        handle_key_event(leave, &mut app, &config);
        assert!(matches!(
            handle_key_event(key('q'), &mut app, &config),
            Action::Quit
        ));
    }

    #[test]
    fn a_paste_goes_into_a_prompt_or_nowhere() {
        let config = Config::default();
        let mut app = two_member_app(&[]);
        // On the list: dropped (as keys, `d` would open the drop dialog).
        paste_into_prompt("d\ny", &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        // In the filter: its text, on one line.
        app.filter_active = true;
        paste_into_prompt("fe\nat", &mut app, &config);
        assert_eq!(app.filter.value(), "feat");
        assert!(app.filter_active);
    }

    #[test]
    fn enter_gives_the_pane_the_keyboard_until_ctrl_bracket() {
        use tam_proto::AgentState::{Blocked, Working};
        let config = Config::default();
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::None
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-2"));

        // Every key is the agent's, the dashboard's own keys too.
        let typed = |app: &mut App, code, modifiers| match handle_key_event(
            key(code, modifiers),
            app,
            &Config::default(),
        ) {
            Action::Keys(bytes) => bytes,
            _ => panic!("not typed"),
        };
        assert_eq!(
            typed(&mut app, KeyCode::Char('q'), KeyModifiers::NONE),
            b"q"
        );
        assert_eq!(
            typed(&mut app, KeyCode::Char('d'), KeyModifiers::NONE),
            b"d"
        );
        assert_eq!(typed(&mut app, KeyCode::Enter, KeyModifiers::NONE), b"\r");
        assert_eq!(
            typed(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL),
            [3]
        );
        assert_eq!(typed(&mut app, KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert!(matches!(app.mode, Mode::Terminal { .. }));

        // ctrl-] (read as ctrl-5 without the kitty protocol): back to the list.
        let leave = key(KeyCode::Char('5'), KeyModifiers::CONTROL);
        assert!(matches!(
            handle_key_event(leave, &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(matches!(
            handle_key_event(
                key(KeyCode::Char('q'), KeyModifiers::NONE),
                &mut app,
                &config
            ),
            Action::Quit
        ));

        // shift-enter (told from enter by some terminals): full screen, as `f`.
        let shift_enter = key(KeyCode::Enter, KeyModifiers::SHIFT);
        assert!(matches!(
            handle_key_event(shift_enter, &mut app, &config),
            Action::Attach { id, .. } if id == "m-2"
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // A click in the list gives it the keyboard back too.
        handle_key_event(enter, &mut app, &config);
        app.hits.list = ratatui::layout::Rect::new(0, 1, 40, 10);
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 9,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(click, &mut app);
        assert!(matches!(app.mode, Mode::Normal));

        // Nothing selected: nothing to type into.
        app.set_tasks(Vec::new());
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn member_keys_act_on_the_member_that_needs_the_user() {
        use tam_proto::AgentState::{Blocked, Ready, Working};
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-2"));

        // The one the pane shows. It stays when the other one comes to
        // need the user more: a key never acts on a member the pane did
        // not show.
        app.update_state("m-2", Working);
        app.update_state("m-1", Blocked);
        app.sync_focus();
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-2"));
        assert_eq!(app.peek_agent().as_deref(), Some("m-2"));
        // Back on the task after another one: the most urgent again.
        let feat = app.selected;
        app.selected = 1 - feat;
        app.sync_focus();
        app.selected = feat;
        app.sync_focus();
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));
        app.update_state("m-1", Working);
        app.update_state("m-2", Blocked);
        app.sync_focus();
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-1"));
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));

        // Back on the task after another one: the most urgent again.
        let feat = app.selected;
        app.selected = 1 - feat;
        app.sync_focus();
        app.selected = feat;
        app.sync_focus();
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-2"));

        // ←/→ move it.
        let config = Config::default();
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        handle_normal_key(right, &mut app, &config);
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-1"));
        handle_normal_key(right, &mut app, &config);
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-2"));
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::NONE);
        handle_normal_key(left, &mut app, &config);
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-1"));
        // gg and G: the first and the last task; one g alone does nothing.
        let press = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let before = app.selected;
        let last = app.visible_tasks().len() - 1;
        handle_normal_key(press('G'), &mut app, &config);
        assert_eq!(app.selected, last);
        handle_normal_key(press('g'), &mut app, &config);
        assert_eq!(app.selected, last, "one g");
        handle_normal_key(press('j'), &mut app, &config);
        handle_normal_key(press('g'), &mut app, &config);
        assert_eq!(app.selected, last, "g, another key, g: not gg");
        handle_normal_key(press('g'), &mut app, &config);
        assert_eq!(app.selected, 0);
        app.selected = before;
        app.sync_focus();
        let order = app.order;
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        handle_normal_key(tab, &mut app, &config);
        assert_ne!(app.order, order, "tab switches the order");
        handle_normal_key(tab, &mut app, &config);
        app.sync_focus();
        handle_normal_key(right, &mut app, &config);
        handle_normal_key(left, &mut app, &config);
        // h/l are the same keys.
        let l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE);
        handle_normal_key(l, &mut app, &config);
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-2"));
        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE);
        handle_normal_key(h, &mut app, &config);
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-1"));
        // ctrl-d, ctrl-u, ctrl-f and ctrl-b scrolled the pane by pages
        // once: never the drop dialog nor full screen.
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        for c in ['d', 'u', 'f', 'b'] {
            assert!(matches!(
                handle_normal_key(ctrl(c), &mut app, &config),
                Action::None
            ));
        }
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(attach_target(&mut app).as_deref(), Some("m-1"));

        // `x` and `enter` too: here `enter` runs the idle one.
        app.remove_agent("m-1");
        assert!(matches!(
            handle_normal_key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                &mut app,
                &config
            ),
            Action::Resume { ref id, .. } if id == "m-1"
        ));
        app.mode = Mode::Normal;
        app.starting = None;
        app.update_state("m-2", Ready);
        app.cycle_member(1);
        assert!(matches!(
            handle_normal_key(press('x'), &mut app, &config),
            Action::StopAgent { ref id, ref label } if id == "m-2" && label == "feat/web"
        ));
    }

    fn set_ask(app: &mut App, id: &str, ask: Option<tam_proto::Ask>) {
        let mut info = app.find_member(id).unwrap().1.agent_info.clone().unwrap();
        info.detail.ask = ask;
        app.update_agent(info);
    }

    fn bash_ask(id: &str) -> tam_proto::Ask {
        tam_proto::Ask {
            id: id.into(),
            tool: "Bash".into(),
            kind: tam_proto::AskKind::Permission {
                input: "command: ls".into(),
                cut: false,
            },
        }
    }

    // -- Chats --------------------------------------------------------------

    fn chat_info(id: &str, title: &str) -> tam_proto::ChatInfo {
        tam_proto::ChatInfo {
            provider: "claude".into(),
            id: id.into(),
            name: None,
            repo: "api".into(),
            dir: PathBuf::from("/src/api"),
            created_at: task::now() - 3600,
            keep: false,
            session: Some(format!("s-{id}")),
            last_turn_at: None,
            closes_at: Some(task::now() + 3 * 86400),
            run_count: 1,
            title: Some(title.into()),
            last_prompt: None,
            snooze: None,
            project: None,
        }
    }

    fn agent_info(id: &str, state: tam_proto::AgentState) -> tam_proto::AgentInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "provider": "claude", "dir": "/src/api", "state": state,
            "pid": 1, "uptime_secs": 1,
        }))
        .unwrap()
    }

    /// Tasks `feat` (two members, `m-1` working) and `other`, and chats
    /// `c-1` (its agent ready) and `c-2` (none), the first chat selected.
    fn chat_app() -> App {
        use tam_proto::AgentState::{Ready, Working};
        let mut app = two_member_app(&[("m-1", Working)]);
        app.set_chats(vec![
            Chat::new(
                chat_info("c-1", "Running chat"),
                &[agent_info("c-1", Ready)],
            ),
            Chat::new(chat_info("c-2", "Idle chat"), &[]),
        ]);
        app.selected = 0;
        app.sync_focus();
        app
    }

    fn selected(app: &App) -> Option<Pick> {
        app.pick()
    }

    fn select(app: &mut App, pick: Pick) {
        app.selected = app
            .visible_entries()
            .iter()
            .position(|e| e.pick() == pick)
            .unwrap();
        app.sync_focus();
    }

    fn agent_mut<'a>(app: &'a mut App, id: &str) -> &'a mut tam_proto::AgentInfo {
        app.agent_slot(id).and_then(Option::as_mut).expect("agent")
    }

    #[test]
    fn a_goes_to_what_has_waited_the_longest_then_to_the_next() {
        use tam_proto::AgentState::{Blocked, Question, Ready, Working};
        let config = Config::default();
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked), ("m-3", Ready)]);
        app.set_chats(vec![Chat::new(
            chat_info("c-1", "Chat"),
            &[agent_info("c-1", Question)],
        )]);
        agent_mut(&mut app, "m-2").state_since = Some(10);
        agent_mut(&mut app, "c-1").state_since = Some(20);
        app.selected = 0;
        app.sync_focus();
        app.peek.from = Some(3);
        let typing = |app: &App| match &app.mode {
            Mode::Terminal { agent } => Some(agent.clone()),
            _ => None,
        };
        let a = |app: &mut App| {
            assert!(matches!(
                handle_key_event(press('a'), app, &config),
                Action::None
            ));
        };
        let back = |app: &mut App| {
            let leave = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
            handle_key_event(leave, app, &config);
        };

        // The oldest, though a filter hides it: its member focused, its pane
        // typed into at the live screen.
        app.filter = TextInput::from("Chat");
        a(&mut app);
        assert_eq!(typing(&app).as_deref(), Some("m-2"));
        assert_eq!(app.pick(), Some(Pick::Task("feat".into())));
        assert_eq!(app.focused().map(|f| f.id()), Some("m-2"));
        assert!(app.filter.is_empty());
        assert_eq!(app.peek.from, None);
        // Typing, `a` is the agent's.
        let action = handle_key_event(press('a'), &mut app, &config);
        assert!(matches!(action, Action::Keys(keys) if keys == b"a"));

        // Left without an answer: the next one, then round.
        back(&mut app);
        a(&mut app);
        assert_eq!(typing(&app).as_deref(), Some("c-1"));
        back(&mut app);
        a(&mut app);
        assert_eq!(typing(&app).as_deref(), Some("m-2"));

        // Answered: the pane keeps the keyboard, no other agent takes it.
        agent_mut(&mut app, "m-2").state = Working;
        app.check_typing();
        assert_eq!(typing(&app).as_deref(), Some("m-2"));
        back(&mut app);
        a(&mut app);
        assert_eq!(typing(&app).as_deref(), Some("c-1"));

        // Put aside: `a` leaves it there.
        back(&mut app);
        app.chats[0].info.snooze = snoozed(None);
        assert!(app.requests().is_empty());
        a(&mut app);
        assert_eq!(typing(&app), None);
        app.chats[0].info.snooze = None;
        assert_eq!(app.requests().len(), 1);

        agent_mut(&mut app, "c-1").state = Working;
        back(&mut app);
        a(&mut app);
        assert_eq!(typing(&app), None);
        assert_eq!(app.pick(), Some(Pick::Chat("c-1".into())));
        assert_eq!(app.status_message(), Some("No agent waits on an answer"));
    }

    #[test]
    fn the_selection_goes_from_the_chats_to_the_tasks() {
        let config = Config::default();
        let mut app = chat_app();
        assert_eq!(selected(&app), Some(Pick::Chat("c-1".into())));
        app.select_next();
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        app.select_next();
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert_eq!(app.focused().map(|f| f.id()), Some("m-1"));
        app.select_prev();
        assert!(app.focused_member().is_none(), "a chat has no member");
        handle_key_event(press('G'), &mut app, &config);
        assert_eq!(selected(&app), Some(Pick::Task("other".into())));
        handle_key_event(press('g'), &mut app, &config);
        handle_key_event(press('g'), &mut app, &config);
        assert_eq!(selected(&app), Some(Pick::Chat("c-1".into())));

        // A click on a chat's row.
        app.hits.list = ratatui::layout::Rect::new(0, 1, 40, 10);
        app.hits.rows = vec![
            None,
            Some((0, None)),
            Some((1, None)),
            None,
            Some((2, None)),
        ];
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse(click(3), &mut app);
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        handle_mouse(click(5), &mut app);
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));

        // A new dashboard starts on the top entry: the first chat.
        let mut fresh = App::new();
        fresh.set_chats(app.chats.clone());
        fresh.set_tasks(app.tasks.clone());
        assert_eq!(selected(&fresh), Some(Pick::Chat("c-1".into())));
    }

    #[test]
    fn enter_types_into_a_chat_resuming_it_first() {
        use tam_proto::AgentState::Working;
        let config = Config::default();
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let enter = key(KeyCode::Enter, KeyModifiers::NONE);
        let leave = key(KeyCode::Char('5'), KeyModifiers::CONTROL);
        let mut app = chat_app();

        // Its agent runs: the pane takes the keyboard.
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::None
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "c-1"));
        app.check_typing();
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        handle_key_event(leave, &mut app, &config);

        // None runs: started, the pane taking the keyboard at once, kept
        // while its agent is on its way.
        app.select_next();
        match handle_key_event(enter, &mut app, &config) {
            Action::Resume { id, label, attach } => {
                assert_eq!((id.as_str(), label.as_str()), ("c-2", "Idle chat"));
                assert!(!attach);
            }
            _ => panic!("not resumed"),
        }
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "c-2"));
        assert_eq!(app.starting.as_deref(), Some("c-2"));
        app.check_typing();
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        // It shows up: typing goes on.
        apply_event(
            &mut app,
            tam_proto::Event::AgentSpawned {
                id: "c-2".into(),
                info: agent_info("c-2", Working),
            },
        );
        assert_eq!(app.starting, None);
        app.check_typing();
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "c-2"));
        // It exits: back to the list.
        apply_event(
            &mut app,
            tam_proto::Event::AgentExited {
                id: "c-2".into(),
                exit_code: 0,
            },
        );
        app.check_typing();
        assert!(matches!(app.mode, Mode::Normal));

        // Not starting, or starting for a chat the pane no longer shows:
        // the keyboard goes back.
        app.dropping_keys_until = None;
        app.mode = Mode::Terminal {
            agent: "c-2".into(),
        };
        app.check_typing();
        assert!(matches!(app.mode, Mode::Normal));
        app.mode = Mode::Terminal {
            agent: "c-2".into(),
        };
        app.starting = Some("c-2".into());
        app.select_next();
        app.sync_focus();
        app.check_typing();
        assert!(matches!(app.mode, Mode::Normal));
        app.select_prev();
        app.starting = None;
        app.dropping_keys_until = None;

        // `f` and shift-enter start it too, then attach; on a running one
        // they attach.
        for key in [press('f'), key(KeyCode::Enter, KeyModifiers::SHIFT)] {
            assert!(matches!(
                handle_key_event(key, &mut app, &config),
                Action::Resume { id, attach: true, .. } if id == "c-2"
            ));
        }
        app.select_prev();
        assert!(matches!(
            handle_key_event(press('f'), &mut app, &config),
            Action::Attach { id, .. } if id == "c-1"
        ));
        app.select_next();
    }

    #[test]
    fn d_closes_a_chat_once_confirmed_p_keeps_it_and_n_names_it() {
        let config = Config::default();
        let mut app = chat_app();
        app.select_next();

        handle_key_event(press('d'), &mut app, &config);
        assert!(matches!(
            &app.mode,
            Mode::ConfirmCloseChat { id, label } if id == "c-2" && label == "Idle chat"
        ));
        assert!(matches!(
            handle_key_event(press('t'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        for confirm in [
            press('y'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ] {
            handle_key_event(press('d'), &mut app, &config);
            assert!(matches!(
                handle_key_event(confirm, &mut app, &config),
                Action::CloseChat { id, .. } if id == "c-2"
            ));
            assert!(matches!(app.mode, Mode::Normal));
        }

        // Keep, then stop keeping.
        assert!(matches!(
            handle_key_event(press('p'), &mut app, &config),
            Action::KeepChat { id, keep: true, .. } if id == "c-2"
        ));
        let mut kept = chat_info("c-2", "Idle chat");
        kept.keep = true;
        app.upsert_chat(kept);
        assert!(matches!(
            handle_key_event(press('p'), &mut app, &config),
            Action::KeepChat { keep: false, .. }
        ));

        // Name it; empty, its session's title again.
        handle_key_event(press('N'), &mut app, &config);
        let Mode::RenameChat { name, title, .. } = &app.mode else {
            panic!("no rename");
        };
        assert!(name.is_empty());
        assert_eq!(title.as_deref(), Some("Idle chat"));
        for c in "  deploy ".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::RenameChat { id, name: Some(name), .. } if id == "c-2" && name == "deploy"
        ));
        let mut named = chat_info("c-2", "Idle chat");
        named.name = Some("deploy".into());
        app.upsert_chat(named);
        handle_key_event(press('N'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::RenameChat { name, .. } if name.value() == "deploy"));
        let erase = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        handle_key_event(erase, &mut app, &config);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::RenameChat { name: None, .. }
        ));
        handle_key_event(press('N'), &mut app, &config);
        handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut app,
            &config,
        );
        assert!(matches!(app.mode, Mode::Normal));
        // A paste goes into the name.
        handle_key_event(press('N'), &mut app, &config);
        paste_into_prompt("-v2\n", &mut app, &config);
        assert!(matches!(&app.mode, Mode::RenameChat { name, .. } if name.value() == "deploy-v2"));
        app.mode = Mode::Normal;

        // On a task: `p` and `N` do nothing, `d` drops.
        app.select_next();
        assert!(matches!(
            handle_key_event(press('p'), &mut app, &config),
            Action::None
        ));
        handle_key_event(press('N'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        handle_key_event(press('d'), &mut app, &config);
        assert!(matches!(app.mode, Mode::ConfirmDropTask { .. }));
    }

    #[test]
    fn custom_commands_on_a_chat_and_the_keys_they_took() {
        let mut app = chat_app();
        let command = |key: &str| CustomCommand {
            name: format!("cmd {key}"),
            key: key.into(),
            command: "true".into(),
        };
        let config = Config {
            commands: vec![command("o"), command("p")],
            ..Config::default()
        };
        app.commands = config.commands.clone();
        let run = |app: &mut App, c| match handle_key_event(press(c), app, &config) {
            Action::CustomCommand {
                name,
                task,
                id,
                dir,
                ..
            } => (name, task, id, dir),
            _ => panic!("no command"),
        };
        // `{task}` is the chat's label, `{id}` its id, `{dir}` its main
        // checkout.
        assert_eq!(
            run(&mut app, 'o'),
            (
                "cmd o".into(),
                "Running chat".into(),
                "c-1".into(),
                PathBuf::from("/src/api")
            )
        );
        // `p` is the custom command's, also on a chat.
        assert_eq!(run(&mut app, 'p').0, "cmd p");
        // On a task: its name, the member's id and worktree.
        select(&mut app, Pick::Task("feat".into()));
        assert_eq!(
            run(&mut app, 'o'),
            (
                "cmd o".into(),
                "feat".into(),
                "m-1".into(),
                PathBuf::from("/w/app--feat")
            )
        );
    }

    #[test]
    fn a_chat_s_request_is_answered_and_its_events_followed() {
        use tam_proto::AgentState::{Blocked, Question, Ready};
        let config = Config::default();
        let mut app = chat_app();
        let mut info = agent_info("c-1", Blocked);
        info.detail.ask = Some(bash_ask("ask-9"));
        apply_event(
            &mut app,
            tam_proto::Event::AgentUpdated {
                id: "c-1".into(),
                info,
            },
        );
        open_answer(&mut app);
        assert!(matches!(&app.mode, Mode::Answer(d) if d.agent == "c-1"));
        assert!(!app.answer_stale());
        draw(&mut app, 100, 30);
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::Answer { agent, ask, label, .. }
                if agent == "c-1" && ask == "ask-9" && label == "Running chat"
        ));
        assert!(matches!(
            handle_key_event(press('x'), &mut app, &config),
            Action::StopAgent { id, .. } if id == "c-1"
        ));

        // The header's count and the spinner take chats.
        assert_eq!(app.needs_attention_count(), 1);
        apply_event(
            &mut app,
            tam_proto::Event::StateChange {
                id: "c-1".into(),
                old: Blocked,
                new: Ready,
            },
        );
        apply_event(
            &mut app,
            tam_proto::Event::ContextUpdate {
                id: "c-1".into(),
                context_percent: 42,
            },
        );
        let agent = app.chats[0].agent.as_ref().unwrap();
        assert_eq!((agent.state, agent.context_percent), (Ready, Some(42)));

        // Attention first, the selection follows its chat as it moves.
        select(&mut app, Pick::Chat("c-2".into()));
        app.toggle_order();
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        apply_event(
            &mut app,
            tam_proto::Event::AgentSpawned {
                id: "c-2".into(),
                info: agent_info("c-2", Question),
            },
        );
        assert_eq!(app.selected, 0, "the most urgent: {:?}", app.pick());
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        app.toggle_order();

        // Made, renamed (its agent kept), closed.
        let mut made = chat_info("c-3", "Made elsewhere");
        apply_event(
            &mut app,
            tam_proto::Event::ChatCreated { chat: made.clone() },
        );
        let ids: Vec<&str> = app.chats.iter().map(|c| c.info.id.as_str()).collect();
        assert_eq!(ids, ["c-1", "c-2", "c-3"], "creation order");
        let mut renamed = chat_info("c-1", "Running chat");
        renamed.name = Some("release".into());
        apply_event(&mut app, tam_proto::Event::ChatUpdated { chat: renamed });
        assert_eq!(app.chats[0].info.label(), "release");
        assert!(app.chats[0].agent.is_some());
        made.keep = true;
        apply_event(&mut app, tam_proto::Event::ChatUpdated { chat: made });
        assert!(app.chats[2].info.keep);
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        apply_event(&mut app, tam_proto::Event::ChatClosed { id: "c-2".into() });
        assert_eq!(app.chats.len(), 2);
        assert_eq!(selected(&app), Some(Pick::Chat("c-3".into())));
    }

    #[test]
    fn the_pane_keeps_a_chat_s_runs_and_messages() {
        let mut app = chat_app();
        assert!(app.detail_stale());
        app.detail = Some(TaskDetail::of(Pick::Chat("c-1".into())));
        assert!(!app.detail_stale());
        let message = |id: &str, to: &str| tam_proto::MessageInfo {
            id: id.into(),
            from: Some("m-1".into()),
            from_label: "feat/app".into(),
            to: to.into(),
            to_label: to.into(),
            text: "hello".into(),
            hop: 0,
            reply_to: None,
            sent_at: task::now(),
            delivered_at: None,
            report: None,
        };
        app.note_message(message("msg-1", "c-1"));
        app.note_message(message("msg-2", "c-2"));
        let ids: Vec<&str> = app
            .detail
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["msg-1"]);
        // A run started or ended: fetched again.
        app.upsert_chat(chat_info("c-1", "Running chat"));
        assert!(app.detail_stale());
        app.select_next();
        app.detail = Some(TaskDetail::of(Pick::Chat("c-1".into())));
        assert!(app.detail_stale(), "another chat shown");
    }

    #[test]
    fn another_leave_key_gives_the_keyboard_back_and_is_esc_elsewhere() {
        use tam_proto::AgentState::{Blocked, Working};
        let config = Config::default();
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        app.leave = LeaveKey::parse("ctrl-x").unwrap();

        // Typing: ctrl-] is the agent's (nvim's jump to tag), ctrl-x leaves.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key_event(enter, &mut app, &config);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-2"));
        assert!(matches!(
            handle_key_event(ctrl(']'), &mut app, &config),
            Action::Keys(bytes) if bytes == [0x1d]
        ));
        assert!(matches!(
            handle_key_event(ctrl('x'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // Pressed again in the list, to be sure: no stop (`x`'s).
        assert!(matches!(
            handle_key_event(ctrl('x'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // Scrolling: back to the list, on the live screen.
        handle_key_event(press('v'), &mut app, &config);
        app.peek.from = Some(4);
        handle_key_event(ctrl('x'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.peek.from, None);
        // Set to a page key, it leaves; the other one still pages.
        app.leave = LeaveKey::parse("ctrl-f").unwrap();
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(
            handle_key_event(ctrl('b'), &mut app, &config),
            Action::ScrollPeek(Scroll::PageUp)
        ));
        assert!(matches!(
            handle_key_event(ctrl('f'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        app.leave = LeaveKey::parse("ctrl-x").unwrap();

        // In a dialog it is esc, never what its letter does there.
        app.leave = LeaveKey::parse("ctrl-y").unwrap();
        handle_key_event(press('d'), &mut app, &config);
        assert!(matches!(app.mode, Mode::ConfirmDropTask { .. }));
        assert!(matches!(
            handle_key_event(ctrl('y'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        set_ask(&mut app, "m-2", Some(bash_ask("ask-1")));
        open_answer(&mut app);
        draw(&mut app, 100, 30);
        assert!(matches!(app.mode, Mode::Answer(_)));
        assert!(matches!(
            handle_key_event(ctrl('y'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // In a prompt: no editing key, it closes it.
        app.leave = LeaveKey::parse("ctrl-w").unwrap();
        handle_key_event(press('/'), &mut app, &config);
        handle_key_event(ctrl('w'), &mut app, &config);
        assert!(!app.filter_active);
    }

    /// The answer dialog (no key opens it: `open_answer` is kept for
    /// another way in).
    #[test]
    fn the_answer_dialog_answers_the_request_it_opened_on_and_nothing_else() {
        use tam_proto::AgentState::{Blocked, Working};
        let mut app = two_member_app(&[("m-1", Working), ("m-2", Blocked)]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        let config = Config::default();

        // Blocked on what the dashboard cannot answer (its hook is gone).
        open_answer(&mut app);
        assert!(matches!(app.mode, Mode::Normal));
        let status = app.status_message().unwrap().to_string();
        assert!(status.contains("enter attaches"), "{status}");

        // The other member asks: the dialog is about that one.
        set_ask(&mut app, "m-2", Some(bash_ask("ask-1")));
        open_answer(&mut app);
        let Mode::Answer(dialog) = &app.mode else {
            panic!("no answer dialog");
        };
        assert_eq!(
            (dialog.agent.as_str(), dialog.ask.id.as_str()),
            ("m-2", "ask-1")
        );
        // Typed before the request was drawn: nothing.
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::None
        ));
        draw(&mut app, 100, 30);
        // Another member comes to need the user more: the dialog keeps to
        // its own.
        app.update_state("m-1", Blocked);
        app.sync_focus();
        match handle_key_event(press('y'), &mut app, &config) {
            Action::Answer {
                agent,
                ask,
                answer,
                label,
                what,
            } => {
                assert_eq!((agent.as_str(), ask.as_str()), ("m-2", "ask-1"));
                assert_eq!(answer, tam_proto::AskAnswer::Allow);
                assert_eq!(
                    (label.as_str(), what.as_str()),
                    ("feat/web", "Bash allowed once")
                );
            }
            _ => panic!("no answer sent"),
        }
        assert!(matches!(app.mode, Mode::Normal));

        // The request changes while the dialog is open: any key closes it,
        // nothing sent.
        app.update_state("m-1", Working);
        app.sync_focus();
        open_answer(&mut app);
        draw(&mut app, 100, 30);
        set_ask(&mut app, "m-2", Some(bash_ask("ask-2")));
        assert!(app.answer_stale());
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // Answered in the terminal: the same.
        open_answer(&mut app);
        draw(&mut app, 100, 30);
        set_ask(&mut app, "m-2", None);
        assert!(app.answer_stale());
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::None
        ));

        // Not waiting: nothing to answer.
        app.update_state("m-2", Working);
        open_answer(&mut app);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn state_changes_note_when_they_happened() {
        let mut app = two_member_app(&[("m-1", tam_proto::AgentState::Working)]);
        let since = |app: &App| {
            app.find_member("m-1")
                .unwrap()
                .1
                .agent_info
                .as_ref()
                .unwrap()
                .state_since
        };
        assert_eq!(since(&app), None);
        app.update_state("m-1", tam_proto::AgentState::Blocked);
        let now = task::now();
        assert!(since(&app).is_some_and(|s| s + 1 >= now));
        // Already the daemon's (from a hook's AgentUpdated): kept.
        let agent = app.tasks.iter_mut().find_map(|t| t.member_mut("m-1"));
        agent.unwrap().agent_info.as_mut().unwrap().state_since = Some(5);
        app.update_state("m-1", tam_proto::AgentState::Blocked);
        assert_eq!(since(&app), Some(5));
    }

    #[test]
    fn the_pane_keeps_the_shown_task_runs_and_messages() {
        let mut app = two_member_app(&[]);
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        assert!(app.detail_stale());
        app.detail = Some(TaskDetail::of(Pick::Task("feat".into())));
        assert!(!app.detail_stale());

        let message = |id: &str, from: Option<&str>, to: &str| tam_proto::MessageInfo {
            id: id.into(),
            from: from.map(str::to_string),
            from_label: "user".into(),
            to: to.into(),
            to_label: to.into(),
            text: "hi".into(),
            hop: 0,
            reply_to: None,
            sent_at: 1,
            delivered_at: None,
            report: None,
        };
        app.note_message(message("msg-1", None, "m-2"));
        app.note_message(message("msg-2", Some("m-3"), "m-3"));
        app.note_message(message("msg-3", Some("m-1"), "m-3"));
        let mut delivered = message("msg-1", None, "m-2");
        delivered.delivered_at = Some(2);
        app.note_message(delivered);
        let detail = app.detail.as_ref().unwrap();
        let ids: Vec<&str> = detail.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["msg-1", "msg-3"], "only the task's members'");
        assert_eq!(detail.messages[0].delivered_at, Some(2));

        // A report, taken back, then one that gets there.
        let report = tam_proto::MessageInfo {
            report: Some(tam_proto::ReportKind::Question),
            from_label: "feat/app".into(),
            ..message("msg-4", Some("m-1"), "c-1")
        };
        let sent = tam_proto::Event::MessageSent {
            message: report.clone(),
        };
        apply_event(&mut app, sent);
        assert_eq!(app.detail.as_ref().unwrap().messages.len(), 3);
        let withdrawn = tam_proto::Event::MessageWithdrawn {
            id: "msg-4".into(),
            to: "c-1".into(),
        };
        apply_event(&mut app, withdrawn);
        assert_eq!(app.detail.as_ref().unwrap().messages.len(), 2);
        apply_event(
            &mut app,
            tam_proto::Event::MessageDelivered { message: report },
        );
        let told = "Told c-1 how feat/app goes (msg-4)";
        assert_eq!(app.status_message(), Some(told));

        // A run started or ended: fetched again. Another task: too.
        let info = tam_proto::TaskInfo {
            name: "feat".into(),
            members: app.tasks[app.selected]
                .members
                .iter()
                .map(|m| m.info.clone())
                .collect(),
            created_at: 0,
            run_count: 1,
            last_activity: Some(task::now()),
            snooze: None,
            project: None,
        };
        app.update_task_info(info);
        assert!(app.detail_stale());
        app.detail.as_mut().unwrap().stale = false;
        app.selected = 1 - app.selected;
        assert!(app.detail_stale());
    }

    #[test]
    fn c_picks_a_repository_then_what_the_chat_starts_from() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = tam_worktree::git::command()
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        let (api, web) = (tmp.path().join("api"), tmp.path().join("web"));
        for repo in [&api, &web] {
            std::fs::create_dir_all(repo).unwrap();
            git(repo, &["init", "-q", "-b", "main"]);
            git(
                repo,
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "i",
                ],
            );
        }
        let web_wt = tmp.path().join("web--x");
        git(
            &web,
            &["worktree", "add", "-q", "-b", "x", web_wt.to_str().unwrap()],
        );
        let config = Config::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = chat_app();

        assert!(matches!(
            handle_key_event(press('c'), &mut app, &config),
            Action::PickRepo(Purpose::Chat)
        ));
        start_pick_repo(&mut app, Purpose::Chat);
        let Mode::PickRepo(picker, Purpose::Chat) = &mut app.mode else {
            panic!("not picking");
        };
        assert_eq!(picker.title, "New chat · pick a repository");
        let item = |display: &str, id: &std::path::Path| PickerItem {
            display: display.into(),
            id: id.to_str().unwrap().into(),
        };
        picker.set_items(vec![
            PickerItem {
                display: "enter path...".into(),
                id: "__enter_path__".into(),
            },
            item("api", &api),
            item("web", &web),
            item("x @web", &web_wt),
        ]);
        // One repository: tab picks nothing; a worktree stands for its
        // repository's main checkout.
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        handle_key_event(key(KeyCode::Tab), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert!(picker.marked.is_empty());
        assert_eq!(picker.selected, 1, "tab did not move");
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        let web_root = std::fs::canonicalize(&web).unwrap();
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::ChatHistory { dir } if dir == web_root
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // Or a path typed (the picker's second item).
        start_pick_repo(&mut app, Purpose::Chat);
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        handle_key_event(key(KeyCode::Enter), &mut app, &config);
        assert!(matches!(app.mode, Mode::SpawnEnterPath(_, Purpose::Chat)));
        paste_into_prompt(api.to_str().unwrap(), &mut app, &config);
        let api_root = std::fs::canonicalize(&api).unwrap();
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::ChatHistory { dir } if dir == api_root
        ));

        // The daemon's history of the repository (newest first, those a
        // chat holds already left out): a new chat first, then each.
        let session =
            |id: &str, title: Option<&str>, prompt: &str, ago: u64| tam_proto::SessionInfo {
                id: id.into(),
                title: title.map(str::to_string),
                last_prompt: Some(prompt.into()),
                modified_at: task::now() - ago,
            };
        let open = |app: &mut App| {
            app.mode = Mode::PickSession(SessionPicker::new(
                web_root.clone(),
                vec![
                    session("s-1", Some("Release deployment"), "deploy 26.8.4", 7200),
                    session("s-2", None, "why is build 1234 slow", 9 * 86400),
                ],
            ));
        };
        open(&mut app);
        let Mode::PickSession(sessions) = &app.mode else {
            panic!("no sessions");
        };
        let ids: Vec<&str> = sessions
            .picker
            .filtered_items()
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(ids, [NEW_SESSION, "s-1", "s-2"]);
        assert_eq!(sessions.picker.title, "New chat in web");
        // Enter on the first: a new session.
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::CreateChat { dir, session: None } if dir == web_root
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // Down to one: that session; tab picks nothing.
        open(&mut app);
        handle_key_event(key(KeyCode::Tab), &mut app, &config);
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::CreateChat { session: Some(s), .. } if s == "s-2"
        ));
        // The filter matches titles and prompts: what it leaves is what
        // enter takes, never a new chat it does not match.
        open(&mut app);
        for c in "deploy".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::CreateChat { session: Some(s), .. } if s == "s-1"
        ));
        open(&mut app);
        paste_into_prompt("1234", &mut app, &config);
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::CreateChat { session: Some(s), .. } if s == "s-2"
        ));
        open(&mut app);
        for c in "new".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::CreateChat { session: None, .. }
        ));
        // Nothing matches: enter does nothing; esc closes.
        open(&mut app);
        for c in "zzz".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::None
        ));
        handle_key_event(key(KeyCode::Esc), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));

        // A custom command on `c` keeps it.
        app.commands = vec![CustomCommand {
            name: "code".into(),
            key: "c".into(),
            command: "true".into(),
        }];
        assert!(matches!(
            handle_key_event(press('c'), &mut app, &config),
            Action::CustomCommand { name, .. } if name == "code"
        ));
    }

    fn snoozed(until: Option<u64>) -> Option<Box<tam_proto::Snooze>> {
        Some(Box::new(tam_proto::Snooze { at: 0, until }))
    }

    /// The daemon's view of task `name`, snoozed or awake.
    fn task_updated(
        app: &App,
        name: &str,
        snooze: Option<Box<tam_proto::Snooze>>,
    ) -> tam_proto::TaskInfo {
        let task = app.tasks.iter().find(|t| t.name == name).unwrap();
        tam_proto::TaskInfo {
            name: name.into(),
            members: task.members.iter().map(|m| m.info.clone()).collect(),
            created_at: 0,
            run_count: task.run_count,
            last_activity: task.last_activity,
            snooze,
            project: None,
        }
    }

    #[test]
    fn z_asks_until_when_then_snoozes() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let config = Config::default();
        let mut app = shell_app();
        // A task, by its name.
        select(&mut app, Pick::Task("feat".into()));
        handle_key_event(press('z'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Snooze(d) if d.target == "feat" && d.label == "feat"));
        // Typed and pasted into it: never the list's keys.
        for c in "2d".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        paste_into_prompt(" 14:00\n", &mut app, &config);
        assert!(matches!(&app.mode, Mode::Snooze(d) if d.when.value() == "2d 14:00"));
        let expected = when::parse("2d 14:00", Clock::system()).unwrap();
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::Snooze { target, until, .. } if target == "feat" && until == expected
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // A chat, by its id. The leave key cancels, as esc.
        select(&mut app, Pick::Chat("c-1".into()));
        handle_key_event(press('z'), &mut app, &config);
        let leave = KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL);
        assert!(matches!(
            handle_key_event(leave, &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        handle_key_event(press('z'), &mut app, &config);
        for c in "no end".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::Snooze { target, label, until: None }
                if target == "c-1" && label == "Running chat"
        ));

        // The mouse picks a time.
        handle_key_event(press('z'), &mut app, &config);
        draw(&mut app, 100, 30);
        let (area, _) = app.hits.picker.unwrap();
        let click = MouseEventKind::Down(MouseButton::Left);
        handle_mouse(mouse(click, area.x, area.bottom() - 1), &mut app);
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::Snooze { until: None, .. }
        ));

        // Not a shell (its task may be), nor ctrl-z.
        select(&mut app, shell_pick("sh-a1"));
        handle_key_event(press('z'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        select(&mut app, Pick::Task("feat".into()));
        let ctrl_z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
        handle_key_event(ctrl_z, &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));

        // A custom command on `z` keeps it.
        app.commands = vec![CustomCommand {
            name: "zoom".into(),
            key: "z".into(),
            command: "true".into(),
        }];
        assert!(matches!(
            handle_key_event(press('z'), &mut app, &config),
            Action::CustomCommand { name, .. } if name == "zoom"
        ));
    }

    /// The pane shows the screen of agent `id`.
    fn shows(app: &mut App, id: &str) {
        app.peek.agent = Some(id.into());
        app.peek.set_screen(&nvim_screen());
    }

    #[test]
    fn a_result_is_seen_once_the_pane_showed_it_for_a_while() {
        use tam_proto::AgentState::{Ready, Working};
        let config = Config::default();
        let start = std::time::Instant::now();
        let mut app = chat_app();
        let shown = move |app: &mut App, ms| app.result_shown(start + Duration::from_millis(ms));
        assert_eq!(selected(&app), Some(Pick::Chat("c-1".into())));
        assert_eq!(app.needs_attention_count(), 1);

        // Nothing counts before its screen is there.
        assert_eq!(shown(&mut app, 0), None);
        assert_eq!(shown(&mut app, 4_000), None);
        shows(&mut app, "c-1");
        assert_eq!(shown(&mut app, 5_000), None);
        assert_eq!(shown(&mut app, 7_900), None);
        // What starts the time again: another window took the focus, a dialog
        // is open, the filter is typed in, the pane showed something else, the
        // agent worked meanwhile.
        app.focus_changed(false);
        assert_eq!(shown(&mut app, 9_000), None);
        app.focus_changed(true);
        assert_eq!(shown(&mut app, 10_000), None);
        handle_key_event(press('?'), &mut app, &config);
        assert_eq!(shown(&mut app, 13_000), None);
        handle_key_event(press('?'), &mut app, &config);
        assert_eq!(shown(&mut app, 14_000), None);
        app.filter_active = true;
        assert_eq!(shown(&mut app, 17_000), None);
        app.filter_active = false;
        assert_eq!(shown(&mut app, 18_000), None);
        shows(&mut app, "m-1");
        assert_eq!(shown(&mut app, 21_000), None);
        shows(&mut app, "c-1");
        assert_eq!(shown(&mut app, 22_000), None);
        app.update_state("c-1", Working);
        assert_eq!(shown(&mut app, 25_000), None);
        app.update_state("c-1", Ready);
        assert_eq!(shown(&mut app, 26_000), None);

        // Told once.
        assert_eq!(shown(&mut app, 28_900), None);
        assert_eq!(shown(&mut app, 29_000).as_deref(), Some("c-1"));
        assert_eq!(app.needs_attention_count(), 0);
        assert_eq!(shown(&mut app, 40_000), None);
        // How its next turn ends is new.
        app.update_state("c-1", Working);
        app.update_state("c-1", Ready);
        assert_eq!(app.needs_attention_count(), 1);
    }

    #[test]
    fn a_result_seen_keeps_its_place_until_the_selection_leaves_it() {
        use tam_proto::AgentState::{Ready, Working};
        let picks = |app: &App| -> Vec<Pick> {
            let entries = app.visible_entries();
            entries.iter().map(|e| e.pick()).collect()
        };
        let task = |name: &str| Pick::Task(name.into());
        let chat = |id: &str| Pick::Chat(id.into());
        // The daemon says that the user saw the result of `id`.
        let seen = |app: &mut App, id: &str| {
            let mut agent = agent_info(id, Ready);
            agent.detail.seen = true;
            app.update_agent(agent);
            app.sync_focus();
        };

        // Attention first: feat (with its shells) and c-1 are ready.
        let mut app = shell_app();
        app.update_state("m-1", Ready);
        app.update_agent(agent_info("m-3", Working));
        app.toggle_order();
        let feat = [
            task("feat"),
            shell_pick("sh-a1"),
            shell_pick("sh-a2"),
            shell_pick("sh-w1"),
        ];
        let rest = [task("other"), chat("c-2"), shell_pick("sh-c1")];
        let before = [&feat[..], &[chat("c-1")], &rest].concat();
        assert_eq!(picks(&app), before);
        select(&mut app, task("feat"));
        seen(&mut app, "m-1");
        assert_eq!(picks(&app), before);
        // Its shells are part of it.
        for _ in 0..3 {
            app.select_next();
            app.sync_focus();
            assert_eq!(picks(&app), before);
        }
        assert_eq!(selected(&app), Some(shell_pick("sh-w1")));
        // The entry after them is not: feat then goes below what works.
        app.select_next();
        app.sync_focus();
        assert_eq!(selected(&app), Some(chat("c-1")));
        let after = [&[chat("c-1"), task("other")], &feat[..], &rest[1..]].concat();
        assert_eq!(picks(&app), after);
        // Back on it, it does not move.
        select(&mut app, task("feat"));
        assert_eq!(picks(&app), after);

        // Grouped, the same within a repository.
        let member = app.tasks.iter().find(|t| t.name == "other").unwrap();
        let member = member.members[0].info.clone();
        let of = |name: &str, id: &str| {
            let info = tam_proto::TaskInfo {
                name: name.into(),
                members: vec![tam_proto::MemberInfo {
                    id: id.into(),
                    ..member.clone()
                }],
                created_at: 0,
                run_count: 0,
                last_activity: Some(crate::task::now()),
                snooze: None,
                project: None,
            };
            Task::from_info(info, &[agent_info(id, Ready)])
        };
        let mut app = App::new();
        app.set_tasks(vec![of("one", "m-1"), of("two", "m-2")]);
        app.sync_focus();
        seen(&mut app, "m-1");
        assert_eq!(picks(&app), [task("one"), task("two")]);
        app.select_next();
        app.sync_focus();
        assert_eq!(picks(&app), [task("two"), task("one")]);
        assert_eq!(selected(&app), Some(task("two")));
    }

    #[test]
    fn a_snoozed_entry_leaves_the_list_and_comes_back() {
        use tam_proto::AgentState::Ready;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let config = Config::default();
        let mut app = shell_app();
        app.update_state("m-1", Ready);
        // c-1 and feat are ready; feat's three shells follow it.
        assert_eq!(app.needs_attention_count(), 2);
        select(&mut app, Pick::Task("feat".into()));
        let info = task_updated(&app, "feat", snoozed(None));
        app.take_snoozed(Listed::Task(info));
        // It leaves with its shells, the selection on what comes next.
        assert_eq!(selected(&app), Some(Pick::Task("other".into())));
        assert_eq!(app.needs_attention_count(), 1);
        let picks = |app: &App| -> Vec<Pick> {
            let entries = app.visible_entries();
            entries.iter().map(|e| e.pick()).collect()
        };
        let folded = [
            Pick::Chat("c-1".into()),
            Pick::Chat("c-2".into()),
            shell_pick("sh-c1"),
            Pick::Task("other".into()),
            Pick::Snoozed,
        ];
        assert_eq!(picks(&app), folded);

        // On the head of the snoozed ones, the keys for a task or an agent do
        // nothing.
        select(&mut app, Pick::Snoozed);
        assert!(app.focused().is_none());
        for c in ['x', 'd', 'v', 'f', 'p', 'N', 'z'] {
            let action = handle_key_event(press(c), &mut app, &config);
            assert!(matches!(action, Action::None), "{c}");
            assert!(matches!(app.mode, Mode::Normal), "{c}");
        }
        // Enter, `l` and `h` unfold and fold it, the selection staying.
        let entries = |app: &App| app.visible_entries().len();
        for (code, open) in [
            (KeyCode::Enter, true),
            (KeyCode::Enter, false),
            (KeyCode::Char('l'), true),
            (KeyCode::Right, true),
            (KeyCode::Char('h'), false),
        ] {
            handle_key_event(key(code), &mut app, &config);
            assert_eq!(app.snoozed_open, open, "{code:?}");
            assert_eq!(selected(&app), Some(Pick::Snoozed));
            assert_eq!(entries(&app), if open { 9 } else { 5 });
        }
        // A click does too.
        draw(&mut app, 100, 40);
        let list = app.hits.list;
        let row = |app: &App, entry: usize| {
            let rows = &app.hits.rows;
            let row = rows
                .iter()
                .position(|r| matches!(r, Some((i, _)) if *i == entry));
            row.unwrap() as u16
        };
        let click = MouseEventKind::Down(MouseButton::Left);
        let head = list.y + row(&app, 4);
        handle_mouse(mouse(click, list.x + 3, head), &mut app);
        assert!(app.snoozed_open);
        // On a row below it, the entry of that row.
        draw(&mut app, 100, 40);
        let below = app.hits.list.y + row(&app, 5);
        handle_mouse(mouse(click, list.x + 3, below), &mut app);
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert!(app.snoozed_open);

        // Its agent is there to type into; `z` wakes it.
        handle_key_event(key(KeyCode::Enter), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "m-1"));
        app.mode = Mode::Normal;
        assert!(matches!(
            handle_key_event(press('z'), &mut app, &config),
            Action::Wake { target, .. } if target == "feat"
        ));
        // Awake (a prompt typed, say): still selected and typed into.
        app.mode = Mode::Terminal {
            agent: "m-1".into(),
        };
        let task = task_updated(&app, "feat", None);
        apply_event(&mut app, tam_proto::Event::TaskUpdated { task });
        app.check_typing();
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        assert!(!picks(&app).contains(&Pick::Snoozed));
        assert_eq!(app.needs_attention_count(), 2);
    }

    #[test]
    fn a_chat_snoozed_elsewhere_or_with_the_section_open() {
        let mut app = shell_app();
        app.snoozed_open = true;
        select(&mut app, Pick::Chat("c-1".into()));
        let mut chat = app.chats[0].info.clone();
        chat.snooze = snoozed(Some(task::now() + 86400));
        // From here: the next one, though it is still in sight.
        app.take_snoozed(Listed::Chat(Box::new(chat.clone())));
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        let last = app.visible_entries().last().unwrap().pick();
        assert_eq!(last, Pick::Chat("c-1".into()));
        // Woken, back to its place: chats are in creation order.
        chat.snooze = None;
        select(&mut app, Pick::Chat("c-1".into()));
        app.update_listed(Listed::Chat(Box::new(chat.clone())));
        assert_eq!((app.selected, selected(&app)), (0, Some(last)));
        // By another client, folded: the entry now in its place.
        app.snoozed_open = false;
        chat.snooze = snoozed(None);
        apply_event(&mut app, tam_proto::Event::ChatUpdated { chat });
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
    }

    #[test]
    fn a_snoozed_task_folded_away_is_left_alone() {
        let mut app = shell_app();
        app.set_chats(vec![]);
        let feat = task_updated(&app, "feat", snoozed(None));
        app.update_listed(Listed::Task(feat));
        // Git is not asked about its worktrees.
        select(&mut app, Pick::Task("other".into()));
        let mut asked = Vec::new();
        while let Some((id, _)) = app.branch_due() {
            app.set_branch(id.clone(), Err("no".into()));
            asked.push(id);
        }
        assert_eq!(asked, ["m-3"]);
        app.snoozed_open = true;
        assert_eq!(app.branch_due().unwrap().0, "m-1");
        app.snoozed_open = false;

        // A shell opened in one is shown and typed into, its section open.
        app.filter = TextInput::from("oth");
        app.take_shell(shell("sh-a3", Some("m-1"), 3));
        assert!(app.snoozed_open && app.filter.is_empty());
        assert_eq!(selected(&app), Some(shell_pick("sh-a3")));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-a3"));
        // One no task has: nothing unfolds for it.
        app.mode = Mode::Normal;
        app.snoozed_open = false;
        app.reveal(&shell_pick("sh-none"));
        assert!(!app.snoozed_open);
    }

    // -- Shells -------------------------------------------------------------

    /// Shell `id`, number `number`, in the worktree of `member` (`m-1`:
    /// feat/app, `m-2`: feat/web), else on the main checkout of api.
    fn shell(id: &str, member: Option<&str>, number: u32) -> ShellInfo {
        let (dir, repo) = match member {
            Some("m-1") => ("/w/app--feat", "app"),
            Some("m-2") => ("/w/web--feat", "web"),
            Some(other) => panic!("no member {other}"),
            None => ("/src/api", "api"),
        };
        ShellInfo {
            id: id.into(),
            member: member.map(str::to_string),
            dir: dir.into(),
            name: None,
            repo: Some(repo.into()),
            number,
            pid: 1,
            opened_at: task::now(),
            viewers: 0,
            command: None,
            cwd: None,
            last_output_at: 0,
            project: None,
        }
    }

    /// `chat_app` with shells: #1 and #2 in feat/app's worktree, #1 in
    /// feat/web's and #1 on api's main checkout (the chats'). The list:
    /// c-1, c-2, sh-c1, feat, sh-a1, sh-a2, sh-w1, other.
    fn shell_app() -> App {
        let mut app = chat_app();
        app.set_shells(vec![
            shell("sh-a1", Some("m-1"), 1),
            shell("sh-c1", None, 1),
            shell("sh-a2", Some("m-1"), 2),
            shell("sh-w1", Some("m-2"), 1),
        ]);
        app
    }

    #[test]
    fn an_attach_names_the_agent_started_before_the_list_has_it() {
        let mut app = shell_app();
        app.chats[1].info.provider = "pi".into();
        let configured = || "pi".to_string();
        // Listed: the agent's own.
        let listed = app.find_agent("m-1").unwrap().provider.clone();
        assert_eq!(attached_provider(&app, "m-1", configured), listed);
        // Not yet: a member's is the configured agent, a chat's its own.
        assert_eq!(attached_provider(&app, "m-2", configured), "pi");
        assert_eq!(attached_provider(&app, "c-2", || "claude".into()), "pi");
        // A shell has none.
        assert_eq!(attached_provider(&app, "sh-a1", configured), "");
    }

    fn shell_pick(id: &str) -> Pick {
        Pick::Shell(id.into())
    }

    #[test]
    fn shells_are_entries_of_the_list() {
        let config = Config::default();
        let mut app = shell_app();
        let order: Vec<Pick> = app.visible_entries().iter().map(|e| e.pick()).collect();
        assert_eq!(
            order,
            [
                Pick::Chat("c-1".into()),
                Pick::Chat("c-2".into()),
                shell_pick("sh-c1"),
                Pick::Task("feat".into()),
                shell_pick("sh-a1"),
                shell_pick("sh-a2"),
                shell_pick("sh-w1"),
                Pick::Task("other".into()),
            ]
        );
        // j/k go through them.
        select(&mut app, Pick::Chat("c-2".into()));
        for pick in [
            shell_pick("sh-c1"),
            Pick::Task("feat".into()),
            shell_pick("sh-a1"),
        ] {
            assert!(matches!(
                handle_key_event(press('j'), &mut app, &config),
                Action::SelectNext
            ));
            app.select_next();
            app.sync_focus();
            assert_eq!(selected(&app), Some(pick));
        }
        // A shell is what the pane shows; members keep ←/→ (nothing here).
        assert_eq!(app.peek_agent().as_deref(), Some("sh-a1"));
        assert!(app.focused_member().is_none());
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        handle_key_event(right, &mut app, &config);
        assert_eq!(selected(&app), Some(shell_pick("sh-a1")));
        assert_eq!(app.peek_agent().as_deref(), Some("sh-a1"));

        // The mouse: each row's entry, a member's row its task's.
        draw(&mut app, 80, 40);
        let member = |m: &str| Some(m.to_string());
        assert_eq!(
            app.hits.rows[..14],
            [
                None,            // chats
                Some((0, None)), // c-1
                Some((1, None)), // c-2
                None,            // shells
                Some((2, None)), // sh-c1
                None,            // app + web
                Some((3, None)), // feat
                Some((3, member("m-1"))),
                Some((4, None)), // sh-a1
                Some((5, None)), // sh-a2
                Some((3, member("m-2"))),
                Some((6, None)), // sh-w1
                None,            // lib
                Some((7, None)), // other
            ]
        );
        let list = app.hits.list;
        let click = |row: u16| mouse(MouseEventKind::Down(MouseButton::Left), 3, list.y + row);
        handle_mouse(click(11), &mut app);
        assert_eq!(selected(&app), Some(shell_pick("sh-w1")));
        handle_mouse(click(10), &mut app);
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert_eq!(app.focused().map(|f| f.id()), Some("m-2"));

        // Opened and closed elsewhere: the daemon's events.
        apply_event(
            &mut app,
            tam_proto::Event::ShellOpened {
                shell: shell("sh-w2", Some("m-2"), 2),
            },
        );
        let at = |app: &App, id: &str| {
            app.visible_entries()
                .iter()
                .position(|e| e.pick() == shell_pick(id))
        };
        assert_eq!(at(&app, "sh-w2"), Some(7));
        // Its reply and its event: one shell.
        apply_event(
            &mut app,
            tam_proto::Event::ShellOpened {
                shell: shell("sh-w2", Some("m-2"), 2),
            },
        );
        assert_eq!(app.shells.len(), 5);
        apply_event(
            &mut app,
            tam_proto::Event::ShellClosed { id: "sh-w2".into() },
        );
        assert_eq!(at(&app, "sh-w2"), None);
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
    }

    /// `s` then `enter`: the picker's first item, where the selection is,
    /// its name in the filter; `Some((filter, where it opens))`.
    fn s_enter(app: &mut App, config: &Config) -> Option<(String, ShellPlace)> {
        assert!(matches!(
            handle_key_event(press('s'), app, config),
            Action::PickRepo(Purpose::Shell)
        ));
        start_pick_repo(app, Purpose::Shell);
        let Mode::PickRepo(picker, Purpose::Shell) = &app.mode else {
            panic!("not picking");
        };
        let filter = picker.filter.value().to_string();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        match handle_key_event(enter, app, config) {
            Action::OpenShell { on } => Some((filter, on)),
            _ => None,
        }
    }

    #[test]
    fn s_enter_opens_a_shell_where_the_selection_is() {
        let config = Config::default();
        let mut app = shell_app();
        let member = |id: &str| ShellPlace::Member(id.into());
        // A chat: its main checkout.
        let api = ShellPlace::Checkout("/src/api".into());
        assert_eq!(s_enter(&mut app, &config), Some(("api".into(), api)));
        // A task: the focused member's worktree.
        select(&mut app, Pick::Task("feat".into()));
        assert_eq!(
            s_enter(&mut app, &config),
            Some(("feat/app".into(), member("m-1")))
        );
        app.cycle_member(1);
        assert_eq!(
            s_enter(&mut app, &config),
            Some(("feat/web".into(), member("m-2")))
        );
        // A shell: another one there.
        select(&mut app, shell_pick("sh-a2"));
        assert_eq!(
            s_enter(&mut app, &config),
            Some(("feat/app".into(), member("m-1")))
        );
        select(&mut app, shell_pick("sh-w1"));
        assert_eq!(
            s_enter(&mut app, &config),
            Some(("feat/web".into(), member("m-2")))
        );
        select(&mut app, shell_pick("sh-c1"));
        let dir = ShellPlace::Dir("/src/api".into());
        assert_eq!(s_enter(&mut app, &config), Some(("api".into(), dir)));
        // Nothing selected: no first item, nothing in the filter.
        let mut empty = App::new();
        handle_key_event(press('s'), &mut empty, &config);
        start_pick_repo(&mut empty, Purpose::Shell);
        let Mode::PickRepo(picker, _) = &empty.mode else {
            panic!("not picking");
        };
        assert!(picker.filter.is_empty() && !picker.prefilled);
        assert!(picker.items.iter().all(|i| i.id != HERE));
        // `!` is no longer the dashboard's.
        assert!(matches!(
            handle_key_event(press('!'), &mut app, &config),
            Action::None
        ));

        // The daemon's reply: listed, selected, typed into at once.
        select(&mut app, Pick::Task("other".into()));
        app.take_shell(shell("sh-w2", Some("m-2"), 2));
        assert_eq!(selected(&app), Some(shell_pick("sh-w2")));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-w2"));
        app.check_typing();
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-w2"));
        // A filter that would hide it is emptied.
        app.mode = Mode::Normal;
        app.filter = TextInput::from("other");
        app.filter_active = true;
        app.take_shell(shell("sh-c2", None, 2));
        assert!(app.filter.is_empty() && !app.filter_active);
        assert_eq!(selected(&app), Some(shell_pick("sh-c2")));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-c2"));
    }

    #[test]
    fn s_picks_a_repository_for_a_shell() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = tam_worktree::git::command()
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        let (api, web) = (tmp.path().join("api"), tmp.path().join("web"));
        for repo in [&api, &web] {
            std::fs::create_dir_all(repo).unwrap();
            git(repo, &["init", "-q", "-b", "main"]);
            git(
                repo,
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "i",
                ],
            );
        }
        let web_wt = tmp.path().join("web--x");
        git(
            &web,
            &["worktree", "add", "-q", "-b", "x", web_wt.to_str().unwrap()],
        );
        let config = Config::default();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = shell_app();

        // `s` no longer stops: on a task with a running agent too.
        select(&mut app, Pick::Task("feat".into()));
        assert!(matches!(
            handle_key_event(press('s'), &mut app, &config),
            Action::PickRepo(Purpose::Shell)
        ));
        start_pick_repo(&mut app, Purpose::Shell);
        let Mode::PickRepo(picker, Purpose::Shell) = &mut app.mode else {
            panic!("not picking");
        };
        assert_eq!(picker.title, "New shell · where");
        // Where the selection is first, its name in the filter, then home.
        let home = dirs::home_dir().unwrap();
        assert_eq!(picker.items[0].display, "feat/app (here)");
        assert_eq!(
            (
                picker.items[1].display.as_str(),
                picker.items[1].id.as_str()
            ),
            ("~ (home)", "__home__")
        );
        assert_eq!(
            (picker.filter.value(), picker.prefilled),
            ("feat/app", true)
        );
        let item = |display: &str, id: &std::path::Path| PickerItem {
            display: display.into(),
            id: id.to_str().unwrap().into(),
        };
        // The repositories found replace those of last time: the first item
        // stays highlighted, home stays.
        app.set_repos(vec![
            item("api", &api),
            item("x @web", &web_wt),
            item("feat @app", Path::new("/w/app--feat")),
        ]);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(
            picker
                .items
                .iter()
                .map(|i| i.display.as_str())
                .collect::<Vec<_>>()[..2],
            ["feat/app (here)", "~ (home)"]
        );
        assert_eq!(picker.selected_item().map(|i| i.id.as_str()), Some(HERE));
        assert_eq!(
            picker
                .filtered_items()
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            [HERE]
        );

        // Typing replaces the name put there: one key away from any other.
        handle_key_event(press('x'), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!((picker.filter.value(), picker.prefilled), ("x", false));
        // Then it is a filter like any: backspace takes a character.
        handle_key_event(press('w'), &mut app, &config);
        handle_key_event(key(KeyCode::Backspace), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(picker.filter.value(), "x");
        // One directory: tab picks nothing; a worktree is opened in, the
        // daemon puts the shell where it belongs.
        handle_key_event(key(KeyCode::Tab), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert!(picker.marked.is_empty());
        assert_eq!(
            picker.selected_item().map(|i| i.display.as_str()),
            Some("x @web")
        );
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::OpenShell { on: ShellPlace::Dir(dir) } if dir == web_wt
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // The first backspace takes the whole name away; home is a
        // directory like any.
        start_pick_repo(&mut app, Purpose::Shell);
        handle_key_event(key(KeyCode::Backspace), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!((picker.filter.value(), picker.prefilled), ("", false));
        assert_eq!(picker.selected_item().map(|i| i.id.as_str()), Some(HERE));
        handle_key_event(key(KeyCode::Down), &mut app, &config);
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::OpenShell { on: ShellPlace::Dir(dir) } if dir == home
        ));

        // A key that moves the cursor keeps the name, to edit it.
        start_pick_repo(&mut app, Purpose::Shell);
        handle_key_event(key(KeyCode::Left), &mut app, &config);
        handle_key_event(press('X'), &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(picker.filter.value(), "feat/apXp");
        // A paste replaces it too.
        start_pick_repo(&mut app, Purpose::Shell);
        paste_into_prompt("api", &mut app, &config);
        let Mode::PickRepo(picker, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(picker.filter.value(), "api");
        app.mode = Mode::Normal;

        // Or a path typed, `~` for home: any directory.
        start_pick_repo(&mut app, Purpose::Shell);
        handle_key_event(key(KeyCode::Backspace), &mut app, &config);
        for c in "enter path".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        handle_key_event(key(KeyCode::Enter), &mut app, &config);
        assert!(matches!(app.mode, Mode::SpawnEnterPath(_, Purpose::Shell)));
        paste_into_prompt(api.to_str().unwrap(), &mut app, &config);
        let api_root = std::fs::canonicalize(&api).unwrap();
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::OpenShell { on: ShellPlace::Dir(dir) } if dir == api_root
        ));
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~/src"), home.join("src"));
        // Typed, only a home that exists opens: not the Nix build
        // sandbox's `/homeless-shelter`.
        if home.is_dir() {
            app.mode = Mode::SpawnEnterPath(TextInput::from("~"), Purpose::Shell);
            assert!(matches!(
                handle_key_event(key(KeyCode::Enter), &mut app, &config),
                Action::OpenShell { on: ShellPlace::Dir(dir) } if dir == home.canonicalize().unwrap()
            ));
        }
        app.mode = Mode::SpawnEnterPath(TextInput::from("/nowhere/at/all"), Purpose::Shell);
        assert!(matches!(
            handle_key_event(key(KeyCode::Enter), &mut app, &config),
            Action::None
        ));
        assert!(app.status_message().unwrap().contains("Not a directory"));
    }

    #[test]
    fn n_names_a_shell() {
        let config = Config::default();
        let mut app = shell_app();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        select(&mut app, shell_pick("sh-w1"));
        handle_key_event(press('N'), &mut app, &config);
        let Mode::RenameShell {
            label,
            number,
            name,
            ..
        } = &app.mode
        else {
            panic!("not naming");
        };
        assert_eq!(
            (label.as_str(), *number, name.value()),
            ("Shell #1 of feat/web", 1, "")
        );
        for c in " logs ".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::RenameShell { id, name: Some(name), .. } if id == "sh-w1" && name == "logs"
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // The daemon's event: its name everywhere.
        let mut named = shell("sh-w1", Some("m-2"), 1);
        named.name = Some("logs".into());
        apply_event(&mut app, tam_proto::Event::ShellUpdated { shell: named });
        assert_eq!(app.focused().unwrap().label(), "logs · feat/web");
        // Named, its name is there to edit; emptied, its number again.
        handle_key_event(press('N'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::RenameShell { name, .. } if name.value() == "logs"));
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        handle_key_event(ctrl_u, &mut app, &config);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::RenameShell { name: None, .. }
        ));
        // Esc cancels.
        handle_key_event(press('N'), &mut app, &config);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(
            handle_key_event(esc, &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
        // The filter finds a shell by its name, and the task it is in.
        app.filter = TextInput::from("logs");
        assert!(app
            .visible_entries()
            .iter()
            .any(|e| e.pick() == Pick::Task("feat".into())));
    }

    #[test]
    fn x_stops_and_x_or_d_close_a_shell_once_confirmed() {
        let config = Config::default();
        let mut app = shell_app();
        // Stop: on a chat and on a task.
        assert!(matches!(
            handle_key_event(press('x'), &mut app, &config),
            Action::StopAgent { id, .. } if id == "c-1"
        ));
        select(&mut app, Pick::Task("feat".into()));
        assert!(matches!(
            handle_key_event(press('x'), &mut app, &config),
            Action::StopAgent { id, label } if id == "m-1" && label == "feat/app"
        ));
        // Nothing runs: nothing to stop.
        select(&mut app, Pick::Chat("c-2".into()));
        assert!(matches!(
            handle_key_event(press('x'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));

        // A shell: closed once confirmed, `x` or `d`.
        select(&mut app, shell_pick("sh-a2"));
        for (close, confirm) in [
            ('x', press('n')),
            ('d', KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        ] {
            handle_key_event(press(close), &mut app, &config);
            assert!(matches!(
                &app.mode,
                Mode::ConfirmCloseShell { id, label } if id == "sh-a2" && label == "Shell #2 of feat/app"
            ));
            assert!(matches!(
                handle_key_event(confirm, &mut app, &config),
                Action::None
            ));
            assert!(matches!(app.mode, Mode::Normal));
        }
        for (close, confirm) in [
            ('x', press('y')),
            ('d', KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ] {
            handle_key_event(press(close), &mut app, &config);
            assert!(matches!(
                handle_key_event(confirm, &mut app, &config),
                Action::CloseShell { id, .. } if id == "sh-a2"
            ));
        }
        select(&mut app, shell_pick("sh-c1"));
        handle_key_event(press('d'), &mut app, &config);
        assert!(matches!(
            &app.mode,
            Mode::ConfirmCloseShell { label, .. } if label == "Shell #1 of api"
        ));
        app.mode = Mode::Normal;

        // `p` keeps a chat: nothing on a shell.
        select(&mut app, shell_pick("sh-a1"));
        let action = handle_key_event(press('p'), &mut app, &config);
        assert!(matches!(action, Action::None));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.status_message().is_none());
    }

    #[test]
    fn enter_and_f_on_a_shell_type_and_attach() {
        let config = Config::default();
        let mut app = shell_app();
        select(&mut app, shell_pick("sh-w1"));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            handle_key_event(enter, &mut app, &config),
            Action::None
        ));
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-w1"));
        app.check_typing();
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-w1"));
        // Every key is the shell's.
        assert!(matches!(
            handle_key_event(press('d'), &mut app, &config),
            Action::Keys(bytes) if bytes == b"d"
        ));
        let leave = KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL);
        handle_key_event(leave, &mut app, &config);
        assert!(matches!(app.mode, Mode::Normal));
        // On the whole screen.
        for key in [
            press('f'),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
        ] {
            assert!(matches!(
                handle_key_event(key, &mut app, &config),
                Action::Attach { id, label } if id == "sh-w1" && label == "Shell #1 · feat/web"
            ));
        }
        // Scrolled; enter from there types into it, as into an agent.
        handle_key_event(press('v'), &mut app, &config);
        assert!(matches!(&app.mode, Mode::Scroll { agent } if agent == "sh-w1"));
        handle_key_event(enter, &mut app, &config);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-w1"));
    }

    #[test]
    fn a_shell_that_closes_gives_back_the_selection_and_the_keyboard() {
        use tam_proto::AgentState::Blocked;
        let config = Config::default();
        let closed = |app: &mut App, id: &str| {
            apply_event(app, tam_proto::Event::ShellClosed { id: id.into() });
            app.sync_focus();
            app.check_typing();
        };
        let mut app = shell_app();
        // feat/web more urgent than feat/app.
        app.update_agent(agent_info("m-2", Blocked));

        // Selected: its task, its member shown (not the most urgent one).
        select(&mut app, shell_pick("sh-a2"));
        closed(&mut app, "sh-a2");
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));

        // Typed into: back to the list, even with its member's agent to
        // show, and the keys still coming are dropped.
        select(&mut app, shell_pick("sh-a1"));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        handle_key_event(enter, &mut app, &config);
        assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == "sh-a1"));
        closed(&mut app, "sh-a1");
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.status_message().unwrap().contains("the shell closed"));
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));
        let before = app.selected;
        for c in ['j', 'd', 'q'] {
            assert!(matches!(
                handle_key_event(press(c), &mut app, &config),
                Action::None
            ));
        }
        assert_eq!(app.selected, before);
        assert!(matches!(app.mode, Mode::Normal));
        app.dropping_keys_until = None;

        // On a main checkout: the entry now in its place.
        select(&mut app, shell_pick("sh-c1"));
        closed(&mut app, "sh-c1");
        assert_eq!(selected(&app), Some(Pick::Task("feat".into())));

        // Not selected: the selection stays.
        select(&mut app, Pick::Chat("c-2".into()));
        closed(&mut app, "sh-w1");
        assert_eq!(selected(&app), Some(Pick::Chat("c-2".into())));
        assert!(app.shells.is_empty());
    }

    #[test]
    fn a_shell_s_status_bar_names_no_provider() {
        let leave = LeaveKey::default();
        let agent = status_bar_seq("feat", "claude", leave, 80, 24);
        assert!(agent.contains(" tam > feat (claude) "), "{agent:?}");
        assert!(agent.contains("ctrl-]: detach "), "{agent:?}");
        let shell = status_bar_seq("Shell #1 · feat", "", leave, 80, 24);
        assert!(shell.contains(" tam > Shell #1 · feat "), "{shell:?}");
        assert!(!shell.contains("()"), "{shell:?}");
    }

    #[test]
    fn the_status_bar_names_the_leave_key() {
        let leave = LeaveKey::parse("ctrl-o").unwrap();
        let bar = status_bar_seq("feat", "claude", leave, 80, 24);
        assert!(bar.contains("ctrl-o: detach "), "{bar:?}");
        assert!(!bar.contains("ctrl-]"), "{bar:?}");
    }

    #[test]
    fn custom_commands_on_shells_and_the_keys_they_took() {
        let command = |key: &str| CustomCommand {
            name: format!("cmd {key}"),
            key: key.into(),
            command: "true".into(),
        };
        let config = Config {
            commands: vec![command("o"), command("!"), command("x")],
            ..Config::default()
        };
        let mut app = shell_app();
        app.commands = config.commands.clone();
        let run = |app: &mut App, c| match handle_key_event(press(c), app, &config) {
            Action::CustomCommand {
                name,
                task,
                id,
                dir,
                provider,
                ..
            } => (name, task, id, dir, provider),
            _ => panic!("no command"),
        };
        // In a worktree: its member's task, id and worktree.
        select(&mut app, shell_pick("sh-a2"));
        assert_eq!(
            run(&mut app, 'o'),
            (
                "cmd o".into(),
                "feat".into(),
                "m-1".into(),
                PathBuf::from("/w/app--feat"),
                "claude".into()
            )
        );
        // On a main checkout: its name, its id and the checkout.
        select(&mut app, shell_pick("sh-c1"));
        assert_eq!(
            run(&mut app, 'o'),
            (
                "cmd o".into(),
                "Shell #1".into(),
                "sh-c1".into(),
                PathBuf::from("/src/api"),
                String::new()
            )
        );
        // `!` and `x` are the commands', on a shell and on a task.
        assert_eq!(run(&mut app, '!').0, "cmd !");
        assert_eq!(run(&mut app, 'x').0, "cmd x");
        select(&mut app, Pick::Task("feat".into()));
        assert_eq!(run(&mut app, 'x').0, "cmd x");
        // Typed with shift, as `!` is on most keyboards.
        let shifted = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT);
        assert!(matches!(
            handle_key_event(shifted, &mut app, &config),
            Action::CustomCommand { name, .. } if name == "cmd !"
        ));
    }

    #[test]
    fn tab_picks_several_repositories_in_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = tam_worktree::git::command()
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
        };
        let (api, web) = (tmp.path().join("api"), tmp.path().join("web"));
        for repo in [&api, &web] {
            std::fs::create_dir_all(repo).unwrap();
            git(repo, &["init", "-q", "-b", "main"]);
            git(
                repo,
                &[
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "i",
                ],
            );
        }
        // A worktree of web stands for web.
        let web_wt = tmp.path().join("web--x");
        git(
            &web,
            &["worktree", "add", "-q", "-b", "x", web_wt.to_str().unwrap()],
        );
        let item = |display: &str, id: &str| PickerItem {
            display: display.into(),
            id: id.into(),
        };
        let picker = PickerState::new(
            "Pick repository",
            vec![
                item("enter path...", "__enter_path__"),
                item("api", api.to_str().unwrap()),
                item("web", web.to_str().unwrap()),
                item("x @web", web_wt.to_str().unwrap()),
            ],
        );
        let mut app = App::new();
        app.mode = Mode::PickRepo(picker, Purpose::Task);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // The path entry is an action, not a repository: tab skips it.
        handle_picker_key(key(KeyCode::Tab), &mut app);
        let Mode::PickRepo(p, _) = &app.mode else {
            panic!("still picking");
        };
        assert!(p.marked.is_empty());
        // Items: enter path (0), api (1), web (2), x @web (3). Tab picks
        // and moves down. web, then api: picked in that order.
        let keys = |app: &mut App, codes: &[KeyCode]| {
            for code in codes {
                handle_picker_key(key(*code), app);
            }
        };
        keys(&mut app, &[KeyCode::Down, KeyCode::Down, KeyCode::Tab]);
        keys(&mut app, &[KeyCode::Up, KeyCode::Up, KeyCode::Tab]);
        // Tab again unpicks.
        keys(&mut app, &[KeyCode::Up, KeyCode::Tab]);
        let Mode::PickRepo(p, _) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(p.marked, [web.to_str().unwrap()]);
        keys(&mut app, &[KeyCode::Up, KeyCode::Tab]);
        // web's worktree too: web once.
        keys(&mut app, &[KeyCode::Down, KeyCode::Tab]);
        handle_picker_key(key(KeyCode::Enter), &mut app);
        let Mode::NewTaskEnterName { repo_dirs, .. } = &app.mode else {
            panic!("expected the name input");
        };
        let expected = [web.canonicalize().unwrap(), api.canonicalize().unwrap()];
        assert_eq!(repo_dirs, &expected);

        // Typed, then entered: one action with both.
        for c in "feat".chars() {
            handle_new_task_name_key(press(c), &mut app);
        }
        let action = handle_new_task_name_key(key(KeyCode::Enter), &mut app);
        assert!(
            matches!(action, Action::DoNewTask { ref name, ref dirs } if name == "feat" && *dirs == expected)
        );
    }

    /// An app showing task `feat` with members `api` (m-1) and `web` (m-2),
    /// web's worktree with `web_health`.
    fn app_with_two(web_health: Option<tam_proto::MemberHealth>) -> App {
        let info: tam_proto::TaskInfo = serde_json::from_value(serde_json::json!({
            "name": "feat",
            "members": [
                {"id": "m-1", "name": "api", "repo": "api", "branch": "feat", "dir": "/w/api--feat"},
                {"id": "m-2", "name": "web", "repo": "web", "branch": "feat", "dir": "/w/web--feat",
                 "health": web_health},
            ],
            "created_at": 0,
        }))
        .unwrap();
        let mut app = App::new();
        app.set_tasks(vec![Task::from_info(info, &[])]);
        app
    }

    #[test]
    fn drop_dialog_offers_the_focused_member_alone() {
        let config = Config::default();
        let open = || {
            let mut app = app_with_two(None);
            handle_normal_key(press('d'), &mut app, &config);
            let Mode::ConfirmDropTask { name, member } = &app.mode else {
                panic!("expected the drop dialog");
            };
            assert_eq!(name, "feat");
            let member = member.clone().expect("a member to drop alone");
            assert!(["feat/api", "feat/web"].contains(&member.label.as_str()));
            (app, member)
        };

        // `m`: that member, by id, keeping its branch; `M`: and its branch.
        let (mut app, member) = open();
        let action = handle_key_event(press('m'), &mut app, &config);
        assert!(matches!(
            action,
            Action::DropTask { ref name, ref label, force: false, delete_branch: false }
                if *name == member.id && *label == member.label
        ));
        let (mut app, member) = open();
        let shift_m = KeyEvent::new(KeyCode::Char('M'), KeyModifiers::SHIFT);
        assert!(matches!(
            handle_key_event(shift_m, &mut app, &config),
            Action::DropTask { ref name, delete_branch: true, .. } if *name == member.id
        ));
        // `y` still drops the task.
        let (mut app, _) = open();
        assert!(matches!(
            handle_key_event(press('y'), &mut app, &config),
            Action::DropTask { ref name, ref label, .. } if name == "feat" && label == "feat"
        ));

        // A single member: nothing to drop alone, `m` cancels.
        let mut app = app_with(None);
        handle_normal_key(press('d'), &mut app, &config);
        assert!(matches!(
            app.mode,
            Mode::ConfirmDropTask { member: None, .. }
        ));
        assert!(matches!(
            handle_key_event(press('m'), &mut app, &config),
            Action::None
        ));
    }

    #[test]
    fn a_gone_member_can_be_dropped_alone() {
        let config = Config::default();
        let gone = tam_proto::MemberHealth::Gone {
            cannot_repair: Some("branch 'feat' no longer exists".into()),
        };
        let mut app = app_with_two(Some(gone));
        handle_normal_key(press('d'), &mut app, &config);
        let Mode::ConfirmRepairOrDrop { member, .. } = &app.mode else {
            panic!("expected the repair-or-drop dialog");
        };
        let member = member.clone().expect("a member to drop alone");
        assert!(matches!(
            handle_key_event(press('m'), &mut app, &config),
            Action::DropTask { ref name, delete_branch: false, .. } if *name == member.id
        ));
    }

    #[test]
    fn a_forced_member_drop_names_the_member() {
        let mut app = App::new();
        app.mode = Mode::ConfirmForceDrop {
            name: "feat/web".into(),
            target: "m-2".into(),
            delete_branch: false,
            report: vec![],
        };
        assert!(matches!(
            handle_confirm_force_drop_key(press('y'), &mut app),
            Action::DropTask { ref name, ref label, force: true, .. }
                if name == "m-2" && label == "feat/web"
        ));
    }

    #[test]
    fn git_looks_at_one_worktree_at_a_time_the_focused_one_first() {
        use std::time::{Duration, Instant};
        let mut app = two_member_app(&[]);
        let looked = |app: &mut App, id: &str, ago: u64| {
            app.set_branch(id.into(), Ok(Default::default()));
            app.branches.get_mut(id).unwrap().at = Some(Instant::now() - Duration::from_secs(ago));
        };
        // Never looked at: each in turn, one at a time.
        let mut seen = Vec::new();
        while let Some((id, _)) = app.branch_due() {
            assert_eq!(app.branch_due(), None, "one at a time");
            looked(&mut app, &id, 0);
            seen.push(id);
        }
        seen.sort();
        assert_eq!(seen, ["m-1", "m-2", "m-3"]);

        // Looked at 30s ago: the member the pane shows is due (every 10s),
        // the others are not (every 60s).
        for id in ["m-1", "m-2", "m-3"] {
            looked(&mut app, id, 30);
        }
        app.selected = app.tasks.iter().position(|t| t.name == "feat").unwrap();
        app.sync_focus();
        let focused = app.focused_member().unwrap().1.id().to_string();
        assert_eq!(app.branch_due().map(|(id, _)| id), Some(focused.clone()));
        looked(&mut app, &focused, 0);
        assert_eq!(app.branch_due(), None);

        // The oldest look goes first; a state change asks for a new one.
        looked(&mut app, "m-3", 90);
        app.update_state("m-1", tam_proto::AgentState::Ready);
        assert_eq!(app.branch_due().map(|(id, _)| id).as_deref(), Some("m-1"));
        looked(&mut app, "m-1", 0);
        assert_eq!(app.branch_due().map(|(id, _)| id).as_deref(), Some("m-3"));
        looked(&mut app, "m-3", 0);

        // A gone worktree is not looked at.
        let mut gone = app_with(Some(tam_proto::MemberHealth::Gone {
            cannot_repair: None,
        }));
        assert_eq!(gone.branch_due(), None);
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn prompts_edit_at_the_cursor() {
        let config = Config::default();
        let mut app = App::new();
        app.mode = Mode::NewTaskEnterName {
            repo_dirs: vec![PathBuf::from("/src/api")],
            name: TextInput::from("feat-x"),
        };
        // ctrl-u clears (it typed a `u` before), ← then a character inserts.
        handle_key_event(
            key(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut app,
            &config,
        );
        for c in "fix-nav".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        for _ in 0..3 {
            handle_key_event(key(KeyCode::Left, KeyModifiers::NONE), &mut app, &config);
        }
        handle_key_event(press('x'), &mut app, &config);
        let action = handle_key_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &config);
        assert!(
            matches!(action, Action::DoNewTask { ref name, ref dirs } if name == "fix-xnav" && dirs.len() == 1),
        );

        // The filter: typed, edited, esc clears it, esc again closes it.
        let mut app = two_member_app(&[]);
        handle_key_event(press('/'), &mut app, &config);
        assert!(app.filter_active);
        for c in "wxb".chars() {
            handle_key_event(press(c), &mut app, &config);
        }
        handle_key_event(key(KeyCode::Left, KeyModifiers::NONE), &mut app, &config);
        handle_key_event(
            key(KeyCode::Backspace, KeyModifiers::NONE),
            &mut app,
            &config,
        );
        assert_eq!(app.filter.value(), "wb");
        // Fuzzy, on members too: w-b in feat's member web.
        let names: Vec<&str> = app
            .visible_tasks()
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(names, ["feat"]);
        // Esc empties it, the task found still selected.
        app.filter = TextInput::from("lb");
        assert_eq!(app.selected_task().unwrap().name, "other");
        handle_key_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &config);
        assert!(app.filter_active && app.filter.is_empty());
        assert_eq!(app.selected_task().unwrap().name, "other");
        assert_eq!(app.visible_tasks().len(), 2);
        handle_key_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &config);
        assert!(!app.filter_active);

        // `?` shows the keys; any key closes them, and does nothing else.
        handle_key_event(press('?'), &mut app, &config);
        assert!(matches!(app.mode, Mode::Help));
        assert!(matches!(
            handle_key_event(press('q'), &mut app, &config),
            Action::None
        ));
        assert!(matches!(app.mode, Mode::Normal));
    }

    /// Draw `app` (so that it knows where things are), `width`x`height`.
    fn draw(app: &mut App, width: u16, height: u16) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui::render(f, app)).unwrap();
    }

    #[test]
    fn a_frame_is_one_synchronized_update() {
        let mut app = App::new();
        // A prompt: its cursor is shown, as the agent's is while typing.
        app.filter_active = true;
        let mut out = Vec::new();
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(&mut out),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(area),
            },
        )
        .unwrap();
        draw_frame(&mut terminal, &mut app).unwrap();
        app.filter.handle(press('x'));
        draw_frame(&mut terminal, &mut app).unwrap();
        drop(terminal);

        let out = String::from_utf8(out).unwrap();
        let frames: Vec<&str> = out.split_inclusive("\x1b[?2026l").collect();
        assert_eq!(frames.len(), 2, "{out:?}");
        for frame in frames {
            // Nothing out of it: neither the cells nor the cursor, shown
            // then put in its place.
            assert!(frame.starts_with("\x1b[?2026h"), "{frame:?}");
            assert!(frame.ends_with("\x1b[?2026l"), "{frame:?}");
            assert_eq!(frame.matches("\x1b[?2026h").count(), 1, "{frame:?}");
            assert!(frame.contains("\x1b[?25h"), "{frame:?}");
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_mouse_selects_and_scrolls() {
        let click = MouseEventKind::Down(MouseButton::Left);
        // Rows: header (0), column names (1), then
        // `api + web` (2), feat (3), ├ app (4), └ web (5), lib (6), other (7).
        let mut app = two_member_app(&[]);
        draw(&mut app, 80, 24);
        assert_eq!(app.selected_task().unwrap().name, "feat");
        handle_mouse(mouse(click, 10, 7), &mut app);
        assert_eq!(app.selected_task().unwrap().name, "other");
        // A group's header: nothing.
        handle_mouse(mouse(click, 10, 6), &mut app);
        assert_eq!(app.selected_task().unwrap().name, "other");
        // A member's row selects its task, and with the pane open, it.
        handle_mouse(mouse(click, 10, 5), &mut app);
        assert_eq!(app.selected_task().unwrap().name, "feat");
        app.peek = Peek::default();
        app.sync_focus();
        draw(&mut app, 80, 24);
        handle_mouse(mouse(click, 10, 5), &mut app);
        assert_eq!(app.focused_member().unwrap().1.id(), "m-2");
        handle_mouse(mouse(click, 10, 4), &mut app);
        assert_eq!(app.focused_member().unwrap().1.id(), "m-1");

        // The wheel: over the list it moves the selection, over the pane it
        // scrolls the screen.
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::ScrollDown, 10, 4), &mut app),
            Action::SelectNext
        ));
        let pane = app.hits.pane.unwrap();
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::ScrollUp, 10, pane.y + 2), &mut app),
            Action::ScrollPeek(Scroll::Up(3))
        ));
        // Outside both (the footer): nothing.
        assert!(matches!(
            handle_mouse(mouse(MouseEventKind::ScrollUp, 10, 23), &mut app),
            Action::None
        ));

        // A click closes the help.
        app.mode = Mode::Help;
        handle_mouse(mouse(click, 0, 0), &mut app);
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn text_dragged_over_in_the_pane_is_copied_when_let_go() {
        use tam_proto::AgentState::Working;
        let mut app = two_member_app(&[("m-1", Working)]);
        app.sync_focus();
        assert_eq!(app.peek_agent().as_deref(), Some("m-1"));
        let size = |n| std::num::NonZeroU16::new(n).unwrap();
        let mut vt = vt100::Parser::new(size(5), size(80), 0);
        vt.process(b"\x1b[?25lline 10\r\nline 11\r\nline 12");
        app.peek = Peek {
            agent: Some("m-1".into()),
            ..Default::default()
        };
        app.peek.set_screen(&tam_proto::ScreenInfo {
            cols: 80,
            rows: 5,
            contents: vt.screen().contents_formatted(),
            top: 10,
            oldest: 0,
            live: 10,
        });
        let config = Config::default();
        let (down, drag, up) = (
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        );
        // What the dashboard draws: the selection in reverse video.
        let drawn = |app: &mut App| {
            let backend = ratatui::backend::TestBackend::new(80, 24);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| ui::render(f, app)).unwrap();
            terminal.backend().buffer().clone()
        };
        drawn(&mut app);
        let area = app.peek.area;
        assert!(!area.is_empty(), "the pane shows the agent's screen");
        let list = app.hits.list;

        // From the "1" of line 10 to the end of line 12, through the list
        // (the drag stays the selection's: the list's selection stays).
        let start = mouse(down, area.x + 5, area.y);
        assert!(matches!(handle_mouse(start, &mut app), Action::None));
        handle_mouse(mouse(drag, area.x + 3, area.y + 1), &mut app);
        handle_mouse(mouse(drag, 10, list.y + 4), &mut app);
        assert_eq!(app.selected_task().unwrap().name, "feat");
        let end = mouse(up, area.x + 6, area.y + 2);
        let Action::Copy { text, cut: false } = handle_mouse(end, &mut app) else {
            panic!("letting go copies, all of it");
        };
        assert_eq!(text, "10\nline 11\nline 12");
        assert_eq!(copied(&text), "Copied 3 lines");
        let buf = drawn(&mut app);
        let reversed = |buf: &ratatui::buffer::Buffer, x, y| {
            buf[(area.x + x, area.y + y)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        assert!(!reversed(&buf, 4, 0));
        assert!(reversed(&buf, 5, 0));
        assert!(reversed(&buf, 6, 2));
        assert!(!reversed(&buf, 7, 2));
        // The next key takes it away.
        handle_key_event(press('?'), &mut app, &config);
        app.mode = Mode::Normal;
        assert_eq!(app.peek.selection, None);
        assert!(!reversed(&drawn(&mut app), 5, 0));

        // So does the next click; a click alone copies nothing.
        handle_mouse(mouse(down, area.x, area.y), &mut app);
        handle_mouse(mouse(up, area.x + 4, area.y), &mut app);
        assert!(app.peek.selection.is_some());
        assert!(matches!(
            handle_mouse(mouse(down, area.x + 1, area.y + 1), &mut app),
            Action::None
        ));
        assert!(matches!(
            handle_mouse(mouse(up, area.x + 1, area.y + 1), &mut app),
            Action::None
        ));
        assert_eq!(app.peek.selection, None);
        // Nor does letting go of a drag that started in the list.
        handle_mouse(mouse(down, 10, list.y + 1), &mut app);
        handle_mouse(mouse(drag, area.x, area.y), &mut app);
        assert!(matches!(
            handle_mouse(mouse(up, area.x + 4, area.y), &mut app),
            Action::None
        ));

        // Typing into the pane: a drag selects there too, the keyboard
        // stays with the pane, and a click in the list still leaves it.
        app.mode = Mode::Terminal {
            agent: "m-1".into(),
        };
        handle_mouse(mouse(down, area.x, area.y + 1), &mut app);
        assert!(matches!(
            handle_mouse(mouse(up, area.x + 3, area.y + 1), &mut app),
            Action::Copy { text, .. } if text == "line"
        ));
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        handle_mouse(mouse(down, 10, list.y + 1), &mut app);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.peek.selection, None);
    }

    #[test]
    fn copying_goes_through_the_terminal_in_base64() {
        for (text, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
            ("漢\n", "5ryiCg=="),
        ] {
            assert_eq!(base64(text.as_bytes()), encoded, "{text:?}");
        }
        // The clipboard, then the primary selection.
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x1b\\\x1b]52;p;aGk=\x1b\\");
        assert_eq!(copied("a"), "Copied 1 character");
        assert_eq!(copied("漢b"), "Copied 2 characters");
    }

    #[test]
    fn the_picker_opens_at_once_and_takes_the_repositories_when_found() {
        let item = |name: &str| PickerItem {
            display: name.into(),
            id: format!("/src/{name}"),
        };
        let mut app = App::new();
        start_pick_repo(&mut app, Purpose::Task);
        let Mode::PickRepo(picker, Purpose::Task) = &mut app.mode else {
            panic!("the picker opens without waiting");
        };
        assert!(picker.loading);
        assert_eq!(picker.items.len(), 2, "the current directory and a path");
        // Highlight the path entry and pick nothing yet; the repositories come.
        picker.select_next();
        app.set_repos(vec![item("api"), item("web")]);
        let Mode::PickRepo(picker, Purpose::Task) = &mut app.mode else {
            panic!("still picking");
        };
        assert!(!picker.loading);
        let ids: Vec<&str> = picker.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["__cwd__", "__enter_path__", "/src/api", "/src/web"]);
        assert_eq!(picker.selected_item().unwrap().id, "__enter_path__", "kept");

        // A click picks an item on screen, the wheel moves.
        draw(&mut app, 80, 24);
        let (area, first) = app.hits.picker.unwrap();
        assert_eq!(first, 0);
        handle_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                area.x + 1,
                area.y + 3,
            ),
            &mut app,
        );
        handle_mouse(mouse(MouseEventKind::ScrollUp, 0, 0), &mut app);
        let Mode::PickRepo(picker, Purpose::Task) = &app.mode else {
            panic!("still picking");
        };
        assert_eq!(picker.selected_item().unwrap().id, "/src/api");

        // The next time, those found are there from the start; found after
        // the picker closed, they are kept for it.
        app.mode = Mode::Normal;
        app.set_repos(vec![item("docs")]);
        start_pick_repo(&mut app, Purpose::Task);
        let Mode::PickRepo(picker, Purpose::Task) = &app.mode else {
            panic!("picking");
        };
        assert_eq!(picker.items.last().unwrap().id, "/src/docs");
    }
}
