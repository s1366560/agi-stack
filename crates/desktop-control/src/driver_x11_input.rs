//! Native Linux X11 `XTest` + `XKB` input injection engine and cross-platform
//! X11 keysym mapping helpers.

use agistack_runtime::DesktopMouseButton;

pub const KEYSYM_SHIFT_L: u32 = 0xffe1;
pub const KEYSYM_SHIFT_R: u32 = 0xffe2;
pub const KEYSYM_CONTROL_L: u32 = 0xffe3;
pub const KEYSYM_CONTROL_R: u32 = 0xffe4;
pub const KEYSYM_ALT_L: u32 = 0xffe9;
pub const KEYSYM_ALT_R: u32 = 0xffea;
pub const KEYSYM_SUPER_L: u32 = 0xffeb;
pub const KEYSYM_SUPER_R: u32 = 0xffec;
pub const KEYSYM_RETURN: u32 = 0xff0d;
pub const KEYSYM_TAB: u32 = 0xff09;
pub const KEYSYM_BACKSPACE: u32 = 0xff08;
pub const KEYSYM_ESCAPE: u32 = 0xff1b;

pub fn x11_button_code(button: DesktopMouseButton) -> u8 {
    match button {
        DesktopMouseButton::Left => 1,
        DesktopMouseButton::Middle => 2,
        DesktopMouseButton::Right => 3,
    }
}

/// Converts a single character to its canonical X11 keysym.
pub fn x11_keysym_for_char(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => KEYSYM_RETURN,
        '\t' => KEYSYM_TAB,
        '\u{8}' => KEYSYM_BACKSPACE,
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x0100_0000 | (ch as u32),
    }
}

/// Validates and maps a logical key token (e.g. `"Control"`, `"Return"`, `"a"`,
/// `"F12"`) into its X11 keysym.
pub fn x11_keysym_for_key_token(token: &str) -> Result<u32, String> {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return Err(format!("invalid key token '{token}'"));
    }
    if trimmed.chars().count() == 1 {
        let ch = trimmed.chars().next().unwrap_or(' ');
        if ch.is_control() {
            return Err(format!("invalid key token '{token}'"));
        }
        return Ok(x11_keysym_for_char(ch));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("invalid key token '{token}'"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let sym = match lower.as_str() {
        "control" | "ctrl" | "control_l" => KEYSYM_CONTROL_L,
        "control_r" => KEYSYM_CONTROL_R,
        "shift" | "shift_l" => KEYSYM_SHIFT_L,
        "shift_r" => KEYSYM_SHIFT_R,
        "alt" | "option" | "alt_l" => KEYSYM_ALT_L,
        "alt_r" => KEYSYM_ALT_R,
        "meta" | "super" | "command" | "cmd" | "win" | "super_l" => KEYSYM_SUPER_L,
        "super_r" => KEYSYM_SUPER_R,
        "enter" | "return" => KEYSYM_RETURN,
        "esc" | "escape" => KEYSYM_ESCAPE,
        "space" => 0x20,
        "tab" => KEYSYM_TAB,
        "backspace" => KEYSYM_BACKSPACE,
        "delete" | "del" => 0xffff,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" | "page_up" => 0xff55,
        "pagedown" | "page_down" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if s.starts_with('f') => {
            let n = s[1..]
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=24).contains(n))
                .ok_or_else(|| format!("unknown key token '{token}'"))?;
            0xffbd + n
        }
        _ => return Err(format!("unknown key token '{token}'")),
    };
    Ok(sym)
}

/// Operations needed to execute a leak-proof modifier-held click sequence.
#[cfg(any(target_os = "linux", test))]
pub(crate) trait ModifiedClickOps {
    fn resolve_stroke(&self, token: &str) -> Result<(Option<u8>, u8), String>;
    fn key_down(&self, code: u8) -> Result<(), String>;
    fn key_up(&self, code: u8) -> Result<(), String>;
    fn button_down(&self, btn: u8) -> Result<(), String>;
    fn button_up(&self, btn: u8) -> Result<(), String>;
}

