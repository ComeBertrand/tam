//! The list: the projects' section and the chats', the section of the shells
//! on main checkouts, then a row per task under a header row per repository
//! (or projects, chats and tasks together, the most urgent first, those
//! shells last), a row per member below a task with several, and a row per
//! shell in a worktree below its member. An open project has what is in it
//! alone: the chat that supervises it first, then, grouped, its tasks, its
//! other chats and its shells. Last, one row for the snoozed ones, theirs
//! below it when it is open. Its columns fit the width: the least useful go
//! first when it is narrow.

use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, HighlightSpacing, Row as TableRow, Table, TableState};
use ratatui::Frame;
use tam_proto::{AgentInfo, AgentState, ProjectInfo, ShellInfo, Snooze};

use crate::background;
use crate::chat::{Chat, Closes};
use crate::task::{Member, Task, TaskStatus};
use crate::when::{self, Clock};

use super::app::{self, App, Branch, Order, Pick, Row};
use super::branch::Observation;
use super::fuzzy;
use super::theme;
use super::triage::{age, one_line};
use super::ui::{agent_detail_line, context_display, first_line, status_display, CONTEXT_GAUGE};

/// From this width on, a column says what each member waits on.
const NOTE_FROM: u16 = 100;
/// The note column's narrowest.
const NOTE_MIN: u16 = 20;
/// Task names this long are not cut while other columns can make room.
const TASK_WANTED: u16 = 20;
/// Between columns.
const SPACING: u16 = 1;
/// Left of the rows: the selected one's mark.
const MARK: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Col {
    Status,
    /// Time in state.
    Age,
    Task,
    /// Shown when the list is not grouped by repository.
    Repo,
    /// Ahead, behind, uncommitted.
    Branch,
    Ctx,
    /// What the member waits on.
    Note,
}

/// Columns dropped first when the list is too narrow for them all.
const DROP_ORDER: [Col; 5] = [Col::Note, Col::Ctx, Col::Branch, Col::Repo, Col::Age];

impl Col {
    fn header(self) -> &'static str {
        match self {
            Col::Status => "STATUS",
            Col::Age | Col::Note => "",
            Col::Task => "TASK",
            Col::Repo => "REPO",
            Col::Branch => "BRANCH",
            Col::Ctx => "CTX",
        }
    }

    /// Fixed widths, so that the columns do not move as states change.
    fn fixed_width(self) -> Option<u16> {
        match self {
            Col::Status => Some(10),                    // "? question"
            Col::Age => Some(4),                        // "999d"
            Col::Ctx => Some(5 + CONTEXT_GAUGE as u16), // "100% " and the gauge
            _ => None,
        }
    }
}

