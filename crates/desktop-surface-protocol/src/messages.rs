//! Wire message contracts for authenticated local IPC between `agistack-host`
//! and an independent native desktop UI companion process.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{ProtocolError, PROTOCOL_VERSION};

/// Bootstrap configuration written as a single UTF-8 JSON line over an
/// inherited anonymous stdin pipe when the host spawns the UI companion.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    pub protocol_version: u32,
    pub endpoint: String,
    pub nonce: String,
    pub plugin_id: String,
    pub locale: String,
    pub initial_enabled: bool,
}

impl fmt::Debug for BootstrapConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootstrapConfig")
            .field("protocol_version", &self.protocol_version)
            .field("endpoint", &self.endpoint)
            .field("nonce", &"[REDACTED]")
            .field("plugin_id", &self.plugin_id)
            .field("locale", &self.locale)
            .field("initial_enabled", &self.initial_enabled)
            .finish()
    }
}

impl BootstrapConfig {
    /// Parses a UTF-8 JSON bootstrap line, validates `protocol_version`, and
    /// unconditionally zeroizes `raw` before returning.
    pub fn from_json_line_zeroizing(raw: &mut String) -> Result<Self, ProtocolError> {
        let parsed = serde_json::from_str::<Self>(raw.trim());
        raw.zeroize();
        let config = parsed?;
        if config.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                expected: PROTOCOL_VERSION,
                actual: config.protocol_version,
            });
        }
        Ok(config)
    }
}

/// Visual and behavioral HUD mode reflected by the floating pill and tray.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudMode {
    #[default]
    Idle,
    Listening,
    Acting,
    Reviewing,
    Learning,
    Reply,
    Trouble,
    Standby,
}

/// Speaker attribution for streaming voice transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSpeaker {
    User,
    Assistant,
}

/// Severity/category of concise assistant notes shown inside the pill drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoteKind {
    Reply,
    Action,
    Trouble,
}

const fn default_scale_factor() -> f64 {
    1.0
}

/// Display geometry and DPI scale factor for per-monitor click-through canvases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayRect {
    pub display_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_scale_factor")]
    pub scale_factor: f64,
    #[serde(default)]
    pub primary: bool,
}

/// One numbered control badge inside [`OverlayPrimitive::Badges`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayBadge {
    pub number: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Closed-set vector primitives rendered on click-through overlay layers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverlayPrimitive {
    Badges {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        items: Vec<OverlayBadge>,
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

/// Surface visibility, tray status, and hotkey control directives from host to UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum SurfaceCommand {
    ShowPill {
        focus_input: bool,
    },
    HidePill,
    TogglePill,
    SetTrayStatus {
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tooltip: Option<String>,
    },
    BindHotkey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hotkey_id: Option<String>,
        accelerator: String,
    },
    UnbindHotkey,
    ArmEscapeStop {
        active: bool,
    },
}

/// Authoritative plugin lifecycle and HUD snapshot pushed by the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleSnapshot {
    pub plugin_id: String,
    pub installed: bool,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub mode: HudMode,
    pub voice_active: bool,
    pub voice_muted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing: Option<String>,
    pub realtime_available: bool,
    pub model_available: bool,
    pub window_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_window_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotkey: Option<String>,
    pub locale: String,
    pub show_overlay_marks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby_notice: Option<String>,
}

/// Logical role of a native OS window created by the UI companion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowRole {
    Pill,
    Panel,
    Canvas,
    Approval,
}

/// Native window handle exported to the host capture-exclusion registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWindowHandle {
    pub role: WindowRole,
    pub native_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
}

/// Level of OS capture exclusion verified for the companion's native surfaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureExclusionMode {
    NativeVerified,
    Composite,
    HideFallback,
    #[default]
    Unavailable,
}

/// Runtime surface capabilities advertised by the UI companion in `Hello`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiSurfaceCapabilities {
    #[serde(default)]
    pub pill: bool,
    #[serde(default)]
    pub overlay: bool,
    #[serde(default)]
    pub approval: bool,
    #[serde(default)]
    pub tray: bool,
    #[serde(default)]
    pub global_hotkeys: bool,
    #[serde(default)]
    pub inline_ime: bool,
    #[serde(default)]
    pub capture_exclusion: CaptureExclusionMode,
}

/// Voice session control actions emitted from the pill or native tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceControlAction {
    Start,
    Stop,
    Toggle,
    Interrupt,
    Mute,
    Unmute,
    StopSharing,
    StartSharing,
}

/// Trigger source for an immediate host-side emergency stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmergencyStopReason {
    PillStop,
    TrayStop,
    EscapeHotkey,
    DoubleEscape,
}

/// Verified physical input provenance attached to a local consent verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentInputProvenance {
    PhysicalClick,
    PhysicalHotkey,
}

/// Target surface requested in the attached main desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSurfaceTarget {
    Main,
    Workbench,
    Settings,
}

/// Reason the host instructed the UI companion to exit cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    HostExit,
    PluginUninstalled,
    Replaced,
}

