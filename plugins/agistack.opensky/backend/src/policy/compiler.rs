//! Workflow DSL for the admitted generation. Only the wire action bounds
//! and placeholder substitution protocol are shared with the desktop driver.
use super::commands::{
    is_allowlisted_open_target, is_valid_chord, normalize_shortcut, MAX_LABEL_CHARS,
    MAX_SCROLL_DELTA,
};
use super::{
    workflows::{is_valid_var_name, MAX_CONTROL_NAME_CHARS, MAX_LINE_CHARS},
    PolicyError,
};
use agistack_opensky_contracts::OpenskyWorkflowStepDto;
const MAX_WAIT_MS: u64 = 15_000;

const CONDITIONS: &[&str] = &[
    "selected",
    "unselected",
    "checked",
    "unchecked",
    "expanded",
    "collapsed",
];

fn strip_prefix_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    if input[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
}

/// Validate every `{{placeholder}}` token in `text` and return the extracted variable names.
fn extract_placeholders(text: &str) -> Result<Vec<String>, PolicyError> {
    let mut vars = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("{{") {
        let before = &rest[..open];
        if before.contains('{') || before.contains('}') {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "unmatched brace in workflow step".into(),
            });
        }
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "unclosed placeholder in workflow step".into(),
            });
        };
        let name = &after_open[..close];
        if !is_valid_var_name(name) {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: format!("invalid placeholder name '{name}'"),
            });
        }
        vars.push(name.to_string());
        rest = &after_open[close + 2..];
    }
    if rest.contains('{') || rest.contains('}') {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "unmatched brace in workflow step".into(),
        });
    }
    Ok(vars)
}

fn exact_placeholder(text: &str) -> Result<Option<String>, PolicyError> {
    let vars = extract_placeholders(text)?;
    if vars.len() == 1 && text == format!("{{{{{}}}}}", vars[0]) {
        Ok(Some(vars.into_iter().next().unwrap_or_default()))
    } else {
        Ok(None)
    }
}

fn empty_step(action: &str, raw_line: &str) -> OpenskyWorkflowStepDto {
    OpenskyWorkflowStepDto {
        action: action.to_string(),
        text: None,
        placeholder: None,
        condition: None,
        dy: None,
        x: None,
        y: None,
        duration_ms: None,
        raw_line: raw_line.to_string(),
    }
}