/// Draw the rows of `app` (at least one) in `area`, keeping the selected
/// task's rows (its group's header when it is the first in it, its
/// members') in view.
pub fn render(frame: &mut Frame, area: Rect, app: &mut App) {
    let t = theme::get();
    // The first column marks the selected row.
    let width = area.width.saturating_sub(MARK);
    let now = crate::task::now();
    let rows = app.rows();
    let focused = app.focused_member().map(|(_, m)| m.id().to_string());
    let selected = app.pick();

    let mut cols = vec![Col::Status, Col::Age, Col::Task];
    if app.order == Order::Attention {
        cols.push(Col::Repo);
    }
    cols.extend([Col::Branch, Col::Ctx]);
    if width >= NOTE_FROM {
        cols.push(Col::Note);
    }
    let cell = |row: &Row, col| match *row {
        Row::Projects | Row::Supervisor | Row::Group(_) => Line::default(),
        Row::Chats | Row::Shells | Row::Snoozed { .. } => Line::default(),
        Row::Project(project, status) => project_cell(col, project, status, app, now),
        Row::Chat(chat) => chat_cell(col, chat, app, now),
        Row::Shell { shell, tree } => shell_cell(col, shell, tree, app),
        Row::Task(task) => task_cell(col, task, app, now),
        Row::Member { task, member, last } => {
            let marked = focused.as_deref() == Some(member.id());
            member_cell(col, task, member, last, marked, app, now)
        }
    };
    // Below the snoozed ones' head, every cell is dim but the name's: it is
    // dimmed where it is made, the filter's matches standing out.
    let awake = rows
        .iter()
        .position(|row| matches!(row, Row::Snoozed { .. }))
        .unwrap_or(rows.len());
    let mut cells: Vec<Vec<Line<'static>>> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let cells = cols.iter().map(|&col| match cell(row, col) {
                line if i > awake && col != Col::Task => dimmed(line),
                line => line,
            });
            cells.collect()
        })
        .collect();

    let widths = fit(&mut cols, &mut cells, width);
    let task_width = cols
        .iter()
        .position(|&c| c == Col::Task)
        .map_or(0, |i| widths[i]);
    let note_width = width.saturating_sub(
        widths.iter().sum::<u16>() + SPACING * (cols.len() as u16).saturating_sub(1),
    );

    let header =
        TableRow::new(cols.iter().map(|c| Cell::from(c.header()))).style(Style::new().fg(t.muted));
    let table_rows: Vec<TableRow> = rows
        .iter()
        .zip(cells)
        .map(|(row, cells)| match row {
            Row::Projects => header_row("projects".into(), "", width, cols.len(), app),
            Row::Supervisor => header_row("supervisor".into(), "", width, cols.len(), app),
            Row::Group(task) => header_row(app::repo_group(task), "", width, cols.len(), app),
            Row::Chats => header_row("chats".into(), "", width, cols.len(), app),
            Row::Shells => header_row("shells".into(), "", width, cols.len(), app),
            Row::Snoozed { count, next, open } => {
                let name = format!("{} snoozed", if *open { "▾" } else { "▸" });
                let mut after = count.to_string();
                if let Some(next) = next {
                    let next = when::show(*next, Clock::system());
                    after.push_str(&format!(" · next {next}"));
                }
                header_row(name, &after, width, cols.len(), app)
            }
            _ => {
                let row_cells = cols.iter().zip(cells).map(|(&col, line)| {
                    Cell::from(match (col, row) {
                        // `ellipsize` would cut the mark after the name.
                        (Col::Task, Row::Chat(chat)) => chat_name(chat, app, now, task_width),
                        (Col::Task, _) => ellipsize(line, task_width),
                        (Col::Note, _) => ellipsize(line, note_width),
                        _ => line,
                    })
                });
                let marked = match row {
                    Row::Task(task) => is_marked(app, Pick::Task, &task.name),
                    Row::Chat(chat) => is_marked(app, Pick::Chat, &chat.info.id),
                    Row::Shell { shell, .. } => is_marked(app, Pick::Shell, &shell.id),
                    _ => false,
                };
                TableRow::new(row_cells).style(match marked {
                    true => t.marked,
                    false => Style::new(),
                })
            }
        })
        .collect();

    let constraints: Vec<Constraint> = cols
        .iter()
        .zip(&widths)
        .map(|(&col, &w)| match col {
            Col::Note => Constraint::Fill(1),
            _ => Constraint::Length(w),
        })
        .collect();

    // The selected entry's rows, from its group's header when it is the
    // first in it, to a task's last member or shell.
    let selected_row = rows.iter().position(|r| match (r, &selected) {
        (Row::Project(p, _), Some(Pick::Project(id))) => p.id == *id,
        (Row::Task(t), Some(Pick::Task(name))) => t.name == *name,
        (Row::Chat(c), Some(Pick::Chat(id))) => c.info.id == *id,
        (Row::Shell { shell, .. }, Some(Pick::Shell(id))) => shell.id == *id,
        (Row::Snoozed { .. }, Some(Pick::Snoozed)) => true,
        _ => false,
    });
    let block = selected_row.map(|i| {
        let header = i > 0
            && !matches!(
                rows[i - 1],
                Row::Project(..)
                    | Row::Chat(_)
                    | Row::Task(_)
                    | Row::Member { .. }
                    | Row::Shell { .. }
            );
        let start = if header { i - 1 } else { i };
        let below = match rows[i] {
            Row::Task(_) => rows[i + 1..]
                .iter()
                .take_while(|r| matches!(r, Row::Member { .. } | Row::Shell { tree: Some(_), .. }))
                .count(),
            _ => 0,
        };
        (start, i, i + 1 + below)
    });
    let height = area.height.saturating_sub(1) as usize;
    let mut offset = app.table_offset.min(rows.len().saturating_sub(height));
    if let Some((start, row, end)) = block {
        if start < offset {
            offset = start;
        } else if end > offset + height {
            // Taller than the list: from the task's row.
            offset = (end - height).min(row);
        }
    }
    // For the mouse: the entry (its index among the visible ones) and the
    // member each row is about.
    let mut index = 0;
    let mut task = 0;
    let row_tasks: Vec<Option<(usize, Option<String>)>> = rows
        .iter()
        .map(|row| match row {
            Row::Projects | Row::Supervisor => None,
            Row::Group(_) | Row::Chats | Row::Shells => None,
            Row::Task(_) => {
                task = index;
                index += 1;
                Some((task, None))
            }
            Row::Project(..) | Row::Chat(_) | Row::Shell { .. } | Row::Snoozed { .. } => {
                index += 1;
                Some((index - 1, None))
            }
            // Its task's: the shells between members are entries too.
            Row::Member { member, .. } => Some((task, Some(member.id().to_string()))),
        })
        .collect();
    drop(rows);

    let table = Table::new(table_rows, constraints)
        .header(header)
        .column_spacing(SPACING)
        .row_highlight_style(t.selection)
        .highlight_symbol(Line::styled(
            "▌",
            Style::new().fg(if t.rainbow {
                theme::rainbow(0, app.spin.unwrap_or(0) * 2)
            } else {
                t.accent
            }),
        ))
        .highlight_spacing(HighlightSpacing::Always);
    let mut state = TableState::new()
        .with_offset(offset)
        .with_selected(selected_row);
    frame.render_stateful_widget(table, area, &mut state);
    app.table_offset = state.offset();
    app.hits.list = Rect {
        y: area.y + 1,
        height: area.height.saturating_sub(1),
        ..area
    };
    app.hits.rows = row_tasks
        .into_iter()
        .skip(app.table_offset)
        .take(height)
        .collect();
}

