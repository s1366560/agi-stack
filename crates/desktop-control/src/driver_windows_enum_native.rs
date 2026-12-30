//! Native Win32 display/window enumeration (`EnumDisplayMonitors`,
//! `GetDpiForMonitor`, `DWMWA_EXTENDED_FRAME_BOUNDS`, `DWMWA_CLOAKED`),
//! foreground identity, virtual adapter detection, and scoped DPI guard.

use std::io;
use std::mem::size_of;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, DISPLAY_DEVICEW,
    HDC, HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
};

use super::{
    filter_and_map_windows, is_virtual_display_adapter, map_raw_displays,
    select_foreground_identity, RawWindowsDisplay, RawWindowsWindow,
};
use crate::driver::{ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo};

/// Scoped Per-Monitor V2 DPI awareness context for worker threads (never mutates
/// process-wide DPI policy from a Tokio blocking worker).
pub(crate) struct PhysicalPixelsGuard(DPI_AWARENESS_CONTEXT);

impl PhysicalPixelsGuard {
    pub(crate) fn enter() -> Self {
        // SAFETY: Valid built-in Windows DPI awareness context handle.
        let prev =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        Self(prev)
    }
}

impl Drop for PhysicalPixelsGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Restores the calling thread's previous DPI awareness context.
            unsafe {
                let _ = SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

struct OwnedWinHandle(HANDLE);

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Owned kernel handle closed exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn wide_slice_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&ch| ch == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn rect_to_bounds(rect: RECT) -> ControlBounds {
    ControlBounds {
        x: f64::from(rect.left),
        y: f64::from(rect.top),
        width: f64::from((rect.right - rect.left).max(0)),
        height: f64::from((rect.bottom - rect.top).max(0)),
    }
}

unsafe extern "system" fn collect_monitor_cb(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    // SAFETY: `EnumDisplayMonitors` invokes this callback synchronously on the caller's stack.
    let list = &mut *(data as *mut Vec<HMONITOR>);
    list.push(monitor);
    1
}

pub(crate) fn read_raw_displays() -> Result<Vec<RawWindowsDisplay>, String> {
    let _dpi = PhysicalPixelsGuard::enter();
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: Synchronous monitor enumeration passing a valid pointer to `monitors`.
    let ok = unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor_cb),
            std::ptr::from_mut(&mut monitors) as LPARAM,
        )
    };
    if ok == 0 {
        return Err(format!(
            "EnumDisplayMonitors failed: {}",
            io::Error::last_os_error()
        ));
    }
    let mut out = Vec::with_capacity(monitors.len());
    for monitor in monitors {
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` has `cbSize` set for `MONITORINFOEXW`.
        if unsafe { GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast()) } == 0 {
            continue;
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        // SAFETY: `monitor` is a valid `HMONITOR` returned by `EnumDisplayMonitors`.
        let hr = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let dpi = if hr >= 0 && dpi_x > 0 { dpi_x } else { 96 };
        let rc = info.monitorInfo.rcMonitor;
        let width = (rc.right - rc.left).max(0) as u32;
        let height = (rc.bottom - rc.top).max(0) as u32;
        if width == 0 || height == 0 {
            continue;
        }
        out.push(RawWindowsDisplay {
            device_name: wide_slice_to_string(&info.szDevice),
            x: rc.left,
            y: rc.top,
            width,
            height,
            dpi,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    Ok(out)
}

pub(crate) fn native_list_displays() -> Result<Vec<DisplayInfo>, String> {
    let raw = read_raw_displays()?;
    Ok(map_raw_displays(&raw))
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: Valid `DWMWA_CLOAKED` u32 query.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            std::ptr::from_mut(&mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

pub(crate) fn dwm_extended_frame_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: Valid `DWMWA_EXTENDED_FRAME_BOUNDS` `RECT` query.
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            std::ptr::from_mut(&mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    (hr == 0 && rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

fn query_window_title(hwnd: HWND) -> String {
    // SAFETY: Standard Win32 window title query.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize).saturating_add(1)];
    // SAFETY: `buf` has capacity `len + 1`.
    let written = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if written <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..written as usize])
}

fn query_process_exe_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    // SAFETY: Limited read-only process query handle closed by `OwnedWinHandle`.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return String::new();
    }
    let handle = OwnedWinHandle(raw);
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` UTF-16 units for `QueryFullProcessImageNameW`.
    let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return String::new();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&full)
        .to_string()
}

