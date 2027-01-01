//! Execution bounds and single-pass placeholder binding.

use std::collections::BTreeMap;

use crate::OpenskyWorkflowStepDto;

use super::PolicyError;

pub const MAX_LINE_CHARS: usize = 5_000;
pub const MAX_CONTROL_NAME_CHARS: usize = 96;
pub fn is_valid_var_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn substitute_single_pass(
    text: &str,
    vars: &BTreeMap<String, String>,
    is_control_target: bool,
) -> Result<String, PolicyError> {
    let mut rendered = String::with_capacity(text.len().min(MAX_LINE_CHARS));
    let mut total_chars = 0usize;
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        let literal = &rest[..open];
        total_chars += literal.chars().count();
        if total_chars > MAX_LINE_CHARS {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "bound workflow step exceeds 5000 characters".into(),
            });
        }
        rendered.push_str(literal);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "unclosed placeholder in workflow step".into(),
            });
        };
        let name = &after_open[..close];
        if !is_valid_var_name(name) {
            return Err(PolicyError::InvalidWorkflowVariable {
                name: name.to_string(),
                reason: "invalid placeholder identifier".into(),
            });
        }
        let Some(value) = vars.get(name) else {
            return Err(PolicyError::MissingWorkflowVariable {
                name: name.to_string(),
            });
        };
        let val_chars = value.chars().count();
        if value.trim().is_empty() || val_chars > MAX_LINE_CHARS {
            return Err(PolicyError::InvalidWorkflowVariable {
                name: name.to_string(),
                reason: "variable value must be 1..=5000 non-whitespace characters".into(),
            });
        }
        total_chars += val_chars;
        if total_chars > MAX_LINE_CHARS {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "bound workflow step exceeds 5000 characters".into(),
            });
        }
        rendered.push_str(value);
        rest = &after_open[close + 2..];
    }
    total_chars += rest.chars().count();
    if total_chars > MAX_LINE_CHARS {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "bound workflow step exceeds 5000 characters".into(),
        });
    }
    rendered.push_str(rest);
    if is_control_target && (rendered.trim().is_empty() || total_chars > MAX_CONTROL_NAME_CHARS) {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "bound control target must be 1..=96 characters".into(),
        });
    }
    Ok(rendered)
}

/// Bind `{{placeholder}}` variables across workflow steps in a single pass.
/// Fails closed if any required variable is missing or invalid.
pub fn bind_workflow_placeholders(
    steps: &[OpenskyWorkflowStepDto],
    vars: &BTreeMap<String, String>,
) -> Result<Vec<OpenskyWorkflowStepDto>, PolicyError> {
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        let mut bound = step.clone();
        let is_control_target = matches!(step.action.as_str(), "click" | "wait_for" | "expect");
        if let Some(placeholder) = &step.placeholder {
            let Some(value) = vars.get(placeholder) else {
                return Err(PolicyError::MissingWorkflowVariable {
                    name: placeholder.clone(),
                });
            };
            if value.trim().is_empty() || value.chars().count() > MAX_LINE_CHARS {
                return Err(PolicyError::InvalidWorkflowVariable {
                    name: placeholder.clone(),
                    reason: "variable value must be 1..=5000 non-whitespace characters".into(),
                });
            }
            if is_control_target && value.chars().count() > MAX_CONTROL_NAME_CHARS {
                return Err(PolicyError::InvalidWorkflowVariable {
                    name: placeholder.clone(),
                    reason: "control target variable exceeds 96 characters".into(),
                });
            }
            bound.text = Some(value.clone());
            bound.placeholder = None;
        } else if let Some(text) = &step.text {
            if text.contains("{{") {
                bound.text = Some(substitute_single_pass(text, vars, is_control_target)?);
            }
        }
        out.push(bound);
    }
    Ok(out)
}
