//! Pure-Rust 5-field (standard), 6-field (`robfig/cron` second-precision), and `@every <duration>`
//! Cron parser & evaluator.

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};

use crate::error::{HexError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CronField {
    mask: u64,
    is_wildcard: bool,
}

impl CronField {
    fn contains(&self, val: u32) -> bool {
        val < 64 && (self.mask & (1u64 << val)) != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScheduleKind {
    Cron {
        seconds: CronField,
        minutes: CronField,
        hours: CronField,
        dom: CronField,
        months: CronField,
        dow: CronField,
        has_seconds_field: bool,
    },
    Every {
        interval_secs: i64,
    },
}

/// Parsed 5-field (`min hour dom month dow`), 6-field (`sec min hour dom month dow`),
/// standard descriptor (`@hourly`, `@daily`, ...), or `@every <duration>` Cron schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    expr: String,
    kind: ScheduleKind,
}

impl CronSchedule {
    /// Parse a 5-field, 6-field, standard descriptor (`@hourly`, `@daily`, `@midnight`,
    /// `@weekly`, `@monthly`, `@yearly`, `@annually`), or `@every <duration>` Cron expression.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HexError::Parse("cron expression is empty".into()));
        }

        if let Some(rest) = strip_every_prefix(trimmed) {
            let interval_secs = parse_go_every_duration(rest, raw)?;
            return Ok(Self {
                expr: trimmed.to_owned(),
                kind: ScheduleKind::Every { interval_secs },
            });
        }

        let normalized = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };

        let parts: Vec<&str> = normalized.split_whitespace().collect();
        let (sec_str, min_str, hour_str, dom_str, mon_str, dow_str, has_seconds_field) =
            match parts.len() {
                5 => (
                    "0", parts[0], parts[1], parts[2], parts[3], parts[4], false,
                ),
                6 => (
                    parts[0], parts[1], parts[2], parts[3], parts[4], parts[5], true,
                ),
                n => {
                    return Err(HexError::Parse(format!(
                        "invalid cron expression {raw:?}: expected 5 or 6 fields, got {n}"
                    )));
                }
            };

        let seconds = parse_field(sec_str, 0, 59, false, None)?;
        let minutes = parse_field(min_str, 0, 59, false, None)?;
        let hours = parse_field(hour_str, 0, 23, false, None)?;
        let dom = parse_field(dom_str, 1, 31, true, None)?;
        let months = parse_field(mon_str, 1, 12, false, Some(parse_month_name))?;
        let dow = parse_dow_field(dow_str)?;

        Ok(Self {
            expr: trimmed.to_owned(),
            kind: ScheduleKind::Cron {
                seconds,
                minutes,
                hours,
                dom,
                months,
                dow,
                has_seconds_field,
            },
        })
    }

    pub fn expression(&self) -> &str {
        &self.expr
    }

    pub fn has_seconds_field(&self) -> bool {
        match &self.kind {
            ScheduleKind::Cron {
                has_seconds_field, ..
            } => *has_seconds_field,
            ScheduleKind::Every { interval_secs } => *interval_secs % 60 != 0,
        }
    }

    /// Report whether this schedule was parsed from an `@every <duration>` descriptor.
    pub fn is_every(&self) -> bool {
        matches!(self.kind, ScheduleKind::Every { .. })
    }

    /// Return the interval in whole seconds if this schedule is an `@every <duration>` descriptor.
    pub fn interval_seconds(&self) -> Option<i64> {
        match self.kind {
            ScheduleKind::Every { interval_secs } => Some(interval_secs),
            ScheduleKind::Cron { .. } => None,
        }
    }

    /// Report whether `dt` matches this schedule (second-accurate; 5-field expressions match at second `0`).
    pub fn matches<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> bool {
        match &self.kind {
            ScheduleKind::Cron { .. } => self.matches_naive(dt.naive_local()),
            ScheduleKind::Every { interval_secs } => {
                dt.timestamp().rem_euclid(*interval_secs) == 0
            }
        }
    }

    /// Report whether `dt` matches at minute granularity (ignoring seconds).
    pub fn matches_minute<Tz: TimeZone>(&self, dt: &DateTime<Tz>) -> bool {
        match &self.kind {
            ScheduleKind::Cron {
                minutes,
                hours,
                dom,
                months,
                dow,
                ..
            } => {
                let naive = dt.naive_local();
                months.contains(naive.month())
                    && day_matches(dom, dow, naive.day(), naive.weekday().num_days_from_sunday())
                    && hours.contains(naive.hour())
                    && minutes.contains(naive.minute())
            }
            ScheduleKind::Every { interval_secs } => {
                let minute_start = dt.timestamp().div_euclid(60) * 60;
                let rem = minute_start.rem_euclid(*interval_secs);
                rem == 0 || (*interval_secs - rem) < 60
            }
        }
    }

    pub fn matches_naive(&self, dt: NaiveDateTime) -> bool {
        match &self.kind {
            ScheduleKind::Cron {
                seconds,
                minutes,
                hours,
                dom,
                months,
                dow,
                ..
            } => {
                months.contains(dt.month())
                    && day_matches(dom, dow, dt.day(), dt.weekday().num_days_from_sunday())
                    && hours.contains(dt.hour())
                    && minutes.contains(dt.minute())
                    && seconds.contains(dt.second())
            }
            ScheduleKind::Every { interval_secs } => {
                dt.and_utc().timestamp().rem_euclid(*interval_secs) == 0
            }
        }
    }

    /// Compute the earliest UTC timestamp strictly after `after` matching this schedule.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_after_naive(after.naive_utc())
            .map(|naive| Utc.from_utc_datetime(&naive))
    }

    /// Compute the earliest `NaiveDateTime` strictly after `after` matching this schedule.
    pub fn next_after_naive(&self, after: NaiveDateTime) -> Option<NaiveDateTime> {
        let base = after.with_nanosecond(0)?;
        match &self.kind {
            ScheduleKind::Every { interval_secs } => {
                base.checked_add_signed(Duration::seconds(*interval_secs))
            }
            ScheduleKind::Cron {
                seconds,
                minutes,
                hours,
                dom,
                months,
                dow,
                ..
            } => {
                let mut t = base + Duration::seconds(1);
                let max_year = after.year() + 5;

                while t.year() <= max_year {
                    if !months.contains(t.month()) {
                        let (ny, nm) = if t.month() == 12 {
                            (t.year() + 1, 1)
                        } else {
                            (t.year(), t.month() + 1)
                        };
                        t = NaiveDate::from_ymd_opt(ny, nm, 1)?.and_hms_opt(0, 0, 0)?;
                        continue;
                    }
                    if !day_matches(dom, dow, t.day(), t.weekday().num_days_from_sunday()) {
                        let next_day = t.date().succ_opt()?;
                        t = next_day.and_hms_opt(0, 0, 0)?;
                        continue;
                    }
                    if !hours.contains(t.hour()) {
                        let next_hour = (t + Duration::hours(1))
                            .with_minute(0)?
                            .with_second(0)?;
                        t = next_hour;
                        continue;
                    }
                    if !minutes.contains(t.minute()) {
                        let next_min = (t + Duration::minutes(1)).with_second(0)?;
                        t = next_min;
                        continue;
                    }
                    if !seconds.contains(t.second()) {
                        t += Duration::seconds(1);
                        continue;
                    }
                    return Some(t);
                }
                None
            }
        }
    }
}

