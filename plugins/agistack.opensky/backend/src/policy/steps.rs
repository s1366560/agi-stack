//! Compile line-oriented and structured edits through one versioned DSL.
use super::{compile_workflow_step, workflows::is_valid_var_name};
use agistack_opensky_contracts::OpenskyWorkflowStepDto;
const MAX_WORKFLOW_STEPS: usize = 64;

fn reject_extra_fields(has_extra: bool, action: &str) -> Result<(), String> {
    if has_extra {
        return Err(format!(
            "workflow step '{action}' contains unsupported fields"
        ));
    }
    Ok(())
}

fn validate_structured_workflow_step(
    step: OpenskyWorkflowStepDto,
) -> Result<OpenskyWorkflowStepDto, String> {
    const MAX_STEP_TEXT_CHARS: usize = 5_000;
    const MAX_WAIT_MS: u64 = 15_000;
    const VALID_CONDITIONS: &[&str] = &[
        "selected",
        "unselected",
        "checked",
        "unchecked",
        "expanded",
        "collapsed",
    ];

    if let Some(ref p) = step.placeholder {
        if !is_valid_var_name(p) {
            return Err(format!("invalid workflow placeholder identifier '{p}'"));
        }
    }
    if let Some(ref text) = step.text {
        if text.chars().count() > MAX_STEP_TEXT_CHARS {
            return Err("workflow step text exceeds 5000 characters".into());
        }
        if text.contains('\n') || text.contains('\r') {
            return Err("workflow step text must not contain newlines".into());
        }
    }

    let action = step.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "wait" => {
            reject_extra_fields(
                step.text.is_some()
                    || step.placeholder.is_some()
                    || step.condition.is_some()
                    || step.dy.is_some()
                    || step.x.is_some()
                    || step.y.is_some(),
                "wait",
            )?;
            let ms = step.duration_ms.unwrap_or(400);
            if ms > MAX_WAIT_MS {
                return Err("wait duration exceeds 15000ms".into());
            }
            compile_workflow_step(&format!("wait {ms}"), true).map_err(|e| e.to_string())
        }
        "wait_for" | "expect" | "click" => {
            reject_extra_fields(
                step.dy.is_some() || step.x.is_some() || step.y.is_some(),
                &action,
            )?;
            if action != "wait_for" && step.duration_ms.is_some() {
                return Err(format!(
                    "workflow step '{action}' does not accept duration_ms"
                ));
            }
            if let Some(ms) = step.duration_ms {
                if ms > MAX_WAIT_MS {
                    return Err("wait_for duration exceeds 15000ms".into());
                }
            }
            let cond_prefix = if let Some(ref cond) = step.condition {
                if action == "click" {
                    return Err("click step does not accept a condition".into());
                }
                let normalized = cond.trim().to_ascii_lowercase();
                if !VALID_CONDITIONS.contains(&normalized.as_str()) {
                    return Err(format!("unsupported workflow condition '{cond}'"));
                }
                format!("{normalized} ")
            } else {
                String::new()
            };
            let target = match (&step.placeholder, step.text.as_deref().map(str::trim)) {
                (Some(p), Some(t)) => {
                    let expected = format!("{{{{{p}}}}}");
                    if t != expected {
                        return Err("workflow step text must match declared placeholder".into());
                    }
                    expected
                }
                (Some(p), None) => format!("{{{{{p}}}}}"),
                (None, Some(t)) if !t.is_empty() => t.to_string(),
                (None, _) => {
                    return Err(format!("{action} requires a target control name"));
                }
            };
            let line = match action.as_str() {
                "wait_for" => format!("wait for {cond_prefix}{target}"),
                "expect" => format!("expect {cond_prefix}{target}"),
                _ => format!("click {target}"),
            };
            let mut compiled = compile_workflow_step(&line, true).map_err(|e| e.to_string())?;
            if action == "wait_for" {
                compiled.duration_ms = step.duration_ms;
            }
            Ok(compiled)
        }
        "type" => {
            reject_extra_fields(
                step.condition.is_some()
                    || step.dy.is_some()
                    || step.x.is_some()
                    || step.y.is_some()
                    || step.duration_ms.is_some(),
                "type",
            )?;
            let text = match (&step.placeholder, step.text.as_deref()) {
                (Some(p), Some(t)) => {
                    let expected = format!("{{{{{p}}}}}");
                    if t.trim() != expected {
                        return Err("type step text must match declared placeholder".into());
                    }
                    expected
                }
                (Some(p), None) => format!("{{{{{p}}}}}"),
                (None, Some(t)) if !t.trim().is_empty() => t.to_string(),
                (None, _) => {
                    return Err("type step requires non-empty text or placeholder".into());
                }
            };
            compile_workflow_step(&format!("type {text}"), true).map_err(|e| e.to_string())
        }
        "open" => {
            reject_extra_fields(
                step.placeholder.is_some()
                    || step.condition.is_some()
                    || step.dy.is_some()
                    || step.x.is_some()
                    || step.y.is_some()
                    || step.duration_ms.is_some(),
                "open",
            )?;
            let target = step.text.as_deref().map(str::trim).unwrap_or("");
            if target.is_empty() {
                return Err("open step requires a target application".into());
            }
            compile_workflow_step(&format!("open {target}"), true).map_err(|e| e.to_string())
        }
        "scroll" => {
            reject_extra_fields(
                step.text.is_some()
                    || step.placeholder.is_some()
                    || step.condition.is_some()
                    || step.x.is_some()
                    || step.y.is_some()
                    || step.duration_ms.is_some(),
                "scroll",
            )?;
            let dy = step.dy.unwrap_or(0);
            if dy == 0 || !(-3_000..=3_000).contains(&dy) {
                return Err("scroll step requires non-zero dy within -3000..=3000".into());
            }
            let line = if dy > 0 {
                format!("scroll down {dy}")
            } else {
                format!("scroll up {}", dy.saturating_abs())
            };
            compile_workflow_step(&line, true).map_err(|e| e.to_string())
        }
        "press" => {
            reject_extra_fields(
                step.placeholder.is_some()
                    || step.condition.is_some()
                    || step.dy.is_some()
                    || step.x.is_some()
                    || step.y.is_some()
                    || step.duration_ms.is_some(),
                "press",
            )?;
            let chord = step.text.as_deref().map(str::trim).unwrap_or("");
            if chord.is_empty() {
                return Err("press step requires a valid shortcut chord".into());
            }
            compile_workflow_step(&format!("press {chord}"), true).map_err(|e| e.to_string())
        }
        "label" => {
            reject_extra_fields(
                step.placeholder.is_some()
                    || step.condition.is_some()
                    || step.dy.is_some()
                    || step.duration_ms.is_some(),
                "label",
            )?;
            let text = step.text.as_deref().map(str::trim).unwrap_or("");
            if text.is_empty() {
                return Err("label step requires non-empty text".into());
            }
            let mut compiled =
                compile_workflow_step(&format!("label {text}"), true).map_err(|e| e.to_string())?;
            match (step.x, step.y) {
                (Some(x), Some(y)) => {
                    if !x.is_finite()
                        || !y.is_finite()
                        || !(0.0..=1000.0).contains(&x)
                        || !(0.0..=1000.0).contains(&y)
                    {
                        return Err("label coordinates must be finite and within 0..=1000".into());
                    }
                    compiled.x = Some(x);
                    compiled.y = Some(y);
                }
                (None, None) => {}
                _ => {
                    return Err("label coordinates must specify both x and y".into());
                }
            }
            Ok(compiled)
        }
        other => Err(format!("unsupported workflow step action '{other}'")),
    }
}

