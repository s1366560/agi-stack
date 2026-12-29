//! Native Win32 `WH_MOUSE_LL` / `WH_KEYBOARD_LL` physical-provenance hook
//! thread, physical cursor reader, and Win32 Clipboard with custom marker format.

use std::io;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, GetPhysicalCursorPos,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_USER, WM_XBUTTONDOWN,
};

use super::super::capture::enum_native::PhysicalPixelsGuard;
use super::{
    classify_windows_input_provenance, is_physical_takeover_event, WINDOWS_LLKHF_INJECTED_MASK,
    WINDOWS_LLMHF_INJECTED_MASK,
};
use crate::clipboard::ClipboardSnapshot;
use crate::driver::{CursorPoint, HardwareActivityCounters};

// Wait-free global atomics updated inside `WH_MOUSE_LL`/`WH_KEYBOARD_LL` (zero locks in hooks).
static GLOBAL_MOUSE_EVENTS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_KEY_EVENTS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_CURSOR_X_BITS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_CURSOR_Y_BITS: AtomicU64 = AtomicU64::new(0);
static GLOBAL_HAS_CURSOR: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam != 0 {
        // SAFETY: `lparam` points to `MSLLHOOKSTRUCT` while `WH_MOUSE_LL` callback runs.
        let info = &*(lparam as *const MSLLHOOKSTRUCT);
        let provenance = classify_windows_input_provenance(
            info.flags,
            WINDOWS_LLMHF_INJECTED_MASK,
            info.dwExtraInfo,
        );
        if is_physical_takeover_event(provenance) {
            let msg = wparam as u32;
            if matches!(
                msg,
                WM_LBUTTONDOWN
                    | WM_RBUTTONDOWN
                    | WM_MBUTTONDOWN
                    | WM_XBUTTONDOWN
                    | WM_MOUSEWHEEL
                    | WM_MOUSEHWHEEL
            ) {
                GLOBAL_MOUSE_EVENTS.fetch_add(1, Ordering::Relaxed);
            }
            if msg == WM_MOUSEMOVE || msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN {
                GLOBAL_CURSOR_X_BITS.store(f64::from(info.pt.x).to_bits(), Ordering::Relaxed);
                GLOBAL_CURSOR_Y_BITS.store(f64::from(info.pt.y).to_bits(), Ordering::Relaxed);
                GLOBAL_HAS_CURSOR.store(true, Ordering::Relaxed);
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam != 0 {
        // SAFETY: `lparam` points to `KBDLLHOOKSTRUCT` while `WH_KEYBOARD_LL` callback runs.
        let info = &*(lparam as *const KBDLLHOOKSTRUCT);
        let provenance = classify_windows_input_provenance(
            info.flags,
            WINDOWS_LLKHF_INJECTED_MASK,
            info.dwExtraInfo,
        );
        let msg = wparam as u32;
        if is_physical_takeover_event(provenance) && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) {
            GLOBAL_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

/// Owns the dedicated Win32 message-pump thread hosting `WH_MOUSE_LL` and
/// `WH_KEYBOARD_LL`, cleanly unhooking and joining on `Drop`.
pub(crate) struct NativeHookGuard {
    thread_id: AtomicU32,
    join: Option<JoinHandle<()>>,
}

impl NativeHookGuard {
    pub(crate) fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let join = thread::Builder::new()
            .name("agistack-win-ll-hooks".into())
            .spawn(move || {
                let _dpi = PhysicalPixelsGuard::enter();
                // SAFETY: `GetCurrentThreadId` returns this Win32 thread ID.
                let tid = unsafe { GetCurrentThreadId() };
                // SAFETY: Installs process-wide low-level mouse & keyboard hooks on this pump thread.
                let mouse_hook: HHOOK = unsafe {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), null_mut(), 0)
                };
                if mouse_hook.is_null() {
                    let err = format!(
                        "SetWindowsHookExW(WH_MOUSE_LL) failed: {}",
                        io::Error::last_os_error()
                    );
                    let _ = tx.send(Err(err));
                    return;
                }
                let kb_hook: HHOOK = unsafe {
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), null_mut(), 0)
                };
                if kb_hook.is_null() {
                    let err = format!(
                        "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {}",
                        io::Error::last_os_error()
                    );
                    unsafe {
                        let _ = UnhookWindowsHookEx(mouse_hook);
                    }
                    let _ = tx.send(Err(err));
                    return;
                }
                let mut msg = MSG::default();
                // SAFETY: Forces Win32 message queue creation BEFORE signaling `tid` so an
                // immediate `NativeHookGuard::drop` -> `PostThreadMessageW(WM_QUIT)` never races.
                unsafe {
                    let _ = PeekMessageW(&mut msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                }
                let _ = tx.send(Ok(tid));
                // SAFETY: Standard Win32 message loop required for `WH_*_LL` delivery.
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                }
                // SAFETY: Always unhook both hooks before thread exit.
                unsafe {
                    let _ = UnhookWindowsHookEx(kb_hook);
                    let _ = UnhookWindowsHookEx(mouse_hook);
                }
            })
            .map_err(|e| format!("failed spawning Windows LL hook thread: {e}"))?;

        let tid = rx
            .recv()
            .map_err(|_| "Windows LL hook thread exited before initialization".to_string())??;
        Ok(Self {
            thread_id: AtomicU32::new(tid),
            join: Some(join),
        })
    }
}

