//! Five-field cron evaluation for schedule triggers.
//!
//! The field parser and the minute walk are copied from `nexura-runtime`'s `triggers/cron.rs`
//! (`CronExpr`, `Tz`), not depended on, and extended where Langflow's `croniter` behaves differently:
//!
//! * time zones are IANA names (`chrono-tz`); the walk moves over UTC minutes and every minute is
//!   evaluated on the wall clock, so `0 8 * * *` stays 08:00 local across daylight-saving changes (a
//!   local time skipped by a spring-forward gap never fires; a time repeated by a fall-back fires at both
//!   occurrences). Fixed offsets (`UTC+05:30`, `-0800`) are still accepted;
//! * month (`JAN`..`DEC`) and weekday (`SUN`..`SAT`) names are accepted, as on the canvas;
//! * when both day-of-month and day-of-week are restricted, a day matches when **either** matches
//!   (Vixie cron and croniter's default); the runtime copy ANDs them.

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};

/// A search never looks further than five years (`60*24*366*5` minutes).
pub const MAX_CRON_SEARCH_MINUTES: i64 = 60 * 24 * 366 * 5;

/// An invalid expression, time zone, or an expression that never fires.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CronError(pub String);

/// A time zone: an IANA zone or a fixed offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tz {
    /// IANA zone (`Europe/Lisbon`, `UTC`).
    Named(chrono_tz::Tz),
    /// Fixed offset from UTC in seconds.
    Fixed(i32),
}

impl Tz {
    /// UTC.
    pub const UTC: Tz = Tz::Named(chrono_tz::Tz::UTC);

    /// Parse an IANA name, or `UTC+05:30`, `GMT-8`, `+0530`, `-08:00`.
    pub fn parse(name: &str) -> Result<Tz, CronError> {
        let t = name.trim();
        if t.is_empty() {
            return Err(CronError("A non-empty IANA timezone is required.".into()));
        }
        if let Ok(z) = t.parse::<chrono_tz::Tz>() {
            return Ok(Tz::Named(z));
        }
        let bad = || CronError("Unknown timezone; use an IANA timezone name.".into());
        let rest = t.strip_prefix("UTC").or_else(|| t.strip_prefix("GMT")).unwrap_or(t);
        let (sign, digits) = match rest.chars().next() {
            Some('+') => (1, &rest[1..]),
            Some('-') => (-1, &rest[1..]),
            _ => return Err(bad()),
        };
        let (h, m) = if let Some((h, m)) = digits.split_once(':') {
            (h, m)
        } else if digits.len() == 4 {
            digits.split_at(2)
        } else {
            (digits, "0")
        };
        let h: i32 = h.parse().map_err(|_| bad())?;
        let m: i32 = m.parse().map_err(|_| bad())?;
        if !(0..=14).contains(&h) || !(0..60).contains(&m) {
            return Err(bad());
        }
        Ok(Tz::Fixed(sign * (h * 3600 + m * 60)))
    }

    fn local(&self, at: DateTime<Utc>) -> NaiveDateTime {
        match self {
            Tz::Named(z) => at.with_timezone(z).naive_local(),
            Tz::Fixed(off) => at.naive_utc() + Duration::seconds(i64::from(*off)),
        }
    }
}

/// A parsed 5-field cron expression (`minute hour day-of-month month day-of-week`).
///
/// Fields accept `*`, `*/n`, lists, `a-b` ranges, `a-b/n` and names; day-of-week is 0-7 with 7 = Sunday.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    minutes: u64,
    hours: u64,
    dom: u64,
    months: u64,
    dow: u64,
    dom_any: bool,
    dow_any: bool,
}

const MONTHS: [&str; 12] = ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

fn value(s: &str, names: Option<(&[&str], i64)>) -> Option<i64> {
    if let Ok(v) = s.parse::<i64>() {
        return Some(v);
    }
    let (list, base) = names?;
    let up = s.to_ascii_uppercase();
    list.iter().position(|n| *n == up).map(|i| i as i64 + base)
}

