//! Out-of-process Windows UIA helper entrypoint (`agistack-host --agistack-uia-helper`),
//! running COM MTA on a dedicated worker thread to inspect focused protected entry,
//! enumerate bounded raw-view controls (skipping HUD HWNDs and password fields),
//! and execute `DirectInvoke` patterns safely.

use std::io;
use std::ptr::null_mut;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows_sys::core::{BOOL, BSTR};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::Accessibility::{UIA_InvokePatternId, UIA_ValuePatternId};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};

use super::super::capture::{format_windows_hwnd, parse_windows_hwnd};
use super::com::{
    create_uia, has_pattern, probe_element_password, query_pattern, read_runtime_id, take_bstr,
    walk_tree, ComMtaGuard, ComPtr, IUIAutomationElementVtbl, IUIAutomationInvokePatternVtbl,
    IUIAutomationTreeWalkerVtbl, IUIAutomationValuePatternVtbl, IUIAutomationVtbl, OwnedBstr, Raw,
    IID_IUI_INVOKE_PATTERN, IID_IUI_VALUE_PATTERN,
};
use super::{
    decode_framed_uia_message, encode_framed_uia_message, uia_control_type_role, RawUiaControlNode,
    UiaHelperRequest, UiaHelperResponse, MAX_UIA_REPLY_BYTES, MAX_UIA_REQUEST_BYTES,
};
use crate::driver::ControlBounds;

const MAX_UIA_NODES: usize = 300;
const MAX_UIA_WALK_DURATION: Duration = Duration::from_millis(1_500);

/// Main entrypoint executed when `agistack-host` is launched with `--agistack-uia-helper`.
pub fn run_uia_helper_stdio() -> Result<(), String> {
    let mut stdin = io::stdin().lock();
    let req: UiaHelperRequest = decode_framed_uia_message(&mut stdin, MAX_UIA_REQUEST_BYTES)?;
    let resp = thread::Builder::new()
        .name("agistack-uia-mta".into())
        .spawn(move || execute_request_in_mta(req))
        .map_err(|e| format!("failed spawning UIA MTA thread: {e}"))?
        .join()
        .unwrap_or_else(|_| UiaHelperResponse::Error {
            message: "Windows UIA MTA worker panicked".into(),
        });
    let mut stdout = io::stdout().lock();
    encode_framed_uia_message(&mut stdout, &resp, MAX_UIA_REPLY_BYTES)
}

fn execute_request_in_mta(req: UiaHelperRequest) -> UiaHelperResponse {
    let _mta = match ComMtaGuard::init() {
        Ok(g) => g,
        Err(reason) => return UiaHelperResponse::Unavailable { reason },
    };
    let uia = match create_uia() {
        Ok(u) => u,
        Err(reason) => return UiaHelperResponse::Unavailable { reason },
    };
    match req {
        UiaHelperRequest::FocusedEntry { excluded_hwnds } => {
            handle_focused_entry(&uia, &excluded_hwnds)
        }
        UiaHelperRequest::ActiveControls {
            window_id,
            max_depth,
            excluded_hwnds,
        } => handle_active_controls(&uia, window_id.as_deref(), max_depth, &excluded_hwnds),
        UiaHelperRequest::DirectInvoke {
            control_id,
            action,
            window_id,
            value,
            excluded_hwnds,
        } => handle_direct_invoke(
            &uia,
            &control_id,
            &action,
            window_id.as_deref(),
            value,
            &excluded_hwnds,
        ),
    }
}

fn unfocused_entry() -> UiaHelperResponse {
    UiaHelperResponse::FocusedEntry {
        protected: false,
        has_focus: false,
        role: None,
        control_type: None,
        unsupported: false,
    }
}