/// Pre-resolves all modifier keycodes before pressing any key, and guarantees
/// reverse `key_up` (plus button release if a click fails mid-press) on any
/// partial error.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn execute_modified_click_ops(
    ops: &impl ModifiedClickOps,
    modifiers: &[String],
    btn: u8,
    repeat: u8,
) -> Result<(), String> {
    // Phase 1: pre-resolve every modifier before injecting any key_down.
    let mut mod_codes = Vec::with_capacity(modifiers.len() * 2);
    for m in modifiers {
        let (shift, code) = ops.resolve_stroke(m)?;
        for kc in shift.into_iter().chain([code]) {
            if !mod_codes.contains(&kc) {
                mod_codes.push(kc);
            }
        }
    }

    // Phase 2: press modifiers, breaking immediately on error for cleanup.
    let mut pressed_codes = Vec::with_capacity(mod_codes.len());
    let mut op_res = Ok(());
    for kc in mod_codes {
        if let Err(err) = ops.key_down(kc) {
            op_res = Err(err);
            break;
        }
        pressed_codes.push(kc);
    }

    // Phase 3: perform clicks while held; attempt button_up cleanup on mid-click error.
    if op_res.is_ok() {
        for _ in 0..repeat {
            if let Err(err) = ops.button_down(btn) {
                op_res = Err(err);
                break;
            }
            if let Err(err) = ops.button_up(btn) {
                let _ = ops.button_up(btn);
                op_res = Err(err);
                break;
            }
        }
    }

    // Phase 4: unconditionally unwind all pressed modifiers in reverse order.
    for kc in pressed_codes.into_iter().rev() {
        let _ = ops.key_up(kc);
    }
    op_res
}

#[cfg(target_os = "linux")]
pub use linux_input::X11InputEngine;

#[cfg(target_os = "linux")]
mod linux_input {
    use std::time::Duration;

    use x11rb::connection::Connection as _;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{self, ConnectionExt as _, KeyButMask, Window};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::GrabServer;

    use super::*;
    use crate::driver::CursorPoint;

    const REPEAT_KEY_GAP: Duration = Duration::from_millis(12);

    /// Native `x11rb` `XTest` + `XKB` input injection engine.
    pub struct X11InputEngine {
        conn: RustConnection,
        root: Window,
        xkb: bool,
    }

    impl X11InputEngine {
        pub fn connect() -> Result<Self, String> {
            let (conn, screen) = RustConnection::connect(None)
                .map_err(|e| format!("X11 XTest connect failed: {e}"))?;
            let root = conn.setup().roots[screen].root;
            let ver = conn
                .xtest_get_version(2, 2)
                .map_err(|e| format!("xtest_get_version send failed: {e}"))?
                .reply()
                .map_err(|e| format!("xtest_get_version reply failed: {e}"))?;
            if ver.major_version < 2 {
                return Err("XTEST 2.x extension unavailable".into());
            }
            let xkb = conn
                .xkb_use_extension(1, 0)
                .is_ok_and(|c| c.reply().is_ok_and(|r| r.supported));
            Ok(Self { conn, root, xkb })
        }

        pub fn query_pointer(&self) -> Result<CursorPoint, String> {
            let reply = self
                .conn
                .query_pointer(self.root)
                .map_err(|e| format!("query_pointer send failed: {e}"))?
                .reply()
                .map_err(|e| format!("query_pointer reply failed: {e}"))?;
            Ok(CursorPoint {
                x: f64::from(reply.root_x),
                y: f64::from(reply.root_y),
            })
        }

        fn fake_input(&self, event_type: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
            self.conn
                .xtest_fake_input(event_type, detail, 0, self.root, x, y, 0)
                .map_err(|e| format!("xtest_fake_input send failed: {e}"))?
                .check()
                .map_err(|e| format!("xtest_fake_input rejected: {e}"))?;
            let _ = self.conn.flush();
            Ok(())
        }

        pub fn mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
            let rx = (x.round() as i64).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let ry = (y.round() as i64).clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            self.fake_input(xproto::MOTION_NOTIFY_EVENT, 0, rx, ry)
        }

        pub fn mouse_button_down(&self, btn_code: u8) -> Result<(), String> {
            self.fake_input(xproto::BUTTON_PRESS_EVENT, btn_code, 0, 0)
        }

        pub fn mouse_button_up(&self, btn_code: u8) -> Result<(), String> {
            self.fake_input(xproto::BUTTON_RELEASE_EVENT, btn_code, 0, 0)
        }

        pub fn mouse_wheel(&self, btn_code: u8, steps: u32) -> Result<(), String> {
            for _ in 0..steps.clamp(1, 20) {
                self.mouse_button_down(btn_code)?;
                self.mouse_button_up(btn_code)?;
            }
            Ok(())
        }

        pub fn key_down_code(&self, code: u8) -> Result<(), String> {
            self.fake_input(xproto::KEY_PRESS_EVENT, code, 0, 0)
        }

        pub fn key_up_code(&self, code: u8) -> Result<(), String> {
            self.fake_input(xproto::KEY_RELEASE_EVENT, code, 0, 0)
        }

        fn read_keymap(&self) -> Result<(u8, u8, Vec<u32>), String> {
            let min = self.conn.setup().min_keycode;
            let count = self.conn.setup().max_keycode - min + 1;
            let reply = self
                .conn
                .get_keyboard_mapping(min, count)
                .map_err(|e| format!("get_keyboard_mapping send failed: {e}"))?
                .reply()
                .map_err(|e| format!("get_keyboard_mapping reply failed: {e}"))?;
            Ok((min, reply.keysyms_per_keycode, reply.keysyms))
        }