/// Wire messages sent from `agistack-host` to the independent native UI process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostToUiMessage {
    Welcome {
        host_pid: u32,
        epoch: u64,
        snapshot: LifecycleSnapshot,
    },
    LifecycleSnapshot(LifecycleSnapshot),
    VoiceTranscriptUpdate {
        generation: u64,
        seq: u64,
        speaker: TranscriptSpeaker,
        text: String,
        is_final: bool,
        clear: bool,
    },
    VoiceLevelUpdate {
        generation: u64,
        rms: f32,
        muted: bool,
    },
    AssistantNoteUpdate {
        generation: u64,
        kind: AssistantNoteKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
        needs_hand: bool,
    },
    OverlayUpdate {
        generation: u64,
        display_bounds: Vec<DisplayRect>,
        primitives: Vec<OverlayPrimitive>,
    },
    ConsentPromptOpen {
        request_id: String,
        generation: u64,
        title: String,
        summary: String,
        action_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_png_base64: Option<String>,
        requires_scroll: bool,
        timeout_ms: u64,
    },
    ConsentPromptClose {
        request_id: String,
        reason: String,
    },
    SurfaceCommand(SurfaceCommand),
    HudClearForRecordingRequest {
        seq: u64,
    },
    Shutdown {
        reason: ShutdownReason,
    },
}

impl HostToUiMessage {
    /// Returns `true` for high-priority lifecycle, consent, recording-barrier,
    /// surface-control, and shutdown frames that must never be dropped or
    /// stalled behind telemetry bursts.
    pub fn is_control_priority(&self) -> bool {
        matches!(
            self,
            Self::Welcome { .. }
                | Self::LifecycleSnapshot(_)
                | Self::ConsentPromptOpen { .. }
                | Self::ConsentPromptClose { .. }
                | Self::SurfaceCommand(_)
                | Self::HudClearForRecordingRequest { .. }
                | Self::Shutdown { .. }
        )
    }
}

/// Wire messages sent from the independent native UI process to `agistack-host`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiToHostMessage {
    Hello {
        protocol_version: u32,
        nonce: String,
        pid: u32,
        platform: String,
        capabilities: UiSurfaceCapabilities,
    },
    WindowHandlesUpdated {
        handles: Vec<NativeWindowHandle>,
        capture_exclusion: CaptureExclusionMode,
    },
    VoiceControl {
        action: VoiceControlAction,
    },
    EmergencyStop {
        reason: EmergencyStopReason,
    },
    TogglePlugin {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_patch_revision: Option<u64>,
    },
    SubmitPrompt {
        text: String,
        reset_session: bool,
    },
    ConsentVerdict {
        request_id: String,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        elapsed_ms: u64,
        scroll_reached_bottom: bool,
        input_provenance: ConsentInputProvenance,
    },
    HotkeyTriggered {
        hotkey_id: String,
    },
    OpenHostSurface {
        target: HostSurfaceTarget,
    },
    RequestQuitApp {},
    HudClearForRecordingAck {
        seq: u64,
    },
    RequestQuitStandby {},
}

impl fmt::Debug for UiToHostMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hello {
                protocol_version,
                nonce: _,
                pid,
                platform,
                capabilities,
            } => f
                .debug_struct("Hello")
                .field("protocol_version", protocol_version)
                .field("nonce", &"[REDACTED]")
                .field("pid", pid)
                .field("platform", platform)
                .field("capabilities", capabilities)
                .finish(),
            Self::WindowHandlesUpdated {
                handles,
                capture_exclusion,
            } => f
                .debug_struct("WindowHandlesUpdated")
                .field("handles", handles)
                .field("capture_exclusion", capture_exclusion)
                .finish(),
            Self::VoiceControl { action } => f
                .debug_struct("VoiceControl")
                .field("action", action)
                .finish(),
            Self::EmergencyStop { reason } => f
                .debug_struct("EmergencyStop")
                .field("reason", reason)
                .finish(),
            Self::TogglePlugin {
                enabled,
                expected_patch_revision,
            } => f
                .debug_struct("TogglePlugin")
                .field("enabled", enabled)
                .field("expected_patch_revision", expected_patch_revision)
                .finish(),
            Self::SubmitPrompt {
                text,
                reset_session,
            } => f
                .debug_struct("SubmitPrompt")
                .field("text", text)
                .field("reset_session", reset_session)
                .finish(),
            Self::ConsentVerdict {
                request_id,
                approved,
                reason,
                elapsed_ms,
                scroll_reached_bottom,
                input_provenance,
            } => f
                .debug_struct("ConsentVerdict")
                .field("request_id", request_id)
                .field("approved", approved)
                .field("reason", reason)
                .field("elapsed_ms", elapsed_ms)
                .field("scroll_reached_bottom", scroll_reached_bottom)
                .field("input_provenance", input_provenance)
                .finish(),
            Self::HotkeyTriggered { hotkey_id } => f
                .debug_struct("HotkeyTriggered")
                .field("hotkey_id", hotkey_id)
                .finish(),
            Self::OpenHostSurface { target } => f
                .debug_struct("OpenHostSurface")
                .field("target", target)
                .finish(),
            Self::RequestQuitApp {} => f.write_str("RequestQuitApp {}"),
            Self::HudClearForRecordingAck { seq } => f
                .debug_struct("HudClearForRecordingAck")
                .field("seq", seq)
                .finish(),
            Self::RequestQuitStandby {} => f.write_str("RequestQuitStandby {}"),
        }
    }
}
