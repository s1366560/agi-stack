//! macOS native `CGEventPost(kCGHIDEventTap)` pointer and keyboard synthesis.

use std::ptr;
use std::time::Duration;

use agistack_runtime::DesktopMouseButton;

use super::{
    macos_keycode_for_token, macos_modifier_flag_for_keycode, macos_modifier_flags_from_tokens,
    macos_synthetic_event_marker,
};
use crate::driver::CursorPoint;
use crate::driver_macos::cf::{CFMutRef, CGPoint, OwnedCFMut};
use crate::driver_macos::perms::preflight_post_event;

const K_CG_EVENT_SOURCE_PRIVATE: i32 = -1;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SCROLL_UNIT_LINE: u32 = 1;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CFMutRef;
    fn CGEventCreate(source: CFMutRef) -> CFMutRef;
    fn CGEventGetLocation(event: CFMutRef) -> CGPoint;
    fn CGEventSetLocation(event: CFMutRef, location: CGPoint);
    fn CGEventCreateMouseEvent(
        source: CFMutRef,
        mouse_type: u32,
        pos: CGPoint,
        mouse_button: u32,
    ) -> CFMutRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CFMutRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CFMutRef;
    fn CGEventCreateKeyboardEvent(source: CFMutRef, keycode: u16, key_down: bool) -> CFMutRef;
    fn CGEventKeyboardSetUnicodeString(event: CFMutRef, len: usize, chars: *const u16);
    fn CGEventSetFlags(event: CFMutRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CFMutRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CFMutRef);
}

fn require_post_access() -> Result<(), String> {
    if !preflight_post_event() {
        return Err("macOS Accessibility permission required for CGEventPost".into());
    }
    Ok(())
}

fn private_source() -> Result<OwnedCFMut, String> {
    OwnedCFMut::from_raw(unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_PRIVATE) })
        .ok_or_else(|| "CGEventSourceCreate failed".into())
}

fn post_tagged(event: &OwnedCFMut) {
    unsafe {
        CGEventSetIntegerValueField(
            event.0,
            K_CG_EVENT_SOURCE_USER_DATA,
            macos_synthetic_event_marker(),
        );
        CGEventPost(K_CG_HID_EVENT_TAP, event.0);
    }
}

fn button_tuple(button: DesktopMouseButton) -> (u32, u32, u32, u32) {
    match button {
        DesktopMouseButton::Left => (
            0,
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            K_CG_EVENT_LEFT_MOUSE_UP,
            K_CG_EVENT_LEFT_MOUSE_DRAGGED,
        ),
        DesktopMouseButton::Right => (
            1,
            K_CG_EVENT_RIGHT_MOUSE_DOWN,
            K_CG_EVENT_RIGHT_MOUSE_UP,
            K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
        ),
        DesktopMouseButton::Middle => (
            2,
            K_CG_EVENT_OTHER_MOUSE_DOWN,
            K_CG_EVENT_OTHER_MOUSE_UP,
            K_CG_EVENT_OTHER_MOUSE_DRAGGED,
        ),
    }
}

pub(crate) fn native_cursor_location() -> Option<CursorPoint> {
    let guard = OwnedCFMut::from_raw(unsafe { CGEventCreate(ptr::null_mut()) })?;
    let pt = unsafe { CGEventGetLocation(guard.0) };
    (pt.x.is_finite() && pt.y.is_finite()).then_some(CursorPoint { x: pt.x, y: pt.y })
}

pub(crate) fn native_mouse_move(x: f64, y: f64) -> Result<(), String> {
    require_post_access()?;
    let src = private_source()?;
    let ev = OwnedCFMut::from_raw(unsafe {
        CGEventCreateMouseEvent(src.0, K_CG_EVENT_MOUSE_MOVED, CGPoint { x, y }, 0)
    })
    .ok_or_else(|| "CGEventCreateMouseEvent(move) failed".to_string())?;
    post_tagged(&ev);
    Ok(())
}