/// A section's header row: its name (the repositories, `projects`, `chats`,
/// `shells`, `snoozed`…), what is said of it (`after`, dim), and a rule to the
/// list's edge.
fn header_row(name: String, after: &str, width: u16, cols: usize, app: &App) -> TableRow<'static> {
    let t = theme::get();
    let mut spans = vec![
        Span::styled(name, Style::new().fg(t.accent).add_modifier(Modifier::BOLD)),
        Span::raw(" "),
    ];
    if !after.is_empty() {
        spans.push(Span::styled(format!("{after} "), Style::new().fg(t.muted)));
    }
    let used: usize = spans.iter().map(Span::width).sum();
    let rule = usize::from(width).saturating_sub(used);
    if t.rainbow {
        let tick = app.spin.unwrap_or(0);
        spans.extend(theme::rainbow_spans(&"─".repeat(rule), tick, Style::new()));
    } else {
        spans.push(Span::styled("─".repeat(rule), Style::new().fg(t.subtle)));
    }
    TableRow::new([Cell::from(Line::from(spans)).column_span(cols as u16)])
}

/// A name, the characters the filter matched highlighted.
fn name_line(name: &str, query: &str, style: Style) -> Line<'static> {
    match fuzzy::fuzzy(query, name).filter(|m| !m.positions.is_empty()) {
        Some(m) => fuzzy::highlight(
            name,
            &m.positions,
            style,
            style.fg(theme::get().accent).add_modifier(Modifier::BOLD),
        ),
        None => Line::styled(name.to_string(), style),
    }
}