/// Compile one declarative workflow command line (`wait`, `wait for`, `expect`,
/// `click`, `type {{var}}`, `open`, `scroll`, `press`, `label`) into a typed step.
pub fn compile_workflow_step(
    line: &str,
    allow_states: bool,
) -> Result<OpenskyWorkflowStepDto, PolicyError> {
    if line.chars().count() > MAX_LINE_CHARS {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "workflow line exceeds 5000 characters".into(),
        });
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "workflow line must not be empty".into(),
        });
    }

    if trimmed.eq_ignore_ascii_case("wait") {
        let mut step = empty_step("wait", trimmed);
        step.duration_ms = Some(400);
        return Ok(step);
    }
    if let Some(ms_raw) = strip_prefix_ci(trimmed, "wait ") {
        if !ms_raw.to_ascii_lowercase().starts_with("for ") {
            let ms: u64 = ms_raw
                .trim()
                .parse()
                .map_err(|_| PolicyError::InvalidWorkflowStep {
                    reason: "invalid wait duration".into(),
                })?;
            if ms > MAX_WAIT_MS {
                return Err(PolicyError::InvalidWorkflowStep {
                    reason: "wait duration exceeds 15000ms".into(),
                });
            }
            let mut step = empty_step("wait", trimmed);
            step.duration_ms = Some(ms);
            return Ok(step);
        }
    }

    for (prefix, action) in [
        ("wait for ", "wait_for"),
        ("expect ", "expect"),
        ("click ", "click"),
        ("click_control ", "click"),
    ] {
        if let Some(rest) = strip_prefix_ci(trimmed, prefix) {
            let mut target = rest.trim();
            let mut condition = None;
            if allow_states && action != "click" {
                if let Some((word, after)) = target.split_once(char::is_whitespace) {
                    let word_lower = word.to_ascii_lowercase();
                    if CONDITIONS.contains(&word_lower.as_str()) {
                        condition = Some(word_lower);
                        target = after.trim();
                    } else if word_lower == "named" {
                        target = after.trim();
                    }
                }
            }
            if target.is_empty() {
                return Err(PolicyError::InvalidWorkflowStep {
                    reason: format!("{action} requires a target control name"),
                });
            }
            let placeholder = exact_placeholder(target)?;
            if placeholder.is_none() && target.chars().count() > MAX_CONTROL_NAME_CHARS {
                return Err(PolicyError::InvalidWorkflowStep {
                    reason: "control name exceeds 96 characters".into(),
                });
            }
            let mut step = empty_step(action, trimmed);
            step.text = Some(target.to_string());
            step.placeholder = placeholder;
            step.condition = condition;
            return Ok(step);
        }
    }

    if let Some(typed) = strip_prefix_ci(trimmed, "type ") {
        if typed.trim().is_empty() {
            return Err(PolicyError::InvalidWorkflowStep {
                reason: "type step requires non-empty text or placeholder".into(),
            });
        }
        let placeholder = exact_placeholder(typed.trim())?;
        // Also validate any embedded placeholders.
        let _ = extract_placeholders(typed)?;
        let mut step = empty_step("type", trimmed);
        step.text = Some(typed.to_string());
        step.placeholder = placeholder;
        return Ok(step);
    }

    // Other local commands must not contain placeholders.
    if trimmed.contains('{') || trimmed.contains('}') {
        return Err(PolicyError::InvalidWorkflowStep {
            reason: "placeholders are only supported in type, click, wait for, and expect steps"
                .into(),
        });
    }

    if let Some(target_raw) = strip_prefix_ci(trimmed, "open ") {
        let target = target_raw.trim().to_ascii_lowercase();
        if is_allowlisted_open_target(&target) {
            let mut step = empty_step("open", trimmed);
            step.text = Some(target);
            return Ok(step);
        }
    }

    if let Some(scroll_raw) = strip_prefix_ci(trimmed, "scroll ") {
        let s = scroll_raw.trim().to_ascii_lowercase();
        let dy = if s == "up" {
            Some(-600)
        } else if s == "down" {
            Some(600)
        } else if let Some(rest) = s.strip_prefix("up ") {
            rest.trim()
                .parse::<i32>()
                .ok()
                .filter(|&n| n > 0 && n <= MAX_SCROLL_DELTA)
                .map(|n| -n)
        } else if let Some(rest) = s.strip_prefix("down ") {
            rest.trim()
                .parse::<i32>()
                .ok()
                .filter(|&n| n > 0 && n <= MAX_SCROLL_DELTA)
        } else {
            s.parse::<i32>()
                .ok()
                .filter(|&n| n != 0 && (-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&n))
        };
        if let Some(dy) = dy {
            let mut step = empty_step("scroll", trimmed);
            step.dy = Some(dy);
            return Ok(step);
        }
    }

    if let Some(chord_raw) = strip_prefix_ci(trimmed, "press ") {
        let chord = normalize_shortcut(chord_raw.trim());
        if !chord.is_empty() && is_valid_chord(&chord) {
            let mut step = empty_step("press", trimmed);
            step.text = Some(chord);
            return Ok(step);
        }
    }

    if let Some(lbl_raw) = strip_prefix_ci(trimmed, "label ") {
        let lbl = lbl_raw.trim();
        if !lbl.is_empty() && lbl.chars().count() <= MAX_LABEL_CHARS {
            let mut step = empty_step("label", trimmed);
            step.text = Some(lbl.to_string());
            step.x = Some(500.0);
            step.y = Some(400.0);
            return Ok(step);
        }
    }

    Err(PolicyError::InvalidWorkflowStep {
        reason: format!("unknown workflow step '{trimmed}'"),
    })
}
