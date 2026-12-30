//! Wayland pointer, keyboard, and `zwp_text_input_manager_v3` inline IME
//! dispatch.

use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_keyboard::{self, KeyState, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_client::protocol::wl_seat::{Capability, WlSeat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    self, ContentHint, ContentPurpose, ZwpTextInputV3,
};

use crate::platform::SurfaceEvent;

use super::WaylandState;

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(450);
const BTN_LEFT: u32 = 0x110;

/// Surface object IDs owned by the active Wayland backend for input routing.
#[derive(Default)]
pub struct WaylandSurfaceIds {
    pub pill: Option<ObjectId>,
    pub panel: Option<ObjectId>,
    pub approval: Option<ObjectId>,
}

/// Wayland seat, pointer, keyboard, and `zwp_text_input_v3` inline IME state.
pub struct WaylandInputState {
    pub pointer: Option<WlPointer>,
    pub keyboard: Option<WlKeyboard>,
    pub text_input: Option<ZwpTextInputV3>,
    pub pointer_surface: Option<ObjectId>,
    pub pointer_pos: (f32, f32),
    pub surface_scale: f32,
    pub keyboard_surface: Option<ObjectId>,
    pub text_focus: Option<ObjectId>,
    pub panel_editing: bool,
    pub ime_active: bool,
    /// True strictly while `zwp_text_input_v3` has a non-empty preedit string.
    /// Latin typing via `wl_keyboard::Key` remains enabled while `ime_active`
    /// is true and `preedit_active` is false.
    pub preedit_active: bool,
    pub ctrl_down: bool,
    pub shift_down: bool,
    pub pending_preedit: Option<String>,
    pub pending_commit: Option<String>,
    pub last_escape: Option<Instant>,
    pub surfaces: WaylandSurfaceIds,
    pub approval_open: bool,
}

impl Default for WaylandInputState {
    fn default() -> Self {
        Self {
            pointer: None,
            keyboard: None,
            text_input: None,
            pointer_surface: None,
            pointer_pos: (0.0, 0.0),
            surface_scale: 1.0,
            keyboard_surface: None,
            text_focus: None,
            panel_editing: false,
            ime_active: false,
            preedit_active: false,
            ctrl_down: false,
            shift_down: false,
            pending_preedit: None,
            pending_commit: None,
            last_escape: None,
            surfaces: WaylandSurfaceIds::default(),
            approval_open: false,
        }
    }
}

impl WaylandInputState {
    pub fn set_panel_editing(&mut self, active: bool) {
        self.panel_editing = active;
        self.sync_text_input();
    }

    pub fn sync_text_input(&mut self) {
        let should_activate = self.panel_editing
            && self.surfaces.panel.is_some()
            && self.text_focus == self.surfaces.panel;
        if should_activate == self.ime_active {
            return;
        }
        self.ime_active = should_activate;
        self.preedit_active = false;
        self.pending_preedit = None;
        self.pending_commit = None;

        if let Some(ti) = &self.text_input {
            if should_activate {
                ti.enable();
                // Do not expose quick-command text as surrounding text to IME.
                ti.set_content_type(ContentHint::SensitiveData, ContentPurpose::Normal);
                ti.commit();
            } else if self.text_focus.is_some() {
                ti.disable();
                ti.commit();
            }
        }
    }

    pub fn on_seat_capabilities(
        &mut self,
        seat: &WlSeat,
        caps: Capability,
        qh: &QueueHandle<WaylandState>,
    ) {
        if caps.contains(Capability::Pointer) && self.pointer.is_none() {
            self.pointer = Some(seat.get_pointer(qh, ()));
        }
        if caps.contains(Capability::Keyboard) && self.keyboard.is_none() {
            self.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }

    /// Processes a pending `zwp_text_input_v3.done` batch and updates `preedit_active`.
    pub fn flush_text_input_done(&mut self, emit: &mut impl FnMut(SurfaceEvent)) {
        let had_commit = if let Some(commit) = self.pending_commit.take() {
            if !commit.is_empty() {
                emit(SurfaceEvent::ImeCommit(commit));
                true
            } else {
                false
            }
        } else {
            false
        };

        if let Some(preedit) = self.pending_preedit.take() {
            if preedit.is_empty() {
                self.preedit_active = false;
                emit(SurfaceEvent::ImeCancelPreedit);
            } else {
                self.preedit_active = true;
                emit(SurfaceEvent::ImePreedit(preedit));
            }
        } else if self.preedit_active {
            // Under zwp_text_input_v3 double-buffered semantics, omitting
            // preedit_string before `done` resets active preedit to empty.
            self.preedit_active = false;
            if !had_commit {
                emit(SurfaceEvent::ImeCancelPreedit);
            }
        }
    }

    pub fn handle_key(&mut self, linux_evdev_key: u32, emit: &mut impl FnMut(SurfaceEvent)) {
        let card_focused = self.approval_open
            && self.keyboard_surface.is_some()
            && self.keyboard_surface == self.surfaces.approval;
        // Linux evdev keycodes (Wayland wl_keyboard sends raw evdev scancodes).
        match linux_evdev_key {
            1 => {
                // KEY_ESC
                if card_focused {
                    emit(SurfaceEvent::ApprovalHotkeyDeny);
                    return;
                }
                let now = Instant::now();
                let double_escape = self
                    .last_escape
                    .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESCAPE_WINDOW);
                self.last_escape = Some(now);
                emit(SurfaceEvent::EscapePressed { double_escape });
            }
            14 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeBackspace);
            }
            111 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeDeleteForward);
            }
            105 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeCursorLeft);
            }
            106 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeCursorRight);
            }
            102 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeCursorHome);
            }
            107 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeCursorEnd);
            }
            103 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeHistoryPrev);
            }
            108 if self.panel_editing && !self.preedit_active => {
                emit(SurfaceEvent::ImeHistoryNext);
            }
            28 | 96 => {
                if card_focused && self.ctrl_down && self.shift_down {
                    emit(SurfaceEvent::ApprovalHotkeyApprove);
                } else if self.panel_editing && !self.preedit_active {
                    emit(SurfaceEvent::ImeSubmit {
                        reset_session: self.shift_down,
                    });
                }
            }
            code if self.panel_editing && !self.preedit_active => {
                if let Some(ch) = evdev_us_ascii(code, self.shift_down) {
                    emit(SurfaceEvent::ImeCommit(ch.to_string()));
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                state.input.pointer_surface = Some(surface.id());
                state.input.pointer_pos = (surface_x as f32, surface_y as f32);
            }
            wl_pointer::Event::Leave { surface, .. } => {
                if state.input.pointer_surface.as_ref() == Some(&surface.id()) {
                    state.input.pointer_surface = None;
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.input.pointer_pos = (surface_x as f32, surface_y as f32);
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } if button == BTN_LEFT => {
                let scale = state.input.surface_scale.clamp(1.0, 4.0);
                let x = state.input.pointer_pos.0 * scale;
                let y = state.input.pointer_pos.1 * scale;
                if state.input.pointer_surface == state.input.surfaces.pill {
                    state.emit(SurfaceEvent::PillClick { x, y });
                } else if state.input.pointer_surface == state.input.surfaces.panel {
                    state.emit(SurfaceEvent::PanelClick { x, y });
                } else if state.input.pointer_surface == state.input.surfaces.approval {
                    state.emit(SurfaceEvent::ApprovalClick { x, y });
                }
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if state.input.pointer_surface.is_some()
                && state.input.pointer_surface == state.input.surfaces.approval =>
            {
                state.emit(SurfaceEvent::ApprovalScroll {
                    delta_y: (value as f32) * 3.0,
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                state.input.keyboard_surface = Some(surface.id());
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                if state.input.keyboard_surface.as_ref() == Some(&surface.id()) {
                    state.input.keyboard_surface = None;
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, .. } => {
                state.input.shift_down = (mods_depressed & 0x01) != 0;
                state.input.ctrl_down = (mods_depressed & 0x04) != 0;
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(KeyState::Pressed),
                ..
            } => {
                let mut emitted = Vec::new();
                state.input.handle_key(key, &mut |ev| emitted.push(ev));
                for ev in emitted {
                    state.emit(ev);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.input.text_focus = Some(surface.id());
                state.input.sync_text_input();
            }
            zwp_text_input_v3::Event::Leave { surface } => {
                if state.input.text_focus.as_ref() == Some(&surface.id()) {
                    if state.input.preedit_active {
                        state.emit(SurfaceEvent::ImeCancelPreedit);
                    }
                    state.input.preedit_active = false;
                    state.input.text_focus = None;
                    state.input.sync_text_input();
                }
            }
            zwp_text_input_v3::Event::PreeditString { text, .. } if state.input.ime_active => {
                state.input.pending_preedit = Some(text.unwrap_or_default());
            }
            zwp_text_input_v3::Event::CommitString { text } if state.input.ime_active => {
                state.input.pending_commit = text;
            }
            zwp_text_input_v3::Event::Done { .. } if state.input.ime_active => {
                let mut emitted = Vec::new();
                state
                    .input
                    .flush_text_input_done(&mut |ev| emitted.push(ev));
                for ev in emitted {
                    state.emit(ev);
                }
            }
            _ => {}
        }
    }
}

fn evdev_us_ascii(code: u32, shift: bool) -> Option<char> {
    let ch = match code {
        2..=11 => {
            let unshifted = b"1234567890"[(code - 2) as usize];
            let shifted = b"!@#$%^&*()"[(code - 2) as usize];
            (if shift { shifted } else { unshifted }) as char
        }
        12 => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        13 => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        16..=25 => {
            let base = b"qwertyuiop"[(code - 16) as usize] as char;
            if shift {
                base.to_ascii_uppercase()
            } else {
                base
            }
        }
        26 => {
            if shift {
                '{'
            } else {
                '['
            }
        }
        27 => {
            if shift {
                '}'
            } else {
                ']'
            }
        }
        30..=38 => {
            let base = b"asdfghjkl"[(code - 30) as usize] as char;
            if shift {
                base.to_ascii_uppercase()
            } else {
                base
            }
        }
        39 => {
            if shift {
                ':'
            } else {
                ';'
            }
        }
        40 => {
            if shift {
                '"'
            } else {
                '\''
            }
        }
        41 => {
            if shift {
                '~'
            } else {
                '`'
            }
        }
        43 => {
            if shift {
                '|'
            } else {
                '\\'
            }
        }
        44..=50 => {
            let base = b"zxcvbnm"[(code - 44) as usize] as char;
            if shift {
                base.to_ascii_uppercase()
            } else {
                base
            }
        }
        51 => {
            if shift {
                '<'
            } else {
                ','
            }
        }
        52 => {
            if shift {
                '>'
            } else {
                '.'
            }
        }
        53 => {
            if shift {
                '?'
            } else {
                '/'
            }
        }
        57 => ' ',
        _ => return None,
    };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_keyboard_allows_latin_typing_while_text_input_idle_and_suppresses_during_preedit() {
        let mut input = WaylandInputState {
            panel_editing: true,
            ime_active: true,
            ..Default::default()
        };

        // Text-input enabled, no active preedit -> Latin keystrokes MUST still commit.
        let mut events = Vec::new();
        input.handle_key(30, &mut |ev| events.push(ev)); // KEY_A
        assert_eq!(events, vec![SurfaceEvent::ImeCommit("a".into())]);

        // Active IME preedit begins -> raw wl_keyboard keys are suppressed.
        input.pending_preedit = Some("ni".into());
        events.clear();
        input.flush_text_input_done(&mut |ev| events.push(ev));
        assert!(input.preedit_active);
        assert_eq!(events, vec![SurfaceEvent::ImePreedit("ni".into())]);

        events.clear();
        input.handle_key(30, &mut |ev| events.push(ev));
        assert!(
            events.is_empty(),
            "wl_keyboard must stay suppressed while IME preedit is active"
        );

        // Commit clears preedit_active -> Latin keystrokes work again immediately.
        input.pending_commit = Some("你".into());
        events.clear();
        input.flush_text_input_done(&mut |ev| events.push(ev));
        assert!(!input.preedit_active);
        assert_eq!(events, vec![SurfaceEvent::ImeCommit("你".into())]);

        events.clear();
        input.handle_key(31, &mut |ev| events.push(ev)); // KEY_S
        assert_eq!(events, vec![SurfaceEvent::ImeCommit("s".into())]);
    }

    #[test]
    fn wayland_keyboard_maps_slash_commands_and_url_punctuation() {
        let mut input = WaylandInputState {
            panel_editing: true,
            ..Default::default()
        };
        let mut out = String::new();
        let press = |input: &mut WaylandInputState, code: u32, shift: bool, out: &mut String| {
            input.shift_down = shift;
            input.handle_key(code, &mut |ev| {
                if let SurfaceEvent::ImeCommit(s) = ev {
                    out.push_str(&s);
                }
            });
        };
        // Type: /a-b_c=1:2.3?k,v[0]
        for (code, shift) in [
            (53, false), // /
            (30, false), // a
            (12, false), // -
            (48, false), // b
            (12, true),  // _
            (46, false), // c
            (13, false), // =
            (2, false),  // 1
            (39, true),  // :
            (3, false),  // 2
            (52, false), // .
            (4, false),  // 3
            (53, true),  // ?
            (37, false), // k
            (51, false), // ,
            (47, false), // v
            (26, false), // [
            (11, false), // 0
            (27, false), // ]
        ] {
            press(&mut input, code, shift, &mut out);
        }
        assert_eq!(out, "/a-b_c=1:2.3?k,v[0]");
    }

    #[test]
    fn wayland_approval_physical_hotkeys_route_escape_and_ctrl_shift_enter() {
        let mut input = WaylandInputState {
            approval_open: true,
            ctrl_down: true,
            shift_down: true,
            ..Default::default()
        };

        let mut events = Vec::new();
        input.handle_key(28, &mut |ev| events.push(ev));
        input.handle_key(1, &mut |ev| events.push(ev));
        assert!(matches!(
            events.as_slice(),
            [SurfaceEvent::EscapePressed { .. }]
        ));
        events.clear();
        input.surfaces.approval = Some(ObjectId::null());
        input.keyboard_surface = input.surfaces.approval.clone();
        input.handle_key(28, &mut |ev| events.push(ev)); // KEY_ENTER
        input.handle_key(1, &mut |ev| events.push(ev)); // KEY_ESC
        assert_eq!(
            events,
            vec![
                SurfaceEvent::ApprovalHotkeyApprove,
                SurfaceEvent::ApprovalHotkeyDeny,
            ]
        );
    }

    #[test]
    fn wayland_bare_done_resets_active_preedit_and_re_enables_latin_typing() {
        let mut input = WaylandInputState {
            panel_editing: true,
            ime_active: true,
            ..Default::default()
        };

        // Start active IME preedit composition.
        input.pending_preedit = Some("nihao".into());
        let mut events = Vec::new();
        input.flush_text_input_done(&mut |ev| events.push(ev));
        assert!(input.preedit_active);
        assert_eq!(events, vec![SurfaceEvent::ImePreedit("nihao".into())]);

        // While preedit is active, wl_keyboard Latin/Backspace/Enter are suppressed.
        events.clear();
        input.handle_key(30, &mut |ev| events.push(ev)); // KEY_A
        input.handle_key(14, &mut |ev| events.push(ev)); // KEY_BACKSPACE
        input.handle_key(28, &mut |ev| events.push(ev)); // KEY_ENTER
        assert!(events.is_empty());

        // Bare `done` (no preedit_string, no commit_string) resets preedit per spec.
        events.clear();
        input.flush_text_input_done(&mut |ev| events.push(ev));
        assert!(!input.preedit_active);
        assert_eq!(events, vec![SurfaceEvent::ImeCancelPreedit]);

        // Subsequent bare `done` while idle does not emit spurious cancel events.
        events.clear();
        input.flush_text_input_done(&mut |ev| events.push(ev));
        assert!(!input.preedit_active);
        assert!(events.is_empty());

        // Latin typing, Backspace, and Enter immediately work again.
        events.clear();
        input.handle_key(30, &mut |ev| events.push(ev)); // KEY_A
        input.handle_key(14, &mut |ev| events.push(ev)); // KEY_BACKSPACE
        input.handle_key(28, &mut |ev| events.push(ev)); // KEY_ENTER
        assert_eq!(
            events,
            vec![
                SurfaceEvent::ImeCommit("a".into()),
                SurfaceEvent::ImeBackspace,
                SurfaceEvent::ImeSubmit {
                    reset_session: false
                },
            ]
        );
    }
}
