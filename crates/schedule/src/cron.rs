//! Pure-Rust, `wasm32`-clean 5-field Vixie cron parser and civil-time matcher.

use std::str::FromStr;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

/// Error returned when parsing a 5-field Vixie cron expression fails.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid cron expression: {0}")]
pub struct CronParseError(String);

/// Compiled 5-field Vixie cron expression (`minute hour dom month dow`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExpr {
    minutes: u64,
    hours: u32,
    dom: u32,
    months: u16,
    dow: u8,
    dom_wildcard: bool,
    dow_wildcard: bool,
}

impl FromStr for CronExpr {
    type Err = CronParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CronParseError("empty expression".into()));
        }
        let expanded = match trimmed.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => trimmed,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CronParseError(format!(
                "expected 5 fields, found {}",
                fields.len()
            )));
        }

        let minutes = parse_field(fields[0], 0, 59, FieldKind::Numeric)?;
        let hours = parse_field(fields[1], 0, 23, FieldKind::Numeric)? as u32;
        let dom_wildcard = fields[2] == "*";
        let dom = parse_field(fields[2], 1, 31, FieldKind::Numeric)? as u32;
        let months = parse_field(fields[3], 1, 12, FieldKind::Month)? as u16;
        let dow_wildcard = fields[4] == "*";
        let dow_raw = parse_field(fields[4], 0, 7, FieldKind::Weekday)?;
        // Normalize Sunday = 7 into bit 0.
        let dow = ((dow_raw & 0x7f) | ((dow_raw >> 7) & 1)) as u8;

        if minutes == 0 || hours == 0 || dom == 0 || months == 0 || dow == 0 {
            return Err(CronParseError("empty schedule field".into()));
        }

        Ok(Self {
            minutes,
            hours,
            dom,
            months,
            dow,
            dom_wildcard,
            dow_wildcard,
        })
    }
}

#[derive(Clone, Copy)]
enum FieldKind {
    Numeric,
    Month,
    Weekday,
}

fn parse_field(raw: &str, min: u8, max: u8, kind: FieldKind) -> Result<u64, CronParseError> {
    if raw.is_empty() {
        return Err(CronParseError("empty field".into()));
    }
    let mut mask = 0u64;
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(CronParseError(format!("empty list item in '{raw}'")));
        }
        let (base, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                if rhs.contains('/') || rhs.is_empty() {
                    return Err(CronParseError(format!("invalid step in '{part}'")));
                }
                let step = rhs
                    .parse::<u8>()
                    .map_err(|_| CronParseError(format!("invalid step '{rhs}'")))?;
                if step == 0 {
                    return Err(CronParseError("step cannot be zero".into()));
                }
                (lhs, Some(step))
            }
            None => (part, None),
        };

        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((lo_s, hi_s)) = base.split_once('-') {
            if hi_s.contains('-') {
                return Err(CronParseError(format!("invalid range '{base}'")));
            }
            let lo = parse_atom(lo_s, min, max, kind)?;
            let mut hi = parse_atom(hi_s, min, max, kind)?;
            // Allow named ranges ending on Sunday such as FRI-SUN.
            if matches!(kind, FieldKind::Weekday)
                && hi == 0
                && lo > 0
                && hi_s.eq_ignore_ascii_case("sun")
            {
                hi = 7;
            }
            if lo > hi {
                return Err(CronParseError(format!("inverted range '{base}'")));
            }
            (lo, hi)
        } else {
            let val = parse_atom(base, min, max, kind)?;
            if step.is_some() {
                (val, max)
            } else {
                (val, val)
            }
        };

        let stride = step.unwrap_or(1);
        let mut cur = start;
        while cur <= end {
            mask |= 1u64 << cur;
            match cur.checked_add(stride) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    Ok(mask)
}