pub(crate) fn native_mouse_click(
    x: f64,
    y: f64,
    button: DesktopMouseButton,
    clicks: u8,
    modifiers: &[String],
) -> Result<(), String> {
    require_post_access()?;
    let (_, flags) = macos_modifier_flags_from_tokens(modifiers)?;
    let src = private_source()?;
    let (btn, down_ty, up_ty, _) = button_tuple(button);
    let pt = CGPoint { x, y };
    for click_idx in 1..=clicks.max(1) {
        let down =
            OwnedCFMut::from_raw(unsafe { CGEventCreateMouseEvent(src.0, down_ty, pt, btn) })
                .ok_or_else(|| "CGEventCreateMouseEvent(click down) failed".to_string())?;
        let up = OwnedCFMut::from_raw(unsafe { CGEventCreateMouseEvent(src.0, up_ty, pt, btn) })
            .ok_or_else(|| "CGEventCreateMouseEvent(click up) failed".to_string())?;
        unsafe {
            CGEventSetIntegerValueField(down.0, K_CG_MOUSE_EVENT_CLICK_STATE, i64::from(click_idx));
            CGEventSetIntegerValueField(up.0, K_CG_MOUSE_EVENT_CLICK_STATE, i64::from(click_idx));
            if flags != 0 {
                CGEventSetFlags(down.0, flags);
                CGEventSetFlags(up.0, flags);
            }
        }
        post_tagged(&down);
        post_tagged(&up);
    }
    Ok(())
}

pub(crate) fn native_mouse_drag(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    button: DesktopMouseButton,
    duration_ms: Option<u64>,
) -> Result<(), String> {
    require_post_access()?;
    let src = private_source()?;
    let (btn, down_ty, up_ty, drag_ty) = button_tuple(button);
    let start = CGPoint {
        x: from_x,
        y: from_y,
    };
    let down = OwnedCFMut::from_raw(unsafe { CGEventCreateMouseEvent(src.0, down_ty, start, btn) })
        .ok_or_else(|| "CGEventCreateMouseEvent(drag down) failed".to_string())?;
    post_tagged(&down);

    let steps = 8u32;
    let step_sleep = duration_ms
        .unwrap_or(80)
        .min(2000)
        .checked_div(u64::from(steps))
        .unwrap_or(10);
    for i in 1..=steps {
        let t = f64::from(i) / f64::from(steps);
        let pt = CGPoint {
            x: from_x + (to_x - from_x) * t,
            y: from_y + (to_y - from_y) * t,
        };
        if let Some(drag) =
            OwnedCFMut::from_raw(unsafe { CGEventCreateMouseEvent(src.0, drag_ty, pt, btn) })
        {
            post_tagged(&drag);
        }
        if step_sleep > 0 {
            std::thread::sleep(Duration::from_millis(step_sleep));
        }
    }
    let end = CGPoint { x: to_x, y: to_y };
    let up = OwnedCFMut::from_raw(unsafe { CGEventCreateMouseEvent(src.0, up_ty, end, btn) })
        .ok_or_else(|| "CGEventCreateMouseEvent(drag up) failed".to_string())?;
    post_tagged(&up);
    Ok(())
}

pub(crate) fn native_mouse_scroll(
    x: f64,
    y: f64,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), String> {
    require_post_access()?;
    let src = private_source()?;
    let dy = delta_y.round().clamp(-100.0, 100.0) as i32;
    let dx = delta_x.round().clamp(-100.0, 100.0) as i32;
    let ev = OwnedCFMut::from_raw(unsafe {
        CGEventCreateScrollWheelEvent2(src.0, K_CG_SCROLL_UNIT_LINE, 2, dy, dx, 0)
    })
    .ok_or_else(|| "CGEventCreateScrollWheelEvent2 failed".to_string())?;
    unsafe { CGEventSetLocation(ev.0, CGPoint { x, y }) };
    post_tagged(&ev);
    Ok(())
}

