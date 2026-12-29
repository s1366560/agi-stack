//! macOS AppKit main-thread loop (`run_with_appkit`), Objective-C runtime FFI
//! helpers, autorelease pool guard, and `NSScreen` safe-area display queries.

use std::ffi::{c_char, c_void, CStr};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use agistack_desktop_surface_protocol::DisplayRect;

pub type Id = *mut c_void;

#[cfg(target_arch = "aarch64")]
pub type ObjcBool = bool;
#[cfg(target_arch = "aarch64")]
pub const YES: ObjcBool = true;
#[cfg(target_arch = "aarch64")]
pub const NO: ObjcBool = false;

#[cfg(not(target_arch = "aarch64"))]
pub type ObjcBool = i8;
#[cfg(not(target_arch = "aarch64"))]
pub const YES: ObjcBool = 1;
#[cfg(not(target_arch = "aarch64"))]
pub const NO: ObjcBool = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

impl CGRect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            origin: CGPoint { x, y },
            size: CGSize { width, height },
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NSEdgeInsets {
    pub top: f64,
    pub left: f64,
    pub bottom: f64,
    pub right: f64,
}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    pub fn sel_registerName(name: *const c_char) -> Id;
    pub fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Id;
    fn objc_autoreleasePoolPop(pool: Id);
    pub fn objc_allocateClassPair(parent: Id, name: *const c_char, extra: usize) -> Id;
    pub fn objc_registerClassPair(cls: Id);
    pub fn objc_disposeClassPair(cls: Id);
    pub fn class_addMethod(
        cls: Id,
        selector: Id,
        implementation: *const c_void,
        types: *const c_char,
    ) -> ObjcBool;
}

#[link(name = "Foundation", kind = "framework")]
extern "C" {
    static NSDefaultRunLoopMode: Id;
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSApp: Id;
    pub static NSDeviceRGBColorSpace: Id;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> Id;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: Id);
}

extern "C" {
    fn pthread_main_np() -> i32;
}

macro_rules! msg {
    ($object:expr, $method:literal, $ret:ty $(, $t:ty => $v:expr)* $(,)?) => {{
        let send: unsafe extern "C" fn(
            $crate::platform::macos::appkit::Id,
            $crate::platform::macos::appkit::Id,
            $($t),*
        ) -> $ret = std::mem::transmute(
            $crate::platform::macos::appkit::objc_msgSend as unsafe extern "C" fn()
        );
        send(
            $object,
            $crate::platform::macos::appkit::sel_registerName($method.as_ptr()),
            $($v),*
        )
    }};
}
pub(crate) use msg;

pub fn class(name: &CStr) -> Id {
    // SAFETY: `name` is a valid NUL-terminated C string.
    unsafe { objc_getClass(name.as_ptr()) }
}

/// Scoped Objective-C autorelease pool guard.
pub struct AutoreleasePool(Id);

impl AutoreleasePool {
    pub fn new() -> Self {
        // SAFETY: paired with `objc_autoreleasePoolPop` in `Drop`.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Default for AutoreleasePool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `objc_autoreleasePoolPush`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

/// Returns `true` if a macOS WindowServer GUI session is attached to this process.
pub fn has_gui_session() -> bool {
    // SAFETY: `CGSessionCopyCurrentDictionary` returns NULL when headless.
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return false;
        }
        CFRelease(dict);
        true
    }
}

type MainTask = Box<dyn FnOnce() + Send + 'static>;
type EventInterceptor = Box<dyn FnMut(Id) -> bool + 'static>;
static MAIN_TX: Mutex<Option<mpsc::Sender<MainTask>>> = Mutex::new(None);
static TEARDOWN_HOOKS: Mutex<Vec<MainTask>> = Mutex::new(Vec::new());

thread_local! {
    static EVENT_INTERCEPTOR: std::cell::RefCell<Option<EventInterceptor>> = const { std::cell::RefCell::new(None) };
}

/// Installs or clears the main-thread `NSEvent` interceptor invoked before
/// `NSApplication.sendEvent:`. Returning `true` consumes the event.
pub fn set_event_interceptor(handler: Option<EventInterceptor>) {
    EVENT_INTERCEPTOR.with(|slot| {
        *slot.borrow_mut() = handler;
    });
}