/// Column widths for `width` columns: drops the columns that do not fit
/// (from `cols` and each row of `cells`). The task column is as wide as
/// its longest name while there is room, and takes the room left when no
/// note column does.
fn fit(cols: &mut Vec<Col>, cells: &mut [Vec<Line<'static>>], width: u16) -> Vec<u16> {
    let natural = |cols: &[Col], cells: &[Vec<Line>], i: usize| {
        cols[i].fixed_width().unwrap_or_else(|| {
            cells
                .iter()
                .map(|row| row[i].width() as u16)
                .chain([cols[i].header().len() as u16])
                .max()
                .unwrap_or(0)
        })
    };
    let others = |cols: &[Col], cells: &[Vec<Line>]| {
        let mut sum = SPACING * (cols.len() as u16).saturating_sub(1);
        for (i, col) in cols.iter().enumerate() {
            sum += match col {
                Col::Task => 0,
                Col::Note => NOTE_MIN,
                _ => natural(cols, cells, i),
            };
        }
        sum
    };
    let task = cols
        .iter()
        .position(|&c| c == Col::Task)
        .expect("task column");
    let wanted = natural(cols, cells, task).min(TASK_WANTED);
    for drop in DROP_ORDER {
        if others(cols, cells) + wanted <= width {
            break;
        }
        if let Some(i) = cols.iter().position(|&c| c == drop) {
            cols.remove(i);
            for row in cells.iter_mut() {
                row.remove(i);
            }
        }
    }
    let room = width.saturating_sub(others(cols, cells));
    // The list fills its width: the note column takes what is left, else
    // the task column does (the columns after it sit at the right edge).
    let task_width = if cols.contains(&Col::Note) {
        natural(
            cols,
            cells,
            cols.iter().position(|&c| c == Col::Task).unwrap(),
        )
        .min(room)
    } else {
        room
    };
    (0..cols.len())
        .map(|i| match cols[i] {
            Col::Task => task_width,
            Col::Note => 0,
            _ => natural(cols, cells, i),
        })
        .collect()
}

/// A line in the colour of secondary text, nothing of it standing out.
fn dimmed(mut line: Line<'static>) -> Line<'static> {
    let dim = Style::new().fg(theme::get().muted);
    line.style = dim;
    for span in &mut line.spans {
        span.style = dim;
    }
    line
}

/// Until when an entry is snoozed, after its name: nothing without an end
/// (its section says that it is snoozed).
fn until(snooze: Option<&Snooze>) -> Option<Span<'static>> {
    let until = when::show(snooze?.until?, Clock::system());
    let dim = Style::new().fg(theme::get().muted);
    Some(Span::styled(format!("  until {until}"), dim))
}

fn is_marked(app: &App, of: fn(String) -> Pick, id: &str) -> bool {
    // Asked of each row at each draw: most often there is no mark.
    !app.marked.is_empty() && app.marked.contains(&of(id.to_string()))
}

/// What comes before the name of a marked row: said without colours too.
fn mark() -> Span<'static> {
    Span::styled("✓ ", Style::new().fg(theme::get().accent).bold())
}

/// A project's cells: how it goes and since when, and its name; nothing of
/// what is in it.
fn project_cell(
    col: Col,
    project: &ProjectInfo,
    status: TaskStatus,
    app: &App,
    now: u64,
) -> Line<'static> {
    let dim = Style::new().fg(theme::get().muted);
    match col {
        Col::Status => status_cell(status, app.spin),
        Col::Age => match app.project_since(&project.id) {
            Some(since) => Line::styled(age(now.saturating_sub(since)), dim).right_aligned(),
            None => Line::default(),
        },
        Col::Task => {
            let style = match project.snooze {
                Some(_) => dim,
                None => Style::new().add_modifier(Modifier::BOLD),
            };
            let mut line = name_line(&project.name, app.filter.value(), style);
            line.spans.extend(until(project.snooze.as_deref()));
            line
        }
        Col::Branch if app.order == Order::Attention => Line::styled("project", dim),
        Col::Repo | Col::Branch | Col::Ctx | Col::Note => Line::default(),
    }
}

/// A task's row: its only member's, or for a task with several, its name
/// alone: a status belongs to an agent, and the members' rows below have
/// theirs. A snoozed one's name is dimmed, then comes the time it wakes, if
/// it has one.
fn task_cell(col: Col, task: &Task, app: &App, now: u64) -> Line<'static> {
    let mut line = own_task_cell(col, task, app, now);
    if col == Col::Task && is_marked(app, Pick::Task, &task.name) {
        line.spans.insert(0, mark());
    }
    line
}