impl Drop for NativeHookGuard {
    fn drop(&mut self) {
        let tid = self.thread_id.swap(0, Ordering::AcqRel);
        if tid != 0 {
            // SAFETY: Posts `WM_QUIT` to terminate the hook pump cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) fn native_physical_cursor() -> Option<CursorPoint> {
    let _dpi = PhysicalPixelsGuard::enter();
    let mut pt = POINT::default();
    // SAFETY: `GetPhysicalCursorPos` / `GetCursorPos` write screen coordinates into `pt`.
    let ok = unsafe { GetPhysicalCursorPos(&mut pt) != 0 || GetCursorPos(&mut pt) != 0 };
    ok.then_some(CursorPoint {
        x: f64::from(pt.x),
        y: f64::from(pt.y),
    })
}

pub(crate) fn native_hardware_counters() -> HardwareActivityCounters {
    let cursor = native_physical_cursor().unwrap_or_else(|| {
        if GLOBAL_HAS_CURSOR.load(Ordering::Relaxed) {
            CursorPoint {
                x: f64::from_bits(GLOBAL_CURSOR_X_BITS.load(Ordering::Relaxed)),
                y: f64::from_bits(GLOBAL_CURSOR_Y_BITS.load(Ordering::Relaxed)),
            }
        } else {
            CursorPoint::default()
        }
    });
    HardwareActivityCounters {
        mouse_events: GLOBAL_MOUSE_EVENTS.load(Ordering::Relaxed),
        key_events: GLOBAL_KEY_EVENTS.load(Ordering::Relaxed),
        cursor,
    }
}

struct ClipboardLock;

impl ClipboardLock {
    fn open() -> Result<Self, String> {
        for _ in 0..8 {
            // SAFETY: Opens the system clipboard for the current task.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                return Ok(Self);
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(format!(
            "OpenClipboard failed: {}",
            io::Error::last_os_error()
        ))
    }
}

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        // SAFETY: Paired with successful `OpenClipboard`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn marker_clipboard_format() -> u32 {
    // SAFETY: Static NUL-terminated UTF-16 format name.
    unsafe { RegisterClipboardFormatW(w!("AgiStack.ClipboardMarker")) }
}

fn read_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    // SAFETY: Caller holds `ClipboardLock`.
    unsafe {
        if IsClipboardFormatAvailable(format) == 0 {
            return None;
        }
        let handle: HANDLE = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let hmem: HGLOBAL = handle;
        let size = GlobalSize(hmem);
        if size == 0 {
            return None;
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(hmem);
        Some(data)
    }
}

fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), String> {
    // SAFETY: Allocates movable global memory, copies `bytes`, and transfers ownership to Windows
    // on `SetClipboardData` success (freeing via `GlobalFree` on any error).
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if hmem.is_null() {
            return Err(format!(
                "GlobalAlloc failed: {}",
                io::Error::last_os_error()
            ));
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("GlobalLock failed for clipboard payload".into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(format, hmem).is_null() {
            let err = io::Error::last_os_error();
            let _ = GlobalFree(hmem);
            return Err(format!("SetClipboardData failed: {err}"));
        }
        Ok(())
    }
}

pub(crate) fn native_clipboard_read() -> Result<ClipboardSnapshot, String> {
    let _lock = ClipboardLock::open()?;
    let text = read_clipboard_bytes(u32::from(CF_UNICODETEXT)).map(|raw| {
        let u16s: Vec<u16> = raw
            .chunks_exact(2)
            .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
            .take_while(|&u| u != 0)
            .collect();
        String::from_utf16_lossy(&u16s)
    });
    let marker_fmt = marker_clipboard_format();
    let ownership_marker = if marker_fmt != 0 {
        read_clipboard_bytes(marker_fmt).and_then(|raw| {
            let trimmed: Vec<u8> = raw.into_iter().take_while(|&b| b != 0).collect();
            String::from_utf8(trimmed).ok().filter(|s| !s.is_empty())
        })
    } else {
        None
    };
    Ok(ClipboardSnapshot {
        text,
        ownership_marker,
    })
}

pub(crate) fn native_clipboard_write(text: &str, marker: Option<&str>) -> Result<(), String> {
    let _lock = ClipboardLock::open()?;
    // SAFETY: Caller holds `ClipboardLock`.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(format!(
            "EmptyClipboard failed: {}",
            io::Error::last_os_error()
        ));
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut raw_text = Vec::with_capacity(wide.len() * 2);
    for unit in wide {
        raw_text.extend_from_slice(&unit.to_ne_bytes());
    }
    set_clipboard_bytes(u32::from(CF_UNICODETEXT), &raw_text)?;
    if let Some(m) = marker.filter(|s| !s.is_empty()) {
        let fmt = marker_clipboard_format();
        if fmt != 0 {
            let mut raw_marker = m.as_bytes().to_vec();
            raw_marker.push(0);
            set_clipboard_bytes(fmt, &raw_marker)?;
        }
    }
    Ok(())
}

pub(crate) fn native_clipboard_clear() -> Result<(), String> {
    let _lock = ClipboardLock::open()?;
    // SAFETY: Caller holds `ClipboardLock`.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(format!(
            "EmptyClipboard failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}
