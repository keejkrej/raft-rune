use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveTime, Offset, TimeZone, Weekday};
use chrono_tz::Tz;

#[derive(Clone, Copy)]
pub struct ReminderAnchor {
    pub channel: i64,
    pub message: i64,
}

pub struct Reminder {
    pub id: i64,
    pub title: String,
    pub due_at: i64,
    pub status: String,
    pub revision: i64,
    pub anchor: Option<ReminderAnchor>,
    pub repeat: Option<Repeat>,
    pub pending_at: Option<i64>,
    pub pending_revision: Option<i64>,
    pub trigger_details: Option<String>,
}

impl Reminder {
    pub fn due_label(&self) -> String {
        time_label(self.due_at)
    }

    pub fn pending_label(&self) -> Option<String> {
        self.pending_at.map(time_label)
    }
}

pub struct ReminderEvent {
    pub kind: String,
    pub at: i64,
    pub revision: i64,
    pub title: String,
    pub status: String,
    pub next_at: Option<i64>,
}

impl ReminderEvent {
    pub fn time_label(&self) -> String {
        time_label(self.at)
    }

    pub fn next_label(&self) -> Option<String> {
        self.next_at.map(time_label)
    }
}

pub const TRIGGER_HISTORY_SECONDS: i64 = 7 * 24 * 60 * 60;
pub const TRIGGER_DETAILS_MAX_BYTES: usize = 4096;

pub fn validate_trigger_key(key: &str) -> Result<&str, &'static str> {
    let key = key.trim();
    if key.len() <= 64
        && key.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
    {
        Ok(key)
    } else {
        Err(
            "Use 1 to 64 letters, digits, underscores, periods, colons, or hyphens for the key. End with a letter or digit.",
        )
    }
}

#[derive(Clone, Copy)]
pub enum TriggerLevel {
    Wake,
    Log,
}

pub struct ReminderTrigger<'a> {
    pub key: &'a str,
    pub title: &'a str,
    pub details: Option<&'a str>,
    pub level: TriggerLevel,
    pub merge_seconds: i64,
    pub anchor: Option<ReminderAnchor>,
}

pub struct TriggerEntry {
    pub at: i64,
    pub title: String,
    pub details: Option<String>,
    pub outcome: String,
    pub reminder: Option<i64>,
}

impl TriggerEntry {
    pub fn time_label(&self) -> String {
        time_label(self.at)
    }
}

fn time_label(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_default()
}

