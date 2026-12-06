//! Times as the schedules page reads and writes them, in the local
//! time zone.

use std::fmt;
use std::str::FromStr;

use helm_protocol::schedule::{ScheduleSpec, Weekday};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use nsh_core::t;

/// The days of the week, with their short names.
pub(super) const WEEKDAYS: [(Weekday, &str); 7] = [
    (Weekday::Monday, "一"),
    (Weekday::Tuesday, "二"),
    (Weekday::Wednesday, "三"),
    (Weekday::Thursday, "四"),
    (Weekday::Friday, "五"),
    (Weekday::Saturday, "六"),
    (Weekday::Sunday, "日"),
];

/// A moment in the local time zone, written `YYYY-MM-DD HH:MM` and read
/// back the same way (a `T` between them is taken too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalTime(pub(crate) i64);

impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match Timestamp::from_millisecond(self.0) {
            Ok(at) => write!(
                f,
                "{}",
                TimeZone::system()
                    .to_datetime(at)
                    .strftime("%Y-%m-%d %H:%M")
            ),
            Err(_) => f.write_str("—"),
        }
    }
}

impl FromStr for LocalTime {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let local: DateTime = text
            .trim()
            .replacen(' ', "T", 1)
            .parse()
            .map_err(|_unreadable| t!("时间要写成 2026-01-31 09:00"))?;
        TimeZone::system()
            .to_ambiguous_timestamp(local)
            .compatible()
            .map(|at| Self(at.as_millisecond()))
            .map_err(|error| error.to_string())
    }
}

/// A moment as the page says it beside `now` (both Unix milliseconds):
/// 今天 09:00, 明天 09:00, 12-08 09:00. Callers pass the workspace's
/// minute clock, so the words change at midnight.
pub(crate) struct When(pub(crate) i64, pub(crate) i64);

impl fmt::Display for When {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let zone = TimeZone::system();
        let (Ok(at), Ok(now)) = (
            Timestamp::from_millisecond(self.0),
            Timestamp::from_millisecond(self.1),
        ) else {
            return f.write_str("—");
        };
        let at = zone.to_datetime(at);
        let today = zone.to_datetime(now).date();
        let clock = at.strftime("%H:%M");
        match at.date() {
            day if day == today => {
                write!(f, "{}", t!("今天 %{at}", at = clock))
            }
            day if today.tomorrow().is_ok_and(|next| next == day) => {
                write!(f, "{}", t!("明天 %{at}", at = clock))
            }
            _ => write!(f, "{}", at.strftime("%m-%d %H:%M")),
        }
    }
}

/// A schedule's plan in words, a one-off's time told beside `now`:
/// 每天 09:00, 每周一、三 07:15, 只手动.
pub(super) struct Plan<'a>(pub(super) &'a ScheduleSpec, pub(super) i64);

impl fmt::Display for Plan<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let said = match self.0 {
            ScheduleSpec::Once { at } => {
                t!("一次 %{at}", at = When(*at, self.1))
            }
            ScheduleSpec::Daily { time } => t!("每天 %{time}", time = time),
            ScheduleSpec::Weekdays { time } => {
                t!("工作日 %{time}", time = time)
            }
            ScheduleSpec::Weekly { days, time } => {
                let names: Vec<String> = WEEKDAYS
                    .iter()
                    .filter(|(day, _)| days.contains(day))
                    .map(|(_, name)| t!(*name))
                    .collect();
                t!("每周%{days} %{time}", days = names.join("、"), time = time)
            }
            ScheduleSpec::Hourly { every } => {
                t!("每 %{n} 小时", n = every)
            }
            ScheduleSpec::Manual => t!("只手动"),
        };
        f.write_str(&said)
    }
}