fn post_single_key(src: &OwnedCFMut, code: u16, flags: u64) -> Result<(), String> {
    let down = OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, code, true) })
        .ok_or_else(|| "CGEventCreateKeyboardEvent(down) failed".to_string())?;
    let up = OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, code, false) })
        .ok_or_else(|| "CGEventCreateKeyboardEvent(up) failed".to_string())?;
    if flags != 0 {
        unsafe {
            CGEventSetFlags(down.0, flags);
            CGEventSetFlags(up.0, flags);
        }
    }
    post_tagged(&down);
    post_tagged(&up);
    Ok(())
}

pub(crate) fn native_type_text(text: &str) -> Result<(), String> {
    require_post_access()?;
    let src = private_source()?;
    let mut chunk: Vec<u16> = Vec::with_capacity(20);
    let flush = |buf: &mut Vec<u16>| -> Result<(), String> {
        if buf.is_empty() {
            return Ok(());
        }
        let down = OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, 0, true) })
            .ok_or_else(|| "CGEventCreateKeyboardEvent(unicode down) failed".to_string())?;
        let up = OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, 0, false) })
            .ok_or_else(|| "CGEventCreateKeyboardEvent(unicode up) failed".to_string())?;
        unsafe {
            CGEventKeyboardSetUnicodeString(down.0, buf.len(), buf.as_ptr());
            CGEventKeyboardSetUnicodeString(up.0, buf.len(), buf.as_ptr());
        }
        post_tagged(&down);
        post_tagged(&up);
        buf.clear();
        Ok(())
    };

    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            flush(&mut chunk)?;
            post_single_key(&src, 0x24, 0)?;
        } else if ch == '\n' {
            flush(&mut chunk)?;
            post_single_key(&src, 0x24, 0)?;
        } else if ch == '\t' {
            flush(&mut chunk)?;
            post_single_key(&src, 0x30, 0)?;
        } else {
            let mut pair = [0u16; 2];
            let slice = ch.encode_utf16(&mut pair);
            if chunk.len() + slice.len() > 20 {
                flush(&mut chunk)?;
            }
            chunk.extend_from_slice(slice);
        }
    }
    flush(&mut chunk)
}

pub(crate) fn native_key_press(key: &str, modifiers: &[String]) -> Result<(), String> {
    require_post_access()?;
    let code = macos_keycode_for_token(key)?;
    let (_, flags) = macos_modifier_flags_from_tokens(modifiers)?;
    let src = private_source()?;
    post_single_key(&src, code, flags)
}

pub(crate) fn native_key_combo(keys: &[String]) -> Result<(), String> {
    require_post_access()?;
    if keys.is_empty() {
        return Err("key_combo requires at least one key".into());
    }
    let src = private_source()?;
    let mut codes = Vec::with_capacity(keys.len());
    let mut flags = 0u64;
    for token in keys {
        let code = macos_keycode_for_token(token)?;
        flags |= macos_modifier_flag_for_keycode(code);
        codes.push(code);
    }
    for &code in &codes {
        let ev = OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, code, true) })
            .ok_or_else(|| "CGEventCreateKeyboardEvent(combo down) failed".to_string())?;
        if flags != 0 {
            unsafe { CGEventSetFlags(ev.0, flags) };
        }
        post_tagged(&ev);
    }
    for &code in codes.iter().rev() {
        if let Some(ev) =
            OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, code, false) })
        {
            post_tagged(&ev);
        }
    }
    Ok(())
}

pub(crate) fn native_release_all_modifiers() -> Result<(), String> {
    if !preflight_post_event() {
        return Ok(());
    }
    let src = private_source()?;
    for code in [0x37u16, 0x36, 0x38, 0x3C, 0x3A, 0x3D, 0x3B, 0x3E] {
        if let Some(ev) =
            OwnedCFMut::from_raw(unsafe { CGEventCreateKeyboardEvent(src.0, code, false) })
        {
            post_tagged(&ev);
        }
    }
    Ok(())
}
