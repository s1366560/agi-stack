//! Pure Wasm32-clean Opensky policy engine: closed desktop batch validation,
//! strict explicit `/` protocol parsing, deterministic structural risk floors
//! with bidi/hidden-character escaping, workflow placeholder compilation/binding,
//! and non-overlapping numbered badge layout.

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod badges;
pub mod commands;
pub mod risk;
pub mod workflows;

pub use badges::{layout_numbered_badges, ControlRect, NumberedBadge, MAX_NUMBERED_BADGES};
pub use commands::{
    normalize_shortcut, parse_protocol_command, validate_desktop_batch, BrowserCommand,
    LearningCommand, LocalCommand, ValidatedBatch, MAX_BATCH_SIZE,
};
pub use risk::{
    classify_risk, escape_hidden_chars, higher_risk_cost, structural_risk_floor, RiskContext,
    RiskCost, RiskVerdict, StructuralRiskFloor,
};
pub use workflows::{bind_workflow_placeholders, compile_workflow_step};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum PolicyError {
    InvalidBatchSize { count: usize, max: usize },
    UnsupportedAction { index: usize, action: String },
    MissingEffect { index: usize },
    CoordinateOutOfBounds { index: usize, field: String },
    InvalidArgument { index: usize, reason: String },
    InvalidWorkflowStep { reason: String },
    MissingWorkflowVariable { name: String },
    InvalidWorkflowVariable { name: String, reason: String },
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBatchSize { count, max } => {
                write!(f, "batch size {count} out of bounds (expected 1..={max})")
            }
            Self::UnsupportedAction { index, action } => {
                write!(f, "step {index} uses unsupported action '{action}'")
            }
            Self::MissingEffect { index } => {
                write!(f, "step {index} requires a non-empty effect")
            }
            Self::CoordinateOutOfBounds { index, field } => {
                write!(
                    f,
                    "step {index} coordinate '{field}' must be finite and within 0..=1000"
                )
            }
            Self::InvalidArgument { index, reason } => {
                write!(f, "step {index} has invalid argument: {reason}")
            }
            Self::InvalidWorkflowStep { reason } => {
                write!(f, "invalid workflow step: {reason}")
            }
            Self::MissingWorkflowVariable { name } => {
                write!(f, "missing required workflow variable '{name}'")
            }
            Self::InvalidWorkflowVariable { name, reason } => {
                write!(f, "invalid workflow variable '{name}': {reason}")
            }
        }
    }
}

impl std::error::Error for PolicyError {}