fn day_matches(dom: &CronField, dow: &CronField, day: u32, dow_sun0: u32) -> bool {
    match (dom.is_wildcard, dow.is_wildcard) {
        (true, true) => true,
        (false, true) => dom.contains(day),
        (true, false) => dow.contains(dow_sun0),
        // Standard Vixie / robfig/cron semantics: when both dom and dow are restricted,
        // either matching fires the schedule.
        (false, false) => dom.contains(day) || dow.contains(dow_sun0),
    }
}

/// Extract `<duration>` from `@every <duration>` (case-insensitive prefix followed by whitespace).
fn strip_every_prefix(trimmed: &str) -> Option<&str> {
    let prefix = trimmed.get(..6)?;
    if !prefix.eq_ignore_ascii_case("@every") {
        return None;
    }
    let rest = &trimmed[6..];
    if rest.is_empty() {
        return Some("");
    }
    let first = rest.chars().next()?;
    if first.is_whitespace() {
        Some(rest.trim())
    } else {
        None
    }
}

/// Parse a Go `time.ParseDuration`-compatible positive duration string for `@every <duration>`
/// (`ns`, `us`/`µs`/`μs`, `ms`, `s`, `m`, `h` and combinations like `1h30m`, `2m30s`, `1.5h`),
/// returning whole seconds with a 1-second floor matching `robfig/cron`'s `Every(duration)`.
fn parse_go_every_duration(spec: &str, raw_expr: &str) -> Result<i64> {
    let s = spec.trim();
    if s.is_empty() {
        return Err(HexError::Parse(format!(
            "invalid @every expression {raw_expr:?}: missing duration"
        )));
    }
    if s.chars().any(char::is_whitespace) {
        return Err(HexError::Parse(format!(
            "invalid @every expression {raw_expr:?}: unexpected whitespace in duration"
        )));
    }
    if s.starts_with('-') {
        return Err(HexError::Parse(format!(
            "invalid @every expression {raw_expr:?}: duration must be positive"
        )));
    }
    let s = s.strip_prefix('+').unwrap_or(s);
    if s.is_empty() {
        return Err(HexError::Parse(format!(
            "invalid @every expression {raw_expr:?}: missing duration"
        )));
    }

    const MAX_NS: u128 = (i64::MAX as u128) / 2;
    let bytes = s.as_bytes();
    let mut pos = 0usize;
    let mut total_ns: u128 = 0;

    while pos < bytes.len() {
        // Parse integer part and optional fractional part.
        let num_start = pos;
        let mut has_int_digits = false;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            has_int_digits = true;
            pos += 1;
        }
        let int_str = &s[num_start..pos];

        let mut frac_str = "";
        if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let frac_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            frac_str = &s[frac_start..pos];
        }

        if !has_int_digits && frac_str.is_empty() {
            return Err(HexError::Parse(format!(
                "invalid @every duration {spec:?} in {raw_expr:?}"
            )));
        }

        // Parse unit identifier (letters / micro sign).
        let unit_start = pos;
        while pos < bytes.len() {
            let ch = s[pos..].chars().next().unwrap();
            if ch.is_ascii_digit() || ch == '.' {
                break;
            }
            pos += ch.len_utf8();
        }
        let unit = &s[unit_start..pos];
        let unit_ns: u128 = match unit {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3_600 * 1_000_000_000,
            "" => {
                return Err(HexError::Parse(format!(
                    "missing unit in @every duration {spec:?} ({raw_expr:?})"
                )));
            }
            other => {
                return Err(HexError::Parse(format!(
                    "unknown unit {other:?} in @every duration {spec:?} ({raw_expr:?})"
                )));
            }
        };

        let int_val: u128 = if int_str.is_empty() {
            0
        } else {
            int_str.parse::<u128>().map_err(|_| {
                HexError::Parse(format!(
                    "duration overflow in @every expression {raw_expr:?}"
                ))
            })?
        };
        let int_ns = int_val.checked_mul(unit_ns).ok_or_else(|| {
            HexError::Parse(format!(
                "duration overflow in @every expression {raw_expr:?}"
            ))
        })?;

        let mut frac_ns: u128 = 0;
        if !frac_str.is_empty() {
            // Up to 9 fractional digits suffice for nanosecond precision; compute exact integer scale.
            let mut scale: u128 = 1;
            let mut frac_val: u128 = 0;
            for b in frac_str.bytes().take(9) {
                scale *= 10;
                frac_val = frac_val * 10 + u128::from(b - b'0');
            }
            frac_ns = frac_val
                .checked_mul(unit_ns)
                .map(|v| v / scale)
                .ok_or_else(|| {
                    HexError::Parse(format!(
                        "duration overflow in @every expression {raw_expr:?}"
                    ))
                })?;
        }

        total_ns = total_ns
            .checked_add(int_ns)
            .and_then(|v| v.checked_add(frac_ns))
            .filter(|&v| v <= MAX_NS)
            .ok_or_else(|| {
                HexError::Parse(format!(
                    "duration overflow in @every expression {raw_expr:?}"
                ))
            })?;
    }

    if total_ns == 0 {
        return Err(HexError::Parse(format!(
            "invalid @every expression {raw_expr:?}: duration must be > 0"
        )));
    }

    // Match robfig/cron's `Every(duration)`: truncate sub-second remainder, floor at 1 second.
    let secs = (total_ns / 1_000_000_000).max(1);
    i64::try_from(secs).map_err(|_| {
        HexError::Parse(format!(
            "duration overflow in @every expression {raw_expr:?}"
        ))
    })
}

