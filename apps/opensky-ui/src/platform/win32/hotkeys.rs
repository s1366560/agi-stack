//! Win32 `RegisterHotKey` global accelerator binding, dynamic bare-Escape stop,
//! and Approval Card `Ctrl+Shift+Enter` physical hotkey manager.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_0,
    VK_A, VK_ESCAPE, VK_F1, VK_RETURN, VK_SPACE, VK_TAB,
};

pub const HOTKEY_ID_MAIN: i32 = 1;
pub const HOTKEY_ID_ESCAPE: i32 = 2;
pub const HOTKEY_ID_APPROVAL_CONFIRM: i32 = 3;

/// Manages `RegisterHotKey` registrations bound to the Win32 HUD thread window.
#[derive(Debug, Default)]
pub struct Win32HotkeyManager {
    bound_main: Option<(String, String)>,
    escape_bound: bool,
    approval_bound: bool,
}

impl Win32HotkeyManager {
    pub fn sync_hotkey(
        &mut self,
        hwnd: HWND,
        desired: Option<&(Option<String>, String)>,
    ) -> Option<String> {
        let next =
            desired.map(|(id, accel)| (id.clone().unwrap_or_else(|| accel.clone()), accel.clone()));
        if self.bound_main == next {
            return self.bound_main.as_ref().map(|(id, _)| id.clone());
        }
        if self.bound_main.take().is_some() {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_MAIN);
            }
        }
        if let Some((hotkey_id, accel)) = next {
            if let Some((mods, vk)) = parse_win32_accelerator(&accel) {
                let ok =
                    unsafe { RegisterHotKey(hwnd, HOTKEY_ID_MAIN, mods | MOD_NOREPEAT, vk) != 0 };
                if ok {
                    self.bound_main = Some((hotkey_id.clone(), accel));
                    return Some(hotkey_id);
                }
            }
        }
        None
    }

    pub fn sync_escape_stop(&mut self, hwnd: HWND, armed: bool) {
        if armed == self.escape_bound {
            return;
        }
        if armed {
            let ok = unsafe {
                RegisterHotKey(hwnd, HOTKEY_ID_ESCAPE, MOD_NOREPEAT, u32::from(VK_ESCAPE)) != 0
            };
            self.escape_bound = ok;
        } else {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_ESCAPE);
            }
            self.escape_bound = false;
        }
    }

    pub fn sync_approval_hotkey(&mut self, hwnd: HWND, approval_open: bool) {
        if approval_open == self.approval_bound {
            return;
        }
        if approval_open {
            let ok = unsafe {
                RegisterHotKey(
                    hwnd,
                    HOTKEY_ID_APPROVAL_CONFIRM,
                    MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                    u32::from(VK_RETURN),
                ) != 0
            };
            self.approval_bound = ok;
        } else {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_APPROVAL_CONFIRM);
            }
            self.approval_bound = false;
        }
    }

    pub fn unregister_all(&mut self, hwnd: HWND) {
        if self.bound_main.take().is_some() {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_MAIN);
            }
        }
        if self.escape_bound {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_ESCAPE);
            }
            self.escape_bound = false;
        }
        if self.approval_bound {
            unsafe {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_APPROVAL_CONFIRM);
            }
            self.approval_bound = false;
        }
    }
}

fn parse_win32_accelerator(accel: &str) -> Option<(u32, u32)> {
    let mut mods = 0_u32;
    let mut vk: Option<u32> = None;

    for raw in accel.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "commandorcontrol" | "cmdorctrl" => mods |= MOD_CONTROL,
            "shift" => mods |= MOD_SHIFT,
            "alt" | "option" => mods |= MOD_ALT,
            "super" | "meta" | "command" | "cmd" | "win" => mods |= MOD_WIN,
            "space" => vk = Some(u32::from(VK_SPACE)),
            "enter" | "return" => vk = Some(u32::from(VK_RETURN)),
            "escape" | "esc" => vk = Some(u32::from(VK_ESCAPE)),
            "tab" => vk = Some(u32::from(VK_TAB)),
            single if single.len() == 1 => {
                let byte = single.as_bytes()[0].to_ascii_uppercase();
                if byte.is_ascii_alphabetic() {
                    vk = Some(u32::from(VK_A) + u32::from(byte - b'A'));
                } else if byte.is_ascii_digit() {
                    vk = Some(u32::from(VK_0) + u32::from(byte - b'0'));
                }
            }
            other if other.starts_with('f') => {
                if let Ok(n) = other[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        vk = Some(u32::from(VK_F1) + (n - 1));
                    }
                }
            }
            _ => return None,
        }
    }
    Some((mods, vk?))
}
