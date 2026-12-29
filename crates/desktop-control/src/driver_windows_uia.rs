//! Out-of-process Windows UI Automation (UIA) Job-Object helper protocol,
//! password-control filtering, focused protected-entry classification, and
//! async dispatchers.

use std::io::{Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::driver::{
    filter_password_controls, is_password_control, ControlBounds, DesktopControlNode,
};
use crate::protected_entry::ProtectedEntryState;

#[cfg(target_os = "windows")]
#[path = "driver_windows_uia_com.rs"]
pub(crate) mod com;
#[cfg(target_os = "windows")]
#[path = "driver_windows_uia_native.rs"]
mod native;
#[cfg(target_os = "windows")]
#[path = "driver_windows_uia_worker.rs"]
mod worker;

#[cfg(target_os = "windows")]
pub use worker::run_uia_helper_stdio;

/// CLI flag passed to `agistack-host` when spawned as an isolated Job-Object UIA helper.
pub const UIA_HELPER_ARG: &str = "--agistack-uia-helper";
/// Hard byte cap for a single length-prefixed JSON request sent to the UIA helper.
pub const MAX_UIA_REQUEST_BYTES: usize = 64 * 1024;
/// Hard byte cap for a single length-prefixed JSON reply read from the UIA helper.
pub const MAX_UIA_REPLY_BYTES: usize = 2 * 1024 * 1024;

/// Request sent over stdin from the Host to the isolated Job-Object UIA helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UiaHelperRequest {
    FocusedEntry {
        #[serde(default)]
        excluded_hwnds: Vec<u64>,
    },
    ActiveControls {
        #[serde(default)]
        window_id: Option<String>,
        #[serde(default)]
        max_depth: Option<u32>,
        #[serde(default)]
        excluded_hwnds: Vec<u64>,
    },
    DirectInvoke {
        control_id: String,
        action: String,
        #[serde(default)]
        window_id: Option<String>,
        #[serde(default)]
        value: Option<Value>,
        #[serde(default)]
        excluded_hwnds: Vec<u64>,
    },
}

/// Raw control record returned by the isolated UIA helper prior to host-side
/// password-control filtering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawUiaControlNode {
    pub id: String,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub bounds: ControlBounds,
    pub enabled: bool,
    pub focused: bool,
    #[serde(default)]
    pub is_password: bool,
    #[serde(default)]
    pub actions: Vec<String>,
}

/// Reply written over stdout by the isolated Job-Object UIA helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UiaHelperResponse {
    FocusedEntry {
        protected: bool,
        has_focus: bool,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        control_type: Option<i32>,
        #[serde(default)]
        unsupported: bool,
    },
    Controls {
        nodes: Vec<RawUiaControlNode>,
        #[serde(default)]
        focused_is_password: bool,
        #[serde(default)]
        truncated: bool,
    },
    InvokeResult {
        result: Value,
    },
    Unavailable {
        reason: String,
    },
    Error {
        message: String,
    },
}

/// Writes one length-prefixed (big-endian `u32`) JSON message to `writer`,
/// enforcing `max_bytes`.
pub fn encode_framed_uia_message<W: Write, T: Serialize>(
    writer: &mut W,
    msg: &T,
    max_bytes: usize,
) -> Result<(), String> {
    let payload =
        serde_json::to_vec(msg).map_err(|e| format!("failed serializing UIA message: {e}"))?;
    if payload.len() > max_bytes {
        return Err(format!(
            "UIA message size {} exceeds maximum {max_bytes} bytes",
            payload.len()
        ));
    }
    let len =
        u32::try_from(payload.len()).map_err(|_| "UIA message length overflows u32".to_string())?;
    writer
        .write_all(&len.to_be_bytes())
        .and_then(|()| writer.write_all(&payload))
        .and_then(|()| writer.flush())
        .map_err(|e| format!("failed writing framed UIA message: {e}"))
}

/// Reads one length-prefixed (big-endian `u32`) JSON message from `reader`,
/// rejecting oversized headers before allocating.
pub fn decode_framed_uia_message<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<T, String> {
    let mut header = [0u8; 4];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("failed reading UIA frame length header: {e}"))?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 {
        return Err("UIA frame payload is empty".into());
    }
    if len > max_bytes {
        return Err(format!(
            "UIA frame size {len} exceeds maximum {max_bytes} bytes"
        ));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .map_err(|e| format!("failed reading UIA frame payload: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("failed decoding UIA frame JSON: {e}"))
}

/// Maps Win32 `UIA_*ControlTypeId` integers to canonical lowercase role names.
pub fn uia_control_type_role(control_type: i32) -> &'static str {
    match control_type {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radiobutton",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "datagrid",
        50029 => "dataitem",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        _ => "control",
    }
}

/// Returns `true` when a Win32 HWND class name belongs to a standard Edit or
/// RichEdit control where `GWL_STYLE & ES_PASSWORD` (`0x0020`) indicates a
/// masked password entry field (avoiding collisions with unrelated class-specific
/// style bits such as `TVS_SHOWSELALWAYS` on `SysTreeView32` or `BS_LEFTTEXT`
/// on `Button`).
pub fn is_win32_edit_class_name(class_name: &str) -> bool {
    let lower = class_name.trim().to_ascii_lowercase();
    lower == "edit"
        || lower.starts_with("richedit")
        || lower.starts_with("rich_edit")
        || lower.starts_with("windowsforms10.edit.")
}

fn is_password_role(role: &str) -> bool {
    let probe = DesktopControlNode {
        id: String::new(),
        role: role.to_owned(),
        name: String::new(),
        value: None,
        bounds: ControlBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        },
        enabled: true,
        focused: false,
        is_password: false,
        actions: Vec::new(),
    };
    is_password_control(&probe)
}