/// Quick validation check for 5- or 6-field Cron expressions.
pub fn is_valid_cron(expr: &str) -> bool {
    CronSchedule::parse(expr).is_ok()
}

fn parse_month_name(tok: &str) -> Option<u32> {
    match tok.to_ascii_uppercase().as_str() {
        "JAN" => Some(1),
        "FEB" => Some(2),
        "MAR" => Some(3),
        "APR" => Some(4),
        "MAY" => Some(5),
        "JUN" => Some(6),
        "JUL" => Some(7),
        "AUG" => Some(8),
        "SEP" => Some(9),
        "OCT" => Some(10),
        "NOV" => Some(11),
        "DEC" => Some(12),
        _ => None,
    }
}

fn parse_dow_name(tok: &str) -> Option<u32> {
    match tok.to_ascii_uppercase().as_str() {
        "SUN" => Some(0),
        "MON" => Some(1),
        "TUE" => Some(2),
        "WED" => Some(3),
        "THU" => Some(4),
        "FRI" => Some(5),
        "SAT" => Some(6),
        _ => None,
    }
}

fn parse_dow_field(raw: &str) -> Result<CronField> {
    let parsed = parse_field(raw, 0, 7, true, Some(parse_dow_name))?;
    let mut mask = parsed.mask;
    // Map Sunday=7 onto bit 0.
    if (mask & (1u64 << 7)) != 0 {
        mask |= 1u64 << 0;
        mask &= !(1u64 << 7);
    }
    Ok(CronField {
        mask,
        is_wildcard: parsed.is_wildcard,
    })
}

