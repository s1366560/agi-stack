//! macOS native Accessibility (`AXUIElement`), `IsSecureEventInputEnabled()`,
//! and `Vision` OCR (`VNRecognizeTextRequest`) FFI implementation.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{
    classify_macos_protected_entry, is_macos_secure_role, parse_macos_ax_control_id,
    parse_vision_ocr_json_into_bounds, sanitize_macos_ax_nodes, MacOsOcrLine,
};
use crate::driver::{ControlBounds, DesktopControlNode};
use crate::driver_macos::cf::{
    CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFBooleanGetTypeID,
    CFBooleanGetValue, CFEqual, CFGetTypeID, CFRef, CFRetain, CGPoint, CGSize, OwnedCF,
};
use crate::protected_entry::ProtectedEntryState;

const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
const AX_MESSAGING_TIMEOUT_SECS: f32 = 0.15;
const AX_WALK_DEADLINE: Duration = Duration::from_millis(400);
const AX_MAX_NODES: usize = 256;
const AX_MAX_CHILDREN_PER_NODE: isize = 64;
const OCR_JSON_CAPACITY: usize = 64 * 1024;

extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> CFRef;
    fn AXUIElementCreateApplication(pid: i32) -> CFRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
    fn AXUIElementCopyAttributeValue(element: CFRef, attr: CFRef, value: *mut CFRef) -> i32;
    fn AXUIElementCopyAttributeValues(
        element: CFRef,
        attr: CFRef,
        index: isize,
        max_values: isize,
        values: *mut CFRef,
    ) -> i32;
    fn AXUIElementPerformAction(element: CFRef, action: CFRef) -> i32;
    fn AXUIElementSetAttributeValue(element: CFRef, attr: CFRef, value: CFRef) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: CFRef, kind: u32, out: *mut c_void) -> u8;

    fn agistack_macos_vision_ocr(
        image_bytes: *const u8,
        length: usize,
        width: u32,
        height: u32,
        output: *mut u8,
        capacity: usize,
    ) -> usize;
}

fn ax_as_element(obj: OwnedCF) -> Option<OwnedCF> {
    unsafe {
        if CFGetTypeID(obj.0) != AXUIElementGetTypeID() {
            return None;
        }
        let _ = AXUIElementSetMessagingTimeout(obj.0, AX_MESSAGING_TIMEOUT_SECS);
    }
    Some(obj)
}

fn ax_attr(el: &OwnedCF, name: &str) -> Option<OwnedCF> {
    let key = OwnedCF::cf_str(name)?;
    let mut out = ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(el.0, key.0, &mut out) };
    (status == 0).then(|| OwnedCF::from_raw(out)).flatten()
}

fn ax_pid(el: &OwnedCF) -> Option<i32> {
    let mut pid = 0;
    let status = unsafe { AXUIElementGetPid(el.0, &mut pid) };
    (status == 0 && pid > 0).then_some(pid)
}

fn ax_string(el: &OwnedCF, name: &str) -> Option<String> {
    ax_attr(el, name).and_then(|v| v.to_rust_string())
}

fn ax_bool(el: &OwnedCF, name: &str) -> Option<bool> {
    let val = ax_attr(el, name)?;
    unsafe { (CFGetTypeID(val.0) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(val.0) != 0) }
}

fn ax_bounds(el: &OwnedCF) -> ControlBounds {
    let mut pt = CGPoint::default();
    let mut sz = CGSize::default();
    if let Some(pos) = ax_attr(el, "AXPosition") {
        unsafe {
            if CFGetTypeID(pos.0) == AXValueGetTypeID() {
                let _ =
                    AXValueGetValue(pos.0, K_AX_VALUE_CGPOINT_TYPE, ptr::addr_of_mut!(pt).cast());
            }
        }
    }
    if let Some(size) = ax_attr(el, "AXSize") {
        unsafe {
            if CFGetTypeID(size.0) == AXValueGetTypeID() {
                let _ =
                    AXValueGetValue(size.0, K_AX_VALUE_CGSIZE_TYPE, ptr::addr_of_mut!(sz).cast());
            }
        }
    }
    ControlBounds {
        x: if pt.x.is_finite() { pt.x } else { 0.0 },
        y: if pt.y.is_finite() { pt.y } else { 0.0 },
        width: if sz.width.is_finite() && sz.width > 0.0 {
            sz.width
        } else {
            0.0
        },
        height: if sz.height.is_finite() && sz.height > 0.0 {
            sz.height
        } else {
            0.0
        },
    }
}

