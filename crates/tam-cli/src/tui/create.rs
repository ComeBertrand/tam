//! A new task, or new members of one (`n`), made off the event loop: the
//! daemon creates the worktrees, `.tam.toml` init runs (`auto_init`), then
//! an agent starts in each new member. That is seconds with a large
//! checkout or init commands: the dashboard keeps drawing and taking keys
//! meanwhile, its status line saying what is being made (`App::progress`).
//! The task shows up through the daemon's events, like any other; how its
//! creation ended comes back as a [`Created`] (`App::task_created`).

use std::path::PathBuf;
use std::time::Duration;

use tam_daemon::activity::Phases;
use tam_proto::SessionChoice;
use tokio::sync::mpsc::UnboundedSender;

use super::app::{App, Mode};
use crate::client::Client;
use crate::{names, repos};

/// How a creation ended.
pub struct Created {
    pub task: String,
    /// New members of an existing task.
    pub join: bool,
    /// The repositories asked for.
    pub repos: usize,
    /// Each step's time (`create`, `init`, `start`).
    pub steps: Phases,
    pub ended: Ended,
}

pub enum Ended {
    /// Created; its agents started, but `failed` of them. `init`: the
    /// lines of a notice saying how `.tam.toml` init failed (empty: it did
    /// not).
    Done {
        status: String,
        failed: usize,
        init: Vec<String>,
    },
    /// A notice says why (and what is left behind, if anything).
    Failed { title: String, lines: Vec<String> },
}

/// Create the task `name` (members of it, if it exists; empty: a new task
/// of a generated name) in the repositories `dirs` (main checkouts, each
/// once), off the event loop: the outcome is sent on `done`.
pub fn start(app: &mut App, name: String, dirs: Vec<PathBuf>, done: &UnboundedSender<Created>) {
    let name = match name.is_empty() {
        true => generated_name(app, &dirs),
        false => name,
    };
    // Not in the list yet, so it would be made twice: the second refused.
    if app.being_made(&name) {
        app.set_status(
            format!("'{name}' is still being made: add to it once it is"),
            Duration::from_secs(5),
        );
        return;
    }
    let join = app.tasks.iter().any(|t| t.name == name);
    app.creating.push((name.clone(), join));
    let done = done.clone();
    tokio::spawn(async move {
        let created = create(name, dirs, join).await;
        let _ = done.send(created);
    });
}

/// A name for a new task in `dirs` (see `names`): no task's, nor one being
/// made. Git lists the repositories' branches: milliseconds, on the event
/// loop.
fn generated_name(app: &App, dirs: &[PathBuf]) -> String {
    // A config that cannot be read fails the creation itself.
    let config = tam_worktree::config::load_config().unwrap_or_default();
    names::for_task(dirs, &config, |name| {
        app.tasks.iter().any(|t| t.name == name) || app.being_made(name)
    })
}

async fn create(name: String, dirs: Vec<PathBuf>, join: bool) -> Created {
    let mut steps = Phases::start();
    let repos = dirs.len();
    let ended = run(&name, dirs, join, &mut steps)
        .await
        .unwrap_or_else(|e| Ended::Failed {
            title: match join {
                true => "Add Failed",
                false => "Create Failed",
            }
            .into(),
            // E.g. what a failed worktree left behind: the whole message.
            lines: format!("{e:#}").lines().map(str::to_string).collect(),
        });
    Created {
        task: name,
        join,
        repos,
        steps,
        ended,
    }
}

/// The steps, each timed in `steps`.
async fn run(
    name: &str,
    dirs: Vec<PathBuf>,
    join: bool,
    steps: &mut Phases,
) -> anyhow::Result<Ended> {
    let wt_config = tam_worktree::config::load_config()?;
    let auto_init = wt_config.auto_init;
    let count = dirs.len();
    let members = repos::new_members(&dirs, name, &wt_config);
    // The event loop's connection is its own: requests and events in turn.
    let mut client = Client::connect().await?;
    let task = client.create_members(name, members, None, join).await;
    steps.mark("create");
    let task = task?;
    // The new members joined last.
    let new = &task.members[task.members.len().saturating_sub(count)..];
    let mut init = Vec::new();
    if auto_init {
        let worktrees: Vec<(String, PathBuf)> = new
            .iter()
            .map(|m| (task.member_label(m), m.dir.clone()))
            .collect();
        init = off_thread(move || init_quietly(worktrees))
            .await
            .unwrap_or_default();
        steps.mark("init");
    }

    let mut spawn_errors = Vec::new();
    for member in new {
        let started = client
            .run_agent(&member.id, SessionChoice::New, None, vec![])
            .await;
        if let Err(e) = started {
            spawn_errors.push(format!("{}: {e:#}", task.member_label(member)));
        }
    }
    steps.mark("start");
    let what = match (join, new) {
        (false, [_]) => format!("Created+started '{name}'"),
        (false, _) => format!("Created+started '{name}' in {} repositories", new.len()),
        (true, _) => {
            let labels: Vec<String> = new.iter().map(|m| task.member_label(m)).collect();
            format!("Added+started {}", labels.join(", "))
        }
    };
    let failed = spawn_errors.len();
    let mut status = match failed {
        0 => what,
        _ => format!("{what}; spawn error: {}", spawn_errors.join("; ")),
    };
    if !init.is_empty() {
        status.push_str("; init failed");
    }
    Ok(Ended::Done {
        status,
        failed,
        init,
    })
}