fn parse_field(pattern: &str, min: i64, max: i64, names: Option<(&[&str], i64)>) -> Result<u64, CronError> {
    let pattern = pattern.trim();
    let mut bits = 0u64;
    let err = |what: &str| CronError(format!("Invalid cron expression: invalid {what} '{pattern}'"));
    for part in pattern.split(',') {
        let part = part.trim();
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, Some(s.parse::<i64>().ok().filter(|s| *s > 0).ok_or_else(|| err("step"))?)),
            None => (part, None),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            let a = value(a, names).ok_or_else(|| err("range"))?;
            let b = value(b, names).ok_or_else(|| err("range"))?;
            if a > b || a < min || b > max {
                return Err(err("range"));
            }
            (a, b)
        } else {
            let v = value(range, names).ok_or_else(|| err("value"))?;
            if v < min || v > max {
                return Err(err("value"));
            }
            if step.is_some() { (v, max) } else { (v, v) }
        };
        let mut v = lo;
        while v <= hi {
            bits |= 1 << v;
            v += step.unwrap_or(1);
        }
    }
    Ok(bits)
}

impl CronExpr {
    /// Parse an expression (or `@hourly`-style macro).
    pub fn parse(expr: &str) -> Result<Self, CronError> {
        let expr = expr.trim();
        let expanded = match expr {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            other => other,
        };
        let f: Vec<&str> = expanded.split_whitespace().collect();
        if f.len() != 5 {
            return Err(CronError("Invalid cron expression: a valid five-field cron expression is required.".into()));
        }
        let mut dow = parse_field(f[4], 0, 7, Some((&DAYS, 0)))?;
        if dow & (1 << 7) != 0 {
            dow = (dow & !(1 << 7)) | 1;
        }
        Ok(Self {
            minutes: parse_field(f[0], 0, 59, None)?,
            hours: parse_field(f[1], 0, 23, None)?,
            dom: parse_field(f[2], 1, 31, None)?,
            months: parse_field(f[3], 1, 12, Some((&MONTHS, 1)))?,
            dow,
            dom_any: f[2].trim().starts_with('*'),
            dow_any: f[4].trim().starts_with('*'),
        })
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        use chrono::Datelike;
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let dom = self.dom & (1 << date.day()) != 0;
        let dow = self.dow & (1 << date.weekday().num_days_from_sunday()) != 0;
        match (self.dom_any, self.dow_any) {
            (false, false) => dom || dow,
            _ => dom && dow,
        }
    }

    fn minute_matches(&self, t: NaiveDateTime) -> Option<Step> {
        use chrono::Timelike;
        if !self.day_matches(t.date()) {
            return Some(Step::Day);
        }
        if self.hours & (1 << t.hour()) == 0 {
            return Some(Step::Hour);
        }
        if self.minutes & (1 << t.minute()) == 0 {
            return Some(Step::Minute);
        }
        None
    }

