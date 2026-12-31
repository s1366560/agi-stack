//! Civil-time scheduling policy shared by cloud, desktop, and headless runtimes.

pub mod cron;
pub mod kinds;

pub use cron::{CronExpr, CronParseError};
pub use kinds::{RRuleFreq, ScheduleError, ScheduleSpec, MIN_EVERY_SECONDS};

use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;

/// A cron expression cannot produce a strictly advancing calendar candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CronProjectionError {
    #[error("cron schedule has no valid future candidate")]
    Invalid,
}

/// Returns the first scheduled instant strictly after `observed_at`.
/// Missing civil times are skipped; repeated civil times use their first instant.
///
/// # Errors
/// Returns an error when the cron search fails or does not advance.
pub fn next_cron_fire(
    cron: &CronExpr,
    timezone: Tz,
    observed_at: DateTime<Utc>,
) -> Result<DateTime<Utc>, CronProjectionError> {
    // Search civil calendar values without gap snapping.
    // Resolve each value once: gaps are absent, folds use their earliest instant.
    let mut civil_cursor = observed_at.with_timezone(&timezone).naive_local();
    for _ in 0..4096 {
        let candidate = cron
            .find_next_after(civil_cursor)
            .ok_or(CronProjectionError::Invalid)?;
        if candidate <= civil_cursor {
            return Err(CronProjectionError::Invalid);
        }
        civil_cursor = candidate;
        if let Some(instant) = timezone.from_local_datetime(&candidate).earliest() {
            let utc = instant.with_timezone(&Utc);
            if utc > observed_at {
                return Ok(utc);
            }
        }
    }
    Err(CronProjectionError::Invalid)
}
