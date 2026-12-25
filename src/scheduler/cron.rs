//! Pure Rust 5-field cron parser, Gregorian calendar math, and next-fire calculator.
//! Supports standard `minute hour dom month dow` expressions with wildcards, steps,
//! ranges, lists, month/weekday names, leap years, and timezone/DST offset resolvers.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Maximum number of years `next_after` searches before declaring no future match.
/// 400 years is a full Gregorian leap-year and weekday cycle (146,097 days).
const MAX_SEARCH_YEARS: i32 = 400;

/// Calendar date and wall-clock time without external date crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DateTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl DateTime {
    /// Returns true when `year` is a Gregorian leap year.
    pub const fn is_leap_year(year: i32) -> bool {
        (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
    }

    /// Returns the number of calendar days in `(year, month)`, or 0 for an out-of-range month.
    pub const fn days_in_month(year: i32, month: u8) -> u8 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if Self::is_leap_year(year) {
                    29
                } else {
                    28
                }
            }
            _ => 0,
        }
    }

    /// Constructs a validated `DateTime`, returning `None` for out-of-range fields.
    pub const fn new(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> Option<Self> {
        if month < 1 || month > 12 {
            return None;
        }
        let dim = Self::days_in_month(year, month);
        if day < 1 || day > dim || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    /// Converts a Unix epoch timestamp (seconds since 1970-01-01T00:00:00Z) shifted by
    /// `utc_offset_secs` into a Gregorian wall-clock `DateTime`.
    pub fn from_epoch_secs(epoch_secs: u64, utc_offset_secs: i32) -> Self {
        let local = (epoch_secs as i128) + (utc_offset_secs as i128);
        let days = local.div_euclid(86_400) as i64;
        let sod = local.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        let hour = (sod / 3600) as u8;
        let minute = ((sod % 3600) / 60) as u8;
        let second = (sod % 60) as u8;
        Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    /// Converts this wall-clock `DateTime` (in `utc_offset_secs`) to signed Unix epoch seconds.
    pub fn to_epoch_secs_signed(self, utc_offset_secs: i32) -> i64 {
        let days = days_from_civil(self.year, self.month, self.day);
        let local = days * 86_400
            + (self.hour as i64) * 3600
            + (self.minute as i64) * 60
            + (self.second as i64);
        local - (utc_offset_secs as i64)
    }

    /// Converts this wall-clock `DateTime` (in `utc_offset_secs`) to non-negative Unix epoch seconds.
    pub fn to_epoch_secs(self, utc_offset_secs: i32) -> Option<u64> {
        let signed = self.to_epoch_secs_signed(utc_offset_secs);
        u64::try_from(signed).ok()
    }

    /// Day of week where `0 = Sunday`, `1 = Monday`, ..., `6 = Saturday`.
    pub fn weekday(self) -> u8 {
        weekday_from_days(days_from_civil(self.year, self.month, self.day))
    }

    /// ISO-like `YYYY-MM-DD HH:MM:SS` representation.
    pub fn format_iso(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Voice-friendly wall-clock summary such as `"Mon Mar 15 at 8:00 AM"`.
    pub fn format_spoken(self) -> String {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let dow = DAYS[self.weekday() as usize];
        let mon = MONTHS[(self.month.saturating_sub(1) as usize).min(11)];
        let (h12, period) = match self.hour {
            0 => (12, "AM"),
            1..=11 => (self.hour, "AM"),
            12 => (12, "PM"),
            h => (h - 12, "PM"),
        };
        format!("{dow} {mon} {} at {h12}:{:02} {period}", self.day, self.minute)
    }
}

impl fmt::Display for DateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_iso())
    }
}

/// Howard Hinnant's proleptic Gregorian days-since-1970-01-01 conversion.
pub(crate) fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = if month <= 2 {
        year as i64 - 1
    } else {
        year as i64
    };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Inverse of `days_from_civil`: returns `(year, month 1..=12, day 1..=31)`.
pub(crate) fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u8, d as u8)
}

/// Day of week from days since 1970-01-01 (`0 = Sunday` .. `6 = Saturday`).
pub(crate) fn weekday_from_days(z: i64) -> u8 {
    // 1970-01-01 was a Thursday (4).
    (z + 4).rem_euclid(7) as u8
}

