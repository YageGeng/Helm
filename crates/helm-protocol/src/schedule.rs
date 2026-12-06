//! Schedules: when the core starts a chat or sends a message by itself,
//! and when it next will (`docs/specs/M5-overview-schedules.md` §4). The
//! next run is computed here so clients show the time the core keeps.

use std::fmt;

use jiff::Timestamp;
use jiff::civil::Weekday as CivilWeekday;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

use crate::model::{ConversationId, ProjectId};

string_id! {
    /// Identifier of a schedule.
    ScheduleId,
    /// Identifier of one run of a schedule.
    ScheduleRunId,
}

/// A day of the week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl From<CivilWeekday> for Weekday {
    fn from(day: CivilWeekday) -> Self {
        match day {
            CivilWeekday::Monday => Self::Monday,
            CivilWeekday::Tuesday => Self::Tuesday,
            CivilWeekday::Wednesday => Self::Wednesday,
            CivilWeekday::Thursday => Self::Thursday,
            CivilWeekday::Friday => Self::Friday,
            CivilWeekday::Saturday => Self::Saturday,
            CivilWeekday::Sunday => Self::Sunday,
        }
    }
}

/// A wall-clock time of day, sent as `"HH:MM"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClockTime {
    hour: i8,
    minute: i8,
}

impl ClockTime {
    /// `hour:minute`, if both are in range.
    pub fn new(hour: i8, minute: i8) -> Option<Self> {
        ((0..24).contains(&hour) && (0..60).contains(&minute))
            .then_some(Self { hour, minute })
    }
}

impl TryFrom<String> for ClockTime {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.split_once(':')
            .filter(|(hour, minute)| hour.len() == 2 && minute.len() == 2)
            .and_then(|(hour, minute)| {
                Self::new(hour.parse().ok()?, minute.parse().ok()?)
            })
            .ok_or_else(|| format!("{text:?} is not a time of day HH:MM"))
    }
}

impl From<ClockTime> for String {
    fn from(time: ClockTime) -> Self {
        time.to_string()
    }
}

impl fmt::Display for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// When a schedule runs. Times of day are the core's local wall clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleSpec {
    /// Once, at `at` (Unix milliseconds).
    Once { at: i64 },
    /// Every day.
    Daily { time: ClockTime },
    /// Monday to Friday.
    Weekdays { time: ClockTime },
    /// On the days listed, at least one.
    Weekly { days: Vec<Weekday>, time: ClockTime },
    /// Every `every` hours from local midnight; `every` divides 24.
    Hourly { every: u8 },
    /// Only when the user runs it.
    Manual,
}

impl ScheduleSpec {
    /// The hour steps `Hourly` allows: those that divide a day.
    pub const HOURLY_STEPS: [u8; 7] = [1, 2, 3, 4, 6, 8, 12];

    /// Why the spec cannot run, if it cannot.
    pub fn invalid(&self) -> Option<&'static str> {
        match self {
            Self::Weekly { days, .. } if days.is_empty() => {
                Some("a weekly schedule needs at least one day")
            }
            Self::Hourly { every } if !Self::HOURLY_STEPS.contains(every) => {
                Some("hours between runs must divide 24")
            }
            _ => None,
        }
    }

    /// Whether it repeats by itself.
    pub fn is_periodic(&self) -> bool {
        !matches!(self, Self::Once { .. } | Self::Manual)
    }

    /// Whether a run may fall on `day`.
    fn runs_on(&self, day: CivilWeekday) -> bool {
        match self {
            Self::Weekdays { .. } => day.to_monday_one_offset() <= 5,
            Self::Weekly { days, .. } => days.contains(&day.into()),
            _ => true,
        }
    }

    /// The first run strictly after `after` (Unix milliseconds) in
    /// `zone`, or `None` for `Manual` and a past `Once`. A time the clock
    /// skips (daylight saving) runs when the clock is past it; a time
    /// that happens twice runs the first time only. A spec that cannot
    /// run never does.
    pub fn next_after(&self, after: i64, zone: &TimeZone) -> Option<i64> {
        if self.invalid().is_some() {
            return None;
        }
        let times: Vec<(i8, i8)> = match self {
            Self::Once { at } => return (*at > after).then_some(*at),
            Self::Manual => return None,
            Self::Daily { time }
            | Self::Weekdays { time }
            | Self::Weekly { time, .. } => vec![(time.hour, time.minute)],
            Self::Hourly { every } => (0..24)
                .step_by(usize::from(*every))
                .map(|hour| (hour, 0))
                .collect(),
        };
        let today = zone
            .to_datetime(Timestamp::from_millisecond(after).ok()?)
            .date();
        // A week and a day covers every weekly pattern from any day.
        (0..=7)
            .filter_map(|ahead| {
                today.checked_add(jiff::Span::new().days(ahead)).ok()
            })
            .filter(|date| self.runs_on(date.weekday()))
            .flat_map(|date| {
                times
                    .iter()
                    .map(move |&(hour, minute)| date.at(hour, minute, 0, 0))
            })
            .filter_map(|local| {
                zone.to_ambiguous_timestamp(local).compatible().ok()
            })
            .map(Timestamp::as_millisecond)
            .find(|at| *at > after)
    }
}

