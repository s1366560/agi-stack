//! Native Win32 `WDA_EXCLUDEFROMCAPTURE` verification, temporary HideFallback
//! guard (`DwmFlush`), GDI `BitBlt` fallback, and unified WGC/GDI frame capture.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::null_mut;

use agistack_desktop_surface_protocol::CaptureExclusionMode;
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, ShowWindow,
    SW_HIDE, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

use super::enum_native::{
    dwm_extended_frame_rect, is_monitor_virtual_adapter, monitor_device_name_for_window,
    read_raw_displays, PhysicalPixelsGuard,
};
use super::wgc_com::WgcError;
use super::wgc_native::{capture_monitor_wgc, probe_wgc_available};
use super::{
    encode_rgba_captured_frame, format_windows_hwnd, map_raw_displays, parse_windows_hwnd,
    select_windows_capture_plan, WindowsCaptureBackend, WindowsHudCaptureAction,
};
use crate::driver::CapturedFrame;

fn verify_all_hud_wda_excluded(hwnds: &[u64]) -> bool {
    for &raw_id in hwnds {
        let hwnd = raw_id as usize as HWND;
        if hwnd.is_null() {
            continue;
        }
        // SAFETY: `IsWindow`, `IsWindowVisible`, and `GetWindowDisplayAffinity` are read-only probes.
        unsafe {
            if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) == 0 {
                continue;
            }
            let mut actual: u32 = WDA_NONE;
            if GetWindowDisplayAffinity(hwnd, &mut actual) == 0 || actual != WDA_EXCLUDEFROMCAPTURE
            {
                return false;
            }
        }
    }
    true
}

/// RAII HideFallback guard hiding registered HUD HWNDs before pixel readback
/// and restoring them unconditionally on drop without stealing focus.
struct HudTempHideGuard {
    hidden: Vec<HWND>,
}

impl HudTempHideGuard {
    fn hide(hwnds: &[u64]) -> Self {
        let mut hidden = Vec::new();
        for &raw_id in hwnds {
            let hwnd = raw_id as usize as HWND;
            if hwnd.is_null() {
                continue;
            }
            // SAFETY: Hides only registered companion HUD HWNDs temporarily during capture.
            unsafe {
                if IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    hidden.push(hwnd);
                }
            }
        }
        if !hidden.is_empty() {
            // SAFETY: Waits for DWM composition commit so hidden HUD frames are cleared.
            unsafe {
                let _ = DwmFlush();
            }
        }
        Self { hidden }
    }
}