fn own_task_cell(col: Col, task: &Task, app: &App, now: u64) -> Line<'static> {
    if col == Col::Task && task.snooze.is_some() {
        let dim = Style::new().fg(theme::get().muted);
        let mut line = name_line(&task.name, app.filter.value(), dim);
        line.spans.extend(until(task.snooze.as_ref()));
        return line;
    }
    if let [member] = &task.members[..] {
        return match col {
            Col::Task => name_line(&task.name, app.filter.value(), Style::new()),
            Col::Repo => Line::raw(member.info.repo.clone()),
            _ => member_cell(col, task, member, false, false, app, now),
        };
    }
    match col {
        Col::Task => name_line(
            &task.name,
            app.filter.value(),
            Style::new().add_modifier(Modifier::BOLD),
        ),
        Col::Repo => Line::raw(app::repo_group(task)),
        _ => Line::default(),
    }
}

/// A member's cells. `last`: the last of its task's members' rows;
/// `marked`: the member the keys act on.
fn member_cell(
    col: Col,
    task: &Task,
    member: &Member,
    last: bool,
    marked: bool,
    app: &App,
    now: u64,
) -> Line<'static> {
    let agent = member.agent_info.as_ref();
    match col {
        Col::Status => status_cell(task.member_status(member), app.spin),
        Col::Age => age_cell(task, member, now),
        Col::Task => {
            let tree = if last { "└" } else { "├" };
            let (mark, style) = if marked {
                ("▸", Style::new().add_modifier(Modifier::BOLD))
            } else {
                (" ", Style::new())
            };
            let mut line = name_line(&member.info.name, app.filter.value(), style);
            line.spans.splice(
                0..0,
                [
                    Span::styled(format!(" {tree}"), Style::new().fg(theme::get().subtle)),
                    Span::styled(mark, style),
                ],
            );
            line
        }
        Col::Repo => Line::default(),
        Col::Branch => branch_cell(member, app.branches.get(member.id())),
        Col::Ctx => agent
            .and_then(|a| a.context_percent)
            .map(context_display)
            .unwrap_or_default(),
        Col::Note => match agent {
            Some(agent) => agent_note(agent),
            None => match crate::health::problem(&member.info) {
                Some(problem) => Line::styled(problem, Style::new().fg(theme::get().bad)),
                None => Line::default(),
            },
        },
    }
}

/// A chat's cells: as a task's, its repository where a task has its branch
/// (in the REPO column attention first, the branch's then saying `chat`).
fn chat_cell(col: Col, chat: &Chat, app: &App, now: u64) -> Line<'static> {
    let dim = Style::new().fg(theme::get().muted);
    let agent = chat.agent.as_ref();
    match col {
        Col::Status => status_cell(chat.status(), app.spin),
        Col::Age => {
            let since = agent.and_then(|a| a.state_since).unwrap_or(chat.last());
            Line::styled(age(now.saturating_sub(since)), dim).right_aligned()
        }
        Col::Task => chat_name(chat, app, now, u16::MAX),
        Col::Repo => Line::raw(chat.info.repo.clone()),
        Col::Branch => match app.order {
            Order::Repo => Line::styled(chat.info.repo.clone(), dim),
            Order::Attention if app.is_supervisor(chat) => Line::styled("supervisor", dim),
            Order::Attention => Line::styled("chat", dim),
        },
        Col::Ctx => agent
            .and_then(|a| a.context_percent)
            .map(context_display)
            .unwrap_or_default(),
        // Without an agent: what it was last asked.
        Col::Note => match (agent, chat.last_prompt()) {
            (Some(agent), _) => agent_note(agent),
            (None, Some(prompt)) => Line::styled(one_line(prompt), dim),
            (None, None) => Line::default(),
        },
    }
}

/// A shell's cells: its name alone, then what it is doing, dim (no
/// status, time or context: a shell has none), on a branch below its
/// member for one in a worktree. Another has
/// its repository (else its directory) where a task has its branch (in the
/// REPO column attention first, the branch's then saying `shell`), as a
/// chat.
fn shell_cell(col: Col, shell: &ShellInfo, tree: Option<Branch>, app: &App) -> Line<'static> {
    let t = theme::get();
    let dim = Style::new().fg(t.muted);
    let Some(tree) = tree else {
        return match col {
            Col::Task => {
                let marked = is_marked(app, Pick::Shell, &shell.id).then(mark);
                Line::from_iter(marked.into_iter().chain(shell_name(shell)))
            }
            Col::Repo => Line::raw(crate::shell::where_(shell)),
            Col::Branch => match app.order {
                Order::Repo => Line::styled(crate::shell::where_(shell), dim),
                Order::Attention => Line::styled("shell", dim),
            },
            _ => Line::default(),
        };
    };
    if col != Col::Task {
        return Line::default();
    }
    // The task's branch going on past the member's row (in a task with
    // several), then the shell's own, as a member's.
    let trunk = match tree.member_last {
        None => "",
        Some(false) => " │",
        Some(true) => "  ",
    };
    let fork = if tree.last { "└" } else { "├" };
    let mut spans = vec![
        Span::styled(format!("{trunk} {fork}"), Style::new().fg(t.subtle)),
        Span::raw(" "),
    ];
    spans.extend(shell_name(shell));
    Line::from(spans)
}