fn handle_focused_entry(
    uia: &ComPtr<IUIAutomationVtbl>,
    excluded_hwnds: &[u64],
) -> UiaHelperResponse {
    let mut raw_el: Raw = null_mut();
    // SAFETY: Queries current desktop focused UIA element.
    let hr = unsafe { (uia.vtbl().get_focused_element)(uia.0, &mut raw_el) };
    if hr < 0 || raw_el.is_null() {
        return unfocused_entry();
    }
    // SAFETY: `GetFocusedElement` returned an owned `IUIAutomationElement`.
    let el = unsafe { ComPtr::<IUIAutomationElementVtbl>::from_raw(raw_el) };
    let mut hwnd: HWND = null_mut();
    if unsafe { (el.vtbl().get_current_native_window_handle)(el.0, &mut hwnd) } >= 0
        && !hwnd.is_null()
    {
        let root_hwnd = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if excluded_hwnds.contains(&(hwnd as usize as u64))
            || (!root_hwnd.is_null() && excluded_hwnds.contains(&(root_hwnd as usize as u64)))
        {
            return unfocused_entry();
        }
    }
    // Check password flag BEFORE reading any name/value properties.
    let (is_password, unsupported) = probe_element_password(&el);
    let mut ctype: i32 = 0;
    let has_ctype = unsafe { (el.vtbl().get_current_control_type)(el.0, &mut ctype) } >= 0;
    UiaHelperResponse::FocusedEntry {
        protected: is_password,
        has_focus: true,
        role: has_ctype.then(|| uia_control_type_role(ctype).to_owned()),
        control_type: has_ctype.then_some(ctype),
        unsupported,
    }
}

fn resolve_target_hwnd(
    window_id: Option<&str>,
    excluded_hwnds: &[u64],
) -> Result<u64, UiaHelperResponse> {
    if let Some(raw_id) = window_id {
        let hwnd = parse_windows_hwnd(raw_id).ok_or_else(|| UiaHelperResponse::Error {
            message: format!("invalid Windows HWND '{raw_id}'"),
        })?;
        if excluded_hwnds.contains(&hwnd) {
            return Err(UiaHelperResponse::Error {
                message: "target HWND belongs to excluded companion HUD".into(),
            });
        }
        return Ok(hwnd);
    }
    // SAFETY: Read-only foreground window handle probe.
    let fg = unsafe { GetForegroundWindow() };
    let fg_u64 = fg as usize as u64;
    if fg.is_null() || excluded_hwnds.contains(&fg_u64) {
        return Err(UiaHelperResponse::Unavailable {
            reason: "no non-HUD foreground window available".into(),
        });
    }
    Ok(fg_u64)
}

fn element_from_hwnd(
    uia: &ComPtr<IUIAutomationVtbl>,
    hwnd_u64: u64,
) -> Result<ComPtr<IUIAutomationElementVtbl>, UiaHelperResponse> {
    let mut raw: Raw = null_mut();
    // SAFETY: Requests UIA root element for `hwnd_u64`.
    let hr =
        unsafe { (uia.vtbl().element_from_handle)(uia.0, hwnd_u64 as usize as HWND, &mut raw) };
    if hr < 0 || raw.is_null() {
        return Err(UiaHelperResponse::Unavailable {
            reason: format!("ElementFromHandle failed ({hr:#010x})"),
        });
    }
    // SAFETY: Owned `IUIAutomationElement` returned by `ElementFromHandle`.
    Ok(unsafe { ComPtr::from_raw(raw) })
}

fn raw_walker(
    uia: &ComPtr<IUIAutomationVtbl>,
) -> Result<ComPtr<IUIAutomationTreeWalkerVtbl>, UiaHelperResponse> {
    let mut raw: Raw = null_mut();
    // SAFETY: Retrieves raw view tree walker from `IUIAutomation`.
    let hr = unsafe { (uia.vtbl().get_raw_view_walker)(uia.0, &mut raw) };
    if hr < 0 || raw.is_null() {
        return Err(UiaHelperResponse::Unavailable {
            reason: format!("get_RawViewWalker failed ({hr:#010x})"),
        });
    }
    // SAFETY: Owned `IUIAutomationTreeWalker`.
    Ok(unsafe { ComPtr::from_raw(raw) })
}