        fn lookup_keysym_in_map(
            min: u8,
            per_code: u8,
            keysyms: &[u32],
            target: u32,
        ) -> Option<(u8, bool)> {
            let stride = usize::from(per_code);
            if stride == 0 {
                return None;
            }
            for (idx, row) in keysyms.chunks_exact(stride).enumerate() {
                if row[0] == target {
                    return Some((min + idx as u8, false));
                }
                if row.get(1) == Some(&target) {
                    return Some((min + idx as u8, true));
                }
            }
            None
        }

        pub fn resolve_token_stroke(&self, token: &str) -> Result<(Option<u8>, u8), String> {
            let sym = x11_keysym_for_key_token(token)?;
            let (min, per_code, keysyms) = self.read_keymap()?;
            let Some((code, needs_shift)) =
                Self::lookup_keysym_in_map(min, per_code, &keysyms, sym)
            else {
                return Err(format!(
                    "X11 keymap has no keycode for '{token}' (0x{sym:x})"
                ));
            };
            let shift_code = if needs_shift {
                Self::lookup_keysym_in_map(min, per_code, &keysyms, KEYSYM_SHIFT_L).map(|(c, _)| c)
            } else {
                None
            };
            Ok((shift_code, code))
        }

        pub fn press_chord(&self, tokens: &[String]) -> Result<(), String> {
            let mut strokes = Vec::with_capacity(tokens.len());
            for tok in tokens {
                strokes.push(self.resolve_token_stroke(tok)?);
            }
            let mut pressed: Vec<u8> = Vec::with_capacity(strokes.len() * 2);
            let mut err_out = None;
            for (shift, code) in strokes {
                for keycode in shift.into_iter().chain([code]) {
                    if pressed.contains(&keycode) {
                        continue;
                    }
                    if let Err(err) = self.key_down_code(keycode) {
                        err_out = Some(err);
                        break;
                    }
                    pressed.push(keycode);
                }
                if err_out.is_some() {
                    break;
                }
            }
            for keycode in pressed.into_iter().rev() {
                let _ = self.key_up_code(keycode);
            }
            match err_out {
                Some(err) => Err(err),
                None => Ok(()),
            }
        }

        pub fn click_with_modifiers(
            &self,
            btn: u8,
            repeat: u8,
            modifiers: &[String],
        ) -> Result<(), String> {
            execute_modified_click_ops(self, modifiers, btn, repeat)
        }

        pub fn type_text(&self, text: &str) -> Result<(), String> {
            if text.is_empty() {
                return Ok(());
            }
            let (min, per_code, keysyms) = self.read_keymap()?;
            let stride = usize::from(per_code);
            let shift_code =
                Self::lookup_keysym_in_map(min, per_code, &keysyms, KEYSYM_SHIFT_L).map(|(c, _)| c);
            let caps_lock = self.is_caps_lock_active();

            let vacant_codes: Vec<u8> = if stride > 0 {
                keysyms
                    .chunks_exact(stride)
                    .enumerate()
                    .rev()
                    .filter(|(_, row)| row.iter().all(|&v| v == 0))
                    .map(|(idx, _)| min + idx as u8)
                    .collect()
            } else {
                Vec::new()
            };
            let mut temp = TemporaryKeyBinder {
                conn: &self.conn,
                available: vacant_codes,
                active: Vec::new(),
                width: per_code,
            };

            let mut prev_code = None;
            for ch in text.chars() {
                let sym = x11_keysym_for_char(ch);
                let (code, needs_shift) = if let Some((c, shifted)) =
                    Self::lookup_keysym_in_map(min, per_code, &keysyms, sym)
                {
                    (c, shifted ^ (ch.is_alphabetic() && caps_lock))
                } else {
                    let bound = temp.bind(sym)?;
                    (bound, false)
                };
                if prev_code == Some(code) {
                    std::thread::sleep(REPEAT_KEY_GAP);
                }
                prev_code = Some(code);

                let shift_to_hold = if needs_shift { shift_code } else { None };
                if let Some(s) = shift_to_hold {
                    self.key_down_code(s)?;
                }
                let tap_res = self
                    .key_down_code(code)
                    .and_then(|()| self.key_up_code(code));
                if let Some(s) = shift_to_hold {
                    let _ = self.key_up_code(s);
                }
                tap_res?;
            }
            temp.finish()?;
            Ok(())
        }

