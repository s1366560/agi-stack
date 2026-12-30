//! macOS privacy permissions probing (`CGPreflightScreenCaptureAccess`,
//! `CGRequestScreenCaptureAccess`, `AXIsProcessTrusted` / `AXIsProcessTrustedWithOptions`,
//! `CGPreflightPostEventAccess`, `CGPreflightListenEventAccess`, `AVCaptureDevice`
//! microphone status) and strictly allowlisted System Settings URI launcher.

use serde_json::{json, Value};

#[cfg(target_os = "macos")]
use std::path::Path;

#[cfg(target_os = "macos")]
use crate::process_guard::run_clean_command_output;

/// Fixed macOS System Settings privacy pane URIs (strictly allowlisted).
pub const MACOS_SETTINGS_SCREEN_CAPTURE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const MACOS_SETTINGS_ACCESSIBILITY: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
pub const MACOS_SETTINGS_MICROPHONE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";
pub const MACOS_SETTINGS_AUTOMATION: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation";

#[cfg(target_os = "macos")]
const OPEN_BIN: &str = "/usr/bin/open";

/// Resolves a logical permission name strictly to one of the 4 allowlisted
/// `x-apple.systempreferences:` macOS privacy URIs.
///
/// Rejects raw URIs, paths, shell metacharacters, control characters, and
/// unknown permission names (fail closed).
pub fn resolve_macos_settings_uri(permission: &str) -> Result<&'static str, String> {
    if permission.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("macOS permission target contains control characters".into());
    }
    let normalized = permission.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "screen" | "screen_recording" | "screen-recording" | "screen_capture" => {
            Ok(MACOS_SETTINGS_SCREEN_CAPTURE)
        }
        "accessibility" => Ok(MACOS_SETTINGS_ACCESSIBILITY),
        "microphone" | "mic" => Ok(MACOS_SETTINGS_MICROPHONE),
        "automation" => Ok(MACOS_SETTINGS_AUTOMATION),
        _ => Err(format!(
            "unsupported macOS permission settings target '{permission}'"
        )),
    }
}

/// Canonical macOS TCC / AVFoundation authorization state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MacOsPermissionStatus {
    Granted,
    Denied,
    NotDetermined,
    Restricted,
    #[default]
    Unknown,
}

impl MacOsPermissionStatus {
    /// Converts an `AVAuthorizationStatus` raw integer (`0..=3`) to [`Self`].
    pub const fn from_av_authorization_status(raw: isize) -> Self {
        match raw {
            0 => Self::NotDetermined,
            1 => Self::Restricted,
            2 => Self::Denied,
            3 => Self::Granted,
            _ => Self::Unknown,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::NotDetermined => "not-determined",
            Self::Restricted => "restricted",
            Self::Unknown => "unknown",
        }
    }
}

/// Non-prompting snapshot of macOS privacy & input permissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MacOsPermissionsSnapshot {
    pub accessibility: bool,
    pub screen_capture: bool,
    pub post_event: bool,
    pub listen_event: bool,
    pub microphone: MacOsPermissionStatus,
}

impl MacOsPermissionsSnapshot {
    /// Serializes permissions into the canonical diagnostics JSON consumed by
    /// Opensky `/permissions` and `/diagnostics`.
    pub fn to_diagnostics_json(
        &self,
        screencapture_bin: bool,
        pbcopy_bin: bool,
        pbpaste_bin: bool,
        screen_capture_kit: bool,
    ) -> Value {
        json!({
            "accessibility": self.accessibility,
            "screen": if self.screen_capture { "granted" } else { "denied" },
            "microphone": self.microphone.as_str(),
            "post_event": self.post_event,
            "listen_event": self.listen_event,
            "screen_capture_kit": screen_capture_kit,
            "screencapture": screencapture_bin,
            "pbcopy": pbcopy_bin,
            "pbpaste": pbpaste_bin,
        })
    }
}

#[cfg(target_os = "macos")]
mod native {
    use super::{MacOsPermissionStatus, MacOsPermissionsSnapshot};

    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
        fn CGPreflightListenEventAccess() -> bool;
        fn AXIsProcessTrusted() -> u8;
        fn agistack_macos_ax_trusted_with_prompt(prompt: bool) -> bool;
        fn agistack_macos_microphone_status() -> i64;
        fn agistack_macos_request_microphone();
    }

    pub(crate) fn preflight_screen_capture() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    pub(crate) fn request_screen_capture_access() -> bool {
        unsafe { CGRequestScreenCaptureAccess() }
    }

    pub(crate) fn is_ax_trusted() -> bool {
        unsafe { AXIsProcessTrusted() != 0 }
    }

    pub(crate) fn is_ax_trusted_with_prompt(prompt: bool) -> bool {
        unsafe { agistack_macos_ax_trusted_with_prompt(prompt) }
    }

    pub(crate) fn preflight_post_event() -> bool {
        unsafe { CGPreflightPostEventAccess() }
    }

    pub(crate) fn preflight_listen_event() -> bool {
        unsafe { CGPreflightListenEventAccess() }
    }

    pub(crate) fn probe_microphone_status() -> MacOsPermissionStatus {
        let raw = unsafe { agistack_macos_microphone_status() };
        MacOsPermissionStatus::from_av_authorization_status(raw as isize)
    }

    pub(crate) fn request_permission(permission: &str) -> bool {
        match permission {
            "accessibility" if !is_ax_trusted() => {
                is_ax_trusted_with_prompt(true);
            }
            "screen" if !preflight_screen_capture() => {
                request_screen_capture_access();
            }
            "microphone" if probe_microphone_status() == MacOsPermissionStatus::NotDetermined => {
                // SAFETY: no borrowed state or Rust callbacks cross the async AVFoundation call.
                unsafe { agistack_macos_request_microphone() };
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn probe_permissions() -> MacOsPermissionsSnapshot {
        MacOsPermissionsSnapshot {
            accessibility: is_ax_trusted(),
            screen_capture: preflight_screen_capture(),
            post_event: preflight_post_event(),
            listen_event: preflight_listen_event(),
            microphone: probe_microphone_status(),
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use native::{
    preflight_listen_event, preflight_post_event, preflight_screen_capture, probe_permissions,
    request_permission,
};

/// Validates `permission` strictly against [`resolve_macos_settings_uri`] and
/// opens the allowlisted `x-apple.systempreferences:` URI via `/usr/bin/open`
/// with `env_clear()` (zero shell).
pub(crate) async fn open_macos_permission_settings(permission: &str) -> Result<bool, String> {
    let uri = resolve_macos_settings_uri(permission)?;

    #[cfg(target_os = "macos")]
    {
        let open_path = Path::new(OPEN_BIN);
        let open_available = tokio::fs::metadata(open_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false);
        if !open_available {
            return Err("macOS /usr/bin/open unavailable".into());
        }
        let output = run_clean_command_output(open_path, &[uri]).await?;
        Ok(output.status.success())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = uri;
        Ok(false)
    }
}