/// What a run does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// Starts a new chat with `text`.
    NewChat {
        agent_id: String,
        project_id: Option<ProjectId>,
        text: String,
        /// Model, mode and reasoning effort, as a new conversation takes.
        options: serde_json::Value,
    },
    /// Sends `text` to a chat, after its running turn; only `Once`.
    Message {
        conversation_id: ConversationId,
        text: String,
    },
}

impl ScheduleTarget {
    /// What it sends.
    pub fn text(&self) -> &str {
        match self {
            Self::NewChat { text, .. } | Self::Message { text, .. } => text,
        }
    }
}

/// How a run went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "sqlx",
    derive(sqlx::Type),
    sqlx(rename_all = "snake_case")
)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Its chat started, or its message was sent or queued.
    Started,
    /// It could not start; `error` says why.
    Failed,
    /// The chat of the run before was still busy.
    Skipped,
}

/// One run of a schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct ScheduleRun {
    #[builder(default = ScheduleRunId::random())]
    pub id: ScheduleRunId,
    pub schedule_id: ScheduleId,
    /// When it should have run: before `started_at` when caught up.
    pub due_at: i64,
    pub started_at: i64,
    pub status: RunStatus,
    /// The chat it started or wrote to.
    #[builder(default)]
    pub conversation_id: Option<ConversationId>,
    #[builder(default)]
    pub error: Option<String>,
    /// Whether the user has looked at it.
    #[builder(default)]
    pub seen: bool,
}

/// A schedule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypedBuilder)]
#[cfg_attr(feature = "sqlx", derive(sqlx::FromRow))]
pub struct Schedule {
    #[builder(default = ScheduleId::random())]
    pub id: ScheduleId,
    pub title: String,
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub spec: ScheduleSpec,
    #[cfg_attr(feature = "sqlx", sqlx(json))]
    pub target: ScheduleTarget,
    #[builder(default = true)]
    pub enabled: bool,
    /// When it runs next (Unix milliseconds); `None` when paused, manual
    /// or a `Once` that has run.
    #[builder(default)]
    pub next_run_at: Option<i64>,
    /// Its latest run.
    #[cfg_attr(feature = "sqlx", sqlx(skip))]
    #[builder(default)]
    pub last_run: Option<ScheduleRun>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::civil::date;
    use jiff::tz::TimeZone;

    use super::{ClockTime, ScheduleSpec, Weekday};

    /// A zone with daylight saving: it skips 02:00–03:00 on 2026-03-08
    /// and repeats 01:00–02:00 on 2026-11-01.
    fn new_york() -> TimeZone {
        TimeZone::get("America/New_York").expect("tzdb has New York")
    }

    /// `y-m-d h:m` in New York, in Unix milliseconds.
    fn at(y: i16, m: i8, d: i8, h: i8, min: i8) -> i64 {
        new_york()
            .to_ambiguous_timestamp(date(y, m, d).at(h, min, 0, 0))
            .compatible()
            .expect("a time")
            .as_millisecond()
    }

    /// `"HH:MM"`.
    fn time(text: &str) -> ClockTime {
        ClockTime::try_from(text.to_owned()).expect("a time of day")
    }

    /// The local time of `ms` in New York, written out.
    fn local(ms: i64) -> String {
        new_york()
            .to_datetime(Timestamp::from_millisecond(ms).expect("a time"))
            .strftime("%a %Y-%m-%d %H:%M")
            .to_string()
    }

    /// Up to `n` runs strictly after `from`, written out.
    fn runs(spec: &ScheduleSpec, from: i64, n: usize) -> Vec<String> {
        std::iter::successors(spec.next_after(from, &new_york()), |last| {
            spec.next_after(*last, &new_york())
        })
        .take(n)
        .map(local)
        .collect()
    }

