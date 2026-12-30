//! Wasm32-clean Desktop Surface request/response contracts (`desktop:surface`).
//!
//! Zero `tokio`, zero `std::time`, and zero plugin-specific coupling.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of numbered control badges allowed inside one
/// [`DesktopSurfaceRequest::OverlayBatch`] call.
pub const MAX_DESKTOP_OVERLAY_BADGES: usize = 64;

/// Maximum number of vector primitives allowed inside one
/// [`DesktopSurfaceRequest::OverlayBatch`] call.
pub const MAX_DESKTOP_OVERLAY_PRIMITIVES: usize = 128;

/// Maximum Unicode scalar characters accepted in
/// [`DesktopSurfaceRequest::PublishHudTranscript`].
pub const MAX_DESKTOP_HUD_TRANSCRIPT_CHARS: usize = 512;

/// Global hotkey binding descriptor submitted through [`DesktopSurfaceRequest::BindHotkeys`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopHotkeyBinding {
    pub id: String,
    pub accelerator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One numbered control badge inside [`DesktopOverlayPrimitive::Badges`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesktopOverlayBadge {
    pub number: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Closed-set vector primitives rendered on click-through overlay layers
/// via [`DesktopSurfaceRequest::OverlayBatch`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopOverlayPrimitive {
    Pointer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Tap {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Badges {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        items: Vec<DesktopOverlayBadge>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Label {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        x: f64,
        y: f64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Box {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Line {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Clear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

/// Desktop surface & chrome control request (`desktop:surface`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DesktopSurfaceRequest {
    BindHotkeys {
        bindings: Vec<DesktopHotkeyBinding>,
    },
    UnbindHotkeys {
        #[serde(default)]
        ids: Vec<String>,
    },
    OpenFloatingBar {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
    CloseFloatingBar,
    ResizeFloatingBar {
        width: u32,
        height: u32,
    },
    OverlayMark {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark_id: Option<String>,
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    OverlayClear {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark_id: Option<String>,
    },
    SetTrayStatus {
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tooltip: Option<String>,
    },
    SetLoginItem {
        enabled: bool,
    },
    QueryState,
    PublishHudState {
        mode: String,
        #[serde(default)]
        voice_active: bool,
        #[serde(default)]
        voice_muted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sharing: Option<String>,
        #[serde(default)]
        realtime_available: bool,
        #[serde(default)]
        model_available: bool,
        #[serde(default)]
        window_locked: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locked_window_title: Option<String>,
        locale: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hotkey: Option<String>,
        #[serde(default)]
        show_overlay_marks: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_label: Option<String>,
    },
    PublishHudTranscript {
        seq: u64,
        speaker: String,
        text: String,
        #[serde(default)]
        is_final: bool,
        #[serde(default)]
        clear: bool,
    },
    PublishHudAudioLevel {
        rms: f32,
        #[serde(default)]
        muted: bool,
    },
    PublishHudNote {
        #[serde(rename = "note_kind")]
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
        #[serde(default)]
        needs_hand: bool,
    },
    OverlayBatch {
        primitives: Vec<DesktopOverlayPrimitive>,
    },
}

impl DesktopSurfaceRequest {
    /// Returns `true` strictly for non-mutating surface queries allowed during
    /// parallel candidate preparation.
    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::QueryState)
    }
}

/// Structured response returned by [`super::ScopedDesktopPort::surface_call`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesktopSurfaceResponse {
    pub ok: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DesktopSurfaceResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data,
            error: None,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: Value::Null,
            error: Some(error.into()),
        }
    }
}
