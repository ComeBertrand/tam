//! Marks, and merge and split in the dashboard (#122): `space` marks tasks,
//! chats and shells, `M` on another task merges the marked ones into it (`P`
//! puts all that is marked in a project: see `projects`), `S` splits the
//! focused member off its task. Each asks for a name, in a dialog that stays
//! open on a refusal, with why. The daemon does the rest
//! (`Request::MergeTasks`, `Request::SplitMember`), as for `tam merge` and
//! `tam split`.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};
use ratatui::Frame;

use super::app::{App, Entry, Mode, Pick};
use super::input::TextInput;
use super::table::ellipsize;
use super::theme;
use super::Action;
use crate::client::Client;

/// Asks for the name of the task a merge or a split makes.
pub struct MoveDialog {
    pub what: Move,
    pub name: TextInput,
    /// Why the last `enter` did nothing.
    pub refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Move {
    /// Tasks `from`, in the order they were marked, join `into`, the one `M`
    /// was pressed on.
    Merge { into: String, from: Vec<String> },
    /// A member (its id, and `feat/web`) leaves its task.
    Split { member: String, label: String },
}

const STATUS: Duration = Duration::from_secs(4);

/// `space`: mark the selected task, chat or shell, or take its mark off.
pub fn mark(app: &mut App) {
    let Some(entry) = app.selected_entry() else {
        return;
    };
    let why_not = match entry {
        Entry::Project(..) | Entry::Snoozed { .. } => {
            Some("Marks are for tasks, chats and shells: space on one marks it".into())
        }
        Entry::Shell(shell) if shell.member.is_some() => {
            Some("A shell in a worktree goes with its task: mark the task".into())
        }
        Entry::Chat(chat) => app.supervised(&chat.info.id).map(|p| {
            let name = &p.name;
            format!("It supervises '{name}', which has it: nothing to mark it for")
        }),
        Entry::Task(_) | Entry::Shell(_) => None,
    };
    let mark = entry.pick();
    if let Some(why) = why_not {
        return app.set_status(why, STATUS);
    }
    match app.marked.iter().position(|m| *m == mark) {
        Some(at) => {
            app.marked.remove(at);
        }
        None => app.marked.push(mark),
    }
}

/// `M`: ask for the name of the task that the marked ones and the selected
/// one become.
pub fn ask_merge(app: &mut App) {
    let into = app.selected_task().map(|t| t.name.clone());
    let marks = app.marks();
    let from: Vec<String> = marks
        .iter()
        .filter_map(|mark| match mark {
            Pick::Task(name) => Some(name.clone()),
            _ => None,
        })
        .filter(|name| Some(name) != into.as_ref())
        .collect();
    let Some(into) = into.filter(|_| !from.is_empty()) else {
        let how = "To merge tasks: mark them with space, then M on the one they join";
        return app.set_status(how.into(), STATUS);
    };
    if marks.iter().any(|mark| !matches!(mark, Pick::Task(_))) {
        let why = "Only tasks merge, and a chat or a shell is marked: space on it, or esc";
        return app.set_status(why.into(), STATUS);
    }
    let busy = |task: &&String| app.setting_up.contains(task);
    if let Some(task) = from.iter().chain([&into]).find(busy) {
        let why = format!("Still setting up '{task}': merge it after");
        return app.set_status(why, STATUS);
    }
    let name = TextInput::from(into.as_str());
    ask(app, Move::Merge { into, from }, name);
}

/// `S`: ask for the name of the task the focused member goes to.
pub fn ask_split(app: &mut App) {
    let Some((task, member)) = app.focused_member() else {
        let why = "S splits a member off its task: select a task with several";
        return app.set_status(why.into(), STATUS);
    };
    let name = task.name.clone();
    if app.setting_up.contains(&name) {
        let why = format!("Still setting up '{name}': split it after");
        return app.set_status(why, STATUS);
    }
    if task.members.len() < 2 {
        let why = format!("'{name}' has one member: there is nothing to split");
        return app.set_status(why, STATUS);
    }
    let what = Move::Split {
        member: member.id().to_string(),
        label: task.member_label(member),
    };
    ask(app, what, TextInput::from(name.as_str()));
}

fn ask(app: &mut App, what: Move, name: TextInput) {
    // The dialog's keys are in the footer, where a status would hide them.
    app.status = None;
    app.mode = Mode::Move(MoveDialog {
        what,
        name,
        refused: None,
    });
}

/// A key in the dialog. `enter` sends what is asked; the dialog stays until
/// the daemon said yes.
pub fn handle_key(key: KeyEvent, app: &mut App) -> Action {
    let Mode::Move(dialog) = &mut app.mode else {
        return Action::None;
    };
    match key.code {
        KeyCode::Esc => app.mode = Mode::Normal,
        KeyCode::Enter => {
            let name = dialog.name.value().trim().to_string();
            let own = |task: &str| match &dialog.what {
                Move::Merge { into, from } => into == task || from.iter().any(|t| t == task),
                Move::Split { .. } => false,
            };
            if name.is_empty() {
                dialog.refused = Some("A task needs a name".into());
            } else if app.tasks.iter().any(|t| t.name == name) && !own(&name) {
                dialog.refused = Some(format!("Task '{name}' already exists"));
            } else {
                return Action::Move {
                    what: dialog.what.clone(),
                    name,
                };
            }
        }
        _ => {
            if dialog.name.handle(key) {
                dialog.refused = None;
            }
        }
    }
    Action::None
}

/// Merge or split as the dialog says. Done, the task it made is selected (and
/// after a merge the view has no marks left); refused, the dialog says why and
/// stays open.
pub async fn run(client: &mut Client, app: &mut App, what: &Move, name: &str) {
    let (moved, done) = match what {
        Move::Merge { into, from } => {
            let renamed = (name != into).then_some(name);
            let mut done = format!("Merged {} into {into}", from.join(", "));
            if renamed.is_some() {
                done.push_str(&format!(", now named {name}"));
            }
            (client.merge_tasks(into, from, renamed).await, done)
        }
        Move::Split { member, label } => (
            client.split_member(member, Some(name)).await,
            format!("Split {label} off into {name}"),
        ),
    };
    match moved {
        Ok(moved) => {
            if matches!(what, Move::Merge { .. }) {
                app.clear_marks();
            }
            app.mode = Mode::Normal;
            app.set_status(done, STATUS);
            if let Some(task) = moved.tasks.first() {
                app.await_task(task);
            }
        }
        Err(e) => {
            if let Mode::Move(dialog) = &mut app.mode {
                dialog.refused = Some(format!("{e:#}"));
            }
        }
    }
}

/// The most rows the merge dialog's list takes: with more tasks, the last one
/// counts those left out.
const LISTED: usize = 8;

pub fn render(frame: &mut Frame, app: &App, dialog: &MoveDialog) {
    let (title, lines, hint) = match &dialog.what {
        Move::Merge { into, from } => (
            " Merge Tasks ",
            merged_tasks(app, into, from),
            "Worktrees and branches keep their names, agents keep running.",
        ),
        Move::Split { label, .. } => (
            " Split Task ",
            vec![Line::from(vec![
                Span::raw("Split "),
                Span::raw(label.clone()).bold(),
                Span::raw(" off into a task of its own."),
            ])],
            "Its worktree and branch keep their names, its agent keeps running.",
        ),
    };
    let refused = dialog.refused.as_deref();
    render_name_dialog(frame, title, lines, &dialog.name, refused, hint);
}

/// A dialog that asks for a `name`: `lines` say of what, and below it is
/// `hint`, or why the last one was `refused`.
pub(super) fn render_name_dialog(
    frame: &mut Frame,
    title: &str,
    lines: Vec<Line<'static>>,
    name: &TextInput,
    refused: Option<&str>,
    hint: &str,
) {
    const WIDTH: u16 = 72;
    let t = theme::get();
    let (below, style) = match refused {
        Some(why) => (why, Style::new().fg(t.bad)),
        None => (hint, Style::new().fg(t.muted)),
    };
    // Room for a refusal of a line or two from the start, whichever the hint:
    // the dialog does not move when one comes.
    let text_width = WIDTH.min(frame.area().width).saturating_sub(6).max(1);
    let below_rows = (Span::raw(below).width() as u16 / text_width + 2).clamp(3, 6);
    let rows = lines.len() as u16;
    let area = frame.area().centered(
        Constraint::Length(WIDTH),
        Constraint::Length(rows + below_rows + 7),
    );
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(t.popup())
        .border_style(Style::new().fg(t.accent))
        .title(title)
        .title_style(Style::new().bold().fg(t.accent))
        .padding(Padding::new(2, 2, 1, 1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [top, _, name_row, _, bottom] = Layout::vertical([
        Constraint::Length(rows),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(below_rows),
    ])
    .areas(inner);
    let lines: Vec<Line> = lines
        .into_iter()
        .map(|line| ellipsize(line, top.width))
        .collect();
    frame.render_widget(Paragraph::new(lines), top);
    let label = "Name: ";
    let [prompt, text] =
        Layout::horizontal([Constraint::Length(label.len() as u16), Constraint::Fill(1)])
            .areas(name_row);
    frame.render_widget(Span::raw(label), prompt);
    name.render(frame, text, Style::new().bold(), true);
    let below = Paragraph::new(below).style(style).wrap(Wrap { trim: true });
    frame.render_widget(below, bottom);
}

/// The merge dialog's list: `into` first, then the tasks that join it, each
/// with its repositories.
fn merged_tasks(app: &App, into: &str, from: &[String]) -> Vec<Line<'static>> {
    let all: Vec<&str> = [into]
        .into_iter()
        .chain(from.iter().map(String::as_str))
        .collect();
    let widest = all.iter().map(|t| Span::raw(*t).width()).max();
    let widest = widest.unwrap_or(0).min(30);
    let shown = match all.len() > LISTED {
        true => LISTED - 1,
        false => all.len(),
    };
    let mut lines = vec![Line::raw(format!("These {} tasks become one:", all.len()))];
    for name in &all[..shown] {
        let repos = match app.tasks.iter().find(|t| t.name == *name) {
            Some(task) => super::app::repo_group(task),
            None => String::new(),
        };
        let name = ellipsize(Line::raw(name.to_string()), widest as u16);
        let pad = widest - name.width().min(widest) + 2;
        let mut line = Line::raw("  ");
        line.spans.extend(name.spans.into_iter().map(Span::bold));
        line.spans.push(Span::raw(" ".repeat(pad)));
        let repos = Span::styled(repos, Style::new().fg(theme::get().muted));
        line.spans.push(repos);
        lines.push(line);
    }
    if shown < all.len() {
        lines.push(Line::raw(format!("  and {} more", all.len() - shown)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::app::Pick;
    use super::super::{apply_event, handle_key_event, handle_normal_key, paste_into_prompt};
    use super::*;
    use crate::config::{Config, CustomCommand};
    use crate::task::Task;
    use crossterm::event::KeyModifiers;
    use tam_proto::{Event, TaskInfo};

    /// Task `name` with these members, each a (branch, repository); a member's
    /// id is `m-<branch>-<repository>`.
    fn info(name: &str, members: &[(&str, &str)]) -> TaskInfo {
        let members: Vec<serde_json::Value> = members
            .iter()
            .map(|(of, repo)| {
                serde_json::json!({"id": format!("m-{of}-{repo}"), "name": repo, "repo": repo,
                    "branch": of, "dir": format!("/w/{repo}--{of}")})
            })
            .collect();
        let info = serde_json::json!({"name": name, "members": members, "created_at": 0});
        serde_json::from_value(info).unwrap()
    }

    /// `feat` (api, web), `docs` and `ops`, in that order, `feat` selected.
    fn app() -> App {
        let mut app = App::new();
        app.set_tasks(
            [
                info("feat", &[("feat", "api"), ("feat", "web")]),
                info("docs", &[("docs", "docs")]),
                info("ops", &[("ops", "ops")]),
            ]
            .map(|info| Task::from_info(info, &[]))
            .into(),
        );
        let chat = serde_json::json!({"id": "c-1", "repo": "api", "dir": "/src/api",
            "created_at": 0, "keep": false});
        app.set_chats(vec![crate::chat::Chat::new(
            serde_json::from_value(chat).unwrap(),
            &[],
        )]);
        select(&mut app, "feat");
        app
    }

    fn select(app: &mut App, task: &str) {
        app.select(&Pick::Task(task.into()));
        assert_eq!(app.pick(), Some(Pick::Task(task.into())));
    }

    fn press(app: &mut App, code: KeyCode) -> Action {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        handle_key_event(key, app, &Config::default())
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn dialog(app: &App) -> &MoveDialog {
        match &app.mode {
            Mode::Move(dialog) => dialog,
            _ => panic!("no dialog: {:?}", app.status),
        }
    }

    fn status(app: &mut App) -> String {
        assert!(matches!(app.mode, Mode::Normal));
        app.status_message().unwrap_or_default().to_string()
    }

    /// What is marked, tasks by name and the others by id.
    fn marked(app: &App) -> Vec<&str> {
        app.marked.iter().filter_map(Pick::target).collect()
    }

    fn marks(tasks: &[&str]) -> Vec<Pick> {
        tasks.iter().map(|t| Pick::Task(t.to_string())).collect()
    }

    #[test]
    fn space_marks_tasks_chats_and_shells() {
        let mut app = app();
        press(&mut app, KeyCode::Char(' '));
        select(&mut app, "docs");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(marked(&app), ["feat", "docs"]);
        select(&mut app, "feat");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(marked(&app), ["docs"]);

        // A chat and a shell too, but not a shell in a worktree, which goes
        // where its task does: `space` says so, and the other marks stay.
        let shell = |id: &str, member: Option<&str>| {
            let shell = serde_json::json!({"id": id, "dir": "/src/api", "repo": "api",
                "member": member, "number": 1, "pid": 1, "opened_at": 0, "viewers": 0});
            serde_json::from_value(shell).unwrap()
        };
        app.set_shells(vec![
            shell("sh-1", None),
            shell("sh-2", Some("m-docs-docs")),
        ]);
        for other in [Pick::Chat("c-1".into()), Pick::Shell("sh-1".into())] {
            app.select(&other);
            assert_eq!(app.pick(), Some(other));
            press(&mut app, KeyCode::Char(' '));
        }
        assert_eq!(marked(&app), ["docs", "c-1", "sh-1"]);
        app.select(&Pick::Shell("sh-2".into()));
        press(&mut app, KeyCode::Char(' '));
        assert!(status(&mut app).contains("goes with its task"));
        assert_eq!(marked(&app), ["docs", "c-1", "sh-1"]);
        select(&mut app, "feat");
        press(&mut app, KeyCode::Char('M'));
        assert!(status(&mut app).contains("Only tasks merge"));
        // Closed, they lose their marks.
        let (chat, shell) = ("c-1".to_string(), "sh-1".to_string());
        apply_event(&mut app, Event::ChatClosed { id: chat });
        apply_event(&mut app, Event::ShellClosed { id: shell });
        assert_eq!(marked(&app), ["docs"]);

        // A task that goes away loses its mark; one that comes back under its
        // name has none. esc takes them all off.
        select(&mut app, "ops");
        press(&mut app, KeyCode::Char(' '));
        apply_event(
            &mut app,
            Event::TaskDropped {
                name: "docs".into(),
            },
        );
        assert_eq!(marked(&app), ["ops"]);
        let task = info("docs", &[("docs", "docs")]);
        apply_event(&mut app, Event::TaskCreated { task });
        assert_eq!(marked(&app), ["ops"]);
        press(&mut app, KeyCode::Esc);
        assert!(app.marked.is_empty());
        select(&mut app, "ops");
        press(&mut app, KeyCode::Char(' '));
        app.set_tasks(vec![Task::from_info(info("feat", &[("feat", "api")]), &[])]);
        assert!(app.marked.is_empty(), "the list was fetched again");
    }

    #[test]
    fn merging_asks_for_a_name() {
        let mut app = app();
        // Nothing marked, or the selected task alone: what to do.
        press(&mut app, KeyCode::Char('M'));
        assert!(status(&mut app).contains("mark them with space"));
        press(&mut app, KeyCode::Char(' '));
        app.status = None;
        press(&mut app, KeyCode::Char('M'));
        assert!(status(&mut app).contains("mark them with space"));

        // Marked ones into the selected one, marked too or not; on a chat,
        // nowhere to merge them.
        select(&mut app, "ops");
        press(&mut app, KeyCode::Char(' '));
        app.select(&Pick::Chat("c-1".into()));
        app.status = None;
        press(&mut app, KeyCode::Char('M'));
        assert!(status(&mut app).contains("mark them with space"));
        select(&mut app, "docs");
        press(&mut app, KeyCode::Char('M'));
        let what = Move::Merge {
            into: "docs".into(),
            from: vec!["feat".into(), "ops".into()],
        };
        assert_eq!(dialog(&app).what, what);
        assert_eq!(
            dialog(&app).name.value(),
            "docs",
            "the task M was pressed on"
        );
        // esc changes nothing, the marks stay.
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(marked(&app), ["feat", "ops"]);

        // Its own name, one of the others', or a new one.
        let sent = |action: Action| match action {
            Action::Move { what: sent, name } => {
                assert_eq!(sent, what);
                name
            }
            _ => panic!("nothing sent"),
        };
        press(&mut app, KeyCode::Char('M'));
        assert_eq!(sent(press(&mut app, KeyCode::Enter)), "docs");
        // Still there: until the daemon said yes.
        for _ in 0..4 {
            press(&mut app, KeyCode::Backspace);
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(dialog(&app).refused.as_deref(), Some("A task needs a name"));
        typed(&mut app, "feat");
        assert_eq!(dialog(&app).refused, None);
        assert_eq!(sent(press(&mut app, KeyCode::Enter)), "feat");
        paste_into_prompt("-all\n", &mut app, &Config::default());
        assert_eq!(sent(press(&mut app, KeyCode::Enter)), "feat-all");

        // Another task's: said in the dialog, which stays.
        let task = info("taken", &[("taken", "api")]);
        apply_event(&mut app, Event::TaskCreated { task });
        for _ in 0..8 {
            press(&mut app, KeyCode::Backspace);
        }
        typed(&mut app, "taken");
        assert!(matches!(press(&mut app, KeyCode::Enter), Action::None));
        let refused = dialog(&app).refused.as_deref();
        assert_eq!(refused, Some("Task 'taken' already exists"));
    }

    #[test]
    fn splitting_asks_for_a_name() {
        let mut app = app();
        press(&mut app, KeyCode::Right);
        let (_, member) = app.focused_member().unwrap();
        let what = Move::Split {
            member: member.id().into(),
            label: format!("feat/{}", member.info.repo),
        };
        press(&mut app, KeyCode::Char('S'));
        assert_eq!(dialog(&app).what, what);
        // The task's own name: taken, until one types another.
        assert_eq!(dialog(&app).name.value(), "feat");
        assert!(matches!(press(&mut app, KeyCode::Enter), Action::None));
        let refused = dialog(&app).refused.as_deref();
        assert_eq!(refused, Some("Task 'feat' already exists"));
        typed(&mut app, "-2");
        match press(&mut app, KeyCode::Enter) {
            Action::Move { what: sent, name } => assert_eq!((sent, &*name), (what, "feat-2")),
            _ => panic!("nothing sent"),
        }
        press(&mut app, KeyCode::Esc);

        select(&mut app, "docs");
        press(&mut app, KeyCode::Char('S'));
        assert!(status(&mut app).contains("nothing to split"));
        app.select(&Pick::Chat("c-1".into()));
        press(&mut app, KeyCode::Char('S'));
        assert!(status(&mut app).contains("select a task"));
    }

    #[test]
    fn not_while_a_task_is_set_up() {
        let mut app = app();
        app.setting_up = vec!["feat".into()];
        press(&mut app, KeyCode::Char('S'));
        assert!(status(&mut app).contains("Still setting up 'feat': split"));
        press(&mut app, KeyCode::Char(' '));
        select(&mut app, "docs");
        press(&mut app, KeyCode::Char('M'));
        assert!(status(&mut app).contains("Still setting up 'feat': merge"));
    }

    #[test]
    fn what_a_move_made_is_selected_once_it_is_there() {
        // The merged task has the name of a task merged into it, and the reply
        // comes before the events: the old task of that name is not selected.
        let mut app = app();
        let merged = info(
            "docs",
            &[("feat", "api"), ("feat", "web"), ("docs", "docs")],
        );
        select(&mut app, "ops");
        app.await_task(&merged);
        assert_eq!(app.pick(), Some(Pick::Task("ops".into())));
        app.filter = TextInput::from("ops");
        let task = merged.clone();
        apply_event(&mut app, Event::TaskUpdated { task });
        assert_eq!(app.pick(), Some(Pick::Task("docs".into())));
        assert!(app.filter.is_empty(), "it hid it");
        let name = "feat".into();
        apply_event(&mut app, Event::TaskDropped { name });
        assert_eq!(app.pick(), Some(Pick::Task("docs".into())));

        // The events first: it is selected when the reply comes, and a later
        // event does not select it again.
        let mut app = self::app();
        select(&mut app, "ops");
        let grown = info(
            "feat",
            &[("feat", "api"), ("feat", "web"), ("docs", "docs")],
        );
        let task = grown.clone();
        apply_event(&mut app, Event::TaskUpdated { task });
        let name = "docs".into();
        apply_event(&mut app, Event::TaskDropped { name });
        assert_eq!(app.pick(), Some(Pick::Task("ops".into())));
        app.await_task(&grown);
        assert_eq!(app.pick(), Some(Pick::Task("feat".into())));
        select(&mut app, "ops");
        apply_event(&mut app, Event::TaskUpdated { task: grown });
        assert_eq!(app.pick(), Some(Pick::Task("ops".into())));

        // Not once the user has gone elsewhere meanwhile.
        let mut app = self::app();
        app.await_task(&merged);
        app.select_last();
        apply_event(&mut app, Event::TaskUpdated { task: merged });
        assert_eq!(app.pick(), Some(Pick::Task("ops".into())));
    }

    #[test]
    fn a_member_typed_into_is_followed_where_it_goes() {
        let web = "m-feat-web";
        // Typing into feat/web, whatever its task becomes, elsewhere: each
        // event leaves the keyboard where it is.
        let typing = || {
            let mut app = app();
            for id in ["m-feat-api", web, "m-docs-docs"] {
                let agent = serde_json::json!({"id": id, "provider": "claude", "dir": "/w",
                    "state": "working", "pid": 1, "uptime_secs": 0});
                app.update_agent(serde_json::from_value(agent).unwrap());
            }
            app.cycle_member(1);
            app.mode = Mode::Terminal { agent: web.into() };
            app.marked = marks(&["feat", "ops"]);
            app
        };
        let events = |app: &mut App, events: Vec<Event>, task: &str| {
            for event in events {
                apply_event(app, event);
                app.sync_focus();
                app.check_typing();
                assert!(matches!(&app.mode, Mode::Terminal { agent } if agent == web));
                let (now, member) = app.focused_member().unwrap();
                assert_eq!((&*now.name, member.id()), (task, web));
            }
        };
        let dropped = |name: &str| Event::TaskDropped { name: name.into() };
        let all = [("feat", "api"), ("feat", "web"), ("docs", "docs")];
        let names = |app: &App| -> Vec<String> {
            let mut names: Vec<_> = app.tasks.iter().map(|t| t.name.clone()).collect();
            names.sort();
            names
        };

        // Merged under a new name.
        let mut app = typing();
        let task = info("items", &all);
        let told = vec![
            Event::TaskCreated { task },
            dropped("docs"),
            dropped("feat"),
        ];
        events(&mut app, told, "items");
        assert_eq!(names(&app), ["items", "ops"]);
        assert_eq!(marked(&app), ["ops"]);
        let agents = app.tasks.iter().find(|t| t.name == "items").unwrap();
        assert!(agents.members.iter().all(|m| m.agent_info.is_some()));

        // Merged into another.
        let mut app = typing();
        let task = info("docs", &[all[2], all[0], all[1]]);
        let told = vec![Event::TaskUpdated { task }, dropped("feat")];
        events(&mut app, told, "docs");

        // Split off; the member left stays with its task.
        let mut app = typing();
        let task = info("page", &[all[1]]);
        let rest = info("feat", &[all[0]]);
        let told = vec![
            Event::TaskCreated { task },
            Event::TaskUpdated { task: rest },
        ];
        events(&mut app, told, "page");
        assert_eq!(names(&app), ["docs", "feat", "ops", "page"]);

        // The other one split off: nothing moves here.
        let mut app = typing();
        let task = info("server", &[all[0]]);
        let rest = info("feat", &[all[1]]);
        let told = vec![
            Event::TaskCreated { task },
            Event::TaskUpdated { task: rest },
        ];
        events(&mut app, told, "feat");
    }

    #[test]
    fn a_custom_command_takes_each_key() {
        for key in [" ", "M", "S", "P"] {
            let config = Config {
                commands: vec![CustomCommand {
                    name: "mine".into(),
                    key: key.into(),
                    command: "true".into(),
                }],
                ..Config::default()
            };
            let mut app = app();
            app.commands = config.commands.clone();
            app.marked = marks(&["docs"]);
            let key = KeyCode::Char(key.chars().next().unwrap());
            let key = KeyEvent::new(key, KeyModifiers::NONE);
            let action = handle_normal_key(key, &mut app, &config);
            assert!(matches!(action, Action::CustomCommand { .. }));
            assert_eq!(marked(&app), ["docs"]);
            assert!(matches!(app.mode, Mode::Normal));
        }
    }
}
