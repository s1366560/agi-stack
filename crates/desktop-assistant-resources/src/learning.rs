//! In-memory 5-minute TTL `WorkflowLesson` recorder with strict secret redaction.
//!
//! Lessons stay strictly in memory until explicitly reviewed and saved via
//! `POST /learning/save`. Raw typed values, keystrokes, password fields, and
//! screenshots are NEVER retained.

use std::time::{Duration, Instant};

use agistack_opensky_contracts::{DesktopActionDto, OpenskyLessonDto, OpenskyWorkflowDto};
use agistack_runtime::PrincipalContext;
use serde_json::json;

use crate::guard::verify::clean_name;
use crate::plugin::OpenskyState;
use crate::policy::normalize_shortcut;
use crate::workflows::{create_workflow, CreateWorkflowInput, WorkflowError};

pub const LESSON_TTL: Duration = Duration::from_secs(300);
pub const MAX_LESSON_STEPS: usize = 32;
const MAX_LEARNED_CONTROL_CHARS: usize = 96;

#[derive(Debug, Clone)]
pub struct WorkflowLesson {
    pub name: String,
    pub revision: String,
    pub steps: Vec<String>,
    pub input_counter: usize,
    pub started_at: Instant,
    pub failed: bool,
}

impl WorkflowLesson {
    pub fn new(name: String) -> Self {
        Self {
            name,
            revision: uuid::Uuid::new_v4().to_string(),
            steps: Vec::new(),
            input_counter: 0,
            started_at: Instant::now(),
            failed: false,
        }
    }

    pub fn is_expired(&self) -> bool {
        self.started_at.elapsed() >= LESSON_TTL
    }

    pub fn to_dto(&self) -> OpenskyLessonDto {
        let draft_command = if self.steps.is_empty() {
            None
        } else {
            Some(self.steps.join("\n"))
        };
        OpenskyLessonDto {
            active: true,
            revision: Some(self.revision.clone()),
            remaining_seconds: Some(
                LESSON_TTL
                    .saturating_sub(self.started_at.elapsed())
                    .as_millis()
                    .div_ceil(1000) as u32,
            ),
            name: Some(self.name.clone()),
            steps: self.steps.clone(),
            max_steps: MAX_LESSON_STEPS,
            failed: self.failed,
            draft_command,
        }
    }
}

pub fn inactive_lesson_dto() -> OpenskyLessonDto {
    OpenskyLessonDto {
        active: false,
        revision: None,
        remaining_seconds: None,
        name: None,
        steps: Vec::new(),
        max_steps: MAX_LESSON_STEPS,
        failed: false,
        draft_command: None,
    }
}

async fn lesson_details(
    state: &OpenskyState,
    principal: &PrincipalContext,
    name: &str,
) -> Result<(String, String), WorkflowError> {
    let result: Result<(String, String), String> =
        crate::policies::session(state, principal, "opensky.lesson", json!({"name":name}))
            .await
            .map_err(WorkflowError::Execution)?;
    result.map_err(WorkflowError::Invalid)
}

pub async fn start_lesson(
    state: &OpenskyState,
    principal: &PrincipalContext,
    raw_name: &str,
) -> Result<OpenskyLessonDto, WorkflowError> {
    let tenant_id = &principal.tenant_id;
    let (slug, _) = lesson_details(state, principal, raw_name).await?;
    let dto = state.start_lesson_inner(tenant_id, slug).ok_or_else(|| {
        WorkflowError::Conflict(
            "Review, save or discard the active lesson before starting another".into(),
        )
    })?;
    state.broadcast_status_for_tenant(tenant_id);
    Ok(dto)
}

pub async fn cancel_lesson(
    state: &OpenskyState,
    tenant_id: &str,
    expected: Option<&str>,
) -> Result<OpenskyLessonDto, WorkflowError> {
    let _write = state.workflow_write(tenant_id).await;
    if !state.clear_lesson_inner(tenant_id, expected) {
        return Err(WorkflowError::Conflict(
            "Learning draft changed or expired".into(),
        ));
    }
    state.broadcast_status_for_tenant(tenant_id);
    Ok(inactive_lesson_dto())
}

pub async fn review_lesson(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Result<OpenskyLessonDto, String> {
    let Some(lesson) = state.active_lesson_snapshot(&principal.tenant_id) else {
        return Err("no active workflow learning lesson (or 5-minute TTL expired)".into());
    };
    let mut dto = lesson.to_dto();
    if !dto.steps.is_empty() {
        let decision: Result<agistack_opensky_contracts::resource::WorkflowDraft, String> =
            crate::policies::session(
                state,
                principal,
                "opensky.workflow_edit",
                json!({"lines":dto.steps}),
            )
            .await?;
        dto.failed |= decision.is_err();
    }
    Ok(dto)
}

pub async fn save_lesson(
    state: &OpenskyState,
    principal: &PrincipalContext,
    override_name: Option<String>,
    override_lines: Option<Vec<String>>,
    expected: Option<&str>,
) -> Result<OpenskyWorkflowDto, WorkflowError> {
    let _write = state.workflow_write(&principal.tenant_id).await;
    let lesson = state
        .active_lesson_snapshot(&principal.tenant_id)
        .ok_or_else(|| {
            WorkflowError::Invalid(
                "no active workflow learning lesson (or 5-minute TTL expired)".into(),
            )
        })?;

    if expected.is_some_and(|rev| rev != lesson.revision) {
        return Err(WorkflowError::Conflict(
            "Learning draft changed since review".into(),
        ));
    }
    let name = override_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&lesson.name);
    let (name, description) = lesson_details(state, principal, name).await?;
    let lines = override_lines.unwrap_or(lesson.steps);
    let saved = create_workflow(
        state,
        principal,
        CreateWorkflowInput {
            name,
            description,
            lines: Some(lines),
            steps: None,
        },
    )
    .await?;
    // A newly recorded step or a fresh draft after stop must survive a late KV write.
    state.clear_lesson_inner(&principal.tenant_id, Some(&lesson.revision));
    state.broadcast_status_for_tenant(&principal.tenant_id);
    Ok(saved)
}