/// Errors produced when parsing a 5-field cron expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronError {
    Empty,
    WrongFieldCount { found: usize },
    InvalidField { field: &'static str, token: String, reason: &'static str },
    ImpossibleSchedule,
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Cron expression is empty"),
            Self::WrongFieldCount { found } => {
                write!(f, "Expected 5 cron fields (minute hour dom month dow), found {found}")
            }
            Self::InvalidField { field, token, reason } => {
                write!(f, "Invalid {field} field `{token}`: {reason}")
            }
            Self::ImpossibleSchedule => {
                f.write_str("Cron schedule can never match any calendar date")
            }
        }
    }
}

impl std::error::Error for CronError {}

/// Parsed 5-field cron schedule (`minute hour dom month dow`).
///
/// Field semantics follow standard Vixie cron:
/// - `minute`: `0..=59`
/// - `hour`: `0..=23`
/// - `dom`: `1..=31`
/// - `month`: `1..=12` or `JAN`..`DEC`
/// - `dow`: `0..=7` (`0` and `7` both mean Sunday) or `SUN`..`SAT`
///
/// When both `dom` and `dow` are restricted (neither is `*`), a day matches if
/// EITHER `dom` OR `dow` matches. When only one is restricted, only that one applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExpr {
    raw: String,
    minutes: u64,
    hours: u32,
    doms: u32,
    months: u16,
    dows: u8,
    dom_wildcard: bool,
    dow_wildcard: bool,
}

