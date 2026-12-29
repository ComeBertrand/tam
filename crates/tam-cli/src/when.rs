//! When a snooze ends: what the user types (`tam snooze fix monday`, the
//! dashboard's `z`), and how tam shows it. A day starts at 09:00, in the
//! local time zone.

use tam_daemon::clock::{civil, days_from_civil, local_offset};

const DAY: i64 = 86_400;
/// When a day named without a time starts.
const MORNING: i64 = 9 * 3600;

/// From Sunday; 1970-01-01, day 0, was a Thursday.
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// The time now and the local time zone: given to what follows, not read by
/// it, so that tests can say what a text means at a given time.
#[derive(Clone, Copy)]
pub struct Clock {
    /// Unix time, in seconds.
    pub now: u64,
    /// Seconds east of UTC at a Unix time.
    pub offset: fn(i64) -> i64,
}

impl Clock {
    pub fn system() -> Self {
        Self {
            now: crate::task::now(),
            offset: local_offset,
        }
    }

    /// The local day (since 1970-01-01) and the seconds into it at `at`.
    fn local(self, at: u64) -> (i64, i64) {
        let at = at as i64;
        let local = at + (self.offset)(at);
        (local.div_euclid(DAY), local.rem_euclid(DAY))
    }

    /// The Unix time of a local day and seconds into it.
    fn at(self, day: i64, secs: i64) -> Option<u64> {
        let local = day.checked_mul(DAY)?.checked_add(secs)?;
        // The offset must be the one at the time being computed. A first guess
        // of that time gives it, except within the hour of a clock change.
        let guess = local - (self.offset)(local);
        u64::try_from(local - (self.offset)(guess)).ok()
    }
}

/// The time a text names, `None` for an empty one (no end). `Err` says why
/// it is none, for the user.
///
/// - `30m`, `3h`: from now;
/// - `tomorrow`, `monday` (the next one), `3d`, `2w`, `2027-01-04`: that
///   day at 09:00, or at a time that follows (`monday 14:00`);
/// - `14:00`: today, tomorrow when that is past.
pub fn parse(text: &str, clock: Clock) -> Result<Option<u64>, String> {
    let lower = text.to_lowercase();
    let mut words: Vec<String> = lower.split_whitespace().map(str::to_string).collect();
    // `3 hours`, as `3hours`.
    if words.len() > 1 && words[0].bytes().all(|b| b.is_ascii_digit()) {
        let number = words.remove(0);
        words[0].insert_str(0, &number);
    }
    let (today, elapsed) = clock.local(clock.now);
    let at = match &words[..] {
        [] => return Ok(None),
        [one] => match (time(one), amount(one)) {
            (Some(secs), _) => clock.at(today + i64::from(secs <= elapsed), secs),
            (_, Some((n, unit @ (60 | 3600)))) => n
                .checked_mul(unit)
                .and_then(|secs| clock.now.checked_add_signed(secs)),
            _ => match one.split_once('t').map(|(d, t)| (date(d), time(t))) {
                // `2027-01-04T14:00`.
                Some((Some(day), Some(secs))) => clock.at(day, secs),
                _ => day(one, today).and_then(|day| clock.at(day, MORNING)),
            },
        },
        [one, at] => match (day(one, today), time(at)) {
            (Some(day), Some(secs)) => clock.at(day, secs),
            _ => None,
        },
        _ => None,
    };
    match at {
        Some(at) if at > clock.now => Ok(Some(at)),
        Some(_) => Err(format!("'{text}' is in the past")),
        None => Err(format!(
            "'{text}' is no time: use 3h, 3d, tomorrow, monday, 2027-01-04 or 14:00 (a day \
             may have a time: monday 14:00)"
        )),
    }
}

