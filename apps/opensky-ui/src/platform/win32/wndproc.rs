//! Win32 window procedure handling `WM_MOUSEACTIVATE` (`MA_NOACTIVATE`),
//! rounded-rectangle `WM_NCHITTEST` hit masking, clicks, scroll wheel,
//! `WM_IME_COMPOSITION` / `WM_CHAR` inline IME, and `WM_HOTKEY` dispatch.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_COMPSTR, GCS_RESULTSTR,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, PostQuitMessage, SetForegroundWindow, HTCLIENT, HTTRANSPARENT, MA_ACTIVATE,
    MA_NOACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_HOTKEY,
    WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEWHEEL,
    WM_NCHITTEST,
};

use crate::platform::SurfaceEvent;

use super::hotkeys::{HOTKEY_ID_APPROVAL_CONFIRM, HOTKEY_ID_ESCAPE, HOTKEY_ID_MAIN};

pub const WM_OPENSKY_WAKE: u32 = WM_APP + 1;
const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(450);

/// Rounded-rectangle hit-mask geometry stored per interactive Win32 surface.
#[derive(Debug, Clone, Copy, Default)]
pub struct RoundedHitMask {
    pub width: u32,
    pub height: u32,
    pub radius_px: f32,
}

impl RoundedHitMask {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || (x as u32) >= self.width || (y as u32) >= self.height {
            return false;
        }
        let r = self
            .radius_px
            .clamp(0.0, (self.width as f32) * 0.5)
            .min((self.height as f32) * 0.5);
        if r < 1.0 {
            return true;
        }
        let px = x as f32 + 0.5;
        let py = y as f32 + 0.5;
        let dx = if px < r {
            r - px
        } else if px > (self.width as f32) - r {
            px - ((self.width as f32) - r)
        } else {
            0.0
        };
        let dy = if py < r {
            r - py
        } else if py > (self.height as f32) - r {
            py - ((self.height as f32) - r)
        } else {
            0.0
        };
        dx * dx + dy * dy <= r * r
    }
}

/// Thread-local state accessed by `opensky_wndproc` on the Win32 HUD thread.
pub struct WndProcState {
    pub pill: HWND,
    pub panel: HWND,
    pub approval: HWND,
    pub pill_mask: RoundedHitMask,
    pub panel_mask: RoundedHitMask,
    pub approval_mask: RoundedHitMask,
    pub panel_input_rect: crate::render::Rect,
    pub main_hotkey_id: String,
    pub approval_open: bool,
    pub high_surrogate: Option<u16>,
    pub last_escape: Option<Instant>,
    pub events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    pub waker: Arc<Mutex<Option<Arc<Notify>>>>,
}

impl WndProcState {
    pub fn emit(&self, ev: SurfaceEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ev);
        if let Some(w) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            w.notify_one();
        }
    }

    fn hit_mask_for(&self, hwnd: HWND) -> Option<RoundedHitMask> {
        if hwnd == self.pill {
            Some(self.pill_mask)
        } else if hwnd == self.panel {
            Some(self.panel_mask)
        } else if hwnd == self.approval {
            Some(self.approval_mask)
        } else {
            None
        }
    }

    fn handle_char(&mut self, unit: u16) {
        if (0xd800..=0xdbff).contains(&unit) {
            self.high_surrogate = Some(unit);
            return;
        }
        let iter = self.high_surrogate.take().into_iter().chain([unit]);
        let Some(ch) = char::decode_utf16(iter).find_map(Result::ok) else {
            return;
        };
        match ch {
            '\r' => {
                let shift_down = unsafe { (GetKeyState(i32::from(VK_SHIFT)) as u16 & 0x8000) != 0 };
                self.emit(SurfaceEvent::ImeSubmit {
                    reset_session: shift_down,
                });
            }
            '\u{8}' => self.emit(SurfaceEvent::ImeBackspace),
            '\u{1b}' => self.emit_escape(),
            c if !c.is_control() => self.emit(SurfaceEvent::ImeCommit(c.to_string())),
            _ => {}
        }
    }

    fn emit_escape(&mut self) {
        let now = Instant::now();
        let double_escape = self
            .last_escape
            .is_some_and(|prev| now.duration_since(prev) <= DOUBLE_ESCAPE_WINDOW);
        self.last_escape = Some(now);
        self.emit(SurfaceEvent::EscapePressed { double_escape });
    }
}

thread_local! {
    pub static WNDPROC_STATE: RefCell<Option<WndProcState>> = const { RefCell::new(None) };
}

fn read_ime_string(hwnd: HWND, flags: u32) -> Option<String> {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_null() {
            return None;
        }
        let byte_len = ImmGetCompositionStringW(himc, flags, null_mut(), 0);
        let result = if byte_len > 0 {
            let u16_len = (byte_len as usize) / 2;
            let mut buf = vec![0_u16; u16_len];
            let written =
                ImmGetCompositionStringW(himc, flags, buf.as_mut_ptr().cast(), byte_len as u32);
            if written > 0 {
                let units = (written as usize) / 2;
                Some(String::from_utf16_lossy(&buf[..units.min(buf.len())]))
            } else {
                None
            }
        } else {
            None
        };
        ImmReleaseContext(hwnd, himc);
        result
    }
}

