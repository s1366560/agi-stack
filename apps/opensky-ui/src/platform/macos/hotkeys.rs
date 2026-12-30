//! macOS Carbon `RegisterEventHotKey` global accelerator binding plus Escape
//! EmergencyStop and Approval physical hotkey support.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::platform::SurfaceEvent;

const CMD_KEY: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION_KEY: u32 = 1 << 11;
const CONTROL_KEY: u32 = 1 << 12;

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"OSKY");

const HOTKEY_ID_MAIN: u32 = 1;
const HOTKEY_ID_ESCAPE: u32 = 2;
const HOTKEY_ID_APPROVAL_CONFIRM: u32 = 3;
const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(450);

/// Matches Carbon `EventTypeSpec { OSType eventClass; UInt32 eventKind; }`.
type EventTypeSpec = [u32; 2];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventTargetRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;
type EventHandlerUPP = unsafe extern "C" fn(EventHandlerCallRef, EventRef, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        target: EventTargetRef,
        handler: EventHandlerUPP,
        num_types: usize,
        list: *const EventTypeSpec,
        user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> i32;
    fn RemoveEventHandler(handler: EventHandlerRef) -> i32;
    fn RegisterEventHotKey(
        hot_key_code: u32,
        hot_key_modifiers: u32,
        hot_key_id: EventHotKeyID,
        target: EventTargetRef,
        options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> i32;
    fn UnregisterEventHotKey(hot_key: EventHotKeyRef) -> i32;
    fn GetEventParameter(
        event: EventRef,
        name: u32,
        desired_type: u32,
        actual_type: *mut u32,
        buffer_size: usize,
        actual_size: *mut usize,
        data: *mut c_void,
    ) -> i32;
}

struct HotkeyCallbackState {
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    main_hotkey_id: Mutex<String>,
    last_escape: Mutex<Option<Instant>>,
}

unsafe extern "C" fn carbon_hotkey_handler(
    _next: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> i32 {
    if user_data.is_null() {
        return 0;
    }
    let state = &*user_data.cast::<HotkeyCallbackState>();
    let mut hkid = EventHotKeyID::default();
    let status = GetEventParameter(
        event,
        K_EVENT_PARAM_DIRECT_OBJECT,
        TYPE_EVENT_HOT_KEY_ID,
        null_mut(),
        std::mem::size_of::<EventHotKeyID>(),
        null_mut(),
        std::ptr::from_mut(&mut hkid).cast(),
    );
    if status != 0 || hkid.signature != HOTKEY_SIGNATURE {
        return 0;
    }

    let ev = match hkid.id {
        HOTKEY_ID_MAIN => {
            let id = state
                .main_hotkey_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            SurfaceEvent::HotkeyTriggered(id)
        }
        HOTKEY_ID_ESCAPE => {
            let now = Instant::now();
            let mut last = state.last_escape.lock().unwrap_or_else(|e| e.into_inner());
            let double_escape =
                last.is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESCAPE_WINDOW);
            *last = Some(now);
            SurfaceEvent::EscapePressed { double_escape }
        }
        HOTKEY_ID_APPROVAL_CONFIRM => SurfaceEvent::ApprovalHotkeyApprove,
        _ => return 0,
    };

    state
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(ev);
    if let Some(w) = state
        .waker
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        w.notify_one();
    }
    0
}

/// Manages macOS Carbon global hotkeys on the AppKit main thread.
pub struct MacHotkeyManager {
    handler_ref: EventHandlerRef,
    state_ptr: *mut HotkeyCallbackState,
    main_ref: EventHotKeyRef,
    main_bound: Option<(String, String)>,
    escape_ref: EventHotKeyRef,
    approval_ref: EventHotKeyRef,
}

impl MacHotkeyManager {
    pub fn install(
        events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
        waker: Arc<Mutex<Option<Arc<Notify>>>>,
    ) -> Self {
        let state_ptr = Box::into_raw(Box::new(HotkeyCallbackState {
            events,
            waker,
            main_hotkey_id: Mutex::new(String::new()),
            last_escape: Mutex::new(None),
        }));
        let spec: EventTypeSpec = [K_EVENT_CLASS_KEYBOARD, K_EVENT_HOT_KEY_PRESSED];
        let mut handler_ref: EventHandlerRef = null_mut();
        unsafe {
            let _ = InstallEventHandler(
                GetApplicationEventTarget(),
                carbon_hotkey_handler,
                1,
                &spec,
                state_ptr.cast(),
                &mut handler_ref,
            );
        }
        Self {
            handler_ref,
            state_ptr,
            main_ref: null_mut(),
            main_bound: None,
            escape_ref: null_mut(),
            approval_ref: null_mut(),
        }
    }

    pub fn sync_hotkey(&mut self, desired: Option<&(Option<String>, String)>) {
        let desired_pair =
            desired.map(|(id, accel)| (id.clone().unwrap_or_else(|| accel.clone()), accel.clone()));
        if self.main_bound == desired_pair {
            return;
        }
        if !self.main_ref.is_null() {
            unsafe {
                let _ = UnregisterEventHotKey(self.main_ref);
            }
            self.main_ref = null_mut();
        }
        self.main_bound = None;

        if let Some((hotkey_id, accel)) = desired_pair {
            if let Some((mods, keycode)) = parse_macos_accelerator(&accel) {
                unsafe {
                    *(*self.state_ptr)
                        .main_hotkey_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = hotkey_id.clone();
                    let mut out_ref: EventHotKeyRef = null_mut();
                    let rc = RegisterEventHotKey(
                        keycode,
                        mods,
                        EventHotKeyID {
                            signature: HOTKEY_SIGNATURE,
                            id: HOTKEY_ID_MAIN,
                        },
                        GetApplicationEventTarget(),
                        0,
                        &mut out_ref,
                    );
                    if rc == 0 && !out_ref.is_null() {
                        self.main_ref = out_ref;
                        self.main_bound = Some((hotkey_id, accel));
                    }
                }
            }
        }
    }