/// Registers a main-thread cleanup task executed before `run_with_appkit` exits.
pub fn register_teardown_hook(hook: impl FnOnce() + Send + 'static) {
    TEARDOWN_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(Box::new(hook));
}

/// Posts a synthetic `NSEventTypeApplicationDefined` wake event to `NSApp`.
pub fn post_wake() {
    let _pool = AutoreleasePool::new();
    unsafe {
        let app = NSApp;
        if app.is_null() {
            return;
        }
        let event = msg!(
            class(c"NSEvent"),
            c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
            Id,
            usize => 15,
            CGPoint => CGPoint::default(),
            usize => 0,
            f64 => 0.0,
            isize => 0,
            Id => null_mut(),
            i16 => 0,
            isize => 0,
            isize => 0
        );
        if !event.is_null() {
            msg!(app, c"postEvent:atStart:", (), Id => event, ObjcBool => NO);
        }
    }
}

/// Enqueues a closure for execution on the macOS AppKit main thread.
pub fn dispatch_main(task: impl FnOnce() + Send + 'static) -> bool {
    let tx = MAIN_TX.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(tx) = tx else {
        return false;
    };
    if tx.send(Box::new(task)).is_err() {
        return false;
    }
    post_wake();
    true
}

/// Executes a closure synchronously on the macOS AppKit main thread.
pub fn dispatch_main_sync<T: Send + 'static>(
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (res_tx, res_rx) = mpsc::sync_channel(1);
    if !dispatch_main(move || {
        let _ = res_tx.send(task());
    }) {
        return Err("AppKit main loop is not active".into());
    }
    res_rx
        .recv()
        .map_err(|_| "AppKit main loop terminated before completing task".to_owned())
}

/// Runs `NSApplication` (accessory policy, no Dock icon) on the process main
/// thread while executing `run` (Tokio runtime + IPC loop) on a worker thread.
pub fn run_with_appkit<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    // SAFETY: `pthread_main_np` is thread-safe and read-only.
    let on_main = unsafe { pthread_main_np() != 0 };
    if !on_main || !has_gui_session() {
        return run();
    }

    let _pool = AutoreleasePool::new();
    let app = unsafe {
        let app = msg!(class(c"NSApplication"), c"sharedApplication", Id);
        if app.is_null() {
            return run();
        }
        // NSApplicationActivationPolicyAccessory = 1 (no Dock icon, can host NSPanel & NSStatusItem).
        msg!(app, c"setActivationPolicy:", ObjcBool, isize => 1);
        msg!(app, c"finishLaunching", ());
        app
    };

    let (tx, rx) = mpsc::channel::<MainTask>();
    *MAIN_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);

    struct DoneGuard(Arc<AtomicBool>);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            post_wake();
        }
    }

    let done = Arc::new(AtomicBool::new(false));
    let guard = DoneGuard(Arc::clone(&done));
    let worker = std::thread::Builder::new()
        .name("opensky-ui-worker".into())
        .spawn(move || {
            let _guard = guard;
            run()
        })
        .expect("spawn opensky-ui worker thread");

    loop {
        let _iter_pool = AutoreleasePool::new();
        while let Ok(task) = rx.try_recv() {
            task();
        }
        if done.load(Ordering::Acquire) {
            break;
        }
        unsafe {
            let until = msg!(class(c"NSDate"), c"distantFuture", Id);
            let event = msg!(
                app,
                c"nextEventMatchingMask:untilDate:inMode:dequeue:",
                Id,
                u64 => u64::MAX,
                Id => until,
                Id => NSDefaultRunLoopMode,
                ObjcBool => YES
            );
            if !event.is_null() {
                let consumed = EVENT_INTERCEPTOR.with(|slot| {
                    if let Some(handler) = slot.borrow_mut().as_mut() {
                        handler(event)
                    } else {
                        false
                    }
                });
                if !consumed {
                    msg!(app, c"sendEvent:", (), Id => event);
                }
            }
            msg!(app, c"updateWindows", ());
        }
    }

    set_event_interceptor(None);
    MAIN_TX.lock().unwrap_or_else(|e| e.into_inner()).take();
    while let Ok(task) = rx.try_recv() {
        task();
    }
    let hooks: Vec<MainTask> = TEARDOWN_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect();
    for hook in hooks {
        hook();
    }

    worker.join().expect("opensky-ui worker thread panicked")
}

