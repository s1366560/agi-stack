//! macOS background `CGEventTap` listen-only physical input provenance monitor.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Arc;

use super::{
    classify_macos_event_provenance, classify_macos_tap_event_action, macos_synthetic_event_marker,
    MacOsEventTapCounters, MacOsTapEventAction,
};
use crate::driver::CursorPoint;
use crate::driver_macos::cf::{CFMutRef, CFRelease, CGPoint};
use crate::driver_macos::perms::preflight_listen_event;

const K_CG_ANNOTATED_SESSION_EVENT_TAP: u32 = 2;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

const K_CG_EVENT_SOURCE_UNIX_PID: u32 = 41;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

type CGEventTapCallback =
    unsafe extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void;

extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: CFMutRef,
        order: isize,
    ) -> CFMutRef;
    fn CFMachPortInvalidate(port: CFMutRef);
    fn CFRunLoopGetCurrent() -> CFMutRef;
    fn CFRunLoopAddSource(rl: CFMutRef, source: CFMutRef, mode: *const c_void);
    fn CFRunLoopRemoveSource(rl: CFMutRef, source: CFMutRef, mode: *const c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;

    fn CGEventGetLocation(event: CFMutRef) -> CGPoint;
    fn CGEventGetIntegerValueField(event: CFMutRef, field: u32) -> i64;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallback,
        user_info: *mut c_void,
    ) -> CFMutRef;
    fn CGEventTapEnable(tap: CFMutRef, enable: bool);
}

const TAP_EVENT_TYPES: &[u32] = &[
    K_CG_EVENT_LEFT_MOUSE_DOWN,
    K_CG_EVENT_LEFT_MOUSE_UP,
    K_CG_EVENT_RIGHT_MOUSE_DOWN,
    K_CG_EVENT_RIGHT_MOUSE_UP,
    K_CG_EVENT_MOUSE_MOVED,
    K_CG_EVENT_LEFT_MOUSE_DRAGGED,
    K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
    K_CG_EVENT_KEY_DOWN,
    K_CG_EVENT_KEY_UP,
    K_CG_EVENT_FLAGS_CHANGED,
    K_CG_EVENT_SCROLL_WHEEL,
    K_CG_EVENT_OTHER_MOUSE_DOWN,
    K_CG_EVENT_OTHER_MOUSE_UP,
    K_CG_EVENT_OTHER_MOUSE_DRAGGED,
];

struct TapRunGuard {
    counters: Arc<MacOsEventTapCounters>,
}

impl Drop for TapRunGuard {
    fn drop(&mut self) {
        self.counters.release_tap_thread();
    }
}

struct TapCallbackContext {
    counters: Arc<MacOsEventTapCounters>,
    tap_port: AtomicPtr<c_void>,
    disabled_by_user: AtomicBool,
}