impl CronExpr {
    /// Parses a 5-field cron expression or a standard `@`-macro (`@daily`, `@hourly`, etc.).
    pub fn parse(input: &str) -> Result<Self, CronError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CronError::Empty);
        }
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };
        let parts: Vec<&str> = expanded.split_whitespace().collect();
        if parts.len() != 5 {
            return Err(CronError::WrongFieldCount { found: parts.len() });
        }

        let minutes = parse_field(parts[0], "minute", 0, 59, FieldKind::Numeric)?;
        let hours = parse_field(parts[1], "hour", 0, 23, FieldKind::Numeric)? as u32;
        let doms = parse_field(parts[2], "day-of-month", 1, 31, FieldKind::Numeric)? as u32;
        let months = parse_field(parts[3], "month", 1, 12, FieldKind::Month)? as u16;
        let dows = parse_field(parts[4], "day-of-week", 0, 7, FieldKind::Dow)? as u8;

        let dom_wildcard = parts[2] == "*";
        let dow_wildcard = parts[4] == "*";

        // Reject impossible date combinations such as Feb 31 when dow is unrestricted.
        if dow_wildcard && !has_possible_dom_month(doms, months) {
            return Err(CronError::ImpossibleSchedule);
        }

        Ok(Self {
            raw: parts.join(" "),
            minutes,
            hours,
            doms,
            months,
            dows,
            dom_wildcard,
            dow_wildcard,
        })
    }

    /// Returns the normalized 5-field cron string.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Bitmask of matching minutes (bits `0..=59`).
    pub const fn minutes_mask(&self) -> u64 {
        self.minutes
    }

    /// Bitmask of matching hours (bits `0..=23`).
    pub const fn hours_mask(&self) -> u32 {
        self.hours
    }

    /// Bitmask of matching days of month (bits `1..=31`).
    pub const fn doms_mask(&self) -> u32 {
        self.doms
    }

    /// Bitmask of matching months (bits `1..=12`).
    pub const fn months_mask(&self) -> u16 {
        self.months
    }

    /// Bitmask of matching days of week (bits `0..=6`, `0 = Sunday`).
    pub const fn dows_mask(&self) -> u8 {
        self.dows
    }

    /// Returns true if `dt` (ignoring seconds) matches this cron schedule.
    pub fn matches(&self, dt: DateTime) -> bool {
        if dt.month < 1 || dt.month > 12 || dt.day < 1 || dt.day > 31 || dt.hour > 23 || dt.minute > 59 {
            return false;
        }
        let month_ok = (self.months & (1u16 << dt.month)) != 0;
        let hour_ok = (self.hours & (1u32 << dt.hour)) != 0;
        let minute_ok = (self.minutes & (1u64 << dt.minute)) != 0;
        month_ok && hour_ok && minute_ok && self.day_matches(dt.year, dt.month, dt.day)
    }

    /// Computes the next UTC epoch timestamp strictly after `after_epoch_secs` (evaluated in UTC).
    pub fn next_after(&self, after_epoch_secs: u64) -> Option<u64> {
        self.next_after_with_offset(after_epoch_secs, 0)
    }

    /// Computes the next UTC epoch timestamp strictly after `after_epoch_secs` using a fixed
    /// `utc_offset_secs` wall-clock offset.
    pub fn next_after_with_offset(&self, after_epoch_secs: u64, utc_offset_secs: i32) -> Option<u64> {
        let start_epoch = (after_epoch_secs / 60).checked_add(1)?.checked_mul(60)?;
        let start_dt = DateTime::from_epoch_secs(start_epoch, utc_offset_secs);
        let matched = self.next_wall_clock_at_or_after(start_dt)?;
        matched.to_epoch_secs(utc_offset_secs)
    }

    /// Computes the next UTC epoch timestamp strictly after `after_epoch_secs` using a dynamic
    /// timezone offset resolver `offset_at(utc_epoch_secs) -> utc_offset_secs`.
    ///
    /// Daylight saving behavior:
    /// - **Fall-back (repeated local hour)**: each matching wall-clock time fires at most once
    ///   (at its earliest valid UTC instant), preventing duplicate triggers.
    /// - **Spring-forward (skipped local hour)**: a matching wall-clock time inside a gap fires
    ///   once at the first valid UTC instant at the transition boundary.
    pub fn next_after_with_tz<F>(&self, after_epoch_secs: u64, offset_at: F) -> Option<u64>
    where
        F: Fn(u64) -> i32,
    {
        let start_offset = offset_at(after_epoch_secs);
        let after_dt = DateTime::from_epoch_secs(after_epoch_secs, start_offset);
        // Start wall-clock search at the next whole minute in local time.
        let mut cursor = increment_minute(DateTime {
            second: 0,
            ..after_dt
        })?;
        let max_year = after_dt.year.saturating_add(MAX_SEARCH_YEARS);

        // Bounded loop handles repeated/skipped DST wall-clock candidates cleanly.
        for _ in 0..4096 {
            if cursor.year > max_year {
                return None;
            }
            let candidate = self.next_wall_clock_at_or_after(cursor)?;
            if candidate.year > max_year {
                return None;
            }
            if let Some(resolved) =
                resolve_wall_clock_epoch(candidate, after_epoch_secs, start_offset, &offset_at)
            {
                return Some(resolved);
            }
            cursor = increment_minute(candidate)?;
        }
        None
    }

    /// Computes up to `count` future UTC epoch timestamps strictly after `after_epoch_secs` (UTC).
    pub fn next_n_after(&self, after_epoch_secs: u64, count: usize) -> Vec<u64> {
        self.next_n_after_with_offset(after_epoch_secs, count, 0)
    }

    /// Computes up to `count` future UTC epoch timestamps strictly after `after_epoch_secs`
    /// using a fixed `utc_offset_secs`.
    pub fn next_n_after_with_offset(
        &self,
        after_epoch_secs: u64,
        count: usize,
        utc_offset_secs: i32,
    ) -> Vec<u64> {
        self.next_n_after_with_tz(after_epoch_secs, count, |_| utc_offset_secs)
    }

    /// Computes up to `count` future UTC epoch timestamps strictly after `after_epoch_secs`
    /// using a dynamic timezone offset resolver.
    pub fn next_n_after_with_tz<F>(
        &self,
        after_epoch_secs: u64,
        count: usize,
        offset_at: F,
    ) -> Vec<u64>
    where
        F: Fn(u64) -> i32,
    {
        let mut out = Vec::with_capacity(count.min(128));
        let mut cursor = after_epoch_secs;
        for _ in 0..count {
            let Some(next) = self.next_after_with_tz(cursor, &offset_at) else {
                break;
            };
            out.push(next);
            cursor = next;
        }
        out
    }

    fn day_matches(&self, year: i32, month: u8, day: u8) -> bool {
        let dom_ok = (self.doms & (1u32 << day)) != 0;
        let dow = weekday_from_days(days_from_civil(year, month, day));
        let dow_ok = (self.dows & (1u8 << dow)) != 0;
        match (self.dom_wildcard, self.dow_wildcard) {
            (true, true) => true,
            (true, false) => dow_ok,
            (false, true) => dom_ok,
            (false, false) => dom_ok || dow_ok,
        }
    }

    /// Finds the earliest wall-clock `DateTime` `>= start` (with `second == 0`) matching `self`.
    fn next_wall_clock_at_or_after(&self, start: DateTime) -> Option<DateTime> {
        let mut year = start.year;
        let mut month = start.month;
        let mut day = start.day;
        let mut hour = start.hour;
        let mut minute = start.minute;
        let limit_year = start.year.saturating_add(MAX_SEARCH_YEARS);

        while year <= limit_year {
            // 1. Advance month until it matches `self.months`.
            if let Some(next_month) = next_set_bit_u16(self.months, month, 12) {
                if next_month != month {
                    month = next_month;
                    day = 1;
                    hour = 0;
                    minute = 0;
                }
            } else {
                year = year.checked_add(1)?;
                month = 1;
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            // 2. Advance day within this month until `day_matches` succeeds.
            let dim = DateTime::days_in_month(year, month);
            let mut found_day = None;
            for d in day..=dim {
                if self.day_matches(year, month, d) {
                    found_day = Some(d);
                    break;
                }
            }
            match found_day {
                Some(d) => {
                    if d != day {
                        day = d;
                        hour = 0;
                        minute = 0;
                    }
                }
                None => {
                    if month == 12 {
                        year = year.checked_add(1)?;
                        month = 1;
                    } else {
                        month += 1;
                    }
                    day = 1;
                    hour = 0;
                    minute = 0;
                    continue;
                }
            }

            // 3. Advance hour until it matches `self.hours`.
            if let Some(next_hour) = next_set_bit_u32(self.hours, hour, 23) {
                if next_hour != hour {
                    hour = next_hour;
                    minute = 0;
                }
            } else {
                advance_one_day(&mut year, &mut month, &mut day)?;
                hour = 0;
                minute = 0;
                continue;
            }

            // 4. Advance minute until it matches `self.minutes`.
            if let Some(next_minute) = next_set_bit_u64(self.minutes, minute, 59) {
                return Some(DateTime {
                    year,
                    month,
                    day,
                    hour,
                    minute: next_minute,
                    second: 0,
                });
            } else {
                if hour < 23 {
                    hour += 1;
                    minute = 0;
                } else {
                    advance_one_day(&mut year, &mut month, &mut day)?;
                    hour = 0;
                    minute = 0;
                }
            }
        }
        None
    }
}

