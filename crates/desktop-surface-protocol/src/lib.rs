//! Authenticated local IPC framing, wire contracts, and coalescing queue for
//! native desktop UI companions.

mod framing;
mod messages;
mod transport;
#[cfg(unix)]
mod transport_unix;
#[cfg(windows)]
mod transport_win32;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_fixtures;

use thiserror::Error;

/// Current local UI IPC wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum serialized UTF-8 JSON payload size (8 MiB) accepted on the UI socket.
pub const MAX_UI_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Default bounded outbound queue capacity for host-to-UI traffic.
pub const OUTBOUND_QUEUE_CAPACITY: usize = 128;

/// Minimum interval between consecutive `VoiceLevelUpdate` emissions (ms).
pub const VOICE_LEVEL_MIN_INTERVAL_MS: u64 = 60;

/// Soft character budget for live voice transcript lines in the floating pill.
pub const MAX_TRANSCRIPT_CHARS: usize = 512;

/// Errors returned by framing, validation, nonce auth, and local IPC transport.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("frame payload size {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },

    #[error("invalid protocol frame: {0}")]
    InvalidFrame(String),

    #[error("unexpected EOF while reading protocol frame")]
    UnexpectedEof,

    #[error("unsupported protocol version {actual} (expected {expected})")]
    UnsupportedProtocolVersion { expected: u32, actual: u32 },

    #[error("unsafe local IPC endpoint: {0}")]
    UnsafeEndpoint(String),

    #[error("local IPC peer authentication failed: {0}")]
    PeerAuthFailed(String),

    #[error("failed to generate cryptographic nonce: {0}")]
    RandomFailed(String),

    #[error("JSON serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("local IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub use framing::{
    read_frame, read_frame_optional, write_frame, CoalescingOutboundQueue, CoalescingOutboundSender,
};
pub use messages::{
    AssistantNoteKind, BootstrapConfig, CaptureExclusionMode, ConsentInputProvenance, DisplayRect,
    EmergencyStopReason, HostSurfaceTarget, HostToUiMessage, HudMode, LifecycleSnapshot,
    NativeWindowHandle, OverlayBadge, OverlayPrimitive, ShutdownReason, SurfaceCommand,
    TranscriptSpeaker, UiSurfaceCapabilities, UiToHostMessage, VoiceControlAction, WindowRole,
};
pub use transport::{generate_nonce_hex, verify_nonce_constant_time};
#[cfg(any(unix, windows))]
pub use transport::{resolve_socket_endpoint, SurfaceIpcListener, SurfaceIpcStream};