impl Drop for HudTempHideGuard {
    fn drop(&mut self) {
        for &hwnd in &self.hidden {
            // SAFETY: Restores HUD HWNDs without stealing focus.
            unsafe {
                if IsWindow(hwnd) != 0 {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
    }
}

struct GdiDib {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev_obj: HGDIOBJ,
    bits: *mut u8,
    len: usize,
}

impl Drop for GdiDib {
    fn drop(&mut self) {
        // SAFETY: Releases owned GDI resources in reverse creation order.
        unsafe {
            if !self.prev_obj.is_null() {
                let _ = SelectObject(self.mem_dc, self.prev_obj);
            }
            if !self.bitmap.is_null() {
                let _ = DeleteObject(self.bitmap);
            }
            if !self.mem_dc.is_null() {
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.screen_dc.is_null() {
                let _ = ReleaseDC(null_mut(), self.screen_dc);
            }
        }
    }
}

fn gdi_capture_rect(
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .filter(|&n| n > 0 && n <= i32::MAX as usize)
        .ok_or_else(|| "Windows GDI capture dimensions invalid or overflow".to_string())?;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: Standard Win32 screen DC + top-down DIB section allocation cleaned by `GdiDib::drop`.
    let dib = unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err(format!("GetDC failed: {}", io::Error::last_os_error()));
        }
        let mut dib = GdiDib {
            screen_dc,
            mem_dc: null_mut(),
            bitmap: null_mut(),
            prev_obj: null_mut(),
            bits: null_mut(),
            len,
        };
        dib.mem_dc = CreateCompatibleDC(dib.screen_dc);
        if dib.mem_dc.is_null() {
            return Err(format!(
                "CreateCompatibleDC failed: {}",
                io::Error::last_os_error()
            ));
        }
        let mut raw_bits: *mut c_void = null_mut();
        dib.bitmap = CreateDIBSection(
            dib.screen_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut raw_bits,
            null_mut(),
            0,
        );
        if dib.bitmap.is_null() || raw_bits.is_null() {
            return Err(format!(
                "CreateDIBSection failed: {}",
                io::Error::last_os_error()
            ));
        }
        dib.bits = raw_bits.cast();
        dib.prev_obj = SelectObject(dib.mem_dc, dib.bitmap);
        if dib.prev_obj.is_null() {
            return Err("SelectObject failed for GDI capture DIB".into());
        }
        if BitBlt(
            dib.mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            dib.screen_dc,
            origin_x,
            origin_y,
            SRCCOPY | CAPTUREBLT,
        ) == 0
            || GdiFlush() == 0
        {
            return Err(format!("BitBlt failed: {}", io::Error::last_os_error()));
        }
        dib
    };
    // SAFETY: `GdiFlush` completed the blit into our private DIB buffer of length `dib.len`.
    let mut data = unsafe { std::slice::from_raw_parts(dib.bits, dib.len).to_vec() };
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    Ok(data)
}

pub(crate) fn probe_capture_ready() -> (bool, bool) {
    let _dpi = PhysicalPixelsGuard::enter();
    // A capability probe must not blit even one pixel. The actual capture
    // still checks for secure desktops and excluded targets at point of use.
    // SAFETY: release the same DC on this thread, without reading its contents.
    let gdi_ok = unsafe {
        let dc = GetDC(null_mut());
        if !dc.is_null() {
            let _ = ReleaseDC(null_mut(), dc);
        }
        !dc.is_null()
    };
    let wgc_ok = probe_wgc_available();
    (gdi_ok || wgc_ok, wgc_ok)
}

struct CaptureTarget {
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    single_display: bool,
    device_name: String,
    resolved_display: Option<String>,
    resolved_window: Option<String>,
}

fn resolve_capture_target(
    display_id: Option<&str>,
    window_id: Option<&str>,
) -> Result<CaptureTarget, String> {
    if let Some(raw_wid) = window_id {
        let hwnd_u64 = parse_windows_hwnd(raw_wid)
            .ok_or_else(|| format!("invalid Windows HWND '{raw_wid}' for capture"))?;
        let hwnd = hwnd_u64 as usize as HWND;
        // SAFETY: Read-only window state and bounds probes.
        let valid = unsafe { IsWindow(hwnd) != 0 && IsIconic(hwnd) == 0 };
        if !valid {
            return Err(format!(
                "Windows capture target '{raw_wid}' is minimized or closed"
            ));
        }
        let rect = dwm_extended_frame_rect(hwnd)
            .or_else(|| {
                let mut r = RECT::default();
                (unsafe { GetWindowRect(hwnd, &mut r) } != 0).then_some(r)
            })
            .ok_or_else(|| format!("failed reading bounds for Windows HWND '{raw_wid}'"))?;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return Err(format!("Windows HWND '{raw_wid}' has zero area"));
        }
        return Ok(CaptureTarget {
            origin_x: rect.left,
            origin_y: rect.top,
            width,
            height,
            single_display: false,
            device_name: monitor_device_name_for_window(hwnd),
            resolved_display: None,
            resolved_window: Some(format_windows_hwnd(hwnd_u64)),
        });
    }

    let raw_displays = read_raw_displays()?;
    let mapped = map_raw_displays(&raw_displays);
    let selected = if let Some(req_did) = display_id.map(str::trim).filter(|s| !s.is_empty()) {
        mapped
            .iter()
            .find(|d| d.id.eq_ignore_ascii_case(req_did) || d.name.eq_ignore_ascii_case(req_did))
            .ok_or_else(|| format!("Windows display '{req_did}' not found"))?
    } else {
        mapped
            .iter()
            .find(|d| d.primary)
            .or_else(|| mapped.first())
            .ok_or_else(|| "no active Windows displays found".to_string())?
    };
    let device_name = raw_displays
        .iter()
        .find(|r| {
            r.x == selected.x
                && r.y == selected.y
                && r.width == selected.width
                && r.height == selected.height
        })
        .map(|r| r.device_name.clone())
        .unwrap_or_default();
    Ok(CaptureTarget {
        origin_x: selected.x,
        origin_y: selected.y,
        width: selected.width,
        height: selected.height,
        single_display: true,
        device_name,
        resolved_display: Some(selected.id.clone()),
        resolved_window: None,
    })
}

pub(crate) fn native_capture_frame(
    display_id: Option<&str>,
    window_id: Option<&str>,
    max_width: Option<u32>,
    format: Option<&str>,
    excluded_hud_hwnds: &[u64],
    exclusion_mode: CaptureExclusionMode,
) -> Result<CapturedFrame, String> {
    let _dpi = PhysicalPixelsGuard::enter();
    let target = resolve_capture_target(display_id, window_id)?;
    let virtual_adapter =
        !target.device_name.is_empty() && is_monitor_virtual_adapter(&target.device_name);
    let all_wda_ok = verify_all_hud_wda_excluded(excluded_hud_hwnds);
    let plan = select_windows_capture_plan(
        target.single_display,
        virtual_adapter,
        true,
        excluded_hud_hwnds.len(),
        all_wda_ok,
        exclusion_mode,
    );
    let _hide_guard = (plan.hud_action == WindowsHudCaptureAction::HideFallback)
        .then(|| HudTempHideGuard::hide(excluded_hud_hwnds));

    let rgba = match plan.backend {
        WindowsCaptureBackend::Wgc => {
            match capture_monitor_wgc(
                target.origin_x,
                target.origin_y,
                target.width,
                target.height,
            ) {
                Ok(px) => px,
                Err(WgcError::Protected) => {
                    return Err("Windows WGC capture refused: protected content detected".into());
                }
                Err(WgcError::Unsupported(reason)) | Err(WgcError::Failed(reason)) => {
                    tracing::debug!(
                        reason = %reason,
                        "Windows WGC capture unavailable; falling back to GDI BitBlt"
                    );
                    gdi_capture_rect(
                        target.origin_x,
                        target.origin_y,
                        target.width,
                        target.height,
                    )
                    .map_err(|gdi_err| {
                        format!("Windows GDI fallback failed after WGC ({reason}): {gdi_err}")
                    })?
                }
            }
        }
        WindowsCaptureBackend::Gdi => gdi_capture_rect(
            target.origin_x,
            target.origin_y,
            target.width,
            target.height,
        )?,
    };
    drop(_hide_guard);

    encode_rgba_captured_frame(
        &rgba,
        target.width,
        target.height,
        max_width,
        format,
        target.resolved_display,
        target.resolved_window,
    )
}