    /// First fire strictly after `after`. The walk moves over UTC minutes and evaluates each one on the
    /// wall clock of `tz`, jumping by the local distance to the next day or hour: a jump never passes an
    /// existing local time (only times skipped by a spring-forward gap), and a fall-back hour is seen twice.
    pub fn next_fire(&self, after: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>, CronError> {
        let mut t = utc_minute_floor(after) + Duration::minutes(1);
        let limit = t + Duration::minutes(MAX_CRON_SEARCH_MINUTES);
        while t < limit {
            let local = tz.local(t);
            let jump = match self.minute_matches(local) {
                None => return Ok(t),
                Some(Step::Day) => (local.date() + Duration::days(1)).and_hms_opt(0, 0, 0).map(|m| m - minute_floor(local)).unwrap_or(Duration::days(1)),
                Some(Step::Hour) => hour_floor(local) + Duration::hours(1) - minute_floor(local),
                Some(Step::Minute) => Duration::minutes(1),
            };
            t += jump.max(Duration::minutes(1));
        }
        Err(CronError("Invalid cron expression: it never matches a real date.".into()))
    }

    /// Latest fire at or before `at` (same walk as [`CronExpr::next_fire`], backwards).
    pub fn prev_fire(&self, at: DateTime<Utc>, tz: Tz) -> Result<DateTime<Utc>, CronError> {
        let mut t = utc_minute_floor(at);
        let limit = t - Duration::minutes(MAX_CRON_SEARCH_MINUTES);
        while t > limit {
            let local = minute_floor(tz.local(t));
            let jump = match self.minute_matches(local) {
                None => return Ok(t),
                Some(Step::Day) => local - local.date().and_hms_opt(0, 0, 0).unwrap_or(local) + Duration::minutes(1),
                Some(Step::Hour) => local - hour_floor(local) + Duration::minutes(1),
                Some(Step::Minute) => Duration::minutes(1),
            };
            t -= jump.max(Duration::minutes(1));
        }
        Err(CronError("Invalid cron expression: no prior fire time could be evaluated.".into()))
    }
}

enum Step {
    Day,
    Hour,
    Minute,
}

fn utc_minute_floor(t: DateTime<Utc>) -> DateTime<Utc> {
    use chrono::Timelike;
    t.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(t)
}

fn minute_floor(t: NaiveDateTime) -> NaiveDateTime {
    use chrono::Timelike;
    t.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(t)
}

fn hour_floor(t: NaiveDateTime) -> NaiveDateTime {
    use chrono::Timelike;
    minute_floor(t).with_minute(0).unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn next(expr: &str, from: &str) -> String {
        CronExpr::parse(expr).unwrap().next_fire(utc(from), Tz::UTC).unwrap().to_rfc3339()
    }

    #[test]
    fn utc_next_fire() {
        // 2024-03-10 12:00 UTC is a Sunday
        assert_eq!(next("* * * * *", "2024-03-10T12:00:00Z"), "2024-03-10T12:01:00+00:00");
        assert_eq!(next("*/5 * * * *", "2024-03-10T12:00:30Z"), "2024-03-10T12:05:00+00:00");
        assert_eq!(next("0 12 * * *", "2024-03-10T12:00:00Z"), "2024-03-11T12:00:00+00:00", "strictly after");
        assert_eq!(next("10-20/5 * * * *", "2024-03-10T12:00:00Z"), "2024-03-10T12:10:00+00:00");
        assert_eq!(next("0 8 * * 1-5", "2024-03-10T12:00:00Z"), "2024-03-11T08:00:00+00:00");
        assert_eq!(next("0 8 * * MON-FRI", "2024-03-10T12:00:00Z"), "2024-03-11T08:00:00+00:00");
        assert_eq!(next("0 0 1 JAN *", "2024-03-10T12:00:00Z"), "2025-01-01T00:00:00+00:00");
        assert_eq!(next("0 0 * * 7", "2024-03-10T12:00:00Z"), "2024-03-17T00:00:00+00:00");
        assert_eq!(next("0 0 29 2 *", "2024-03-10T12:00:00Z"), "2028-02-29T00:00:00+00:00");
        assert_eq!(next("@hourly", "2024-12-31T23:59:00Z"), "2025-01-01T00:00:00+00:00");
    }

    #[test]
    fn restricted_day_of_month_and_weekday_are_ored() {
        // the 15th OR any Friday: Friday 2024-03-15 is both, but Friday 2024-03-22 also fires
        assert_eq!(next("0 0 15 * 5", "2024-03-15T00:00:00Z"), "2024-03-22T00:00:00+00:00");
        assert_eq!(next("0 0 13 * 5", "2024-03-10T12:00:00Z"), "2024-03-13T00:00:00+00:00");
    }

    #[test]
    fn iana_zone_and_daylight_saving() {
        let tz = Tz::parse("Europe/Lisbon").unwrap();
        let c = CronExpr::parse("0 8 * * *").unwrap();
        // winter: Lisbon = UTC
        assert_eq!(c.next_fire(utc("2024-03-30T12:00:00Z"), tz).unwrap(), utc("2024-03-31T07:00:00Z"), "DST starts 2024-03-31 01:00 UTC: 08:00 WEST = 07:00 UTC");
        assert_eq!(c.next_fire(utc("2024-03-29T12:00:00Z"), tz).unwrap(), utc("2024-03-30T08:00:00Z"));
        let ny = Tz::parse("America/New_York").unwrap();
        assert_eq!(c.next_fire(utc("2024-11-02T13:00:00Z"), ny).unwrap(), utc("2024-11-03T13:00:00Z"), "EST after fall back");
        assert_eq!(c.next_fire(utc("2024-11-01T13:00:00Z"), ny).unwrap(), utc("2024-11-02T12:00:00Z"), "EDT before");
        // 02:30 does not exist on 2024-03-10 in New York: that day is skipped
        let c = CronExpr::parse("30 2 * * *").unwrap();
        assert_eq!(c.next_fire(utc("2024-03-09T12:00:00Z"), ny).unwrap(), utc("2024-03-11T06:30:00Z"));
        // 01:30 happens twice on 2024-11-03: both occurrences fire
        let c = CronExpr::parse("30 1 * * *").unwrap();
        let first = c.next_fire(utc("2024-11-03T04:00:00Z"), ny).unwrap();
        assert_eq!(first, utc("2024-11-03T05:30:00Z"));
        assert_eq!(c.next_fire(first, ny).unwrap(), utc("2024-11-03T06:30:00Z"));
    }

    #[test]
    fn prev_fire_is_inclusive_and_zone_aware() {
        let c = CronExpr::parse("0 * * * *").unwrap();
        assert_eq!(c.prev_fire(utc("2024-03-10T12:00:00Z"), Tz::UTC).unwrap(), utc("2024-03-10T12:00:00Z"));
        assert_eq!(c.prev_fire(utc("2024-03-10T12:59:59Z"), Tz::UTC).unwrap(), utc("2024-03-10T12:00:00Z"));
        let c = CronExpr::parse("0 8 * * 1-5").unwrap();
        let tz = Tz::parse("Asia/Kolkata").unwrap();
        // Sunday 2024-03-10 12:00 UTC -> last weekday 08:00 IST was Friday 2024-03-08 02:30 UTC
        assert_eq!(c.prev_fire(utc("2024-03-10T12:00:00Z"), tz).unwrap(), utc("2024-03-08T02:30:00Z"));
    }

    #[test]
    fn fixed_offsets_and_bad_zones() {
        assert_eq!(Tz::parse("UTC+05:30").unwrap(), Tz::Fixed(19_800));
        assert_eq!(Tz::parse("-0800").unwrap(), Tz::Fixed(-28_800));
        assert!(Tz::parse("Mars/Base").is_err());
        assert!(Tz::parse("").is_err());
        let c = CronExpr::parse("0 9 * * *").unwrap();
        assert_eq!(c.next_fire(utc("2024-03-10T12:00:00Z"), Tz::Fixed(19_800)).unwrap(), utc("2024-03-11T03:30:00Z"));
    }

    #[test]
    fn rejects_bad_and_impossible_expressions() {
        for bad in ["* * * *", "* * * * * *", "60 * * * *", "* 24 * * *", "* * 0 * *", "* * * 13 *", "* * * * 8", "*/0 * * * *", "5-1 * * * *", "a * * * *", "@never"] {
            assert!(CronExpr::parse(bad).is_err(), "{bad}");
        }
        let c = CronExpr::parse("0 0 31 2 *").unwrap();
        assert!(c.next_fire(utc("2024-03-10T12:00:00Z"), Tz::UTC).is_err());
    }
}
