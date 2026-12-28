//! What still goes on after an agent's turn (#114), in words, for `tam wait`,
//! `tam result`, `tam peers` and the dashboard. The daemon says what it is
//! and whether it holds the end of the turn (`tam_proto::Background`).

use tam_proto::{Background, BackgroundWork};

use crate::when::{self, Clock};

/// What goes on, on one line: `in the background: Run the tests · 2 more`.
/// `None` when nothing does.
pub fn line(background: Option<&Background>, clock: Clock) -> Option<String> {
    let (first, more) = background?.work.split_first()?;
    let mut line = format!("in the background: {}", one(first, clock));
    if !more.is_empty() {
        line.push_str(&format!(" · {} more", more.len()));
    }
    Some(line)
}

/// `Run the tests`; `wake-up 14:05: check the deploy` for what comes at a
/// time.
fn one(work: &BackgroundWork, clock: Clock) -> String {
    let kind = match work.kind.as_str() {
        "wakeup" => "wake-up",
        "schedule" => "schedule",
        _ => return work.summary.clone(),
    };
    let at = work.at.map(|at| format!(" {}", when::show(at, clock)));
    format!("{kind}{}: {}", at.unwrap_or_default(), work.summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_one_line() {
        let clock = Clock {
            now: 14 * 3600,
            offset: |_| 0,
        };
        let work = |kind: &str, summary: &str, at| BackgroundWork {
            kind: kind.into(),
            summary: summary.into(),
            at,
        };
        let line_of = |work: Vec<BackgroundWork>| {
            let background = Background { busy: true, work };
            line(Some(&background), clock)
        };
        assert_eq!(line(None, clock), None);
        assert_eq!(line_of(Vec::new()), None);
        let tests = work("shell", "Run the tests", None);
        assert_eq!(
            line_of(vec![tests.clone()]).unwrap(),
            "in the background: Run the tests"
        );
        let wakeup = work("wakeup", "check the deploy", Some(14 * 3600 + 300));
        assert_eq!(
            line_of(vec![wakeup.clone()]).unwrap(),
            "in the background: wake-up 14:05: check the deploy"
        );
        assert_eq!(
            line_of(vec![tests, wakeup.clone(), wakeup]).unwrap(),
            "in the background: Run the tests · 2 more"
        );
        assert_eq!(
            line_of(vec![work("schedule", "say hi", None)]).unwrap(),
            "in the background: schedule: say hi"
        );
    }
}