fn open_target_tree(
    uia: &ComPtr<IUIAutomationVtbl>,
    window_id: Option<&str>,
    excluded_hwnds: &[u64],
) -> Result<
    (
        u64,
        ComPtr<IUIAutomationElementVtbl>,
        ComPtr<IUIAutomationTreeWalkerVtbl>,
    ),
    UiaHelperResponse,
> {
    let hwnd_u64 = resolve_target_hwnd(window_id, excluded_hwnds)?;
    let root = element_from_hwnd(uia, hwnd_u64)?;
    let walker = raw_walker(uia)?;
    Ok((hwnd_u64, root, walker))
}

fn format_control_id(
    hwnd_u64: u64,
    el: &ComPtr<IUIAutomationElementVtbl>,
    fallback_idx: usize,
) -> String {
    let rids = read_runtime_id(el);
    if rids.is_empty() {
        format!("uia:{}:{fallback_idx}", format_windows_hwnd(hwnd_u64))
    } else {
        let joined: Vec<String> = rids.iter().map(i32::to_string).collect();
        format!("uia:{}:{}", format_windows_hwnd(hwnd_u64), joined.join("."))
    }
}

fn handle_active_controls(
    uia: &ComPtr<IUIAutomationVtbl>,
    window_id: Option<&str>,
    max_depth: Option<u32>,
    excluded_hwnds: &[u64],
) -> UiaHelperResponse {
    let (hwnd_u64, root, walker) = match open_target_tree(uia, window_id, excluded_hwnds) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let depth_limit = max_depth.unwrap_or(6).clamp(1, 12);
    let deadline = Instant::now() + MAX_UIA_WALK_DURATION;
    let mut nodes = Vec::new();
    let mut focused_is_password = false;

    let truncated = walk_tree(
        &walker,
        root,
        depth_limit,
        MAX_UIA_NODES,
        deadline,
        |el, idx| {
            let mut focused: BOOL = 0;
            let _ = unsafe { (el.vtbl().get_current_has_keyboard_focus)(el.0, &mut focused) };
            // ALWAYS check password BEFORE reading name or value!
            let (is_password, _) = probe_element_password(el);
            if is_password {
                if focused != 0 {
                    focused_is_password = true;
                }
                return true;
            }
            let mut ctype: i32 = 0;
            let _ = unsafe { (el.vtbl().get_current_control_type)(el.0, &mut ctype) };
            let mut name_bstr: BSTR = std::ptr::null();
            let name = if unsafe { (el.vtbl().get_current_name)(el.0, &mut name_bstr) } >= 0 {
                take_bstr(name_bstr)
            } else {
                String::new()
            };
            let mut enabled: BOOL = 1;
            let _ = unsafe { (el.vtbl().get_current_is_enabled)(el.0, &mut enabled) };
            let mut rect = RECT::default();
            let _ = unsafe { (el.vtbl().get_current_bounding_rectangle)(el.0, &mut rect) };
            let width = f64::from((rect.right - rect.left).max(0));
            let height = f64::from((rect.bottom - rect.top).max(0));
            if width <= 0.0 || height <= 0.0 {
                return true;
            }
            let mut actions = Vec::new();
            if has_pattern(el, UIA_InvokePatternId, &IID_IUI_INVOKE_PATTERN) {
                actions.push("invoke".into());
            }
            if has_pattern(el, UIA_ValuePatternId, &IID_IUI_VALUE_PATTERN) {
                actions.push("set_value".into());
            }
            nodes.push(RawUiaControlNode {
                id: format_control_id(hwnd_u64, el, idx),
                role: uia_control_type_role(ctype).into(),
                name,
                value: None,
                bounds: ControlBounds {
                    x: f64::from(rect.left),
                    y: f64::from(rect.top),
                    width,
                    height,
                },
                enabled: enabled != 0,
                focused: focused != 0,
                is_password: false,
                actions,
            });
            true
        },
    );

    UiaHelperResponse::Controls {
        nodes,
        focused_is_password,
        truncated,
    }
}