unsafe extern "C" fn event_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    let ctx = &*(user_info as *const TapCallbackContext);
    match classify_macos_tap_event_action(event_type) {
        MacOsTapEventAction::ReenableTap => {
            let port = ctx.tap_port.load(Ordering::Acquire);
            if !port.is_null() && !ctx.counters.stop_requested() {
                CGEventTapEnable(port, true);
                ctx.counters.set_tap_active(true);
            }
            return event;
        }
        MacOsTapEventAction::StopCurrentThread => {
            ctx.counters.set_tap_active(false);
            ctx.disabled_by_user.store(true, Ordering::Release);
            return event;
        }
        MacOsTapEventAction::ProcessEvent => {}
    }
    if event.is_null() {
        return event;
    }
    let pid = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PID);
    let tag = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA);
    let prov = classify_macos_event_provenance(pid, tag, macos_synthetic_event_marker());
    let is_mouse = matches!(
        event_type,
        K_CG_EVENT_LEFT_MOUSE_DOWN
            | K_CG_EVENT_LEFT_MOUSE_UP
            | K_CG_EVENT_RIGHT_MOUSE_DOWN
            | K_CG_EVENT_RIGHT_MOUSE_UP
            | K_CG_EVENT_OTHER_MOUSE_DOWN
            | K_CG_EVENT_OTHER_MOUSE_UP
            | K_CG_EVENT_SCROLL_WHEEL
    );
    let is_key = matches!(
        event_type,
        K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP | K_CG_EVENT_FLAGS_CHANGED
    );
    let cursor = matches!(
        event_type,
        K_CG_EVENT_MOUSE_MOVED
            | K_CG_EVENT_LEFT_MOUSE_DRAGGED
            | K_CG_EVENT_RIGHT_MOUSE_DRAGGED
            | K_CG_EVENT_OTHER_MOUSE_DRAGGED
            | K_CG_EVENT_LEFT_MOUSE_DOWN
            | K_CG_EVENT_RIGHT_MOUSE_DOWN
            | K_CG_EVENT_OTHER_MOUSE_DOWN
    )
    .then(|| {
        let pt = CGEventGetLocation(event);
        CursorPoint { x: pt.x, y: pt.y }
    });
    ctx.counters.record_event(prov, is_key, is_mouse, cursor);
    event
}

fn run_event_tap_thread(counters: Arc<MacOsEventTapCounters>) {
    let _run_guard = TapRunGuard {
        counters: Arc::clone(&counters),
    };
    let mask = TAP_EVENT_TYPES
        .iter()
        .fold(0u64, |acc, &ty| acc | (1u64 << ty));
    let ctx_ptr = Box::into_raw(Box::new(TapCallbackContext {
        counters: Arc::clone(&counters),
        tap_port: AtomicPtr::new(ptr::null_mut()),
        disabled_by_user: AtomicBool::new(false),
    }));
    let port = unsafe {
        CGEventTapCreate(
            K_CG_ANNOTATED_SESSION_EVENT_TAP,
            K_CG_HEAD_INSERT_EVENT_TAP,
            K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
            mask,
            event_tap_callback,
            ctx_ptr.cast::<c_void>(),
        )
    };
    if port.is_null() {
        let _ = unsafe { Box::from_raw(ctx_ptr) };
        return;
    }
    unsafe { (*ctx_ptr).tap_port.store(port, Ordering::Release) };
    let rl_source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), port, 0) };
    if rl_source.is_null() {
        unsafe {
            (*ctx_ptr)
                .tap_port
                .store(ptr::null_mut(), Ordering::Release);
            CFMachPortInvalidate(port);
            CFRelease(port.cast());
            let _ = Box::from_raw(ctx_ptr);
        }
        return;
    }
    unsafe {
        let rl = CFRunLoopGetCurrent();
        CFRunLoopAddSource(rl, rl_source, kCFRunLoopDefaultMode);
        CGEventTapEnable(port, true);
        counters.set_tap_active(true);
        while !counters.stop_requested() && !(*ctx_ptr).disabled_by_user.load(Ordering::Acquire) {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 1);
        }
        counters.set_tap_active(false);
        (*ctx_ptr)
            .tap_port
            .store(ptr::null_mut(), Ordering::Release);
        CFRunLoopRemoveSource(rl, rl_source, kCFRunLoopDefaultMode);
        CFMachPortInvalidate(port);
        CFRelease(rl_source.cast());
        CFRelease(port.cast());
        let _ = Box::from_raw(ctx_ptr);
    }
}

pub(crate) fn start_event_tap_if_permitted(counters: Arc<MacOsEventTapCounters>) {
    if counters.stop_requested() || counters.is_tap_running() {
        return;
    }
    if !preflight_listen_event() {
        return;
    }
    if !counters.try_claim_tap_thread() {
        return;
    }
    let thread_counters = Arc::clone(&counters);
    if std::thread::Builder::new()
        .name("agistack-macos-event-tap".into())
        .spawn(move || run_event_tap_thread(thread_counters))
        .is_err()
    {
        counters.release_tap_thread();
    }
}