fn parse_field(
    raw: &str,
    min: u32,
    max: u32,
    allow_question: bool,
    name_parser: Option<fn(&str) -> Option<u32>>,
) -> Result<CronField> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HexError::Parse("empty cron field".into()));
    }
    if trimmed == "*" || (allow_question && trimmed == "?") {
        let mut mask = 0u64;
        for v in min..=max {
            mask |= 1u64 << v;
        }
        return Ok(CronField {
            mask,
            is_wildcard: true,
        });
    }

    let mut mask = 0u64;
    for item in trimmed.split(',') {
        let part = item.trim();
        if part.is_empty() {
            return Err(HexError::Parse(format!(
                "empty list element in cron field {raw:?}"
            )));
        }

        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let step: u32 = rhs.trim().parse().map_err(|_| {
                HexError::Parse(format!("invalid step {rhs:?} in cron field {raw:?}"))
            })?;
            if step == 0 {
                return Err(HexError::Parse(format!(
                    "step cannot be 0 in cron field {raw:?}"
                )));
            }
            (lhs.trim(), step)
        } else {
            (part, 1u32)
        };

        let (start, end) = if range_part == "*" || (allow_question && range_part == "?") {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start = parse_atom(a.trim(), min, max, name_parser)?;
            let end = parse_atom(b.trim(), min, max, name_parser)?;
            if start > end {
                return Err(HexError::Parse(format!(
                    "range start {start} > end {end} in cron field {raw:?}"
                )));
            }
            (start, end)
        } else {
            let val = parse_atom(range_part, min, max, name_parser)?;
            if part.contains('/') {
                (val, max)
            } else {
                (val, val)
            }
        };

        let mut cur = start;
        while cur <= end {
            mask |= 1u64 << cur;
            cur = cur.saturating_add(step);
        }
    }

    if mask == 0 {
        return Err(HexError::Parse(format!(
            "cron field {raw:?} matched no values"
        )));
    }
    Ok(CronField {
        mask,
        is_wildcard: false,
    })
}

