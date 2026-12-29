//! Native Win32 `SendInput` synthesis (`dwExtraInfo = 0x4444_5645`) and
//! `ShellExecuteExW` `ms-settings:` URI launcher (zero `cmd.exe`/PowerShell).

use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::Duration;

use agistack_runtime::DesktopMouseButton;
use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_SHOWNORMAL, WHEEL_DELTA,
};

use super::super::capture::enum_native::PhysicalPixelsGuard;
use super::{
    is_extended_vk, normalize_virtual_desktop_coord, windows_vk_for_token,
    WINDOWS_SYNTHETIC_INPUT_MARKER,
};

const MODIFIER_VKS: &[u16] = &[0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: `inputs` is a contiguous initialized slice of Win32 `INPUT` structs.
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if sent as usize != inputs.len() {
        return Err(format!(
            "SendInput sent {sent}/{} events (UIPI or session block): {}",
            inputs.len(),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: WINDOWS_SYNTHETIC_INPUT_MARKER,
            },
        },
    }
}

fn vk_input(vk: u16, key_up: bool) -> INPUT {
    // SAFETY: `MapVirtualKeyW` is a pure Win32 keyboard layout lookup.
    let scan_ex = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
    let mut flags = if key_up { KEYEVENTF_KEYUP } else { 0 };
    if is_extended_vk(vk, scan_ex) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: (scan_ex & 0xFF) as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: WINDOWS_SYNTHETIC_INPUT_MARKER,
            },
        },
    }
}

fn unicode_input(unit: u16, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE | if key_up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: WINDOWS_SYNTHETIC_INPUT_MARKER,
            },
        },
    }
}

fn button_flags(button: DesktopMouseButton) -> (u32, u32) {
    // SAFETY: Read-only Win32 system metric for left-handed mouse button swap.
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    match (button, swapped) {
        (DesktopMouseButton::Left, false) | (DesktopMouseButton::Right, true) => {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        }
        (DesktopMouseButton::Right, false) | (DesktopMouseButton::Left, true) => {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        }
        (DesktopMouseButton::Middle, _) => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

fn send_mouse_move_abs(x: f64, y: f64) -> Result<(), String> {
    let _dpi = PhysicalPixelsGuard::enter();
    // SAFETY: Read-only virtual desktop metrics under Per-Monitor V2 DPI context.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let nx = normalize_virtual_desktop_coord(x.round() as i32, vx, vw)?;
    let ny = normalize_virtual_desktop_coord(y.round() as i32, vy, vh)?;
    send_inputs(&[mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )])
}

pub(crate) fn native_mouse_move(x: f64, y: f64) -> Result<(), String> {
    send_mouse_move_abs(x, y)
}

pub(crate) fn native_mouse_click(
    x: Option<f64>,
    y: Option<f64>,
    button: DesktopMouseButton,
    clicks: u8,
    modifiers: &[String],
) -> Result<(), String> {
    if let (Some(px), Some(py)) = (x, y) {
        send_mouse_move_abs(px, py)?;
    }
    let mod_vks: Vec<u16> = modifiers
        .iter()
        .map(|m| windows_vk_for_token(m))
        .collect::<Result<_, _>>()?;
    let (down, up) = button_flags(button);
    let count = clicks.clamp(1, 3);
    if !mod_vks.is_empty() {
        let downs: Vec<INPUT> = mod_vks.iter().map(|&vk| vk_input(vk, false)).collect();
        send_inputs(&downs)?;
    }
    let click_res = (|| -> Result<(), String> {
        for idx in 0..count {
            send_inputs(&[mouse_input(0, 0, 0, down), mouse_input(0, 0, 0, up)])?;
            if idx + 1 < count {
                thread::sleep(Duration::from_millis(35));
            }
        }
        Ok(())
    })();
    if !mod_vks.is_empty() {
        let ups: Vec<INPUT> = mod_vks.iter().rev().map(|&vk| vk_input(vk, true)).collect();
        let _ = send_inputs(&ups);
    }
    click_res
}

pub(crate) fn native_mouse_drag(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    button: DesktopMouseButton,
    duration_ms: Option<u64>,
) -> Result<(), String> {
    let (down, up) = button_flags(button);
    send_mouse_move_abs(from_x, from_y)?;
    send_inputs(&[mouse_input(0, 0, 0, down)])?;
    let total_ms = duration_ms.unwrap_or(180).clamp(20, 5_000);
    let steps = (total_ms / 15).clamp(4, 60) as usize;
    let step_delay = Duration::from_millis((total_ms / steps as u64).max(1));
    let drag_res = (|| -> Result<(), String> {
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let cx = from_x + (to_x - from_x) * t;
            let cy = from_y + (to_y - from_y) * t;
            send_mouse_move_abs(cx, cy)?;
            thread::sleep(step_delay);
        }
        Ok(())
    })();
    let up_res = send_inputs(&[mouse_input(0, 0, 0, up)]);
    drag_res.and(up_res)
}