fn day(word: &str, today: i64) -> Option<i64> {
    let weekday = |name: &&str| word.len() >= 3 && name.starts_with(word);
    match word {
        "today" => return Some(today),
        "tomorrow" => return Some(today + 1),
        _ => {}
    }
    if let Some(wanted) = WEEKDAYS.iter().position(weekday) {
        // The next one: a week from today when it is today's.
        let ahead = (wanted as i64 - weekday_of(today) - 1).rem_euclid(7) + 1;
        return Some(today + ahead);
    }
    match amount(word) {
        Some((n, unit)) if unit >= DAY => Some(today + n.checked_mul(unit / DAY)?),
        Some(_) => None,
        None => date(word),
    }
}

fn weekday_of(day: i64) -> i64 {
    (day + 4).rem_euclid(7)
}

/// `3h`, `3hours`: a number, and its unit in seconds.
fn amount(word: &str) -> Option<(i64, i64)> {
    let digits = word.find(|c: char| !c.is_ascii_digit())?;
    let (number, unit) = word.split_at(digits);
    let unit = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => DAY,
        "w" | "week" | "weeks" => 7 * DAY,
        _ => return None,
    };
    // A number over `u32` is refused: no snooze is that long.
    Some((number.parse::<u32>().ok()?.into(), unit))
}

/// `14:00`: seconds into the day.
fn time(word: &str) -> Option<i64> {
    let (hour, minute) = word.split_once(':')?;
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (h, m): (i64, i64) = (number(hour)?, number(minute)?);
    (h < 24 && m < 60 && minute.len() == 2).then_some(h * 3600 + m * 60)
}

/// `2027-01-04`: the day.
fn date(word: &str) -> Option<i64> {
    let mut parts = word.split('-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || y.len() != 4 {
        return None;
    }
    let (y, m, d) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let valid = (1..=12).contains(&m) && (1..=31).contains(&d);
    let day = valid.then(|| days_from_civil(y, m, d))?;
    // No 30 February.
    (civil(day) == (y, m, d)).then_some(day)
}

/// A time to come, as short as is clear: `18:00` today, `tomorrow 09:00`,
/// `Mon 09:00` within a week, else its date.
pub fn show(at: u64, clock: Clock) -> String {
    let (day, secs) = clock.local(at);
    let (today, _) = clock.local(clock.now);
    let time = format!("{:02}:{:02}", secs / 3600, secs / 60 % 60);
    match day - today {
        0 => time,
        1 => format!("tomorrow {time}"),
        2..=6 => {
            let name = WEEKDAYS[weekday_of(day) as usize];
            format!("{}{} {time}", name[..1].to_uppercase(), &name[1..3])
        }
        _ => {
            let (y, m, d) = civil(day);
            format!("{y}-{m:02}-{d:02} {time}")
        }
    }
}