impl fmt::Display for CronExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl Serialize for CronExpr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for CronExpr {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        CronExpr::parse(&s).map_err(serde::de::Error::custom)
    }
}

fn resolve_wall_clock_epoch<F>(
    candidate: DateTime,
    after_epoch_secs: u64,
    hint_offset: i32,
    offset_at: &F,
) -> Option<u64>
where
    F: Fn(u64) -> i32,
{
    let base_epoch = candidate.to_epoch_secs_signed(0);
    let approx = (base_epoch - hint_offset as i64).max(0) as u64;

    // Probe offsets around the candidate instant so DST transitions are always discovered.
    let probes = [
        approx.saturating_sub(86_400),
        approx.saturating_sub(7_200),
        approx.saturating_sub(3_600),
        approx,
        approx.saturating_add(3_600),
        approx.saturating_add(7_200),
        approx.saturating_add(86_400),
    ];
    let mut offsets: Vec<i32> = Vec::with_capacity(probes.len() + 1);
    offsets.push(hint_offset);
    for p in probes {
        let off = offset_at(p);
        if !offsets.contains(&off) {
            offsets.push(off);
        }
    }

    let mut valid_epochs: Vec<u64> = Vec::new();
    for &off in &offsets {
        let epoch_i64 = base_epoch - off as i64;
        if let Ok(epoch) = u64::try_from(epoch_i64)
            && offset_at(epoch) == off
            && !valid_epochs.contains(&epoch)
        {
            valid_epochs.push(epoch);
        }
    }
    valid_epochs.sort_unstable();

    if let Some(&earliest) = valid_epochs.first() {
        // Use the earliest instant for this local wall-clock time so fall-back never fires twice.
        return (earliest > after_epoch_secs).then_some(earliest);
    }

    // No exact instant maps to `candidate`: detect a spring-forward gap and fire once at the boundary.
    let (&min_off, &max_off) = (offsets.iter().min()?, offsets.iter().max()?);
    if min_off < max_off {
        let mut lo = (base_epoch - max_off as i64).max(0) as u64;
        let mut hi = (base_epoch - min_off as i64).max(0) as u64;
        if lo < hi {
            // Confirm `lo` is before `candidate` in local time and `hi` is at/after `candidate`.
            let local_at = |e: u64| e as i64 + offset_at(e) as i64;
            if local_at(lo) < base_epoch && local_at(hi) >= base_epoch {
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if local_at(mid) >= base_epoch {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                if lo > after_epoch_secs {
                    return Some(lo);
                }
            }
        }
    }
    None
}

fn increment_minute(dt: DateTime) -> Option<DateTime> {
    let mut year = dt.year;
    let mut month = dt.month;
    let mut day = dt.day;
    let mut hour = dt.hour;
    let mut minute = dt.minute + 1;
    if minute >= 60 {
        minute = 0;
        hour += 1;
        if hour >= 24 {
            hour = 0;
            advance_one_day(&mut year, &mut month, &mut day)?;
        }
    }
    Some(DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second: 0,
    })
}