fn parse_atom(
    tok: &str,
    min: u32,
    max: u32,
    name_parser: Option<fn(&str) -> Option<u32>>,
) -> Result<u32> {
    let val = if let Ok(n) = tok.parse::<u32>() {
        n
    } else if let Some(parser) = name_parser
        && let Some(n) = parser(tok)
    {
        n
    } else {
        return Err(HexError::Parse(format!("invalid cron token {tok:?}")));
    };
    if val < min || val > max {
        return Err(HexError::Parse(format!(
            "cron value {val} out of bounds [{min}, {max}]"
        )));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
    }

    #[test]
    fn parses_five_field_cron_and_computes_next_after() {
        let sched = CronSchedule::parse("*/10 * * * *").unwrap();
        assert!(!sched.has_seconds_field());
        assert!(sched.matches(&utc(2026, 6, 15, 12, 20, 0)));
        assert!(!sched.matches(&utc(2026, 6, 15, 12, 20, 5)));
        assert_eq!(
            sched.next_after(utc(2026, 6, 15, 12, 20, 0)),
            Some(utc(2026, 6, 15, 12, 30, 0))
        );
        assert_eq!(
            sched.next_after(utc(2026, 6, 15, 12, 55, 10)),
            Some(utc(2026, 6, 15, 13, 0, 0))
        );

        let daily = CronSchedule::parse("20 4 * * *").unwrap();
        assert_eq!(
            daily.next_after(utc(2026, 6, 15, 4, 20, 0)),
            Some(utc(2026, 6, 16, 4, 20, 0))
        );
    }

    #[test]
    fn parses_six_field_robfig_cron_ranges_lists_and_names() {
        let sched = CronSchedule::parse("15,45 */5 8-18 * JAN,JUN MON-FRI").unwrap();
        assert!(sched.has_seconds_field());
        // 2026-06-15 is Monday
        assert!(sched.matches(&utc(2026, 6, 15, 8, 5, 15)));
        assert!(sched.matches(&utc(2026, 6, 15, 8, 5, 45)));
        assert!(!sched.matches(&utc(2026, 6, 15, 8, 5, 30)));
        assert!(!sched.matches(&utc(2026, 6, 14, 8, 5, 15))); // Sunday

        assert_eq!(
            sched.next_after(utc(2026, 6, 15, 8, 5, 15)),
            Some(utc(2026, 6, 15, 8, 5, 45))
        );
        assert_eq!(
            sched.next_after(utc(2026, 6, 15, 8, 5, 45)),
            Some(utc(2026, 6, 15, 8, 10, 15))
        );
    }

    #[test]
    fn supports_sunday_7_descriptors_and_rejects_invalid() {
        let sun = CronSchedule::parse("0 9 * * 7").unwrap();
        // 2026-06-14 is Sunday
        assert!(sun.matches(&utc(2026, 6, 14, 9, 0, 0)));

        let hourly = CronSchedule::parse("@hourly").unwrap();
        assert_eq!(
            hourly.next_after(utc(2026, 6, 15, 10, 15, 0)),
            Some(utc(2026, 6, 15, 11, 0, 0))
        );

        assert!(!is_valid_cron(""));
        assert!(!is_valid_cron("* * *"));
        assert!(!is_valid_cron("*/0 * * * *"));
        assert!(!is_valid_cron("60 * * * *"));
        assert!(!is_valid_cron("0 10-5 * * *"));
        assert!(!is_valid_cron("0 0 32 * *"));
    }

    #[test]
    fn parses_every_durations_and_evaluates_schedule() {
        let s30 = CronSchedule::parse("@every 30s").unwrap();
        assert!(s30.is_every());
        assert_eq!(s30.interval_seconds(), Some(30));
        assert!(s30.has_seconds_field());
        assert!(s30.matches(&utc(2026, 6, 15, 12, 0, 0)));
        assert!(s30.matches(&utc(2026, 6, 15, 12, 0, 30)));
        assert!(!s30.matches(&utc(2026, 6, 15, 12, 0, 15)));
        assert!(s30.matches_minute(&utc(2026, 6, 15, 12, 1, 17)));
        assert_eq!(
            s30.next_after(utc(2026, 6, 15, 12, 0, 10)),
            Some(utc(2026, 6, 15, 12, 0, 40))
        );

        let m5 = CronSchedule::parse("@every 5m").unwrap();
        assert_eq!(m5.interval_seconds(), Some(300));
        assert!(!m5.has_seconds_field());
        assert!(m5.matches_minute(&utc(2026, 6, 15, 12, 5, 42)));
        assert!(!m5.matches_minute(&utc(2026, 6, 15, 12, 6, 0)));
        assert_eq!(
            m5.next_after(utc(2026, 6, 15, 12, 2, 15)),
            Some(utc(2026, 6, 15, 12, 7, 15))
        );

        let combo = CronSchedule::parse("@EVERY  1h30m").unwrap();
        assert_eq!(combo.interval_seconds(), Some(5400));
        assert_eq!(
            combo.next_after(utc(2026, 6, 15, 10, 0, 0)),
            Some(utc(2026, 6, 15, 11, 30, 0))
        );
        assert!(combo.matches_minute(&utc(2026, 6, 15, 1, 30, 10)));
        assert!(!combo.matches_minute(&utc(2026, 6, 15, 1, 31, 0)));

        let full = CronSchedule::parse("@every 2h15m45s").unwrap();
        assert_eq!(full.interval_seconds(), Some(2 * 3600 + 15 * 60 + 45));

        let frac = CronSchedule::parse("@every 1.5h").unwrap();
        assert_eq!(frac.interval_seconds(), Some(5400));

        let subsec = CronSchedule::parse("@every 500ms").unwrap();
        assert_eq!(subsec.interval_seconds(), Some(1));

        // 90s interval fires in minutes 0 (at 0s) and 1 (at 90s), skips minute 2 (120..180)
        let s90 = CronSchedule::parse("@every 90s").unwrap();
        assert!(s90.matches_minute(&Utc.timestamp_opt(0, 0).unwrap()));
        assert!(s90.matches_minute(&Utc.timestamp_opt(60, 0).unwrap()));
        assert!(!s90.matches_minute(&Utc.timestamp_opt(120, 0).unwrap()));
        assert!(s90.matches_minute(&Utc.timestamp_opt(180, 0).unwrap()));

        // Reject invalid @every expressions
        for bad in [
            "@every",
            "@every   ",
            "@every 0s",
            "@every -5m",
            "@every 30",
            "@every 5d",
            "@every 5m extra",
            "@everywhere 5m",
            "@every abc",
        ] {
            assert!(!is_valid_cron(bad), "expected {bad:?} to be rejected");
        }
    }
}