fn parse_atom(raw: &str, min: u8, max: u8, kind: FieldKind) -> Result<u8, CronParseError> {
    if raw.is_empty() {
        return Err(CronParseError("empty token".into()));
    }
    if let Ok(num) = raw.parse::<u8>() {
        if (min..=max).contains(&num) {
            return Ok(num);
        }
        return Err(CronParseError(format!(
            "value {num} out of range {min}..={max}"
        )));
    }
    let upper = raw.to_ascii_uppercase();
    let named = match kind {
        FieldKind::Numeric => None,
        FieldKind::Month => match upper.as_str() {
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
        },
        FieldKind::Weekday => match upper.as_str() {
            "SUN" => Some(0),
            "MON" => Some(1),
            "TUE" => Some(2),
            "WED" => Some(3),
            "THU" => Some(4),
            "FRI" => Some(5),
            "SAT" => Some(6),
            _ => None,
        },
    };
    named.ok_or_else(|| CronParseError(format!("invalid token '{raw}'")))
}

impl CronExpr {
    fn matches_month(&self, month: u32) -> bool {
        (1..=12).contains(&month) && (self.months & (1u16 << month)) != 0
    }

    fn matches_day(&self, date: NaiveDate) -> bool {
        let dom_hit = (self.dom & (1u32 << date.day())) != 0;
        let dow_num = date.weekday().num_days_from_sunday();
        let dow_hit = (self.dow & (1u8 << dow_num)) != 0;
        if self.dom_wildcard || self.dow_wildcard {
            dom_hit && dow_hit
        } else {
            // Standard Vixie cron: when both DOM and DOW are restricted, either matches.
            dom_hit || dow_hit
        }
    }

    fn next_hour_ge(&self, hour: u32) -> Option<u32> {
        (hour..=23).find(|&h| (self.hours & (1u32 << h)) != 0)
    }

    fn next_minute_ge(&self, minute: u32) -> Option<u32> {
        (minute..=59).find(|&m| (self.minutes & (1u64 << m)) != 0)
    }