fn advance_one_day(year: &mut i32, month: &mut u8, day: &mut u8) -> Option<()> {
    let dim = DateTime::days_in_month(*year, *month);
    if *day < dim {
        *day += 1;
    } else if *month < 12 {
        *month += 1;
        *day = 1;
    } else {
        *year = year.checked_add(1)?;
        *month = 1;
        *day = 1;
    }
    Some(())
}

fn next_set_bit_u16(mask: u16, from: u8, max: u8) -> Option<u8> {
    (from..=max).find(|&b| (mask & (1u16 << b)) != 0)
}

fn next_set_bit_u32(mask: u32, from: u8, max: u8) -> Option<u8> {
    (from..=max).find(|&b| (mask & (1u32 << b)) != 0)
}

fn next_set_bit_u64(mask: u64, from: u8, max: u8) -> Option<u8> {
    (from..=max).find(|&b| (mask & (1u64 << b)) != 0)
}

fn has_possible_dom_month(doms: u32, months: u16) -> bool {
    for month in 1u8..=12 {
        if (months & (1u16 << month)) == 0 {
            continue;
        }
        // Leap-year February has 29 days, so day 29 is valid in month 2.
        let max_days = DateTime::days_in_month(2024, month);
        for day in 1u8..=max_days {
            if (doms & (1u32 << day)) != 0 {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
enum FieldKind {
    Numeric,
    Month,
    Dow,
}

fn parse_field(
    token: &str,
    field: &'static str,
    min: u8,
    max: u8,
    kind: FieldKind,
) -> Result<u64, CronError> {
    if token.is_empty() {
        return Err(CronError::InvalidField {
            field,
            token: token.to_owned(),
            reason: "field is empty",
        });
    }
    let mut mask: u64 = 0;
    for part in token.split(',') {
        if part.is_empty() {
            return Err(CronError::InvalidField {
                field,
                token: token.to_owned(),
                reason: "empty list item",
            });
        }
        mask |= parse_item(part, field, min, max, kind)?;
    }
    if mask == 0 {
        return Err(CronError::InvalidField {
            field,
            token: token.to_owned(),
            reason: "matches no values",
        });
    }
    Ok(mask)
}

fn parse_item(
    item: &str,
    field: &'static str,
    min: u8,
    max: u8,
    kind: FieldKind,
) -> Result<u64, CronError> {
    let (base, step) = match item.split_once('/') {
        Some((b, s)) => {
            if s.is_empty() || s.contains('/') {
                return Err(CronError::InvalidField {
                    field,
                    token: item.to_owned(),
                    reason: "malformed step",
                });
            }
            let step: u8 = s.parse().map_err(|_| CronError::InvalidField {
                field,
                token: item.to_owned(),
                reason: "step must be a positive integer",
            })?;
            if step == 0 {
                return Err(CronError::InvalidField {
                    field,
                    token: item.to_owned(),
                    reason: "step must be greater than zero",
                });
            }
            (b, Some(step))
        }
        None => (item, None),
    };

    // For day-of-week wildcards (`*` or `*/N`), iterate 0..=6 so Sunday isn't duplicated at 7.
    let effective_max = match kind {
        FieldKind::Dow => 6,
        _ => max,
    };

    let (start, end) = if base == "*" {
        (min, effective_max)
    } else if let Some((a, b)) = base.split_once('-') {
        if a.is_empty() || b.is_empty() || b.contains('-') {
            return Err(CronError::InvalidField {
                field,
                token: item.to_owned(),
                reason: "malformed range",
            });
        }
        let start = parse_atom(a, field, min, max, kind)?;
        let mut end = parse_atom(b, field, min, max, kind)?;
        // Support `FRI-SUN` / `SAT-SUN` as `5-7` / `6-7` in day-of-week ranges.
        if matches!(kind, FieldKind::Dow)
            && start > 0
            && end == 0
            && b.eq_ignore_ascii_case("sun")
                | b.eq_ignore_ascii_case("sunday")
        {
            end = 7;
        }
        if start > end {
            return Err(CronError::InvalidField {
                field,
                token: item.to_owned(),
                reason: "range start exceeds end",
            });
        }
        (start, end)
    } else {
        let val = parse_atom(base, field, min, max, kind)?;
        match step {
            Some(_) => {
                // Vixie cron `N/S` means from `N` through field max stepping by `S`.
                let hi = if matches!(kind, FieldKind::Dow) && val == 7 {
                    7
                } else {
                    effective_max
                };
                if val > hi {
                    return Err(CronError::InvalidField {
                        field,
                        token: item.to_owned(),
                        reason: "step start out of range",
                    });
                }
                (val, hi)
            }
            None => (val, val),
        }
    };

    let step = step.unwrap_or(1);
    let mut mask: u64 = 0;
    let mut v = start;
    while v <= end {
        let bit = if matches!(kind, FieldKind::Dow) && v == 7 {
            0
        } else {
            v
        };
        mask |= 1u64 << bit;
        match v.checked_add(step) {
            Some(next) => v = next,
            None => break,
        }
    }
    Ok(mask)
}

fn parse_atom(
    atom: &str,
    field: &'static str,
    min: u8,
    max: u8,
    kind: FieldKind,
) -> Result<u8, CronError> {
    if atom.is_empty() {
        return Err(CronError::InvalidField {
            field,
            token: atom.to_owned(),
            reason: "empty value",
        });
    }
    if atom.bytes().all(|b| b.is_ascii_digit()) {
        let val: u8 = atom.parse().map_err(|_| CronError::InvalidField {
            field,
            token: atom.to_owned(),
            reason: "value out of range",
        })?;
        if val < min || val > max {
            return Err(CronError::InvalidField {
                field,
                token: atom.to_owned(),
                reason: "value out of range",
            });
        }
        return Ok(val);
    }

    let lower = atom.to_ascii_lowercase();
    let named = match kind {
        FieldKind::Month => match lower.as_str() {
            "jan" | "january" => Some(1),
            "feb" | "february" => Some(2),
            "mar" | "march" => Some(3),
            "apr" | "april" => Some(4),
            "may" => Some(5),
            "jun" | "june" => Some(6),
            "jul" | "july" => Some(7),
            "aug" | "august" => Some(8),
            "sep" | "sept" | "september" => Some(9),
            "oct" | "october" => Some(10),
            "nov" | "november" => Some(11),
            "dec" | "december" => Some(12),
            _ => None,
        },
        FieldKind::Dow => match lower.as_str() {
            "sun" | "sunday" => Some(0),
            "mon" | "monday" => Some(1),
            "tue" | "tues" | "tuesday" => Some(2),
            "wed" | "wednesday" => Some(3),
            "thu" | "thur" | "thurs" | "thursday" => Some(4),
            "fri" | "friday" => Some(5),
            "sat" | "saturday" => Some(6),
            _ => None,
        },
        FieldKind::Numeric => None,
    };

    named.ok_or_else(|| CronError::InvalidField {
        field,
        token: atom.to_owned(),
        reason: "unrecognized value",
    })
}