/// When a snooze ends, for a list: [`show`], or `no end`.
pub fn wakes(snooze: &tam_proto::Snooze, clock: Clock) -> String {
    snooze
        .until
        .map_or_else(|| "no end".into(), |at| show(at, clock))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two hours east of UTC until 2026-10-25 01:00 UTC, then one: Paris.
    fn paris(at: i64) -> i64 {
        let winter = days_from_civil(2026, 10, 25) * DAY + 3600;
        if at < winter {
            7200
        } else {
            3600
        }
    }

    /// The clock in Paris at a local date and time.
    fn at(date: (i64, u32, u32), hour: i64, minute: i64) -> Clock {
        let clock = Clock {
            now: 0,
            offset: paris,
        };
        let (y, m, d) = date;
        let now = clock
            .at(days_from_civil(y, m, d), hour * 3600 + minute * 60)
            .unwrap();
        Clock { now, ..clock }
    }

    fn unix(date: (i64, u32, u32), hour: i64, minute: i64) -> u64 {
        at(date, hour, minute).now
    }

    #[test]
    fn what_a_text_means() {
        // A Monday, 15:30.
        let clock = at((2026, 12, 28), 15, 30);
        assert_eq!(clock.now % 60, 0);
        assert_eq!(unix((1970, 1, 1), 1 + 1, 0), 0, "two hours east in 1970");
        for (text, expected) in [
            ("30m", clock.now + 1800),
            ("3h", clock.now + 3 * 3600),
            ("3 hours", clock.now + 3 * 3600),
            ("1 Hour", clock.now + 3600),
            // From the morning on: days are not 24 hours from now.
            ("1d", unix((2026, 12, 29), 9, 0)),
            ("3d", unix((2026, 12, 31), 9, 0)),
            ("3 days 14:00", unix((2026, 12, 31), 14, 0)),
            ("2w", unix((2027, 1, 11), 9, 0)),
            ("tomorrow", unix((2026, 12, 29), 9, 0)),
            ("Tomorrow 8:05", unix((2026, 12, 29), 8, 5)),
            ("today 18:00", unix((2026, 12, 28), 18, 0)),
            // The next one, never today.
            ("monday", unix((2027, 1, 4), 9, 0)),
            ("tue", unix((2026, 12, 29), 9, 0)),
            ("sunday", unix((2027, 1, 3), 9, 0)),
            ("thurs 14:00", unix((2026, 12, 31), 14, 0)),
            ("2027-01-04", unix((2027, 1, 4), 9, 0)),
            ("2027-01-04 23:59", unix((2027, 1, 4), 23, 59)),
            ("2027-01-04T07:30", unix((2027, 1, 4), 7, 30)),
            ("2028-02-29", unix((2028, 2, 29), 9, 0)),
            // Still ahead today, else tomorrow.
            ("18:00", unix((2026, 12, 28), 18, 0)),
            ("15:30", unix((2026, 12, 29), 15, 30)),
            ("9:00", unix((2026, 12, 29), 9, 0)),
        ] {
            assert_eq!(parse(text, clock), Ok(Some(expected)), "{text}");
        }
        assert_eq!(parse("", clock), Ok(None));
        assert_eq!(parse("  ", clock), Ok(None));
    }

    #[test]
    fn what_names_no_time_to_come() {
        let clock = at((2026, 12, 28), 15, 30);
        for past in [
            "today",
            "today 15:30",
            "2026-12-28",
            "2020-01-01 10:00",
            "0m",
            "0h",
        ] {
            let e = parse(past, clock).unwrap_err();
            assert!(e.contains("in the past"), "{past}: {e}");
        }
        for none in [
            "soon",
            "mo",
            "3",
            "3x",
            "-3h",
            "24:00",
            "12:60",
            "12:5",
            "9am",
            "2027-13-01",
            "2027-02-30",
            "27-01-04",
            "3h 14:00",
            "monday tuesday",
            "monday 14:00 sharp",
            "99999999999h",
            "14:00 monday",
            "h",
            "d",
        ] {
            let e = parse(none, clock).unwrap_err();
            assert!(e.contains("is no time") && e.contains(none), "{none}: {e}");
        }
    }

    #[test]
    fn days_start_at_nine_across_a_clock_change() {
        // The Saturday before the clocks go back.
        let clock = at((2026, 10, 24), 20, 0);
        let sunday = parse("tomorrow", clock).unwrap().unwrap();
        assert_eq!(sunday, unix((2026, 10, 25), 9, 0));
        // An hour more than the clock says.
        assert_eq!(sunday - clock.now, 14 * 3600);
        assert_eq!(show(sunday, clock), "tomorrow 09:00");
    }

    #[test]
    fn a_time_is_shown_as_short_as_is_clear() {
        let clock = at((2026, 12, 28), 15, 30);
        for (at, shown) in [
            (unix((2026, 12, 28), 18, 0), "18:00"),
            (unix((2026, 12, 29), 9, 0), "tomorrow 09:00"),
            (unix((2026, 12, 30), 9, 0), "Wed 09:00"),
            (unix((2027, 1, 3), 14, 5), "Sun 14:05"),
            // Next Monday would read as today's.
            (unix((2027, 1, 4), 9, 0), "2027-01-04 09:00"),
            (unix((2026, 12, 27), 9, 0), "2026-12-27 09:00"),
        ] {
            assert_eq!(show(at, clock), shown);
        }
        let snooze = |until| tam_proto::Snooze { at: 0, until };
        assert_eq!(wakes(&snooze(None), clock), "no end");
        assert_eq!(wakes(&snooze(Some(clock.now + 60)), clock), "15:31");
    }
}
