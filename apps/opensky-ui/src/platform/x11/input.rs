//! X11 keyboard, pointer, and wheel event translation into platform-neutral
//! [`SurfaceEvent`] values (including double-Escape detection and Approval
//! Card physical hotkey recognition).

use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ButtonPressEvent, ConnectionExt as _, KeyButMask, KeyPressEvent};
use x11rb::rust_connection::RustConnection;

use crate::platform::SurfaceEvent;

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(450);

/// Window IDs tracked by the X11 input dispatcher.
#[derive(Debug, Clone, Copy)]
pub struct X11InputTargets {
    pub root: u32,
    pub pill: u32,
    pub panel: u32,
    pub approval: u32,
}

/// Stateful X11 input translator (tracks double-Escape timing and keycode map).
pub struct X11InputMapper {
    min_keycode: u8,
    keysyms_per_keycode: usize,
    keysyms: Vec<u32>,
    last_escape: Option<Instant>,
}

impl X11InputMapper {
    pub fn from_connection(conn: &RustConnection) -> Self {
        let min_keycode = conn.setup().min_keycode;
        let max_keycode = conn.setup().max_keycode;
        let count = max_keycode.saturating_sub(min_keycode).saturating_add(1);
        let (keysyms_per_keycode, keysyms) = conn
            .get_keyboard_mapping(min_keycode, count)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (usize::from(r.keysyms_per_keycode), r.keysyms))
            .unwrap_or((0, Vec::new()));

        Self {
            min_keycode,
            keysyms_per_keycode,
            keysyms,
            last_escape: None,
        }
    }

    #[cfg(test)]
    pub fn from_test_empty() -> Self {
        Self {
            min_keycode: 8,
            keysyms_per_keycode: 0,
            keysyms: Vec::new(),
            last_escape: None,
        }
    }

    pub fn keycode_for_keysym(&self, target: u32) -> Option<u8> {
        if self.keysyms_per_keycode == 0 {
            return None;
        }
        for (idx, chunk) in self.keysyms.chunks(self.keysyms_per_keycode).enumerate() {
            if chunk.contains(&target) {
                return u8::try_from(usize::from(self.min_keycode) + idx).ok();
            }
        }
        None
    }

    fn keysym_for_event(&self, detail: u8, state: KeyButMask) -> Option<u32> {
        if self.keysyms_per_keycode == 0 || detail < self.min_keycode {
            return None;
        }
        let offset = usize::from(detail - self.min_keycode) * self.keysyms_per_keycode;
        let shift = state.contains(KeyButMask::SHIFT);
        let col = if shift && self.keysyms_per_keycode > 1 {
            let shifted = self.keysyms.get(offset + 1).copied().unwrap_or(0);
            if shifted != 0 {
                1
            } else {
                0
            }
        } else {
            0
        };
        self.keysyms.get(offset + col).copied().filter(|&k| k != 0)
    }

    pub fn map_button_press(
        &self,
        ev: &ButtonPressEvent,
        targets: X11InputTargets,
    ) -> Option<SurfaceEvent> {
        let x = f32::from(ev.event_x);
        let y = f32::from(ev.event_y);
        match ev.detail {
            1 => {
                if ev.event == targets.pill {
                    Some(SurfaceEvent::PillClick { x, y })
                } else if ev.event == targets.panel {
                    Some(SurfaceEvent::PanelClick { x, y })
                } else if ev.event == targets.approval {
                    Some(SurfaceEvent::ApprovalClick { x, y })
                } else {
                    None
                }
            }
            4 if ev.event == targets.approval => {
                Some(SurfaceEvent::ApprovalScroll { delta_y: -48.0 })
            }
            5 if ev.event == targets.approval => {
                Some(SurfaceEvent::ApprovalScroll { delta_y: 48.0 })
            }
            _ => None,
        }
    }

    pub fn map_key_press(
        &mut self,
        ev: &KeyPressEvent,
        targets: X11InputTargets,
        bound_hotkey: Option<(&str, u8, KeyButMask)>,
        approval_open: bool,
    ) -> Option<SurfaceEvent> {
        // Strip NumLock (MOD2) and CapsLock (LOCK) when matching modifiers.
        let clean_mods = ev.state
            & (KeyButMask::CONTROL | KeyButMask::SHIFT | KeyButMask::MOD1 | KeyButMask::MOD4);

        if let Some((hotkey_id, keycode, expected_mods)) = bound_hotkey {
            if ev.detail == keycode && clean_mods == expected_mods {
                return Some(SurfaceEvent::HotkeyTriggered(hotkey_id.to_owned()));
            }
        }

        let keysym = self.keysym_for_event(ev.detail, ev.state)?;

        // Only Escape delivered to the card itself may deny. Root grabs are for stop.
        if keysym == 0xff1b {
            if approval_open && ev.event == targets.approval {
                return Some(SurfaceEvent::ApprovalHotkeyDeny);
            }
            let now = Instant::now();
            let double_escape = self
                .last_escape
                .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESCAPE_WINDOW);
            self.last_escape = Some(now);
            return Some(SurfaceEvent::EscapePressed { double_escape });
        }

        // Ctrl+Shift+Return -> physical Approval Card confirm hotkey.
        if approval_open
            && matches!(keysym, 0xff0d | 0xff8d)
            && clean_mods.contains(KeyButMask::CONTROL | KeyButMask::SHIFT)
        {
            return Some(SurfaceEvent::ApprovalHotkeyApprove);
        }

        // Quick Panel text input when panel window has keyboard focus.
        if ev.event == targets.panel {
            return match keysym {
                0xff08 => Some(SurfaceEvent::ImeBackspace),
                0xffff => Some(SurfaceEvent::ImeDeleteForward),
                0xff51 => Some(SurfaceEvent::ImeCursorLeft),
                0xff53 => Some(SurfaceEvent::ImeCursorRight),
                0xff50 => Some(SurfaceEvent::ImeCursorHome),
                0xff57 => Some(SurfaceEvent::ImeCursorEnd),
                0xff52 => Some(SurfaceEvent::ImeHistoryPrev),
                0xff54 => Some(SurfaceEvent::ImeHistoryNext),
                0xff0d | 0xff8d => Some(SurfaceEvent::ImeSubmit {
                    reset_session: clean_mods.contains(KeyButMask::SHIFT),
                }),
                sym => keysym_to_char(sym).map(|ch| SurfaceEvent::ImeCommit(ch.to_string())),
            };
        }

        let _ = targets.root;
        None
    }
}