fn is_named_non_printable_key(key: &str) -> bool {
    matches!(
        key,
        "enter"
            | "tab"
            | "escape"
            | "backspace"
            | "delete"
            | "space"
            | "home"
            | "end"
            | "left"
            | "right"
            | "up"
            | "down"
            | "pageup"
            | "pagedown"
            | "f1"
            | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
    )
}

fn is_safe_learned_press(chord: &str) -> bool {
    let parts: Vec<&str> = chord.split('+').collect();
    let Some((&key, mods)) = parts.split_last() else {
        return false;
    };
    let all_known_mods = mods
        .iter()
        .all(|m| matches!(*m, "primary" | "ctrl" | "alt" | "shift" | "meta"));
    if !all_known_mods {
        return false;
    }
    if is_named_non_printable_key(key) {
        return true;
    }
    // Single printable keys MUST include a command modifier (`primary`/`ctrl`/`alt`/`meta`),
    // never bare characters or `shift+<char>` (which can leak typed secrets/passwords).
    mods.iter()
        .any(|m| matches!(*m, "primary" | "ctrl" | "alt" | "meta"))
}

/// Records one strictly sanitized step into the active in-memory lesson.
///
/// Guarantees:
/// - `type` actions ALWAYS become parameterized `type {{input_N}}` (ZERO raw typed text).
/// - `click` / `click_control` actions ONLY record PII-redacted `clean_name(target)` clamped to 96 chars.
/// - Password targets are NEVER recorded.
/// - `press` only records named keys or command-modifier chords (never bare or `shift+<char>`).
/// - `screenshot` / `zoom` / `label` / `move` NEVER record screenshots or coordinates.
pub fn record_sanitized_action(
    state: &OpenskyState,
    tenant_id: &str,
    action: &DesktopActionDto,
    target_control_name: Option<&str>,
    is_password_target: bool,
) {
    if is_password_target {
        return;
    }
    state.record_lesson_step(tenant_id, |lesson| {
        if lesson.steps.len() >= MAX_LESSON_STEPS {
            return;
        }
        let kind = action.action.trim().to_ascii_lowercase();
        let maybe_line = match kind.as_str() {
            "click" | "double_click" | "right_click" | "middle_click" | "click_control" => {
                target_control_name.and_then(|raw| {
                    let sanitized = clean_name(raw);
                    let clamped: String = sanitized
                        .chars()
                        .take(MAX_LEARNED_CONTROL_CHARS)
                        .collect::<String>()
                        .trim()
                        .to_string();
                    (!clamped.is_empty() && !clamped.contains('{') && !clamped.contains('}'))
                        .then(|| format!("click {clamped}"))
                })
            }
            "type" => {
                // Parameterize unconditionally: never retain raw typed values or secrets.
                lesson.input_counter += 1;
                Some(format!("type {{{{input_{}}}}}", lesson.input_counter))
            }
            "press" => action.text.as_deref().and_then(|raw| {
                let chord = normalize_shortcut(raw);
                is_safe_learned_press(&chord).then(|| format!("press {chord}"))
            }),
            "scroll" => {
                let dy = action.dy.unwrap_or(0);
                if dy > 0 {
                    Some(format!("scroll down {dy}"))
                } else if dy < 0 {
                    Some(format!("scroll up {}", dy.saturating_abs()))
                } else {
                    None
                }
            }
            "wait" => {
                let ms = action.duration_ms.unwrap_or(400).min(15_000);
                Some(format!("wait {ms}"))
            }
            // Screenshots, zoom crops, raw pointer moves, and drags are never retained.
            _ => None,
        };

        if let Some(line) = maybe_line {
            // Preserve only the sanitized trace. The admitted policy compiles
            // the complete draft on review and again on an authorized save.
            lesson.steps.push(line);
        }
    });
}

/// Records an allowlisted `open <target>` action during learning.
pub fn record_open_target(state: &OpenskyState, tenant_id: &str, target: &str) {
    let line = format!("open {}", target.trim().to_ascii_lowercase());
    state.record_lesson_step(tenant_id, |lesson| {
        if lesson.steps.len() < MAX_LESSON_STEPS {
            lesson.steps.push(line);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_expires_at_the_reported_deadline() {
        let mut draft = WorkflowLesson::new("daily".into());
        assert_eq!(draft.to_dto().remaining_seconds, Some(300));
        draft.started_at -= LESSON_TTL;
        assert!(draft.is_expired());
        assert_eq!(draft.to_dto().remaining_seconds, Some(0));
    }
}