        fn is_caps_lock_active(&self) -> bool {
            if self.xkb {
                if let Ok(Ok(state)) = self
                    .conn
                    .xkb_get_state(xkb::ID::USE_CORE_KBD.into())
                    .map(|c| c.reply())
                {
                    return state.mods.contains(xproto::ModMask::LOCK);
                }
            }
            self.conn
                .query_pointer(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.mask.contains(KeyButMask::LOCK))
        }

        pub fn release_all_held(&self, buttons: &[u8], keycodes: &[u8]) {
            for &btn in buttons.iter().rev() {
                let _ = self.mouse_button_up(btn);
            }
            let mut released_keys: Vec<u8> = Vec::new();
            for &code in keycodes.iter().rev() {
                if !released_keys.contains(&code) {
                    let _ = self.key_up_code(code);
                    released_keys.push(code);
                }
            }
            if let Ok((min, per_code, keysyms)) = self.read_keymap() {
                for sym in [
                    KEYSYM_SHIFT_L,
                    KEYSYM_SHIFT_R,
                    KEYSYM_CONTROL_L,
                    KEYSYM_CONTROL_R,
                    KEYSYM_ALT_L,
                    KEYSYM_ALT_R,
                    KEYSYM_SUPER_L,
                    KEYSYM_SUPER_R,
                ] {
                    if let Some((code, _)) =
                        Self::lookup_keysym_in_map(min, per_code, &keysyms, sym)
                    {
                        if !released_keys.contains(&code) {
                            let _ = self.key_up_code(code);
                            released_keys.push(code);
                        }
                    }
                }
            }
        }
    }

    impl ModifiedClickOps for X11InputEngine {
        fn resolve_stroke(&self, token: &str) -> Result<(Option<u8>, u8), String> {
            self.resolve_token_stroke(token)
        }

        fn key_down(&self, code: u8) -> Result<(), String> {
            self.key_down_code(code)
        }

        fn key_up(&self, code: u8) -> Result<(), String> {
            self.key_up_code(code)
        }

        fn button_down(&self, btn: u8) -> Result<(), String> {
            self.mouse_button_down(btn)
        }

        fn button_up(&self, btn: u8) -> Result<(), String> {
            self.mouse_button_up(btn)
        }
    }

    struct TemporaryKeyBinder<'a> {
        conn: &'a RustConnection,
        available: Vec<u8>,
        active: Vec<(u8, Vec<u32>)>,
        width: u8,
    }

    impl TemporaryKeyBinder<'_> {
        fn bind(&mut self, sym: u32) -> Result<u8, String> {
            if let Some((code, _)) = self
                .active
                .iter()
                .find(|(_, row)| row.first() == Some(&sym))
            {
                return Ok(*code);
            }
            if self.active.len() >= self.available.len() {
                self.finish()?;
            }
            let Some(&code) = self.available.get(self.active.len()) else {
                return Err("no vacant X11 keycodes available for Unicode character".into());
            };
            let _grab =
                GrabServer::grab(self.conn).map_err(|e| format!("GrabServer failed: {e}"))?;
            let mut row = self
                .conn
                .get_keyboard_mapping(code, 1)
                .map_err(|e| format!("get_keyboard_mapping failed: {e}"))?
                .reply()
                .map_err(|e| format!("get_keyboard_mapping reply failed: {e}"))?;
            if row.keysyms_per_keycode != self.width || row.keysyms.iter().any(|&v| v != 0) {
                return Err("X11 keyboard mapping changed during temporary bind".into());
            }
            row.keysyms[0] = sym;
            self.conn
                .change_keyboard_mapping(1, code, self.width, &row.keysyms)
                .map_err(|e| format!("change_keyboard_mapping failed: {e}"))?
                .check()
                .map_err(|e| format!("change_keyboard_mapping rejected: {e}"))?;
            let installed = self
                .conn
                .get_keyboard_mapping(code, 1)
                .map_err(|e| format!("verify keyboard mapping failed: {e}"))?
                .reply()
                .map_err(|e| format!("verify keyboard mapping reply failed: {e}"))?;
            self.active.push((code, installed.keysyms));
            let _ = self.conn.flush();
            Ok(code)
        }

        fn finish(&mut self) -> Result<(), String> {
            if self.active.is_empty() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
            self.restore()
        }

        fn restore(&mut self) -> Result<(), String> {
            if self.active.is_empty() {
                return Ok(());
            }
            let _grab = GrabServer::grab(self.conn)
                .map_err(|e| format!("GrabServer restore failed: {e}"))?;
            let blank = vec![0u32; usize::from(self.width)];
            for (code, _) in self.active.drain(..) {
                let _ = self
                    .conn
                    .change_keyboard_mapping(1, code, self.width, &blank)
                    .map(|c| c.check());
            }
            let _ = self.conn.flush();
            Ok(())
        }
    }

    impl Drop for TemporaryKeyBinder<'_> {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }
}
