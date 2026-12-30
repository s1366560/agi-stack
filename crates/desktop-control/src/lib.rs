//! Unified Desktop Hardware & Epoch Arbiter, single-use Consent Token Registry,
//! Electron Surface Bridge WS client, and native OS drivers behind
//! [`agistack_runtime::ScopedDesktopPort`].

pub mod arbiter;
pub mod atspi;
pub mod bridge_client;
pub mod clipboard;
pub(crate) mod companion_process;
pub mod companion_supervisor;
mod companion_supervisor_io;
mod companion_supervisor_ops;
mod companion_supervisor_recovery;
mod companion_supervisor_state;
#[cfg(test)]
mod companion_supervisor_tests;
pub mod companion_transport;
mod companion_transport_map;
pub mod consent;
pub mod driver;
pub mod driver_fake;
#[cfg(target_os = "linux")]
pub mod driver_gnome_wayland;
#[cfg(target_os = "linux")]
pub mod driver_hyprland;
#[cfg(target_os = "linux")]
pub mod driver_kde_wayland;
#[cfg(any(target_os = "macos", test))]
pub mod driver_macos;
#[cfg(any(target_os = "windows", test))]
pub mod driver_windows;
#[cfg(target_os = "linux")]
pub mod driver_wlroots_experimental;
#[cfg(any(target_os = "linux", test))]
pub mod driver_x11;
pub mod hud_exclusion;
#[cfg(target_os = "linux")]
pub mod linux_detect;
#[cfg(target_os = "linux")]
pub mod linux_evdev;
pub mod native_audio_fake;
pub mod native_audio_in;
pub mod native_audio_out;
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
pub(crate) mod native_audio_rate;
pub mod native_recording;
pub mod playback_echo;
pub mod port;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod process_guard;
pub mod protected_entry;

pub use arbiter::DesktopHardwareArbiter;
pub use bridge_client::{
    FakeSurfaceBridge, NoopUnavailableBridge, SurfaceBridgeClient, SurfaceBridgeNotification,
    SurfaceBridgeTransport, SURFACE_BRIDGE_PATH,
};
pub use clipboard::{
    paste_preserving_clipboard, ClipboardBackend, ClipboardGuard, ClipboardRestoreOutcome,
    ClipboardSnapshot,
};
pub use companion_supervisor::{
    build_companion_command, CompanionProcessHandle, CompanionSpawnRequest, CompanionSpawner,
    CompanionToggleCallback, NativeSurfaceSupervisor, OsCompanionSpawner, SupervisorConfig,
    COMPANION_ALLOWED_ENV_VARS,
};
pub use companion_transport::NativeSurfaceTransport;
pub use consent::{AudioMuteGuard, ConsentTokenRegistry};
pub use driver::{
    crop_captured_frame, default_native_driver, filter_password_controls, with_borrowed_cursor,
    with_borrowed_cursor_threshold, AppLaunchAllowlist, CapturedFrame, ControlBounds,
    CursorBorrowResult, CursorPoint, DesktopControlNode, DesktopNativeDriver, DisplayInfo,
    DriverCapabilities, DriverClipboardAdapter, DriverDiagnostics, ForegroundWindowIdentity,
    HardwareActivityCounters, ValidatedAppLaunch, WindowInfo, WindowLockState,
    ALLOWED_LAUNCH_ENV_VARS,
};
pub use driver_fake::{FakeDesktopAction, FakeDesktopDriver};
#[cfg(target_os = "linux")]
pub use driver_gnome_wayland::{
    DbusGnomePortalBackend, GnomePortalBackend, GnomePortalCapabilities, GnomePortalSessionInfo,
    GnomeWaylandDriver, MonotonicClock, RestoreTokenStore, SystemMonotonicClock, XkbLayoutInfo,
    GNOME_IDLE_DISCONNECT_TIMEOUT, GNOME_WAYLAND_ACTUATION_GATED,
};
#[cfg(target_os = "linux")]
pub use driver_hyprland::HyprlandDriver;
#[cfg(target_os = "linux")]
pub use driver_kde_wayland::{
    DbusKdeScreenshotBackend, KdeRawScreenshot, KdeScreenshotBackend, KdeScreenshotMetadata,
    KdeWaylandDriver, KDE_WAYLAND_ACTUATION_GATED, KWIN_SCREENSHOT2_INTERFACE,
    KWIN_SCREENSHOT2_PATH, KWIN_SCREENSHOT2_SERVICE,
};
#[cfg(target_os = "linux")]
pub use driver_wlroots_experimental::{WlrootsCompositor, WlrootsExperimentalDriver};
pub use hud_exclusion::HudExclusionRegistry;
#[cfg(target_os = "linux")]
pub use linux_detect::{
    default_linux_driver, detect_linux_session, select_linux_driver, EnvSnapshot,
    LinuxCommandRunner, LinuxDesktopBackend, SystemLinuxCommandRunner, UnsupportedLinuxDriver,
    GNOME_WAYLAND_ENV_ALLOWLIST, HYPRLAND_ENV_ALLOWLIST, KDE_WAYLAND_ENV_ALLOWLIST,
    WLROOTS_ENV_ALLOWLIST,
};
#[cfg(target_os = "linux")]
pub use linux_evdev::{
    is_verified_physical_bus, parse_bus_type_hex, parse_linux_input_event,
    scan_physical_evdev_devices, EvdevCountersSnapshot, EvdevDeviceCandidate, EvdevEvent,
    EvdevPhysicalMonitor, EVDEV_OPT_IN_ENV_VAR,
};
pub use native_audio_fake::FakeNativeAudioBackend;
pub use native_audio_in::{DefaultNativeAudioBackend, NativeAudioBackend, NativeMicHandle};
pub use native_audio_out::NativeSpeakerHandle;
pub use native_recording::{
    sample_valid_mp4_bytes, sample_valid_webm_bytes, DefaultNativeRecorderBackend,
    FakeNativeRecorderBackend, NativeRecorderBackend, NativeRecordingHandle, NativeRecordingOutput,
    NativeRecordingRequest, RecordingRegion, MAX_RECORDING_ENCODE_BYTES,
    RECORDING_ENCODER_UNAVAILABLE, RECORDING_MOOV_HEADROOM_BYTES,
    RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
pub use playback_echo::{AudioOutputTopology, AudioTopologyConfig, PlaybackEchoGate};
pub use port::events::{
    normalize_bridge_displays, TOPIC_DESKTOP_EPOCH_BUMPED, TOPIC_DESKTOP_SURFACE_HOTKEY,
    TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED, TOPIC_DESKTOP_SURFACE_TRAY_ASK,
    TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
};
pub use port::recording::{
    persist_managed_recording, validate_recording_bytes, RecordingFormat,
    HUD_CLEAR_FOR_RECORDING_TIMEOUT, MAX_RECORDING_BYTES,
};
pub use port::DesktopControlPort;
pub use protected_entry::{ProtectedEntryState, PROTECTED_ENTRY_MANUAL_HANDOFF};