/// Converts Latin-1 and Unicode X11 keysyms (`0x0020..=0x00ff` and
/// `0x0100_0000..=0x0110_ffff`) to printable Rust `char`s.
pub fn keysym_to_char(keysym: u32) -> Option<char> {
    if (0x0020..=0x007e).contains(&keysym) || (0x00a0..=0x00ff).contains(&keysym) {
        char::from_u32(keysym)
    } else if (0x0100_0100..=0x0110_ffff).contains(&keysym) {
        char::from_u32(keysym - 0x0100_0000).filter(|c| !c.is_control())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_mapper() -> X11InputMapper {
        // keycode 9 => Escape (0xff1b), keycode 10 => Return (0xff0d)
        X11InputMapper {
            min_keycode: 9,
            keysyms_per_keycode: 1,
            keysyms: vec![0xff1b, 0xff0d],
            last_escape: None,
        }
    }

    fn key_event(window: u32, detail: u8, state: KeyButMask) -> KeyPressEvent {
        KeyPressEvent {
            response_type: 2,
            detail,
            sequence: 1,
            time: 0,
            root: 1,
            event: window,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state,
            same_screen: true,
        }
    }

    #[test]
    fn keysym_to_char_maps_ascii_and_unicode() {
        assert_eq!(keysym_to_char(0x0061), Some('a'));
        assert_eq!(keysym_to_char(0x0020), Some(' '));
        assert_eq!(keysym_to_char(0x0100_4e2d), Some('中'));
        assert_eq!(keysym_to_char(0xff1b), None);
    }

    #[test]
    fn x11_only_focused_card_escape_denies_and_global_escape_still_stops() {
        let mut mapper = test_mapper();
        let targets = X11InputTargets {
            root: 1,
            pill: 2,
            panel: 3,
            approval: 4,
        };

        let esc_on_root = key_event(targets.root, 9, KeyButMask::default());
        assert_eq!(
            mapper.map_key_press(&esc_on_root, targets, None, true),
            Some(SurfaceEvent::EscapePressed {
                double_escape: false
            })
        );
        let esc_on_card = key_event(targets.approval, 9, KeyButMask::default());
        assert_eq!(
            mapper.map_key_press(&esc_on_card, targets, None, true),
            Some(SurfaceEvent::ApprovalHotkeyDeny)
        );

        let approve_on_root = key_event(targets.root, 10, KeyButMask::CONTROL | KeyButMask::SHIFT);
        assert_eq!(
            mapper.map_key_press(&approve_on_root, targets, None, true),
            Some(SurfaceEvent::ApprovalHotkeyApprove)
        );

        let plain_return = key_event(targets.root, 10, KeyButMask::default());
        assert_eq!(
            mapper.map_key_press(&plain_return, targets, None, true),
            None
        );
        assert!(matches!(
            mapper.map_key_press(&esc_on_root, targets, None, false),
            Some(SurfaceEvent::EscapePressed { .. })
        ));
    }
}