/// Calls a typed ObjC getter via `methodForSelector:` so 32-byte struct returns
/// (`CGRect`, `NSEdgeInsets`, `CGPoint`) work identically on both `arm64` and `x86_64`.
pub unsafe fn get_struct_property<T>(target: Id, selector: Id) -> T {
    let imp = msg!(
        target,
        c"methodForSelector:",
        unsafe extern "C" fn(Id, Id) -> T,
        Id => selector
    );
    imp(target, selector)
}

/// macOS display descriptor including notch-aware `safeAreaInsets`.
#[derive(Debug, Clone)]
pub struct MacDisplay {
    pub rect: DisplayRect,
    pub frame: CGRect,
    pub visible_frame: CGRect,
    pub safe_insets: NSEdgeInsets,
}

/// Queries all active `NSScreen` instances on the AppKit main thread, honoring
/// `NSScreen.safeAreaInsets` (macOS 12+ notch / camera housing).
pub fn query_displays_on_main() -> Vec<MacDisplay> {
    let mut out = Vec::new();
    unsafe {
        let screens = msg!(class(c"NSScreen"), c"screens", Id);
        if screens.is_null() {
            return out;
        }
        let count = msg!(screens, c"count", usize);
        let key = msg!(
            class(c"NSString"),
            c"stringWithUTF8String:",
            Id,
            *const c_char => c"NSScreenNumber".as_ptr()
        );
        let sel_frame = sel_registerName(c"frame".as_ptr());
        let sel_visible = sel_registerName(c"visibleFrame".as_ptr());
        let sel_safe = sel_registerName(c"safeAreaInsets".as_ptr());

        for idx in 0..count {
            let screen = msg!(screens, c"objectAtIndex:", Id, usize => idx);
            if screen.is_null() {
                continue;
            }
            let frame: CGRect = get_struct_property(screen, sel_frame);
            let visible_frame: CGRect = get_struct_property(screen, sel_visible);
            let scale = msg!(screen, c"backingScaleFactor", f64).clamp(1.0, 4.0);
            let safe_insets: NSEdgeInsets =
                if msg!(screen, c"respondsToSelector:", ObjcBool, Id => sel_safe) != NO {
                    get_struct_property(screen, sel_safe)
                } else {
                    NSEdgeInsets::default()
                };

            let mut screen_num = idx as u32;
            let desc = msg!(screen, c"deviceDescription", Id);
            if !desc.is_null() && !key.is_null() {
                let num = msg!(desc, c"objectForKey:", Id, Id => key);
                if !num.is_null() {
                    screen_num = msg!(num, c"unsignedIntValue", u32);
                }
            }

            out.push(MacDisplay {
                rect: DisplayRect {
                    display_id: format!("macos-screen-{screen_num}"),
                    x: frame.origin.x.round() as i32,
                    y: frame.origin.y.round() as i32,
                    width: frame.size.width.round().max(1.0) as u32,
                    height: frame.size.height.round().max(1.0) as u32,
                    scale_factor: scale,
                    primary: idx == 0,
                },
                frame,
                visible_frame,
                safe_insets,
            });
        }
    }
    out
}

/// Allocates an autoreleased `NSBitmapImageRep` backed by 32-bit premultiplied
/// RGBA memory sized `(width, height)`.
pub fn make_rgba_bitmap(width: u32, height: u32, rgba_pixels: &[u8]) -> Id {
    unsafe {
        let rep = msg!(class(c"NSBitmapImageRep"), c"alloc", Id);
        let rep = msg!(
            rep,
            c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:",
            Id,
            *mut *mut u8 => null_mut(),
            isize => width as isize,
            isize => height as isize,
            isize => 8,
            isize => 4,
            ObjcBool => YES,
            ObjcBool => NO,
            Id => NSDeviceRGBColorSpace,
            isize => (width as isize) * 4,
            isize => 32
        );
        if rep.is_null() {
            return null_mut();
        }
        let dst = msg!(rep, c"bitmapData", *mut u8);
        if !dst.is_null() && rgba_pixels.len() >= (width as usize * height as usize * 4) {
            std::ptr::copy_nonoverlapping(
                rgba_pixels.as_ptr(),
                dst,
                width as usize * height as usize * 4,
            );
        }
        msg!(rep, c"autorelease", Id)
    }
}