fn ax_children(el: &OwnedCF, limit: isize) -> Vec<OwnedCF> {
    let Some(key) = OwnedCF::cf_str("AXChildren") else {
        return Vec::new();
    };
    let mut raw = ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValues(el.0, key.0, 0, limit, &mut raw) };
    let Some(arr) = (status == 0).then(|| OwnedCF::from_raw(raw)).flatten() else {
        return Vec::new();
    };
    unsafe {
        if CFGetTypeID(arr.0) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let count = CFArrayGetCount(arr.0).clamp(0, limit);
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let item = CFArrayGetValueAtIndex(arr.0, idx);
            if !item.is_null() {
                if let Some(child) = ax_as_element(OwnedCF(CFRetain(item))) {
                    out.push(child);
                }
            }
        }
        out
    }
}

pub(crate) fn native_protected_entry_state() -> ProtectedEntryState {
    if unsafe { IsSecureEventInputEnabled() != 0 } {
        return ProtectedEntryState::Protected;
    }
    if unsafe { AXIsProcessTrusted() == 0 } {
        return ProtectedEntryState::Unavailable;
    }
    let Some(system) =
        OwnedCF::from_raw(unsafe { AXUIElementCreateSystemWide() }).and_then(ax_as_element)
    else {
        return ProtectedEntryState::Unavailable;
    };
    let focused = ax_attr(&system, "AXFocusedUIElement").and_then(ax_as_element);
    let role = focused.as_ref().and_then(|el| ax_string(el, "AXRole"));
    let subrole = focused.as_ref().and_then(|el| ax_string(el, "AXSubrole"));
    classify_macos_protected_entry(false, role.as_deref(), subrole.as_deref(), true)
}

fn resolve_root_window(target_pid: Option<i32>) -> Result<(i32, OwnedCF, Option<OwnedCF>), String> {
    if unsafe { AXIsProcessTrusted() == 0 } {
        return Err("macOS Accessibility permission is not granted".into());
    }
    let system = OwnedCF::from_raw(unsafe { AXUIElementCreateSystemWide() })
        .and_then(ax_as_element)
        .ok_or_else(|| "AXUIElementCreateSystemWide failed".to_string())?;
    let focused_el = ax_attr(&system, "AXFocusedUIElement").and_then(ax_as_element);

    let app = if let Some(pid) = target_pid {
        OwnedCF::from_raw(unsafe { AXUIElementCreateApplication(pid) })
            .and_then(ax_as_element)
            .ok_or_else(|| format!("AXUIElementCreateApplication({pid}) failed"))?
    } else {
        ax_attr(&system, "AXFocusedApplication")
            .and_then(ax_as_element)
            .ok_or_else(|| "no focused macOS application".to_string())?
    };
    let pid = target_pid
        .or_else(|| ax_pid(&app))
        .ok_or_else(|| "AX application pid unavailable".to_string())?;
    let window = ax_attr(&app, "AXFocusedWindow")
        .and_then(ax_as_element)
        .or_else(|| ax_attr(&app, "AXMainWindow").and_then(ax_as_element))
        .ok_or_else(|| "no accessible focused macOS window".to_string())?;
    Ok((pid, window, focused_el))
}

pub(crate) fn native_walk_ax_tree(
    target_pid: Option<i32>,
    max_depth: Option<u32>,
) -> Result<Vec<DesktopControlNode>, String> {
    let (pid, root_window, focused_el) = resolve_root_window(target_pid)?;
    let depth_limit = max_depth.unwrap_or(4).min(8) as usize;
    let deadline = Instant::now() + AX_WALK_DEADLINE;
    let mut queue: VecDeque<(OwnedCF, Vec<usize>)> = VecDeque::new();
    queue.push_back((root_window, Vec::new()));
    let mut nodes = Vec::new();

    while let Some((el, path)) = queue.pop_front() {
        if nodes.len() >= AX_MAX_NODES || Instant::now() >= deadline {
            break;
        }
        let role = ax_string(&el, "AXRole").unwrap_or_default();
        let subrole = ax_string(&el, "AXSubrole");
        // Strictly skip password/secure text fields (never read value or walk children).
        if is_macos_secure_role(Some(&role), subrole.as_deref()) {
            continue;
        }
        let is_focused = focused_el
            .as_ref()
            .is_some_and(|f| unsafe { CFEqual(f.0, el.0) != 0 });
        if !path.is_empty() && !role.is_empty() {
            let name = ax_string(&el, "AXTitle")
                .filter(|s| !s.trim().is_empty())
                .or_else(|| ax_string(&el, "AXDescription").filter(|s| !s.trim().is_empty()))
                .unwrap_or_default();
            let value = ax_string(&el, "AXValue").map(|v| v.chars().take(256).collect());
            let enabled = ax_bool(&el, "AXEnabled").unwrap_or(true);
            let bounds = ax_bounds(&el);
            let path_id = path
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(".");
            let actions = match role.as_str() {
                "AXButton" | "AXCheckBox" | "AXRadioButton" | "AXMenuItem" | "AXLink"
                | "AXPopUpButton" => vec!["press".into()],
                "AXTextField" | "AXTextArea" | "AXComboBox" => {
                    vec!["press".into(), "set_value".into()]
                }
                _ => Vec::new(),
            };
            nodes.push(DesktopControlNode {
                id: format!("ax:{pid}:{path_id}"),
                role,
                name,
                value,
                bounds,
                enabled,
                focused: is_focused,
                is_password: false,
                actions,
            });
        }
        if path.len() < depth_limit {
            for (idx, child) in ax_children(&el, AX_MAX_CHILDREN_PER_NODE)
                .into_iter()
                .enumerate()
            {
                let mut child_path = path.clone();
                child_path.push(idx);
                queue.push_back((child, child_path));
            }
        }
    }
    Ok(sanitize_macos_ax_nodes(nodes))
}