    /// Find the earliest civil wall-clock minute strictly after `from`.
    pub fn find_next_after(&self, from: NaiveDateTime) -> Option<NaiveDateTime> {
        let base_time = NaiveTime::from_hms_opt(from.hour(), from.minute(), 0)?;
        let start = NaiveDateTime::new(from.date(), base_time) + Duration::minutes(1);
        let max_year = start.year().saturating_add(28);

        let mut year = start.year();
        let mut month = start.month();
        let mut day = start.day();
        let mut hour = start.hour();
        let mut minute = start.minute();

        while year <= max_year {
            if !self.matches_month(month) {
                if let Some(next_month) = ((month + 1)..=12).find(|&m| self.matches_month(m)) {
                    month = next_month;
                } else {
                    year += 1;
                    month = (1..=12).find(|&m| self.matches_month(m))?;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                // Past end of month; roll to next month.
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            };

            if !self.matches_day(date) {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            }

            let Some(matched_hour) = self.next_hour_ge(hour) else {
                day += 1;
                hour = 0;
                minute = 0;
                continue;
            };
            if matched_hour != hour {
                hour = matched_hour;
                minute = 0;
            }

            let Some(matched_minute) = self.next_minute_ge(minute) else {
                hour += 1;
                minute = 0;
                if hour >= 24 {
                    day += 1;
                    hour = 0;
                }
                continue;
            };
            minute = matched_minute;

            let time = NaiveTime::from_hms_opt(hour, minute, 0)?;
            return Some(NaiveDateTime::new(date, time));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::next_cron_fire;
    use chrono::{DateTime, Utc};
    use chrono_tz::America::New_York;

    fn dt(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn parses_ranges_steps_lists_names_and_nicknames() {
        let expr: CronExpr = "*/15 9-17 1,15 JAN-MAR MON-FRI".parse().unwrap();
        let next = next_cron_fire(&expr, chrono_tz::UTC, dt("2026-01-01T08:50:00Z")).unwrap();
        assert_eq!(next.to_rfc3339(), "2026-01-01T09:00:00+00:00");

        let sun7: CronExpr = "0 10 * * 7".parse().unwrap();
        let next_sun = next_cron_fire(&sun7, chrono_tz::UTC, dt("2026-03-07T10:00:00Z")).unwrap();
        assert_eq!(next_sun.to_rfc3339(), "2026-03-08T10:00:00+00:00");

        let fri_sun: CronExpr = "30 8 * * FRI-SUN".parse().unwrap();
        let next_sat =
            next_cron_fire(&fri_sun, chrono_tz::UTC, dt("2026-03-06T08:30:00Z")).unwrap();
        assert_eq!(next_sat.to_rfc3339(), "2026-03-07T08:30:00+00:00");

        let daily: CronExpr = "@daily".parse().unwrap();
        let next_day = next_cron_fire(&daily, chrono_tz::UTC, dt("2026-03-06T00:00:00Z")).unwrap();
        assert_eq!(next_day.to_rfc3339(), "2026-03-07T00:00:00+00:00");
    }

    #[test]
    fn vixie_dom_dow_or_semantics_and_leap_day() {
        // 15th of month OR Monday
        let expr: CronExpr = "0 9 15 * 1".parse().unwrap();
        // 2026-03-08 is Sunday -> next Monday is 2026-03-09 (matches DOW)
        let n1 = next_cron_fire(&expr, chrono_tz::UTC, dt("2026-03-08T00:00:00Z")).unwrap();
        assert_eq!(n1.to_rfc3339(), "2026-03-09T09:00:00+00:00");
        // After Monday 2026-03-09 -> Sunday 2026-03-15 (matches DOM)
        let n2 = next_cron_fire(&expr, chrono_tz::UTC, n1).unwrap();
        assert_eq!(n2.to_rfc3339(), "2026-03-15T09:00:00+00:00");

        // Feb 29 leap year
        let leap: CronExpr = "0 12 29 2 *".parse().unwrap();
        let next_leap = next_cron_fire(&leap, chrono_tz::UTC, dt("2026-01-01T00:00:00Z")).unwrap();
        assert_eq!(next_leap.to_rfc3339(), "2028-02-29T12:00:00+00:00");
    }

    #[test]
    fn dst_spring_gap_skips_and_fall_fold_picks_earliest_without_double_fire() {
        // US spring-forward: 2026-03-08 02:30 America/New_York does not exist
        let gap: CronExpr = "30 2 * * *".parse().unwrap();
        let fired = next_cron_fire(&gap, New_York, dt("2026-03-08T06:00:00Z")).unwrap();
        assert_eq!(fired.to_rfc3339(), "2026-03-09T06:30:00+00:00");

        // US fall-back: 2026-11-01 01:30 occurs twice: 05:30Z (EDT) and 06:30Z (EST)
        let fold: CronExpr = "30 1 * * *".parse().unwrap();
        let first = next_cron_fire(&fold, New_York, dt("2026-11-01T05:00:00Z")).unwrap();
        assert_eq!(first.to_rfc3339(), "2026-11-01T05:30:00+00:00");
        // Calling again right after first instant must advance to next day, not re-fire at 06:30Z
        let second = next_cron_fire(&fold, New_York, first).unwrap();
        assert_eq!(second.to_rfc3339(), "2026-11-02T06:30:00+00:00");
    }

    #[test]
    fn rejects_invalid_and_impossible_cron_expressions() {
        for bad in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "5-2 * * * *",
            "0 0 1 FOO *",
        ] {
            assert!(
                bad.parse::<CronExpr>().is_err(),
                "expected error for '{bad}'"
            );
        }
        // Feb 31 parses syntactically in Vixie cron, but has no valid calendar candidate
        let impossible: CronExpr = "0 0 31 2 *".parse().unwrap();
        assert!(next_cron_fire(&impossible, chrono_tz::UTC, dt("2026-01-01T00:00:00Z")).is_err());
    }
}