pub(super) fn compile_steps_from_input(
    lines: Option<Vec<String>>,
    steps: Option<Vec<OpenskyWorkflowStepDto>>,
) -> Result<Vec<OpenskyWorkflowStepDto>, String> {
    let compiled = if let Some(raw_lines) = lines {
        let mut out = Vec::with_capacity(raw_lines.len());
        for line in raw_lines {
            let step = compile_workflow_step(&line, true).map_err(|e| e.to_string())?;
            out.push(step);
        }
        out
    } else if let Some(raw_steps) = steps {
        let mut out = Vec::with_capacity(raw_steps.len());
        for step in raw_steps {
            if !step.raw_line.trim().is_empty() {
                let mut verified =
                    compile_workflow_step(&step.raw_line, true).map_err(|e| e.to_string())?;
                if verified.action == "wait_for" {
                    if let Some(ms) = step.duration_ms {
                        if ms > 15_000 {
                            return Err("wait_for duration exceeds 15000ms".into());
                        }
                        verified.duration_ms = Some(ms);
                    }
                }
                out.push(verified);
            } else {
                out.push(validate_structured_workflow_step(step)?);
            }
        }
        out
    } else {
        return Err("workflow requires non-empty 'lines' or 'steps'".into());
    };

    if compiled.is_empty() || compiled.len() > MAX_WORKFLOW_STEPS {
        return Err(format!(
            "workflow must contain 1..={MAX_WORKFLOW_STEPS} steps"
        ));
    }
    Ok(compiled)
}
