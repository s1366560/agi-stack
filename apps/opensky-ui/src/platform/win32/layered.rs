//! Win32 layered `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE` surfaces,
//! verified `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` (`NativeVerified`
//! vs `HideFallback`), `DwmFlush` presentation pacing, and per-monitor HiDPI
//! enumeration.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use agistack_desktop_surface_protocol::DisplayRect;
use tiny_skia::Pixmap;
use windows_sys::core::{BOOL, PCWSTR};
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, LPARAM, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowDisplayAffinity, GetWindowLongW,
    SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos, ShowWindow, UpdateLayeredWindow,
    GWL_EXSTYLE, HWND_TOPMOST, MONITORINFOF_PRIMARY, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::platform::{logical_display_dimensions, logical_display_origin};

/// Enables Per-Monitor V2 DPI awareness so Win32 monitor rectangles and layered
/// surfaces map 1:1 to physical display pixels without DWM bitmap scaling.
pub fn enable_per_monitor_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Verified monitor geometry with logical `DisplayRect`, physical monitor
/// origin, and physical work-area rectangle (excluding taskbar).
#[derive(Debug, Clone)]
pub struct Win32Display {
    pub rect: DisplayRect,
    pub physical_origin: (i32, i32),
    pub work_rect: (i32, i32, u32, u32),
}

/// Owned top-down 32-bit premultiplied BGRA DIB section for `UpdateLayeredWindow`.
struct DibSection {
    dc: HDC,
    bitmap: HBITMAP,
    old_obj: *mut c_void,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl DibSection {
    fn create(width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        unsafe {
            let screen_dc = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen_dc);
            if !screen_dc.is_null() {
                ReleaseDC(null_mut(), screen_dc);
            }
            if dc.is_null() {
                return Err("CreateCompatibleDC failed".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut c_void = null_mut();
            let bitmap = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, null_mut(), 0);
            if bitmap.is_null() || bits_ptr.is_null() {
                DeleteDC(dc);
                return Err("CreateDIBSection failed".into());
            }
            let old_obj = SelectObject(dc, bitmap);
            Ok(Self {
                dc,
                bitmap,
                old_obj,
                bits: bits_ptr.cast(),
                width: w,
                height: h,
            })
        }
    }

    fn write_pixmap(&mut self, pixmap: &Pixmap, corner_radius_px: f32) {
        let w = self.width as usize;
        let h = self.height as usize;
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, w * h * 4) };
        let src = pixmap.data();
        let r = corner_radius_px
            .clamp(0.0, (self.width as f32) * 0.5)
            .min((self.height as f32) * 0.5);
        let r_sq = r * r;

        for y in 0..h {
            let py = y as f32 + 0.5;
            let dy = if py < r {
                r - py
            } else if py > (h as f32) - r {
                py - ((h as f32) - r)
            } else {
                0.0
            };
            for x in 0..w {
                let off = (y * w + x) * 4;
                let outside_corner = if dy > 0.0 && r >= 1.0 {
                    let px = x as f32 + 0.5;
                    let dx = if px < r {
                        r - px
                    } else if px > (w as f32) - r {
                        px - ((w as f32) - r)
                    } else {
                        0.0
                    };
                    dx * dx + dy * dy > r_sq
                } else {
                    false
                };
                if outside_corner {
                    dst[off..off + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else {
                    // Convert premultiplied RGBA -> premultiplied BGRA.
                    dst[off] = src[off + 2];
                    dst[off + 1] = src[off + 1];
                    dst[off + 2] = src[off];
                    dst[off + 3] = src[off + 3];
                }
            }
        }
    }
}

impl Drop for DibSection {
    fn drop(&mut self) {
        unsafe {
            if !self.dc.is_null() {
                if !self.old_obj.is_null() {
                    SelectObject(self.dc, self.old_obj);
                }
                if !self.bitmap.is_null() {
                    DeleteObject(self.bitmap);
                }
                DeleteDC(self.dc);
            }
        }
    }
}

/// Owned layered Win32 popup window with verified `WDA_EXCLUDEFROMCAPTURE`.
pub struct Win32LayeredWindow {
    pub hwnd: HWND,
    pub display_id: Option<String>,
    pub capture_excluded: bool,
    pub visible: bool,
    activatable: bool,
    dib: Option<DibSection>,
}

impl Win32LayeredWindow {
    pub fn create(
        class_name: PCWSTR,
        click_through: bool,
        activatable: bool,
        display_id: Option<String>,
    ) -> Result<Self, String> {
        let base_ex = WS_EX_TOOLWINDOW
            | WS_EX_TOPMOST
            | if activatable { 0 } else { WS_EX_NOACTIVATE }
            | if click_through { WS_EX_TRANSPARENT } else { 0 };
        // Windows 10 can fail WDA_EXCLUDEFROMCAPTURE with ERROR_NOT_ENOUGH_MEMORY
        // on a pre-layered window. Create hidden plain popup -> set affinity ->
        // add WS_EX_LAYERED -> verify with GetWindowDisplayAffinity.
        let hwnd = unsafe {
            CreateWindowExW(
                base_ex,
                class_name,
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                null_mut(),
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowExW failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut capture_excluded = false;
        unsafe {
            let set_ok = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) != 0;
            SetLastError(0);
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, (base_ex | WS_EX_LAYERED) as i32);
            let ex_err = GetLastError();
            if ex_err == 0 && (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_LAYERED) != 0 {
                let mut current_affinity = 0_u32;
                if set_ok
                    && GetWindowDisplayAffinity(hwnd, &mut current_affinity) != 0
                    && current_affinity == WDA_EXCLUDEFROMCAPTURE
                {
                    capture_excluded = true;
                }
            }
        }

        Ok(Self {
            hwnd,
            display_id,
            capture_excluded,
            visible: false,
            activatable,
            dib: None,
        })
    }

