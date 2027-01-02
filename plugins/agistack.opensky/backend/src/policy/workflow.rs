//! Product decisions for workflow changes, listing, lookup and lessons.
//! Storage handles and execution permissions stay in the resource port.
use super::steps::compile_steps_from_input;
use agistack_opensky_contracts::{
    resource::{WorkflowDraft, WorkflowProgram, WorkflowRef, WorkflowSelection},
    OpenskyWorkflowStepDto,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Edit {
    name: Option<String>,
    description: Option<String>,
    lines: Option<Vec<String>>,
    steps: Option<Vec<OpenskyWorkflowStepDto>>,
    nonce: Option<String>,
}

pub(super) fn edit(input: Edit) -> Result<WorkflowDraft, String> {
    let name = input.name.map(|n| n.trim().to_owned());
    if name
        .as_ref()
        .is_some_and(|n| n.is_empty() || n.chars().count() > 80)
    {
        return Err("workflow name must be 1..=80 characters".into());
    }
    let keys = if let Some(nonce) = input.nonce {
        if nonce.len() < 14 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid workflow nonce".into());
        }
        let base = slugify_name(name.as_deref().ok_or("workflow name required")?, &nonce);
        let alternate = format!("{base}-{}", &nonce[8..14]);
        Some([base, alternate])
    } else {
        None
    };
    let description = input.description.map(|s| s.trim().to_owned());
    let program = if keys.is_some() || input.lines.is_some() || input.steps.is_some() {
        let steps = compile_steps_from_input(input.lines, input.steps)?;
        Some(WorkflowProgram {
            variables: extract_workflow_variables(&steps),
            steps,
        })
    } else {
        None
    };
    Ok(WorkflowDraft {
        name,
        description,
        program,
        keys,
    })
}

pub(super) fn order(items: &[WorkflowRef]) -> Vec<usize> {
    let mut indices: Vec<_> = (0..items.len()).collect();
    indices.sort_by_key(|&i| (&items[i].name, &items[i].id));
    indices
}

pub(super) fn select(target: &str, items: &[WorkflowRef]) -> WorkflowSelection {
    use WorkflowSelection::{Ambiguous, Found, Missing};
    let candidate = target.trim();
    if candidate.is_empty() {
        return Missing;
    }
    let matching = |by_id: bool| {
        let lower = candidate.to_lowercase();
        items
            .iter()
            .enumerate()
            .filter_map(|(index, w)| {
                let matches = if by_id {
                    w.id.eq_ignore_ascii_case(candidate)
                } else {
                    w.name.trim().to_lowercase() == lower
                };
                matches.then_some(index)
            })
            .collect::<Vec<_>>()
    };
    match matching(true).as_slice() {
        [index] => return Found(*index),
        [] => {}
        many => {
            return Ambiguous(format!(
                "ambiguous_workflow_target: target '{target}' matched {} workflow IDs",
                many.len()
            ))
        }
    }
    match matching(false).as_slice() {
        [index] => Found(*index),
        [] => Missing,
        many => {
            let ids = many
                .iter()
                .map(|&i| items[i].id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Ambiguous(format!("ambiguous_workflow_target: workflow name '{target}' matched {} workflows ({ids}); specify the exact workflow ID",many.len()))
        }
    }
}

pub(super) fn lesson(name: &str) -> Result<(String, String), String> {
    validate_lesson_slug(name).map(|slug| {
        (
            slug,
            "Learned from sanitized desktop workflow session".into(),
        )
    })
}

pub fn validate_lesson_slug(raw: &str) -> Result<String, String> {
    let slug = raw
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let valid = !slug.is_empty()
        && slug.len() <= 48
        && slug.as_bytes()[0].is_ascii_lowercase()
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if valid {
        Ok(slug)
    } else {
        Err("workflow name must be 1..=48 lowercase alphanumeric/hyphen characters starting with a letter".into())
    }
}

fn slugify_name(name: &str, nonce: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!("wf-{}", &nonce[..8])
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn extract_workflow_variables(steps: &[OpenskyWorkflowStepDto]) -> Vec<String> {
    let mut vars = Vec::new();
    for step in steps {
        if let Some(ref p) = step.placeholder {
            if !vars.contains(p) {
                vars.push(p.clone());
            }
        }
        if let Some(ref text) = step.text {
            let mut rest = text.as_str();
            while let Some(open) = rest.find("{{") {
                let after = &rest[open + 2..];
                let Some(close) = after.find("}}") else {
                    break;
                };
                let name = after[..close].to_string();
                if !name.is_empty() && !vars.contains(&name) {
                    vars.push(name);
                }
                rest = &after[close + 2..];
            }
        }
    }
    vars
}

/// Show the recorded gesture in the draft even when the current driver has
/// no corresponding replay primitive. The same version's compiler then
/// rejects that command at review and save instead of substituting a click.
pub(super) fn lesson_steps(
    actions: Vec<agistack_opensky_contracts::resource::LessonAction>,
) -> Vec<String> {
    use agistack_opensky_contracts::resource::LessonAction;
    let mut input = 0;
    actions
        .into_iter()
        .map(|step| match step {
            LessonAction::Pointer { action, target } => {
                // The driver can only bind an exact, literal control name.
                // Leave a visible, non-executable line for manual correction.
                match target {
                    Some(name)
                        if !name.trim().is_empty()
                            && !name.contains(['{', '}'])
                            && name.chars().count() <= super::workflows::MAX_CONTROL_NAME_CHARS =>
                    {
                        format!("{action} {name}")
                    }
                    _ => format!("unresolved {action}"),
                }
            }
            LessonAction::Type => {
                input += 1;
                format!("type {{{{input_{input}}}}}")
            }
            LessonAction::Press { chord } => format!("press {chord}"),
            LessonAction::Scroll { dx: 0, dy } if dy > 0 => format!("scroll down {dy}"),
            LessonAction::Scroll { dx: 0, dy } if dy < 0 => {
                format!("scroll up {}", dy.unsigned_abs())
            }
            // The current workflow DSL supports vertical scrolling only.
            LessonAction::Scroll { dx, dy } => format!("scroll dx {dx} dy {dy}"),
            LessonAction::Wait { duration_ms } => {
                format!("wait {}", duration_ms.unwrap_or(400).min(15_000))
            }
            LessonAction::Open { target } => format!("open {}", target.trim().to_ascii_lowercase()),
        })
        .collect()
}