pub(crate) fn native_ax_perform_action(
    control_id: &str,
    action: &str,
    value: Option<Value>,
) -> Result<Value, String> {
    if native_protected_entry_state().is_protected() {
        return Err(
            "protected_entry_manual_handoff: macOS AX invoke refused on secure input".into(),
        );
    }
    let (pid, path) = parse_macos_ax_control_id(control_id)?;
    let (_, mut current, _) = resolve_root_window(Some(pid))?;
    for idx in path {
        current = ax_children(&current, AX_MAX_CHILDREN_PER_NODE)
            .into_iter()
            .nth(idx)
            .ok_or_else(|| format!("macOS AX control '{control_id}' no longer exists"))?;
    }
    let role = ax_string(&current, "AXRole");
    let subrole = ax_string(&current, "AXSubrole");
    if is_macos_secure_role(role.as_deref(), subrole.as_deref()) {
        return Err("protected_entry_manual_handoff: cannot invoke macOS AXSecureTextField".into());
    }
    let normalized = action.trim().to_ascii_lowercase();
    if normalized == "set_value" {
        let text = value
            .as_ref()
            .and_then(Value::as_str)
            .ok_or_else(|| "set_value requires a string value".to_string())?;
        let key =
            OwnedCF::cf_str("AXValue").ok_or_else(|| "CFString allocation failed".to_string())?;
        let cf_val =
            OwnedCF::cf_str(text).ok_or_else(|| "CFString allocation failed".to_string())?;
        let status = unsafe { AXUIElementSetAttributeValue(current.0, key.0, cf_val.0) };
        if status != 0 {
            return Err(format!(
                "AXUIElementSetAttributeValue failed (status {status})"
            ));
        }
        return Ok(json!({ "invoked": true, "control_id": control_id, "action": "set_value" }));
    }
    let ax_action = match normalized.as_str() {
        "press" | "click" | "invoke" => "AXPress",
        "confirm" => "AXConfirm",
        "raise" => "AXRaise",
        "show_menu" => "AXShowMenu",
        other => return Err(format!("unsupported macOS AX action '{other}'")),
    };
    let action_cf =
        OwnedCF::cf_str(ax_action).ok_or_else(|| "CFString allocation failed".to_string())?;
    let status = unsafe { AXUIElementPerformAction(current.0, action_cf.0) };
    if status != 0 {
        return Err(format!(
            "AXUIElementPerformAction({ax_action}) failed (status {status})"
        ));
    }
    Ok(json!({ "invoked": true, "control_id": control_id, "action": ax_action }))
}

pub(crate) fn native_vision_ocr(
    image_bytes: &[u8],
    width: u32,
    height: u32,
    target_bounds: Option<ControlBounds>,
) -> Result<Vec<MacOsOcrLine>, String> {
    if image_bytes.is_empty() || width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let mut out = vec![0u8; OCR_JSON_CAPACITY];
    let written = unsafe {
        agistack_macos_vision_ocr(
            image_bytes.as_ptr(),
            image_bytes.len(),
            width,
            height,
            out.as_mut_ptr(),
            out.len(),
        )
    };
    if written == 0 || written > out.len() {
        return Ok(Vec::new());
    }
    parse_vision_ocr_json_into_bounds(&out[..written], target_bounds)
}
