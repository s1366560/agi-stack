//! Rust FFI bridge to `input.m` (`OpenSkyInputView : NSView <NSTextInputClient>`)
//! routing macOS inline IME composition, commits, backspace, and Enter directly
//! into [`SurfaceEvent`]s with immediate `Notify` wake.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::platform::SurfaceEvent;

use super::appkit::Id;

const OPENSKY_IME_MARK: u32 = 1;
const OPENSKY_IME_INSERT: u32 = 2;
const OPENSKY_IME_UNMARK: u32 = 3;
const OPENSKY_IME_CANCEL: u32 = 4;
const OPENSKY_IME_DELETE: u32 = 5;
const OPENSKY_IME_ENTER: u32 = 6;
const OPENSKY_IME_DELETE_FORWARD: u32 = 7;
const OPENSKY_IME_CURSOR_LEFT: u32 = 8;
const OPENSKY_IME_CURSOR_RIGHT: u32 = 9;
const OPENSKY_IME_CURSOR_HOME: u32 = 10;
const OPENSKY_IME_CURSOR_END: u32 = 11;
const OPENSKY_IME_HISTORY_PREV: u32 = 12;
const OPENSKY_IME_HISTORY_NEXT: u32 = 13;
const NSEVENT_MODIFIER_SHIFT: u32 = 1 << 17;

type OpenSkyInputCallback = unsafe extern "C" fn(
    context: *const c_void,
    window: Id,
    kind: u32,
    utf8_bytes: *const u8,
    utf8_len: usize,
    modifier_flags: u32,
);

extern "C" {
    fn opensky_input_install(window: Id, context: *const c_void, callback: OpenSkyInputCallback);
    fn opensky_input_uninstall(window: Id);
    fn opensky_input_sync(
        window: Id,
        utf8_bytes: *const u8,
        utf8_len: usize,
        marked_len: usize,
        selection_loc: usize,
    );
    fn opensky_input_anchor(window: Id, x: f64, y: f64, width: f64, height: f64);
    fn opensky_input_focus(window: Id, editing: bool, discard: bool) -> bool;
}

/// Heap-allocated context shared with `OpenSkyInputView` on the AppKit main thread.
pub struct MacImeContext {
    pub events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    pub waker: Arc<Mutex<Option<Arc<Notify>>>>,
}

impl MacImeContext {
    fn push(&self, ev: SurfaceEvent) {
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
}

unsafe extern "C" fn ime_callback(
    context: *const c_void,
    _window: Id,
    kind: u32,
    utf8_bytes: *const u8,
    utf8_len: usize,
    modifier_flags: u32,
) {
    if context.is_null() {
        return;
    }
    let ctx = &*context.cast::<MacImeContext>();
    let text = if utf8_bytes.is_null() || utf8_len == 0 {
        ""
    } else {
        std::str::from_utf8(std::slice::from_raw_parts(utf8_bytes, utf8_len)).unwrap_or("")
    };

    match kind {
        OPENSKY_IME_MARK => {
            if text.is_empty() {
                ctx.push(SurfaceEvent::ImeCancelPreedit);
            } else {
                ctx.push(SurfaceEvent::ImePreedit(text.to_owned()));
            }
        }
        OPENSKY_IME_INSERT => {
            if !text.is_empty() {
                ctx.push(SurfaceEvent::ImeCommit(text.to_owned()));
            }
        }
        OPENSKY_IME_UNMARK | OPENSKY_IME_CANCEL => ctx.push(SurfaceEvent::ImeCancelPreedit),
        OPENSKY_IME_DELETE => ctx.push(SurfaceEvent::ImeBackspace),
        OPENSKY_IME_ENTER => ctx.push(SurfaceEvent::ImeSubmit {
            reset_session: (modifier_flags & NSEVENT_MODIFIER_SHIFT) != 0,
        }),
        OPENSKY_IME_DELETE_FORWARD => ctx.push(SurfaceEvent::ImeDeleteForward),
        OPENSKY_IME_CURSOR_LEFT => ctx.push(SurfaceEvent::ImeCursorLeft),
        OPENSKY_IME_CURSOR_RIGHT => ctx.push(SurfaceEvent::ImeCursorRight),
        OPENSKY_IME_CURSOR_HOME => ctx.push(SurfaceEvent::ImeCursorHome),
        OPENSKY_IME_CURSOR_END => ctx.push(SurfaceEvent::ImeCursorEnd),
        OPENSKY_IME_HISTORY_PREV => ctx.push(SurfaceEvent::ImeHistoryPrev),
        OPENSKY_IME_HISTORY_NEXT => ctx.push(SurfaceEvent::ImeHistoryNext),
        _ => {}
    }
}

/// Owned handle keeping the `MacImeContext` alive as long as the Panel exists.
pub struct MacImeBridge {
    window: Id,
    context: *mut MacImeContext,
}

impl MacImeBridge {
    pub fn install(
        window: Id,
        events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
        waker: Arc<Mutex<Option<Arc<Notify>>>>,
    ) -> Self {
        let context = Box::into_raw(Box::new(MacImeContext { events, waker }));
        // SAFETY: `window` is a live `NSPanel` on the main thread; `context` stays
        // valid until `MacImeBridge::drop` detaches input focus on the main thread.
        unsafe {
            opensky_input_install(window, context.cast(), ime_callback);
        }
        Self { window, context }
    }

    pub fn sync_document(&self, text: &str, marked_len: usize) {
        unsafe {
            opensky_input_sync(
                self.window,
                text.as_ptr(),
                text.len(),
                marked_len,
                text.encode_utf16().count(),
            );
        }
    }

    pub fn set_anchor(&self, x: f64, y: f64, width: f64, height: f64) {
        unsafe {
            opensky_input_anchor(self.window, x, y, width, height);
        }
    }

    pub fn set_focus(&self, editing: bool, discard: bool) {
        unsafe {
            let _ = opensky_input_focus(self.window, editing, discard);
        }
    }
}

impl Drop for MacImeBridge {
    fn drop(&mut self) {
        unsafe {
            opensky_input_uninstall(self.window);
            if !self.context.is_null() {
                drop(Box::from_raw(self.context));
                self.context = std::ptr::null_mut();
            }
        }
    }
}