    #[test]
    fn times_of_day_are_read_strictly() {
        assert_eq!(time("09:05").to_string(), "09:05");
        for bad in ["9:05", "24:00", "12:60", "ab:cd", "1200"] {
            assert!(ClockTime::try_from(bad.to_owned()).is_err(), "{bad}");
        }
    }

    #[test]
    fn daily_weekday_and_weekly_runs_follow_the_calendar() {
        // Friday 2026-01-30 10:00, a month's end.
        let friday = at(2026, 1, 30, 10, 0);
        let daily = ScheduleSpec::Daily {
            time: time("09:00"),
        };
        assert_eq!(
            runs(&daily, friday, 3),
            [
                "Sat 2026-01-31 09:00",
                "Sun 2026-02-01 09:00",
                "Mon 2026-02-02 09:00"
            ]
        );
        let weekdays = ScheduleSpec::Weekdays {
            time: time("09:00"),
        };
        assert_eq!(
            runs(&weekdays, friday, 2),
            ["Mon 2026-02-02 09:00", "Tue 2026-02-03 09:00"]
        );
        // Later today when the time has not passed yet.
        let late = ScheduleSpec::Weekdays {
            time: time("18:30"),
        };
        assert_eq!(runs(&late, friday, 1), ["Fri 2026-01-30 18:30"]);
        let weekly = ScheduleSpec::Weekly {
            days: vec![Weekday::Wednesday, Weekday::Sunday],
            time: time("07:15"),
        };
        assert_eq!(
            runs(&weekly, friday, 3),
            [
                "Sun 2026-02-01 07:15",
                "Wed 2026-02-04 07:15",
                "Sun 2026-02-08 07:15"
            ]
        );
        // The same weekday a week on, when today's time has passed.
        let fridays = ScheduleSpec::Weekly {
            days: vec![Weekday::Friday],
            time: time("08:00"),
        };
        assert_eq!(runs(&fridays, friday, 1), ["Fri 2026-02-06 08:00"]);
    }

    #[test]
    fn hourly_runs_align_to_midnight() {
        let spec = ScheduleSpec::Hourly { every: 6 };
        assert_eq!(
            runs(&spec, at(2026, 1, 31, 19, 0), 3),
            [
                "Sun 2026-02-01 00:00",
                "Sun 2026-02-01 06:00",
                "Sun 2026-02-01 12:00"
            ]
        );
    }

    #[test]
    fn daylight_saving_moves_skipped_times_and_runs_repeated_once() {
        // 02:30 does not exist on 2026-03-08: it runs at 03:30.
        let skipped = ScheduleSpec::Daily {
            time: time("02:30"),
        };
        assert_eq!(
            runs(&skipped, at(2026, 3, 7, 12, 0), 2),
            ["Sun 2026-03-08 03:30", "Mon 2026-03-09 02:30"]
        );
        // 01:30 happens twice on 2026-11-01: one run, then the next day.
        let repeated = ScheduleSpec::Daily {
            time: time("01:30"),
        };
        let runs = runs(&repeated, at(2026, 10, 31, 12, 0), 2);
        assert_eq!(runs, ["Sun 2026-11-01 01:30", "Mon 2026-11-02 01:30"]);
        // Hourly over the skipped hour: no run at a time twice.
        let hourly = ScheduleSpec::Hourly { every: 1 };
        assert_eq!(
            super::tests::runs(&hourly, at(2026, 3, 8, 0, 30), 3),
            [
                "Sun 2026-03-08 01:00",
                "Sun 2026-03-08 03:00",
                "Sun 2026-03-08 04:00"
            ]
        );
    }

    #[test]
    fn once_and_manual_runs() {
        let when = at(2026, 5, 1, 9, 0);
        let once = ScheduleSpec::Once { at: when };
        assert_eq!(once.next_after(when - 1, &new_york()), Some(when));
        assert_eq!(once.next_after(when, &new_york()), None);
        assert_eq!(ScheduleSpec::Manual.next_after(0, &new_york()), None);
    }

    #[test]
    fn specs_that_cannot_run_are_named() {
        let empty = ScheduleSpec::Weekly {
            days: vec![],
            time: time("09:00"),
        };
        assert!(empty.invalid().is_some());
        assert!(ScheduleSpec::Hourly { every: 5 }.invalid().is_some());
        assert!(ScheduleSpec::Hourly { every: 8 }.invalid().is_none());
    }
}