/// A shell's label, then what it is doing (`shell::doing`), dim: `Shell #2
/// cargo test`, `logs  tail -f app.log`, `Shell #1  ~/src`.
fn shell_name(shell: &ShellInfo) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw(shell.label())];
    if let Some(doing) = crate::shell::doing(shell) {
        spans.push(Span::styled(
            format!("  {doing}"),
            Style::new().fg(theme::get().muted),
        ));
    }
    spans
}

/// A chat's name (the user's, else its session's title, else its id, dimmed)
/// and its mark, in `width` columns. The name is cut, never the mark: `◔` (in
/// its last day, the name dimmed) or `∞` (kept). A snoozed one's name is
/// dimmed; the time it wakes, if any, follows the mark, and all of it is then
/// cut as one. Before it all, `✓` when the user marked it.
fn chat_name(chat: &Chat, app: &App, now: u64, width: u16) -> Line<'static> {
    if !is_marked(app, Pick::Chat, &chat.info.id) {
        return own_chat_name(chat, app, now, width);
    }
    let mark = mark();
    let room = width.saturating_sub(mark.width() as u16);
    let mut line = own_chat_name(chat, app, now, room);
    line.spans.insert(0, mark);
    line
}

fn own_chat_name(chat: &Chat, app: &App, now: u64, width: u16) -> Line<'static> {
    let t = theme::get();
    let info = &chat.info;
    let closes = Closes::of(info, now);
    let mark = match closes {
        _ if closes.last_day() => Some(Span::styled("◔", Style::new().fg(t.warn))),
        Closes::Kept => Some(Span::styled("∞", Style::new().fg(t.muted))),
        _ => None,
    };
    let untitled = info.name.is_none() && info.title.is_none();
    let style = if untitled || closes.last_day() || info.snooze.is_some() {
        Style::new().fg(t.muted)
    } else {
        Style::new()
    };
    let mut name = name_line(&info.label(), app.filter.value(), style);
    if let Some(until) = until(info.snooze.as_deref()) {
        let mark = mark.into_iter().flat_map(|mark| [Span::raw(" "), mark]);
        name.spans.extend(mark.chain([until]));
        return ellipsize(name, width);
    }
    let Some(mark) = mark else {
        return ellipsize(name, width);
    };
    let mut line = ellipsize(name, width.saturating_sub(2));
    line.spans.extend([Span::raw(" "), mark]);
    line
}

/// A status: its mark and name; a working agent's mark turns (`spin`: the
/// frame).
pub(super) fn status_cell(status: TaskStatus, spin: Option<usize>) -> Line<'static> {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let (text, color) = status_display(&status);
    if let (TaskStatus::Run, Some(frame)) = (status, spin) {
        let name = text.split_once(' ').map_or(text, |(_, name)| name);
        return Line::styled(
            format!("{} {name}", FRAMES[frame % FRAMES.len()]),
            Style::new().fg(if theme::get().rainbow {
                theme::rainbow(0, frame * 3)
            } else {
                color
            }),
        );
    }
    let style = Style::new().fg(color);
    match status {
        // What needs the user stands out.
        TaskStatus::Block | TaskStatus::Question | TaskStatus::Error | TaskStatus::Ready => {
            Line::styled(text, style.add_modifier(Modifier::BOLD))
        }
        _ => Line::styled(text, style),
    }
}