/// Main Win32 window procedure for Pill, Panel, Approval, and Canvas layers.
pub unsafe extern "system" fn opensky_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    match msg {
        WM_OPENSKY_WAKE => 0,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_NCHITTEST => {
            let mut pt = POINT {
                x: i32::from(lp as i16),
                y: i32::from((lp >> 16) as i16),
            };
            let hit = ScreenToClient(hwnd, &mut pt) != 0
                && WNDPROC_STATE.with(|cell| {
                    cell.try_borrow()
                        .ok()
                        .and_then(|guard| guard.as_ref().and_then(|s| s.hit_mask_for(hwnd)))
                        .is_some_and(|mask| mask.contains(pt.x, pt.y))
                });
            if hit {
                HTCLIENT as LRESULT
            } else {
                HTTRANSPARENT as LRESULT
            }
        }
        WM_LBUTTONDOWN => {
            let x = f32::from(lp as i16);
            let y = f32::from((lp >> 16) as i16);
            let focus_panel = WNDPROC_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        if hwnd == state.pill {
                            state.emit(SurfaceEvent::PillClick { x, y });
                        } else if hwnd == state.panel {
                            state.emit(SurfaceEvent::PanelClick { x, y });
                            return state.panel_input_rect.contains(x, y);
                        } else if hwnd == state.approval {
                            state.emit(SurfaceEvent::ApprovalClick { x, y });
                        }
                    }
                }
                false
            });
            if focus_panel {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(hwnd);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from((wp >> 16) as i16);
            WNDPROC_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        if hwnd == state.approval {
                            state.emit(SurfaceEvent::ApprovalScroll {
                                delta_y: (-delta as f32) * 0.4,
                            });
                        }
                    }
                }
            });
            0
        }
        WM_IME_COMPOSITION => {
            let flags = lp as u32;
            let handled_result = WNDPROC_STATE.with(|cell| {
                let Ok(guard) = cell.try_borrow() else {
                    return false;
                };
                let Some(state) = guard.as_ref() else {
                    return false;
                };
                if hwnd != state.panel {
                    return false;
                }
                let mut committed = false;
                if (flags & GCS_RESULTSTR) != 0 {
                    if let Some(text) = read_ime_string(hwnd, GCS_RESULTSTR) {
                        if !text.is_empty() {
                            state.emit(SurfaceEvent::ImeCommit(text));
                        }
                    }
                    committed = true;
                }
                if (flags & GCS_COMPSTR) != 0 {
                    match read_ime_string(hwnd, GCS_COMPSTR) {
                        Some(preedit) if !preedit.is_empty() => {
                            state.emit(SurfaceEvent::ImePreedit(preedit));
                        }
                        _ => state.emit(SurfaceEvent::ImeCancelPreedit),
                    }
                }
                committed
            });
            if handled_result {
                let remaining = lp & !(GCS_RESULTSTR as LPARAM);
                if remaining == 0 {
                    return 0;
                }
                return DefWindowProcW(hwnd, msg, wp, remaining);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_IME_ENDCOMPOSITION => {
            WNDPROC_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        if hwnd == state.panel {
                            state.emit(SurfaceEvent::ImeCancelPreedit);
                        }
                    }
                }
            });
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        0x0100 => {
            // WM_KEYDOWN for non-character navigation & command history keys.
            let handled = WNDPROC_STATE.with(|cell| {
                let Ok(guard) = cell.try_borrow() else {
                    return false;
                };
                let Some(state) = guard.as_ref() else {
                    return false;
                };
                if hwnd != state.panel {
                    return false;
                }
                let ev = match wp as u32 {
                    0x25 => Some(SurfaceEvent::ImeCursorLeft),
                    0x27 => Some(SurfaceEvent::ImeCursorRight),
                    0x24 => Some(SurfaceEvent::ImeCursorHome),
                    0x23 => Some(SurfaceEvent::ImeCursorEnd),
                    0x2e => Some(SurfaceEvent::ImeDeleteForward),
                    0x26 => Some(SurfaceEvent::ImeHistoryPrev),
                    0x28 => Some(SurfaceEvent::ImeHistoryNext),
                    _ => None,
                };
                if let Some(ev) = ev {
                    state.emit(ev);
                    true
                } else {
                    false
                }
            });
            if handled {
                0
            } else {
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
        WM_CHAR => {
            WNDPROC_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(state) = guard.as_mut() {
                        if hwnd == state.panel {
                            state.handle_char(wp as u16);
                        } else if hwnd == state.approval && state.approval_open && wp == 0x1b {
                            state.emit(SurfaceEvent::ApprovalHotkeyDeny);
                        }
                    }
                }
            });
            0
        }
        WM_HOTKEY => {
            let id = wp as i32;
            WNDPROC_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(state) = guard.as_mut() {
                        match id {
                            HOTKEY_ID_MAIN => {
                                let hk = state.main_hotkey_id.clone();
                                state.emit(SurfaceEvent::HotkeyTriggered(hk));
                            }
                            HOTKEY_ID_ESCAPE => state.emit_escape(),
                            HOTKEY_ID_APPROVAL_CONFIRM => {
                                state.emit(SurfaceEvent::ApprovalHotkeyApprove);
                            }
                            _ => {}
                        }
                    }
                }
            });
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            WNDPROC_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        state.emit(SurfaceEvent::WindowHandlesChanged);
                    }
                }
            });
            0
        }
        WM_CLOSE => {
            let should_quit = WNDPROC_STATE.with(|cell| {
                let Ok(guard) = cell.try_borrow() else {
                    return false;
                };
                let Some(state) = guard.as_ref() else {
                    return false;
                };
                if hwnd == state.panel {
                    state.emit(SurfaceEvent::EscapePressed {
                        double_escape: false,
                    });
                    false
                } else {
                    hwnd == state.pill
                }
            });
            if should_quit {
                PostQuitMessage(0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