/// `.tam.toml` init in each of `worktrees` (labelled), printing nothing:
/// the dashboard is on the terminal. The lines of a notice for those it
/// failed in, each failure's first line after its member's label (a
/// command's output follows it).
pub fn init_quietly(worktrees: Vec<(String, PathBuf)>) -> Vec<String> {
    let mut lines = Vec::new();
    for (label, dir) in worktrees {
        if let Err(e) = tam_worktree::init::run_quiet(&dir) {
            let message = format!("{e:#}");
            let mut failure = message.lines();
            lines.push(format!("{label}: {}", failure.next().unwrap_or_default()));
            lines.extend(failure.map(str::to_string));
        }
    }
    lines
}

/// `f` on a thread of its own (init commands): quitting the dashboard
/// never waits for it, as the runtime would for a blocking task. `None` if
/// it panicked.
async fn off_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.await.ok()
}

impl App {
    /// A creation ended (see [`start`]): the status line says so, or a
    /// notice says why it failed (or how its init did), once the list has
    /// the keys (not over what is being typed or answered: see
    /// `show_deferred_notice`). A notice cancels a quit waiting for it (see
    /// [`App::quit`]): it is to be read.
    pub fn task_created(&mut self, created: Created) {
        if let Some(i) = self.creating.iter().position(|(n, _)| *n == created.task) {
            self.creating.remove(i);
        }
        match created.ended {
            // A quit waiting for the others keeps saying so.
            Ended::Done { ref init, .. } if self.quitting && init.is_empty() => {}
            Ended::Done {
                status,
                failed,
                init,
            } => {
                let shown = if failed == 0 && init.is_empty() { 3 } else { 5 };
                self.set_status(status, Duration::from_secs(shown));
                if !init.is_empty() {
                    self.quitting = false;
                    self.deferred_notices
                        .push_back(("Init Failed".into(), init));
                }
            }
            Ended::Failed { title, lines } => {
                self.quitting = false;
                let first = lines.first().map(String::as_str).unwrap_or_default();
                self.set_status(format!("{title}: {first}"), Duration::from_secs(10));
                self.deferred_notices.push_back((title, lines));
            }
        }
    }

    /// `q` (or ctrl-c): `true` to quit now. While tasks are being made,
    /// once they are instead ([`App::quit_due`]): quitting would cut a
    /// creation off, leaving a task without its agents, its init half run,
    /// or none. `q` again quits at once.
    pub fn quit(&mut self) -> bool {
        if self.creating.is_empty() || self.quitting {
            return true;
        }
        self.quitting = true;
        // What the status line says now (`progress`).
        self.status = None;
        false
    }

    /// A quit waited for the tasks being made: they are.
    pub fn quit_due(&self) -> bool {
        self.quitting && self.creating.is_empty()
    }

    /// Whether the task `name` is being made, or members added to it: the
    /// creation starts their agents.
    pub fn being_made(&self, name: &str) -> bool {
        self.creating.iter().any(|(n, _)| n == name)
    }

    /// Whether members are being added to the existing task `name` (not
    /// made with it): the creation starts the new members' agents only.
    pub fn being_joined(&self, name: &str) -> bool {
        self.creating.iter().any(|(n, join)| n == name && *join)
    }

    /// What the status line says while tasks are being made, when it has
    /// nothing else to say.
    pub fn progress(&self) -> Option<String> {
        if self.creating.is_empty() {
            return None;
        }
        if self.quitting {
            let names: Vec<String> = self
                .creating
                .iter()
                .map(|(n, _)| format!("'{n}'"))
                .collect();
            let verb = if names.len() == 1 { "is" } else { "are" };
            return Some(format!(
                "Quitting once {} {verb} made (q again quits now)",
                names.join(", ")
            ));
        }
        // "Creating 'a', adding to 'b'…": what each one is.
        let what: Vec<String> = self
            .creating
            .iter()
            .enumerate()
            .map(|(i, (name, join))| match (i, join) {
                (0, false) => format!("Creating '{name}'"),
                (0, true) => format!("Adding to '{name}'"),
                (_, false) => format!("'{name}'"),
                (_, true) => format!("adding to '{name}'"),
            })
            .collect();
        Some(format!("{}…", what.join(", ")))
    }

