//! X11 `XGrabKey` global accelerator binding and dynamic bare-Escape stop grab
//! across CapsLock / NumLock modifier permutations.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, KeyButMask, ModMask, Window};
use x11rb::rust_connection::RustConnection;

use super::input::X11InputMapper;

fn lock_permutations() -> [ModMask; 4] {
    [
        ModMask::default(),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ]
}

/// Parsed X11 global hotkey specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedX11Accelerator {
    pub mod_mask: ModMask,
    pub key_but_mask: KeyButMask,
    pub keysym: u32,
}

/// Parses an Electron/AGI Stack accelerator (e.g. `"CommandOrControl+Shift+Space"`,
/// `"Alt+Space"`, `"Ctrl+Alt+O"`) into X11 modifier mask + keysym.
pub fn parse_x11_accelerator(accel: &str) -> Option<ParsedX11Accelerator> {
    let mut mod_mask = ModMask::default();
    let mut key_but_mask = KeyButMask::default();
    let mut keysym: Option<u32> = None;

    for raw in accel.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "commandorcontrol" | "cmdorctrl" => {
                mod_mask |= ModMask::CONTROL;
                key_but_mask |= KeyButMask::CONTROL;
            }
            "shift" => {
                mod_mask |= ModMask::SHIFT;
                key_but_mask |= KeyButMask::SHIFT;
            }
            "alt" | "option" => {
                mod_mask |= ModMask::M1;
                key_but_mask |= KeyButMask::MOD1;
            }
            "super" | "meta" | "command" | "cmd" => {
                mod_mask |= ModMask::M4;
                key_but_mask |= KeyButMask::MOD4;
            }
            "space" => keysym = Some(0x0020),
            "enter" | "return" => keysym = Some(0xff0d),
            "escape" | "esc" => keysym = Some(0xff1b),
            "tab" => keysym = Some(0xff09),
            single if single.len() == 1 => {
                let byte = single.as_bytes()[0];
                if byte.is_ascii_alphanumeric() {
                    keysym = Some(u32::from(byte.to_ascii_lowercase()));
                }
            }
            other if other.starts_with('f') => {
                if let Ok(n) = other[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        keysym = Some(0xffbd + n);
                    }
                }
            }
            _ => return None,
        }
    }

    Some(ParsedX11Accelerator {
        mod_mask,
        key_but_mask,
        keysym: keysym?,
    })
}

/// Manages active `XGrabKey` registrations on the X11 root window.
#[derive(Debug, Default)]
pub struct X11HotkeyManager {
    bound_accel: Option<(String, String, u8, ModMask, KeyButMask)>,
    escape_grabbed: Option<u8>,
    approval_grabbed: Option<u8>,
}

impl X11HotkeyManager {
    pub fn bound_match(&self) -> Option<(&str, u8, KeyButMask)> {
        self.bound_accel
            .as_ref()
            .map(|(id, _, kc, _, km)| (id.as_str(), *kc, *km))
    }

    pub fn sync_hotkey(
        &mut self,
        conn: &RustConnection,
        root: Window,
        mapper: &X11InputMapper,
        desired: Option<&(Option<String>, String)>,
    ) {
        let desired_pair =
            desired.map(|(id, accel)| (id.clone().unwrap_or_else(|| accel.clone()), accel.clone()));
        let unchanged = match (&self.bound_accel, &desired_pair) {
            (Some((cur_id, cur_accel, _, _, _)), Some((next_id, next_accel))) => {
                cur_id == next_id && cur_accel == next_accel
            }
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }

        self.ungrab_hotkey(conn, root);

        if let Some((hotkey_id, accel)) = desired_pair {
            if let Some(parsed) = parse_x11_accelerator(&accel) {
                if let Some(keycode) = mapper.keycode_for_keysym(parsed.keysym) {
                    for extra in lock_permutations() {
                        let _ = conn.grab_key(
                            false,
                            root,
                            parsed.mod_mask | extra,
                            keycode,
                            GrabMode::ASYNC,
                            GrabMode::ASYNC,
                        );
                    }
                    let _ = conn.flush();
                    self.bound_accel = Some((
                        hotkey_id,
                        accel,
                        keycode,
                        parsed.mod_mask,
                        parsed.key_but_mask,
                    ));
                }
            }
        }
    }

    pub fn sync_escape_stop(
        &mut self,
        conn: &RustConnection,
        root: Window,
        mapper: &X11InputMapper,
        armed: bool,
    ) {
        if armed == self.escape_grabbed.is_some() {
            return;
        }
        if armed {
            if let Some(keycode) = mapper.keycode_for_keysym(0xff1b) {
                for extra in lock_permutations() {
                    let _ = conn.grab_key(
                        false,
                        root,
                        extra,
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    );
                }
                let _ = conn.flush();
                self.escape_grabbed = Some(keycode);
            }
        } else if let Some(keycode) = self.escape_grabbed.take() {
            for extra in lock_permutations() {
                let _ = conn.ungrab_key(keycode, root, extra);
            }
            let _ = conn.flush();
        }
    }

    pub fn sync_approval_hotkey(
        &mut self,
        conn: &RustConnection,
        root: Window,
        mapper: &X11InputMapper,
        approval_open: bool,
    ) {
        if approval_open == self.approval_grabbed.is_some() {
            return;
        }
        let base_mods = ModMask::CONTROL | ModMask::SHIFT;
        if approval_open {
            if let Some(keycode) = mapper.keycode_for_keysym(0xff0d) {
                for extra in lock_permutations() {
                    let _ = conn.grab_key(
                        false,
                        root,
                        base_mods | extra,
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    );
                }
                let _ = conn.flush();
                self.approval_grabbed = Some(keycode);
            }
        } else if let Some(keycode) = self.approval_grabbed.take() {
            for extra in lock_permutations() {
                let _ = conn.ungrab_key(keycode, root, base_mods | extra);
            }
            let _ = conn.flush();
        }
    }

    pub fn ungrab_all(&mut self, conn: &RustConnection, root: Window) {
        self.ungrab_hotkey(conn, root);
        if let Some(keycode) = self.escape_grabbed.take() {
            for extra in lock_permutations() {
                let _ = conn.ungrab_key(keycode, root, extra);
            }
        }
        if let Some(keycode) = self.approval_grabbed.take() {
            let base_mods = ModMask::CONTROL | ModMask::SHIFT;
            for extra in lock_permutations() {
                let _ = conn.ungrab_key(keycode, root, base_mods | extra);
            }
        }
        let _ = conn.flush();
    }

    fn ungrab_hotkey(&mut self, conn: &RustConnection, root: Window) {
        if let Some((_, _, keycode, mod_mask, _)) = self.bound_accel.take() {
            for extra in lock_permutations() {
                let _ = conn.ungrab_key(keycode, root, mod_mask | extra);
            }
            let _ = conn.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_accelerators() {
        let parsed = parse_x11_accelerator("CommandOrControl+Shift+Space").expect("valid accel");
        assert!(parsed.mod_mask.contains(ModMask::CONTROL | ModMask::SHIFT));
        assert_eq!(parsed.keysym, 0x0020);

        let alt_o = parse_x11_accelerator("Alt+O").expect("alt+o");
        assert!(alt_o.mod_mask.contains(ModMask::M1));
        assert_eq!(alt_o.keysym, u32::from(b'o'));

        assert!(parse_x11_accelerator("Control+UnknownKey").is_none());
    }
}
