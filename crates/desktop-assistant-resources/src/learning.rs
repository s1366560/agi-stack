//! In-memory 5-minute TTL `WorkflowLesson` recorder with strict secret redaction.
//!
//! Lessons stay strictly in memory until explicitly reviewed and saved via
//! `POST /learning/save`. Raw typed values, keystrokes, password fields, and
//! screenshots are NEVER retained.

use std::time::{Duration, Instant};

use agistack_opensky_contracts::resource::LessonAction;
use agistack_opensky_contracts::{DesktopActionDto, OpenskyLessonDto, OpenskyWorkflowDto};
use agistack_runtime::PrincipalContext;
use serde_json::json;

use crate::guard::verify::clean_name;
use crate::plugin::OpenskyState;
use crate::policy::normalize_shortcut;
use crate::workflows::{create_workflow, CreateWorkflowInput, WorkflowError};

pub const LESSON_TTL: Duration = Duration::from_secs(300);
pub const MAX_LESSON_STEPS: usize = 32;

#[derive(Debug, Clone)]
pub struct WorkflowLesson {
    pub name: String,
    pub revision: String,
    pub steps: Vec<LessonAction>,
    pub started_at: Instant,
    pub failed: bool,
}

impl WorkflowLesson {
    pub fn new(name: String) -> Self {
        Self {
            name,
            revision: uuid::Uuid::new_v4().to_string(),
            steps: Vec::new(),
            started_at: Instant::now(),
            failed: false,
        }
    }

    pub fn is_expired(&self) -> bool {
        self.started_at.elapsed() >= LESSON_TTL
    }