/// How long the member has been in its state: its agent's, else since the
/// task's last activity (idle for so long).
fn age_cell(task: &Task, member: &Member, now: u64) -> Line<'static> {
    let since = match &member.agent_info {
        Some(agent) => agent.state_since,
        None => task.last_activity,
    };
    match since {
        Some(since) => Line::styled(
            age(now.saturating_sub(since)),
            Style::new().fg(theme::get().muted),
        )
        .right_aligned(),
        None => Line::default(),
    }
}

/// The member's branch against the one its work goes to (its project's, else
/// the default one): `↑` commits ahead, `↓` behind, `*` paths with
/// uncommitted changes, `merged` when its commits are all there, `=` none of
/// these; `…` until git was asked, `?` when it could not tell. Nothing for a
/// gone worktree (its status says so).
fn branch_cell(member: &Member, observation: Option<&Observation>) -> Line<'static> {
    let dim = Style::new().fg(theme::get().muted);
    if member.is_unhealthy() {
        return Line::default();
    }
    let state = match observation.and_then(|o| o.state.as_ref()) {
        None => return Line::styled("…", dim),
        Some(Err(_)) => return Line::styled("?", dim),
        Some(Ok(state)) => state,
    };
    let mut parts = Vec::new();
    if state.ahead > 0 {
        parts.push(Span::styled(
            format!("↑{}", state.ahead),
            Style::new().fg(theme::get().ok),
        ));
    }
    if state.behind > 0 {
        parts.push(Span::styled(format!("↓{}", state.behind), dim));
    }
    if state.uncommitted > 0 {
        parts.push(Span::styled(
            format!("*{}", state.uncommitted),
            Style::new().fg(theme::get().warn),
        ));
    }
    // Last: a narrow column cuts it, not the counts.
    if state.merged {
        parts.push(Span::styled("merged", dim));
    }
    if parts.is_empty() {
        return Line::styled("=", dim);
    }
    let mut spans = Vec::new();
    for part in parts {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(part);
    }
    Line::from(spans)
}

/// What an agent waits on, on one line: the permission or question, what it
/// is not done with in the background, why its turn failed or what auto mode
/// refused, the start of its last message. Dim when that is with the chat that
/// supervises its project.
fn agent_note(agent: &AgentInfo) -> Line<'static> {
    let dim = Style::new().fg(theme::get().muted);
    if agent.is_busy() {
        let left = background::line(agent.detail.background.as_ref(), Clock::system());
        return Line::styled(one_line(&left.unwrap_or_default()), dim);
    }
    if let Some((text, color)) = agent_detail_line(agent.state, &agent.detail) {
        return match agent.detail.with_supervisor {
            true => Line::styled(format!("supervisor · {}", one_line(&text)), dim),
            false => Line::styled(one_line(&text), Style::new().fg(color)),
        };
    }
    match (&agent.detail.last_message, agent.state) {
        (Some(message), AgentState::Ready) => Line::styled(one_line(first_line(message)), dim),
        _ => Line::default(),
    }
}

/// `line` cut to `width` columns, ending with `…` when cut.
pub(super) fn ellipsize(line: Line<'static>, width: u16) -> Line<'static> {
    let width = width as usize;
    if line.width() <= width {
        return line;
    }
    let mut left = width.saturating_sub(1);
    let mut spans = Vec::new();
    let mut last_style = Style::new();
    for span in line.spans {
        last_style = span.style;
        let mut text = String::new();
        for c in span.content.chars() {
            let w = Span::raw(c.to_string()).width();
            if w > left {
                left = 0;
                break;
            }
            left -= w;
            text.push(c);
        }
        spans.push(Span::styled(text, span.style));
        if left == 0 {
            break;
        }
    }
    if width > 0 {
        spans.push(Span::styled("…", last_style));
    }
    Line::from(spans).style(line.style)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsizing_keeps_styles_and_width() {
        let line = Line::from(vec![
            Span::raw("ab"),
            Span::styled("cdef", Style::new().fg(theme::get().bad)),
        ]);
        let cut = ellipsize(line.clone(), 4);
        assert_eq!(cut.width(), 4);
        assert_eq!(cut.to_string(), "abc…");
        assert_eq!(cut.spans.last().unwrap().style.fg, Some(theme::get().bad));
        assert_eq!(ellipsize(line.clone(), 6).to_string(), "abcdef");
        assert_eq!(ellipsize(Line::raw("漢字漢字"), 5).to_string(), "漢字…");
    }
}