pub(crate) fn native_mouse_scroll(
    x: Option<f64>,
    y: Option<f64>,
    delta_x: f64,
    delta_y: f64,
) -> Result<(), String> {
    if let (Some(px), Some(py)) = (x, y) {
        send_mouse_move_abs(px, py)?;
    }
    let mut events = Vec::new();
    if delta_y.abs() > f64::EPSILON {
        let notches = (delta_y * f64::from(WHEEL_DELTA))
            .round()
            .clamp(-32_000.0, 32_000.0) as i32;
        events.push(mouse_input(0, 0, notches as u32, MOUSEEVENTF_WHEEL));
    }
    if delta_x.abs() > f64::EPSILON {
        let notches = (delta_x * f64::from(WHEEL_DELTA))
            .round()
            .clamp(-32_000.0, 32_000.0) as i32;
        events.push(mouse_input(0, 0, notches as u32, MOUSEEVENTF_HWHEEL));
    }
    send_inputs(&events)
}

pub(crate) fn native_type_text(text: &str) -> Result<(), String> {
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        for &unit in encoded.iter() {
            send_inputs(&[unicode_input(unit, false), unicode_input(unit, true)])?;
        }
        // Small inter-character pacing prevents Win11 RichEdit / Notepad dropped glyphs.
        thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

pub(crate) fn native_key_press(key: &str, modifiers: &[String]) -> Result<(), String> {
    let vk = windows_vk_for_token(key)?;
    let mod_vks: Vec<u16> = modifiers
        .iter()
        .map(|m| windows_vk_for_token(m))
        .collect::<Result<_, _>>()?;
    let mut seq = Vec::with_capacity(mod_vks.len() * 2 + 2);
    for &m in &mod_vks {
        seq.push(vk_input(m, false));
    }
    seq.push(vk_input(vk, false));
    seq.push(vk_input(vk, true));
    for &m in mod_vks.iter().rev() {
        seq.push(vk_input(m, true));
    }
    send_inputs(&seq)
}

pub(crate) fn native_key_combo(keys: &[String]) -> Result<(), String> {
    if keys.is_empty() {
        return Err("key_combo requires at least one key".into());
    }
    let vks: Vec<u16> = keys
        .iter()
        .map(|k| windows_vk_for_token(k))
        .collect::<Result<_, _>>()?;
    let mut seq = Vec::with_capacity(vks.len() * 2);
    for &vk in &vks {
        seq.push(vk_input(vk, false));
    }
    for &vk in vks.iter().rev() {
        seq.push(vk_input(vk, true));
    }
    send_inputs(&seq)
}

pub(crate) fn native_release_all_modifiers() -> Result<(), String> {
    let mut ups = Vec::new();
    for &vk in MODIFIER_VKS {
        // SAFETY: Read-only key state query.
        let pressed = unsafe { GetKeyState(i32::from(vk)) } < 0;
        if pressed {
            ups.push(vk_input(vk, true));
        }
    }
    send_inputs(&ups)
}

/// Launches an allowlisted `ms-settings:` URI via `ShellExecuteExW` directly
/// (zero `cmd.exe` or PowerShell invocation).
pub(crate) fn native_open_settings_uri(uri: &str) -> Result<bool, String> {
    if !uri.starts_with("ms-settings:") {
        return Err(format!("refusing non-ms-settings URI '{uri}'"));
    }
    let wide_verb: Vec<u16> = "open\0".encode_utf16().collect();
    let wide_uri: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: STA COM initialization paired with `CoUninitialize` when S_OK/S_FALSE.
    let com_hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    let should_uninit = com_hr >= 0;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: null_mut(),
        lpVerb: wide_verb.as_ptr(),
        lpFile: wide_uri.as_ptr(),
        lpParameters: null(),
        lpDirectory: null(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: Valid `SHELLEXECUTEINFOW` referencing NUL-terminated UTF-16 buffers.
    let ok = unsafe { ShellExecuteExW(&mut info) } != 0;
    if should_uninit {
        // SAFETY: Balances successful `CoInitializeEx` on this thread.
        unsafe {
            CoUninitialize();
        }
    }
    if !ok {
        return Err(format!(
            "ShellExecuteExW failed for '{uri}': {}",
            io::Error::last_os_error()
        ));
    }
    Ok(true)
}