fn cadence_label(seconds: i64) -> String {
    for (scale, unit) in [(86400, "d"), (3600, "h"), (60, "min"), (1, "s")] {
        if seconds % scale == 0 {
            return format!("{} {unit}", seconds / scale);
        }
    }
    unreachable!()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Repeat {
    Interval(i64),
    Calendar(CalendarRepeat),
}

impl Repeat {
    pub fn label(&self) -> String {
        match self {
            Self::Interval(seconds) => format!("every {}", cadence_label(*seconds)),
            Self::Calendar(rule) => rule.label(),
        }
    }

    pub fn next_after(&self, timestamp: i64) -> Option<i64> {
        match self {
            Self::Interval(seconds) => due_after(*seconds, timestamp).ok(),
            Self::Calendar(rule) => rule.next_after(timestamp),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CalendarRepeat {
    days: Option<Vec<Weekday>>,
    time: NaiveTime,
    zone: Tz,
}

const WEEKDAYS: [(Weekday, &str); 7] = [
    (Weekday::Sun, "sun"),
    (Weekday::Mon, "mon"),
    (Weekday::Tue, "tue"),
    (Weekday::Wed, "wed"),
    (Weekday::Thu, "thu"),
    (Weekday::Fri, "fri"),
    (Weekday::Sat, "sat"),
];

impl CalendarRepeat {
    pub fn parse(request: &str, zone: &str) -> Result<Self, &'static str> {
        let (days, time) = request
            .trim()
            .split_once('@')
            .ok_or("Use daily@09:00 or weekly:mon,fri@09:00.")?;
        let days = match days {
            "daily" => None,
            weekly => {
                let names = weekly
                    .strip_prefix("weekly:")
                    .ok_or("Use daily@09:00 or weekly:mon,fri@09:00.")?;
                let mut days = Vec::new();
                for name in names.split(',') {
                    let (day, _) = WEEKDAYS
                        .iter()
                        .find(|(_, short)| name.trim().eq_ignore_ascii_case(short))
                        .ok_or("Choose weekdays from sun, mon, tue, wed, thu, fri, and sat.")?;
                    days.push(*day);
                }
                days.sort_by_key(Weekday::num_days_from_sunday);
                days.dedup();
                Some(days)
            }
        };
        if !time.split_once(':').is_some_and(|(hour, minute)| {
            matches!(hour.len(), 1 | 2)
                && minute.len() == 2
                && hour
                    .bytes()
                    .chain(minute.bytes())
                    .all(|digit| digit.is_ascii_digit())
        }) {
            return Err("Enter a 24-hour time such as 09:00.");
        }
        let time = NaiveTime::parse_from_str(time, "%H:%M")
            .map_err(|_| "Enter a 24-hour time such as 09:00.")?;
        let zone = zone
            .trim()
            .parse()
            .map_err(|_| "Enter an IANA time zone such as Europe/Berlin.")?;
        Ok(Self { days, time, zone })
    }

    pub fn request(&self) -> String {
        let schedule = self
            .day_names()
            .map_or_else(|| "daily".into(), |days| format!("weekly:{days}"));
        format!("{schedule}@{}", self.time.format("%H:%M"))
    }

    fn label(&self) -> String {
        let schedule = self
            .day_names()
            .map_or_else(|| "daily".into(), |days| format!("weekly {days}"));
        format!("{schedule} at {} {}", self.time.format("%H:%M"), self.zone)
    }

    fn day_names(&self) -> Option<String> {
        self.days.as_ref().map(|days| {
            days.iter()
                .map(|day| WEEKDAYS[day.num_days_from_sunday() as usize].1)
                .collect::<Vec<_>>()
                .join(",")
        })
    }

    pub fn zone(&self) -> &'static str {
        self.zone.name()
    }

    fn local_date(&self, timestamp: i64) -> Option<NaiveDate> {
        let utc = DateTime::from_timestamp(timestamp, 0)?.naive_utc();
        let offset = self.zone.offset_from_utc_datetime(&utc).fix();
        Some(utc.checked_add_offset(offset)?.date())
    }

    fn occurrence(&self, date: NaiveDate) -> Option<i64> {
        self.days
            .as_ref()
            .is_none_or(|days| days.contains(&date.weekday()))
            .then_some(())?;
        // Skip a missing clock time and use the first instant when clocks repeat it.
        self.zone
            .from_local_datetime(&date.and_time(self.time))
            .earliest()
            .map(|occurrence| occurrence.timestamp())
    }

    pub(crate) fn next_after(&self, timestamp: i64) -> Option<i64> {
        let date = self.local_date(timestamp)?;
        // A weekly occurrence can be skipped during a daylight saving gap.
        (0..=14)
            .filter_map(|days| self.occurrence(date.checked_add_days(Days::new(days))?))
            .find(|&occurrence| occurrence > timestamp)
    }

    pub fn latest_due(&self, timestamp: i64) -> Option<i64> {
        let date = self.local_date(timestamp)?;
        (0..=14)
            .filter_map(|days| self.occurrence(date.checked_sub_days(Days::new(days))?))
            .find(|&occurrence| occurrence <= timestamp)
    }
}

pub fn system_zone() -> &'static str {
    iana_time_zone::get_timezone()
        .ok()
        .and_then(|zone| zone.parse::<Tz>().ok())
        .unwrap_or(chrono_tz::UTC)
        .name()
}

pub enum ReminderChange {
    Snooze(i64),
    Acknowledge,
    Cancel,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| i64::try_from(time.as_secs()).ok())
        .unwrap_or(0)
}

pub fn due_after(seconds: i64, current: i64) -> Result<i64, &'static str> {
    current
        .checked_add(seconds)
        .filter(|due| seconds > 0 && DateTime::from_timestamp(*due, 0).is_some())
        .ok_or("Enter a positive delay within the supported date range.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(value: &str) -> i64 {
        DateTime::parse_from_rfc3339(value).unwrap().timestamp()
    }

    #[test]
    fn calendar_reminders_keep_wall_time_through_clock_changes() {
        let sunday = CalendarRepeat::parse("weekly:sun@02:30", "Europe/Berlin").unwrap();
        assert_eq!(
            sunday.next_after(utc("2026-03-22T01:30:00Z")),
            Some(utc("2026-04-05T00:30:00Z"))
        );
        assert_eq!(
            sunday.latest_due(utc("2026-04-04T15:00:00Z")),
            Some(utc("2026-03-22T01:30:00Z"))
        );

        let daily = CalendarRepeat::parse("daily@02:30", "Europe/Berlin").unwrap();
        let first = utc("2026-10-25T00:30:00Z");
        assert_eq!(daily.next_after(first - 1), Some(first));
        assert_eq!(daily.next_after(first), Some(utc("2026-10-26T01:30:00Z")));
        assert_eq!(daily.latest_due(utc("2026-10-25T01:45:00Z")), Some(first));

        let weekdays = CalendarRepeat::parse("weekly:Fri,mon,Fri@9:00", "UTC").unwrap();
        assert_eq!(weekdays.request(), "weekly:mon,fri@09:00");
        for rule in ["daily@09:0", "daily@24:00", "weekly:fri,@09:00"] {
            assert!(CalendarRepeat::parse(rule, "UTC").is_err(), "{rule}");
        }
        assert!(CalendarRepeat::parse("daily@09:00", "Unknown/Zone").is_err());
    }
}