unsafe extern "system" fn collect_window_cb(hwnd: HWND, data: LPARAM) -> i32 {
    // SAFETY: `EnumWindows` invokes synchronously on the caller thread.
    let list = &mut *(data as *mut Vec<RawWindowsWindow>);
    if IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    let mut pid: u32 = 0;
    let thread = GetWindowThreadProcessId(hwnd, &mut pid);
    if thread == 0 || pid == 0 {
        return 1;
    }
    let mut outer = RECT::default();
    if GetWindowRect(hwnd, &mut outer) == 0 {
        return 1;
    }
    let minimized = IsIconic(hwnd) != 0;
    let cloaked = is_window_cloaked(hwnd);
    let extended = dwm_extended_frame_rect(hwnd).map(rect_to_bounds);
    list.push(RawWindowsWindow {
        hwnd: hwnd as usize as u64,
        pid,
        title: query_window_title(hwnd),
        app_id: query_process_exe_name(pid),
        outer_bounds: rect_to_bounds(outer),
        extended_frame_bounds: extended,
        minimized,
        cloaked,
    });
    1
}

pub(crate) fn native_list_windows(
    excluded_hud_hwnds: &[u64],
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    let _dpi = PhysicalPixelsGuard::enter();
    let displays = native_list_displays().unwrap_or_default();
    let mut raw: Vec<RawWindowsWindow> = Vec::new();
    // SAFETY: Synchronous top-level window enumeration.
    if unsafe {
        EnumWindows(
            Some(collect_window_cb),
            std::ptr::from_mut(&mut raw) as LPARAM,
        )
    } == 0
    {
        return Err(format!(
            "EnumWindows failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(filter_and_map_windows(
        raw,
        excluded_hud_hwnds,
        include_minimized,
        &displays,
    ))
}

pub(crate) fn native_foreground_identity(
    excluded_hud_hwnds: &[u64],
) -> Result<ForegroundWindowIdentity, String> {
    let _dpi = PhysicalPixelsGuard::enter();
    // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
    let fg = unsafe { GetForegroundWindow() };
    let fg_u64 = (!fg.is_null()).then_some(fg as usize as u64);
    let windows = native_list_windows(excluded_hud_hwnds, false)?;
    select_foreground_identity(fg_u64, &windows)
}

pub(crate) fn is_monitor_virtual_adapter(device_name: &str) -> bool {
    let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
    dev.cb = size_of::<DISPLAY_DEVICEW>() as u32;
    let target = device_name.trim().trim_start_matches(r"\\.\");
    for idx in 0..64u32 {
        // SAFETY: `dev.cb` is initialized to `size_of::<DISPLAY_DEVICEW>()`.
        if unsafe { EnumDisplayDevicesW(null(), idx, &mut dev, 0) } == 0 {
            break;
        }
        let name = wide_slice_to_string(&dev.DeviceName);
        if name.eq_ignore_ascii_case(device_name)
            || name
                .trim_start_matches(r"\\.\")
                .eq_ignore_ascii_case(target)
        {
            return is_virtual_display_adapter(
                &wide_slice_to_string(&dev.DeviceString),
                &wide_slice_to_string(&dev.DeviceID),
                dev.StateFlags,
            );
        }
    }
    false
}

pub(crate) fn monitor_device_name_for_window(hwnd: HWND) -> String {
    // SAFETY: Resolves the nearest display monitor for `hwnd` and reads its `szDevice`.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return String::new();
    }
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast()) } == 0 {
        return String::new();
    }
    wide_slice_to_string(&info.szDevice)
}
