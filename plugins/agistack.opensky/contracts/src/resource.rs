//! Arguments and principals remain bound to the original host invocation.
pub const TOPIC: &str = "host.desktop_assistant";
pub const CAPABILITY: &str = "host_port:desktop_assistant:v1";

pub fn operation(method: &str, path: &str) -> Option<&'static str> {
    match (method, path) {
        ("GET", "/status") => Some("assistant.status"),
        ("POST", "/bar/resize") => Some("surface.resize"),
        ("POST", "/command") => Some("command.submit"),
        ("POST", "/stop") => Some("activity.stop"),
        ("GET", "/voice") => Some("voice.status"),
        ("POST", "/voice") => Some("voice.control"),
        ("GET", "/stream") => Some("activity.read"),
        ("GET", "/diagnostics") => Some("diagnostics.inspect"),
        ("GET", "/workflows") => Some("workflow.list"),
        ("POST", "/workflows") => Some("workflow.create"),
        ("POST", "/learning/start") => Some("lesson.start"),
        ("POST", "/learning/review") => Some("lesson.review"),
        ("POST", "/learning/save") => Some("lesson.save"),
        ("POST", "/learning/cancel") => Some("lesson.cancel"),
        ("GET", "/displays") => Some("display.list"),
        ("POST", "/displays") => Some("display.select"),
        ("GET", "/window-lock") => Some("window.read"),
        ("POST", "/window-lock") => Some("window.set"),
        ("GET", "/recordings") => Some("recording.list"),
        ("POST", "/recordings") => Some("recording.control"),
        ("POST", "/sharing") => Some("sharing.configure"),
        ("GET", "/permissions") => Some("permission.list"),
        ("POST", "/permissions") => Some("permission.refresh"),
        ("POST", "/permissions/open-settings") => Some("permission.settings"),
        (method, path) if path.starts_with("/workflows/") => {
            match (
                method,
                path.trim_matches('/')
                    .split('/')
                    .collect::<Vec<_>>()
                    .as_slice(),
            ) {
                ("GET", ["workflows", id]) if !id.is_empty() => Some("workflow.get"),
                ("PUT", ["workflows", id]) if !id.is_empty() => Some("workflow.update"),
                ("DELETE", ["workflows", id]) if !id.is_empty() => Some("workflow.delete"),
                ("POST", ["workflows", id, "run"]) if !id.is_empty() => Some("workflow.start"),
                _ => None,
            }
        }
        ("EVENT", "llm.model.rebound") => Some("model.refresh"),
        ("EVENT", "llm.realtime.rebound") => Some("voice.rebind"),
        ("EVENT", "agent.session.deleted") => Some("session.release"),
        ("EVENT", "host.plugin.activated") => Some("skill.register"),
        ("EVENT", "desktop.surface.hotkey") => Some("key.handle"),
        ("EVENT", "desktop.surface.tray_ask") => Some("tray.show"),
        ("EVENT", "desktop.surface.voice_control") => Some("voice.command"),
        ("EVENT", "desktop.surface.prompt_submitted") => Some("command.accept"),
        ("EVENT", "desktop.epoch.bumped") => Some("capture.invalidate"),
        ("EVENT", "opensky.sharing.check") => Some("sharing.check"),
        ("EVENT", "tools.invoke.desktop") => Some("input.batch"),
        ("EVENT", "tools.catalog") => Some("catalog.describe"),
        _ => None,
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepSchedule {
    pub index: usize,
    pub input: bool,
    pub screen: bool,
    pub wait_ms: u64,
    pub poll_ms: u64,
}

/// Pure decisions. The caller owns the storage key, tenancy, revision,
/// timestamps and execution authority. A patch can only edit submitted fields.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDraft {
    pub name: Option<String>,
    pub description: Option<String>,
    pub program: Option<WorkflowProgram>,
    pub keys: Option<[String; 2]>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowProgram {
    pub steps: Vec<crate::OpenskyWorkflowStepDto>,
    pub variables: Vec<String>,
}

/// Only metadata is needed to order and resolve workflow references.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct WorkflowRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum WorkflowSelection {
    Found(usize),
    Missing,
    Ambiguous(String),
}

/// In-memory observations only. No coordinates, raw typed values or
/// credential-bearing fields may be retained or sent to the guest.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LessonAction {
    /// None means sanitization, ambiguity or an absent name prevents
    /// identifying the observed control. Never substitute a display label.
    Pointer {
        action: String,
        target: Option<String>,
    },
    Type,
    Press {
        chord: String,
    },
    Scroll {
        // Preserve the original wire representation for vertical gestures.
        // Older strict decoders must reject a non-zero horizontal component.
        #[serde(default, skip_serializing_if = "zero")]
        dx: i32,
        dy: i32,
    },
    Wait {
        duration_ms: Option<u64>,
    },
    Open {
        target: String,
    },
}

fn zero(value: &i32) -> bool {
    *value == 0
}