    pub fn present(&mut self, pixmap: &Pixmap, x: i32, y: i32, corner_radius_px: f32) {
        let w = pixmap.width().max(1);
        let h = pixmap.height().max(1);
        let needs_dib = self
            .dib
            .as_ref()
            .is_none_or(|d| d.width != w || d.height != h);
        if needs_dib {
            self.dib = DibSection::create(w, h).ok();
        }
        let Some(dib) = self.dib.as_mut() else {
            return;
        };
        dib.write_pixmap(pixmap, corner_radius_px);

        let dst_pt = POINT { x, y };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: w as i32,
            cy: h as i32,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &dst_pt,
                &size,
                dib.dc,
                &src_pt,
                0,
                &blend,
                ULW_ALPHA,
            );
            if !self.visible {
                ShowWindow(
                    self.hwnd,
                    if self.activatable {
                        SW_SHOW
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
                let mut swp_flags = SWP_NOMOVE | SWP_NOSIZE;
                if !self.activatable {
                    swp_flags |= SWP_NOACTIVATE;
                }
                SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, swp_flags);
                self.visible = true;
            }
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn hwnd_id(&self) -> u64 {
        self.hwnd as usize as u64
    }
}

impl Drop for Win32LayeredWindow {
    fn drop(&mut self) {
        self.dib = None;
        if !self.hwnd.is_null() {
            unsafe {
                DestroyWindow(self.hwnd);
            }
            self.hwnd = null_mut();
        }
    }
}

/// Flushes DWM composition so cleared HUD surfaces are committed before
/// screen recording captures frame 0.
pub fn dwm_flush() {
    unsafe {
        let _ = DwmFlush();
    }
}

/// Enumerates connected Win32 monitors, physical work areas, and logical
/// `DisplayRect` dimensions with effective per-monitor DPI.
pub fn query_displays() -> Vec<Win32Display> {
    unsafe extern "system" fn enum_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data as *mut Vec<Win32Display>);
        let mut info = MONITORINFOEXW {
            monitorInfo: MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) == 0 {
            return 1;
        }
        let mut dpi_x = 96_u32;
        let mut dpi_y = 96_u32;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = (f64::from(dpi_x.max(96)) / 96.0).clamp(1.0, 4.0);

        let name_len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let dev_name = String::from_utf16_lossy(&info.szDevice[..name_len]);
        let display_id = if dev_name.is_empty() {
            format!("win32-monitor-{}", list.len())
        } else {
            dev_name
        };

        let rc = info.monitorInfo.rcMonitor;
        let work = info.monitorInfo.rcWork;
        let phys_w = (rc.right - rc.left).max(1) as u32;
        let phys_h = (rc.bottom - rc.top).max(1) as u32;
        let (logical_w, logical_h) = logical_display_dimensions(phys_w, phys_h, scale);
        let (logical_x, logical_y) = logical_display_origin(rc.left, rc.top, scale);

        list.push(Win32Display {
            rect: DisplayRect {
                display_id,
                x: logical_x,
                y: logical_y,
                width: logical_w,
                height: logical_h,
                scale_factor: scale,
                primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            },
            physical_origin: (rc.left, rc.top),
            work_rect: (
                work.left,
                work.top,
                (work.right - work.left).max(1) as u32,
                (work.bottom - work.top).max(1) as u32,
            ),
        });
        1
    }

    let mut displays: Vec<Win32Display> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(enum_cb),
            std::ptr::from_mut(&mut displays) as LPARAM,
        );
    }
    if displays.is_empty() {
        displays.push(Win32Display {
            rect: DisplayRect {
                display_id: "win32-monitor-0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            },
            physical_origin: (0, 0),
            work_rect: (0, 0, 1920, 1040),
        });
    } else if !displays.iter().any(|d| d.rect.primary) {
        displays[0].rect.primary = true;
    }
    displays
}