    pub fn to_dto(&self, lines: Vec<String>) -> OpenskyLessonDto {
        let draft_command = if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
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
            steps: lines,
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

async fn lesson_lines(
    state: &OpenskyState,
    principal: &PrincipalContext,
    actions: &[LessonAction],
) -> Result<Vec<String>, String> {
    if actions.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<String> =
        crate::policies::session(state, principal, "opensky.lesson_steps", json!(actions)).await?;
    if lines.len() != actions.len()
        || lines
            .iter()
            .any(|s| s.chars().count() > crate::policy::workflows::MAX_LINE_CHARS)
    {
        return Err("invalid learned workflow projection".into());
    }
    Ok(lines)
}

pub async fn review_lesson(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Result<OpenskyLessonDto, String> {
    let Some(lesson) = state.active_lesson_snapshot(&principal.tenant_id) else {
        return Err("no active workflow learning lesson (or 5-minute TTL expired)".into());
    };
    let Ok(lines) = lesson_lines(state, principal, &lesson.steps).await else {
        // Older guests cannot project extended observations. Keep the draft
        // reviewable and cancellable. Saving still requires a valid projection
        // or an explicit edit against this revision.
        let mut dto = lesson.to_dto(Vec::new());
        dto.failed = true;
        return Ok(dto);
    };
    let mut dto = lesson.to_dto(lines);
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
    let lines = match override_lines {
        Some(lines) => lines,
        None => lesson_lines(state, principal, &lesson.steps)
            .await
            .map_err(WorkflowError::Execution)?,
    };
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

/// Keep only typed observations allowed by the recording privacy rules.
/// The signed guest renders the draft, including variable names and DSL.
fn sanitized_action(
    action: &DesktopActionDto,
    target_control_name: Option<&str>,
    is_password_target: bool,
) -> Option<LessonAction> {
    if is_password_target {
        return None;
    }
    let kind = action.action.trim().to_ascii_lowercase();
    match kind.as_str() {
        "click" | "double_click" | "right_click" | "middle_click" | "click_control" => {
            // The display sanitizer can normalize whitespace, truncate a
            // label or redact a secret. Only retain an unchanged label.
            let target = target_control_name.and_then(|raw| {
                let safe = clean_name(raw);
                // Legacy guests interpret braces as variable substitution.
                (safe == raw && !safe.is_empty() && !safe.contains(['{', '}'])).then_some(safe)
            });
            Some(LessonAction::Pointer {
                action: kind,
                target,
            })
        }
        "type" => Some(LessonAction::Type),
        "press" => {
            let chord = normalize_shortcut(action.text.as_deref()?);
            is_safe_learned_press(&chord).then_some(LessonAction::Press { chord })
        }
        "scroll" => Some(LessonAction::Scroll {
            dx: action.dx.unwrap_or_default(),
            dy: action.dy.unwrap_or_default(),
        }),
        "wait" => Some(LessonAction::Wait {
            duration_ms: action.duration_ms,
        }),
        _ => None,
    }
}

pub fn record_sanitized_action(
    state: &OpenskyState,
    tenant_id: &str,
    action: &DesktopActionDto,
    target_control_name: Option<&str>,
    is_password_target: bool,
) {
    state.record_lesson_step(tenant_id, |lesson| {
        if lesson.steps.len() < MAX_LESSON_STEPS {
            if let Some(step) = sanitized_action(action, target_control_name, is_password_target) {
                lesson.steps.push(step);
            }
        }
    });
}

/// Only called after the driver has authorized the target.
pub fn record_open_target(state: &OpenskyState, tenant_id: &str, target: &str) {
    state.record_lesson_step(tenant_id, |lesson| {
        if lesson.steps.len() < MAX_LESSON_STEPS {
            lesson.steps.push(LessonAction::Open {
                target: target.into(),
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_recording_preserves_gestures_and_drops_raw_input() {
        let action = |kind: &str| {
            serde_json::from_value::<DesktopActionDto>(json!({
                "action":kind,"effect":"none","x":32.0,"y":64.0,"text":"private-input"
            }))
            .unwrap()
        };
        for kind in [
            "click",
            "double_click",
            "right_click",
            "middle_click",
            "click_control",
        ] {
            let fact = sanitized_action(&action(kind), Some("Save"), false).unwrap();
            assert_eq!(
                json!(fact),
                json!({"kind":"pointer","action":kind,"target":"Save"})
            );
            assert!(sanitized_action(&action(kind), Some("Save"), true).is_none());
        }
        assert_eq!(
            json!(sanitized_action(&action("type"), None, false)),
            json!({"kind":"type"})
        );
        assert!(sanitized_action(&action("press"), None, false).is_none());
        assert!(sanitized_action(&action("screenshot"), None, false).is_none());
    }

    #[test]
    fn changed_control_names_are_neither_retained_nor_silently_dropped() {
        let click = serde_json::from_value(json!({"action":"click","effect":"none"})).unwrap();
        for raw in [
            None,
            Some(""),
            Some("Draft  report"),
            Some("Draft\nreport"),
            Some("a@example.org"),
            Some("{{user}}"),
            Some("hidden\u{202e}account"),
            Some(&"a".repeat(165)),
        ] {
            let fact = sanitized_action(&click, raw, false).unwrap();
            assert_eq!(
                json!(fact),
                json!({"kind":"pointer","action":"click","target":null})
            );
        }
    }

    #[test]
    fn scroll_keeps_both_axes_and_preserves_the_legacy_vertical_wire_format() {
        for (dx, dy) in [(0, 60), (120, 0), (120, 60), (-120, 60)] {
            let scroll =
                serde_json::from_value(json!({"action":"scroll","effect":"none","dx":dx,"dy":dy}))
                    .unwrap();
            let fact = sanitized_action(&scroll, None, false).unwrap();
            let mut expected = json!({"kind":"scroll","dy":dy});
            if dx != 0 {
                expected["dx"] = json!(dx);
            }
            assert_eq!(json!(fact), expected);
        }
    }

    #[test]
    fn a_draft_expires_at_the_reported_deadline() {
        let mut draft = WorkflowLesson::new("daily".into());
        assert_eq!(draft.to_dto(Vec::new()).remaining_seconds, Some(300));
        draft.started_at -= LESSON_TTL;
        assert!(draft.is_expired());
        assert_eq!(draft.to_dto(Vec::new()).remaining_seconds, Some(0));
    }
}
