//! A form preview is read-only. Creation must include the reviewed clock and target.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ScheduleTarget {
    Isolated,
    Session { session_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum ScheduleTiming {
    After { seconds: u32 },
    At { timestamp: String },
    Every { seconds: u32 },
    Daily { time: String },
    Weekly { time: String, weekdays: Vec<u8> },
    Cron { expression: String },
    Rrule { frequency: String, time: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct SchedulePreviewDto {
    #[cfg_attr(test, ts(type = "number"))]
    pub anchor_ms: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub next_fire_at_ms: i64,
    pub time_zone: String,
    pub scope_id: String,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub session_created_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct PlanScheduleRequest {
    pub title: String,
    pub prompt: String,
    pub target: ScheduleTarget,
    pub time_zone: String,
    pub timing: ScheduleTiming,
    pub preview: Option<SchedulePreviewDto>,
}

/// The availability probe contains no instructions. Only an explicit request
/// carries the user's text to the optional model-backed title provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(untagged)]
#[serde(deny_unknown_fields)]
pub enum ScheduleTitleRequest {
    Probe { probe: bool },
    Suggest { prompt: String, locale: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(untagged)]
#[serde(deny_unknown_fields)]
pub enum ScheduleTitleResponse {
    Availability { available: bool },
    Suggestion { title: String },
}