    /// The notice of a creation that failed, once the list has the keys
    /// (it ran while one typed into the pane, a prompt or a dialog); the
    /// next one once it is closed.
    pub fn show_deferred_notice(&mut self) {
        let in_list = matches!(self.mode, Mode::Normal) && !self.filter_active;
        if !in_list {
            return;
        }
        if let Some((title, lines)) = self.deferred_notices.pop_front() {
            // The notice says it.
            self.status = None;
            self.mode = Mode::Notice { title, lines };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> Created {
        Created {
            task: "fix-api".into(),
            join: false,
            repos: 1,
            steps: Phases::start(),
            ended: Ended::Failed {
                title: "Create Failed".into(),
                lines: vec!["cannot create task 'fix-api': taken".into(), "more".into()],
            },
        }
    }

    fn done(task: &str) -> Created {
        Created {
            task: task.into(),
            ended: Ended::Done {
                status: format!("Created+started '{task}'"),
                failed: 0,
                init: vec![],
            },
            ..failed()
        }
    }

    fn notice(app: &App) -> Option<(&str, &[String])> {
        match &app.mode {
            Mode::Notice { title, lines } => Some((title, lines)),
            _ => None,
        }
    }

    #[test]
    fn the_status_line_says_what_is_being_made() {
        let mut app = App::new();
        assert_eq!(app.progress(), None);
        app.creating.push(("fix-api".into(), false));
        assert_eq!(app.progress().as_deref(), Some("Creating 'fix-api'…"));
        // Behind a status of its own, which it outlives.
        app.set_status("Copied 3 lines".into(), Duration::from_secs(3));
        assert_eq!(app.status_line().as_deref(), Some("Copied 3 lines"));
        app.status = None;
        assert_eq!(app.status_line().as_deref(), Some("Creating 'fix-api'…"));

        app.creating.push(("dark-mode".into(), true));
        let both = Some("Creating 'fix-api', adding to 'dark-mode'…");
        assert_eq!(app.progress().as_deref(), both);
        app.creating.push(("ux".into(), false));
        let three = Some("Creating 'fix-api', adding to 'dark-mode', 'ux'…");
        assert_eq!(app.progress().as_deref(), three);
        app.creating.truncate(2);
        app.creating.remove(0);
        assert_eq!(app.progress().as_deref(), Some("Adding to 'dark-mode'…"));
        // Not over a dialog's keys, nor the pane's.
        app.mode = Mode::Help;
        assert_eq!(app.status_line(), None);
    }

    #[test]
    fn an_empty_name_is_a_generated_one() {
        let mut app = App::new();
        app.creating.push(("x".into(), false));
        for _ in 0..50 {
            let name = generated_name(&app, &[]);
            assert!(crate::names::is_generated(&name), "{name}");
        }
        // Not one being made.
        let first = generated_name(&app, &[]);
        app.creating.push((first.clone(), false));
        for _ in 0..50 {
            assert_ne!(generated_name(&app, &[]), first);
        }
    }

    #[test]
    fn a_name_being_made_is_not_made_again() {
        let (done, mut created) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        start(&mut app, "fix-api".into(), vec![], &done);
        assert_eq!(app.creating.len(), 1);
        let status = app.status_message().unwrap();
        assert!(
            status.starts_with("'fix-api' is still being made"),
            "{status}"
        );
        assert!(created.try_recv().is_err(), "nothing started");
    }

    #[test]
    fn a_creation_that_failed_shows_its_notice_in_the_list() {
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        app.task_created(failed());
        // The loop shows it before its next draw.
        app.show_deferred_notice();
        let (title, lines) = notice(&app).expect("a notice");
        assert_eq!(title, "Create Failed");
        assert_eq!(lines.len(), 2);
        assert!(app.deferred_notices.is_empty());
        // Nothing left behind it once it is closed.
        assert_eq!(app.status_line(), None);
    }

    #[test]
    fn creations_that_failed_show_their_notices_one_after_another() {
        let mut app = App::new();
        app.mode = Mode::Help;
        app.task_created(failed());
        let other = Created {
            ended: Ended::Failed {
                title: "Add Failed".into(),
                lines: vec!["worktree left at /w/api--x".into()],
            },
            ..failed()
        };
        app.task_created(other);
        app.mode = Mode::Normal;
        app.show_deferred_notice();
        assert_eq!(notice(&app).expect("the first").0, "Create Failed");
        // Closed: the next one.
        app.mode = Mode::Normal;
        app.show_deferred_notice();
        assert_eq!(notice(&app).expect("the second").0, "Add Failed");
        assert!(app.deferred_notices.is_empty());
    }

    #[test]
    fn a_creation_that_failed_waits_for_the_list_while_typing() {
        let mut app = App::new();
        app.mode = Mode::Terminal {
            agent: "m-1".into(),
        };
        app.task_created(failed());
        app.show_deferred_notice();
        // The pane keeps the keyboard; the status line says it failed.
        assert!(matches!(app.mode, Mode::Terminal { .. }));
        let status = app.status_message().unwrap().to_string();
        assert!(
            status.starts_with("Create Failed: cannot create"),
            "{status}"
        );

        // Typing in the filter is no place for it either.
        app.mode = Mode::Normal;
        app.filter_active = true;
        app.show_deferred_notice();
        assert!(notice(&app).is_none());

        app.filter_active = false;
        app.show_deferred_notice();
        assert_eq!(notice(&app).expect("the notice").0, "Create Failed");
        assert!(app.deferred_notices.is_empty());
    }

    #[test]
    fn a_creation_done_says_so_in_the_status_line() {
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        app.task_created(done("fix-api"));
        assert_eq!(app.status_message(), Some("Created+started 'fix-api'"));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.creating.is_empty());
        assert_eq!(app.progress(), None);
    }

    #[test]
    fn quitting_waits_for_the_tasks_being_made() {
        let mut app = App::new();
        assert!(app.quit(), "nothing being made: at once");

        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        app.creating.push(("dark-mode".into(), false));
        app.set_status("Copied 3 lines".into(), Duration::from_secs(3));
        assert!(!app.quit());
        let status = app.status_line().unwrap();
        assert!(
            status.starts_with("Quitting once 'fix-api', 'dark-mode' are made"),
            "{status}"
        );
        // Once the last one is made; meanwhile, it still says so.
        app.task_created(done("fix-api"));
        assert!(!app.quit_due());
        let status = app.status_line().unwrap();
        assert!(
            status.starts_with("Quitting once 'dark-mode' is made"),
            "{status}"
        );
        app.task_created(done("dark-mode"));
        assert!(app.quit_due());

        // `q` again: now.
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        assert!(!app.quit());
        assert!(app.quit());

        // A failure is read first: no quitting on its notice.
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        assert!(!app.quit());
        app.task_created(failed());
        assert!(!app.quit_due());
        assert!(app.quit(), "nothing being made any more");

        // So is an init's.
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        assert!(!app.quit());
        app.task_created(init_failed());
        assert!(!app.quit_due());
    }

    fn init_failed() -> Created {
        Created {
            ended: Ended::Done {
                status: "Created+started 'fix-api'; init failed".into(),
                failed: 0,
                init: vec!["fix-api: command failed (exit 1): npm ci".into()],
            },
            ..done("fix-api")
        }
    }

    #[test]
    fn an_init_that_failed_shows_its_notice() {
        let mut app = App::new();
        app.creating.push(("fix-api".into(), false));
        app.task_created(init_failed());
        let status = app.status_message().unwrap();
        assert_eq!(status, "Created+started 'fix-api'; init failed");
        app.show_deferred_notice();
        let (title, lines) = notice(&app).expect("a notice");
        assert_eq!(title, "Init Failed");
        assert_eq!(lines, ["fix-api: command failed (exit 1): npm ci"]);
        assert!(app.creating.is_empty());
    }

    #[test]
    fn init_quietly_labels_each_failure() {
        let git = |dir: &std::path::Path, args: &[&str]| {
            let ok = tam_worktree::git::command()
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let mut worktrees = Vec::new();
        for (repo, commands) in [("api", "['echo ok']"), ("web", "['echo why; exit 2']")] {
            let dir = tmp.path().join(repo);
            std::fs::create_dir(&dir).unwrap();
            git(&dir, &["init", "-q"]);
            let config = format!("[init]\ncommands = {commands}\n");
            std::fs::write(dir.join(".tam.toml"), config).unwrap();
            worktrees.push((format!("x/{repo}"), dir));
        }
        assert_eq!(
            init_quietly(worktrees),
            ["x/web: command failed (exit 2): echo why; exit 2", "  why"]
        );
    }
}