fn handle_direct_invoke(
    uia: &ComPtr<IUIAutomationVtbl>,
    control_id: &str,
    action: &str,
    window_id: Option<&str>,
    value: Option<Value>,
    excluded_hwnds: &[u64],
) -> UiaHelperResponse {
    let (hwnd_u64, root, walker) = match open_target_tree(uia, window_id, excluded_hwnds) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let deadline = Instant::now() + MAX_UIA_WALK_DURATION;
    let mut outcome: Option<UiaHelperResponse> = None;

    let _ = walk_tree(&walker, root, 10, MAX_UIA_NODES, deadline, |el, idx| {
        if format_control_id(hwnd_u64, el, idx) != control_id {
            return true;
        }
        let (is_password, _) = probe_element_password(el);
        if is_password {
            outcome = Some(UiaHelperResponse::Error {
                message: "direct_invoke refused: target control is a password field".into(),
            });
            return false;
        }
        outcome = Some(invoke_element_action(
            el,
            control_id,
            action,
            value.as_ref(),
        ));
        false
    });

    outcome.unwrap_or_else(|| UiaHelperResponse::Error {
        message: format!("Windows UIA control '{control_id}' not found"),
    })
}

fn invoke_element_action(
    el: &ComPtr<IUIAutomationElementVtbl>,
    control_id: &str,
    action: &str,
    value: Option<&Value>,
) -> UiaHelperResponse {
    match action.trim().to_ascii_lowercase().as_str() {
        "invoke" | "click" | "press" => {
            let Some(pat) = query_pattern::<IUIAutomationInvokePatternVtbl>(
                el,
                UIA_InvokePatternId,
                &IID_IUI_INVOKE_PATTERN,
            ) else {
                return UiaHelperResponse::Error {
                    message: format!("control '{control_id}' does not support UIA InvokePattern"),
                };
            };
            let hr = unsafe { (pat.vtbl().invoke)(pat.0) };
            if hr < 0 {
                return UiaHelperResponse::Error {
                    message: format!("UIA InvokePattern::Invoke failed ({hr:#010x})"),
                };
            }
            UiaHelperResponse::InvokeResult {
                result: json!({ "ok": true, "control_id": control_id, "action": "invoke" }),
            }
        }
        "focus" => {
            let hr = unsafe { (el.vtbl().set_focus)(el.0) };
            if hr < 0 {
                return UiaHelperResponse::Error {
                    message: format!("UIA SetFocus failed ({hr:#010x})"),
                };
            }
            UiaHelperResponse::InvokeResult {
                result: json!({ "ok": true, "control_id": control_id, "action": "focus" }),
            }
        }
        "set_value" => {
            let Some(text) = value.and_then(Value::as_str) else {
                return UiaHelperResponse::Error {
                    message: "UIA set_value requires a string value".into(),
                };
            };
            let Some(pat) = query_pattern::<IUIAutomationValuePatternVtbl>(
                el,
                UIA_ValuePatternId,
                &IID_IUI_VALUE_PATTERN,
            ) else {
                return UiaHelperResponse::Error {
                    message: format!("control '{control_id}' does not support UIA ValuePattern"),
                };
            };
            let bstr = match OwnedBstr::from_str(text) {
                Ok(b) => b,
                Err(message) => return UiaHelperResponse::Error { message },
            };
            let hr = unsafe { (pat.vtbl().set_value)(pat.0, bstr.0) };
            if hr < 0 {
                return UiaHelperResponse::Error {
                    message: format!("UIA ValuePattern::SetValue failed ({hr:#010x})"),
                };
            }
            UiaHelperResponse::InvokeResult {
                result: json!({ "ok": true, "control_id": control_id, "action": "set_value" }),
            }
        }
        other => UiaHelperResponse::Error {
            message: format!("unsupported Windows UIA direct_invoke action '{other}'"),
        },
    }
}