    pub fn sync_escape_stop(&mut self, armed: bool) {
        if armed == !self.escape_ref.is_null() {
            return;
        }
        if armed {
            let mut out_ref: EventHotKeyRef = null_mut();
            unsafe {
                let rc = RegisterEventHotKey(
                    53, // kVK_Escape
                    0,
                    EventHotKeyID {
                        signature: HOTKEY_SIGNATURE,
                        id: HOTKEY_ID_ESCAPE,
                    },
                    GetApplicationEventTarget(),
                    0,
                    &mut out_ref,
                );
                if rc == 0 {
                    self.escape_ref = out_ref;
                }
            }
        } else if !self.escape_ref.is_null() {
            unsafe {
                let _ = UnregisterEventHotKey(self.escape_ref);
            }
            self.escape_ref = null_mut();
        }
    }

    pub fn sync_approval_hotkey(&mut self, approval_open: bool) {
        if approval_open == !self.approval_ref.is_null() {
            return;
        }
        if approval_open {
            let mut out_ref: EventHotKeyRef = null_mut();
            unsafe {
                let rc = RegisterEventHotKey(
                    36, // kVK_Return
                    CMD_KEY | SHIFT_KEY,
                    EventHotKeyID {
                        signature: HOTKEY_SIGNATURE,
                        id: HOTKEY_ID_APPROVAL_CONFIRM,
                    },
                    GetApplicationEventTarget(),
                    0,
                    &mut out_ref,
                );
                if rc == 0 {
                    self.approval_ref = out_ref;
                }
            }
        } else if !self.approval_ref.is_null() {
            unsafe {
                let _ = UnregisterEventHotKey(self.approval_ref);
            }
            self.approval_ref = null_mut();
        }
    }
}

impl Drop for MacHotkeyManager {
    fn drop(&mut self) {
        unsafe {
            if !self.main_ref.is_null() {
                let _ = UnregisterEventHotKey(self.main_ref);
            }
            if !self.escape_ref.is_null() {
                let _ = UnregisterEventHotKey(self.escape_ref);
            }
            if !self.approval_ref.is_null() {
                let _ = UnregisterEventHotKey(self.approval_ref);
            }
            if !self.handler_ref.is_null() {
                let _ = RemoveEventHandler(self.handler_ref);
            }
            if !self.state_ptr.is_null() {
                drop(Box::from_raw(self.state_ptr));
                self.state_ptr = null_mut();
            }
        }
    }
}

fn parse_macos_accelerator(accel: &str) -> Option<(u32, u32)> {
    let mut mods = 0_u32;
    let mut keycode: Option<u32> = None;

    for raw in accel.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "commandorcontrol" | "cmdorctrl" | "command" | "cmd" | "super" | "meta" => {
                mods |= CMD_KEY;
            }
            "ctrl" | "control" => mods |= CONTROL_KEY,
            "shift" => mods |= SHIFT_KEY,
            "alt" | "option" => mods |= OPTION_KEY,
            "space" => keycode = Some(49),
            "return" | "enter" => keycode = Some(36),
            "escape" | "esc" => keycode = Some(53),
            "tab" => keycode = Some(48),
            "a" => keycode = Some(0),
            "s" => keycode = Some(1),
            "d" => keycode = Some(2),
            "f" => keycode = Some(3),
            "h" => keycode = Some(4),
            "g" => keycode = Some(5),
            "z" => keycode = Some(6),
            "x" => keycode = Some(7),
            "c" => keycode = Some(8),
            "v" => keycode = Some(9),
            "b" => keycode = Some(11),
            "q" => keycode = Some(12),
            "w" => keycode = Some(13),
            "e" => keycode = Some(14),
            "r" => keycode = Some(15),
            "y" => keycode = Some(16),
            "t" => keycode = Some(17),
            "o" => keycode = Some(31),
            "u" => keycode = Some(32),
            "i" => keycode = Some(34),
            "p" => keycode = Some(35),
            "l" => keycode = Some(37),
            "j" => keycode = Some(38),
            "k" => keycode = Some(40),
            "n" => keycode = Some(45),
            "m" => keycode = Some(46),
            "0" => keycode = Some(29),
            "1" => keycode = Some(18),
            "2" => keycode = Some(19),
            "3" => keycode = Some(20),
            "4" => keycode = Some(21),
            "5" => keycode = Some(23),
            "6" => keycode = Some(22),
            "7" => keycode = Some(26),
            "8" => keycode = Some(28),
            "9" => keycode = Some(25),
            "f1" => keycode = Some(122),
            "f2" => keycode = Some(120),
            "f3" => keycode = Some(99),
            "f4" => keycode = Some(118),
            "f5" => keycode = Some(96),
            "f6" => keycode = Some(97),
            "f7" => keycode = Some(98),
            "f8" => keycode = Some(100),
            "f9" => keycode = Some(101),
            "f10" => keycode = Some(109),
            "f11" => keycode = Some(103),
            "f12" => keycode = Some(111),
            _ => return None,
        }
    }
    Some((mods, keycode?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_digits_and_function_keys_on_macos() {
        assert_eq!(
            parse_macos_accelerator("CommandOrControl+Shift+1"),
            Some((CMD_KEY | SHIFT_KEY, 18))
        );
        assert_eq!(parse_macos_accelerator("Alt+F8"), Some((OPTION_KEY, 100)));
        assert_eq!(parse_macos_accelerator("Command+F12"), Some((CMD_KEY, 111)));
        assert!(parse_macos_accelerator("Command+UnknownKey").is_none());
    }
}