/// Maps a [`UiaHelperResponse`] into [`ProtectedEntryState`].
pub fn classify_uia_focused_entry(resp: &UiaHelperResponse) -> ProtectedEntryState {
    match resp {
        UiaHelperResponse::FocusedEntry {
            protected,
            has_focus,
            role,
            unsupported,
            ..
        } => {
            if *protected || role.as_deref().is_some_and(is_password_role) {
                ProtectedEntryState::Protected
            } else if *unsupported {
                ProtectedEntryState::Unavailable
            } else if !*has_focus {
                ProtectedEntryState::UnknownFocus
            } else {
                ProtectedEntryState::Clear
            }
        }
        UiaHelperResponse::Unavailable { .. } | UiaHelperResponse::Error { .. } => {
            ProtectedEntryState::Unavailable
        }
        _ => ProtectedEntryState::UnknownFocus,
    }
}

/// Filters password controls out of a [`UiaHelperResponse::Controls`] payload
/// (both `is_password == true` and password roles) and reports whether focus was
/// on a protected entry field.
pub fn process_uia_controls_response(
    resp: UiaHelperResponse,
) -> Result<(Vec<DesktopControlNode>, ProtectedEntryState), String> {
    match resp {
        UiaHelperResponse::Controls {
            nodes,
            focused_is_password,
            ..
        } => {
            let mut any_focused = false;
            let mut any_focused_password = focused_is_password;
            let converted: Vec<DesktopControlNode> = nodes
                .into_iter()
                .map(|raw| {
                    if raw.focused {
                        any_focused = true;
                    }
                    let node = DesktopControlNode {
                        id: raw.id,
                        role: raw.role,
                        name: raw.name,
                        value: raw.value,
                        bounds: raw.bounds,
                        enabled: raw.enabled,
                        focused: raw.focused,
                        is_password: raw.is_password,
                        actions: raw.actions,
                    };
                    if node.focused && is_password_control(&node) {
                        any_focused_password = true;
                    }
                    node
                })
                .collect();
            let filtered = filter_password_controls(converted);
            let protected_state = if any_focused_password {
                ProtectedEntryState::Protected
            } else if any_focused {
                ProtectedEntryState::Clear
            } else {
                ProtectedEntryState::UnknownFocus
            };
            Ok((filtered, protected_state))
        }
        UiaHelperResponse::Unavailable { reason } => {
            Err(format!("Windows UIA helper unavailable: {reason}"))
        }
        UiaHelperResponse::Error { message } => Err(format!("Windows UIA helper error: {message}")),
        _ => Err("unexpected Windows UIA helper response variant".into()),
    }
}

pub(crate) async fn dispatch_protected_entry_state(
    excluded_hwnds: Vec<u64>,
) -> ProtectedEntryState {
    #[cfg(target_os = "windows")]
    {
        let req = UiaHelperRequest::FocusedEntry { excluded_hwnds };
        match tokio::task::spawn_blocking(move || native::run_uia_helper_request(&req)).await {
            Ok(Ok(resp)) => classify_uia_focused_entry(&resp),
            _ => ProtectedEntryState::Unavailable,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = excluded_hwnds;
        ProtectedEntryState::Unavailable
    }
}

pub(crate) async fn dispatch_active_controls(
    window_id: Option<&str>,
    max_depth: Option<u32>,
    excluded_hwnds: Vec<u64>,
) -> Result<Vec<DesktopControlNode>, String> {
    #[cfg(target_os = "windows")]
    {
        let req = UiaHelperRequest::ActiveControls {
            window_id: window_id.map(str::to_owned),
            max_depth,
            excluded_hwnds,
        };
        let resp = tokio::task::spawn_blocking(move || native::run_uia_helper_request(&req))
            .await
            .map_err(|e| format!("Windows UIA controls task failed: {e}"))??;
        let (controls, _) = process_uia_controls_response(resp)?;
        Ok(controls)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window_id, max_depth, excluded_hwnds);
        Ok(Vec::new())
    }
}

pub(crate) async fn dispatch_direct_invoke(
    control_id: &str,
    action: &str,
    window_id: Option<&str>,
    value: Option<Value>,
    excluded_hwnds: Vec<u64>,
) -> Result<Value, String> {
    #[cfg(target_os = "windows")]
    {
        let req = UiaHelperRequest::DirectInvoke {
            control_id: control_id.to_owned(),
            action: action.to_owned(),
            window_id: window_id.map(str::to_owned),
            value,
            excluded_hwnds,
        };
        let resp = tokio::task::spawn_blocking(move || native::run_uia_helper_request(&req))
            .await
            .map_err(|e| format!("Windows UIA direct_invoke task failed: {e}"))??;
        match resp {
            UiaHelperResponse::InvokeResult { result } => Ok(result),
            UiaHelperResponse::Unavailable { reason } => {
                Err(format!("Windows UIA direct_invoke unavailable: {reason}"))
            }
            UiaHelperResponse::Error { message } => Err(message),
            _ => Err("unexpected Windows UIA direct_invoke response".into()),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (control_id, action, window_id, value, excluded_hwnds);
        Err("Windows UIA direct_invoke unavailable on non-Windows target".into())
    }
}
