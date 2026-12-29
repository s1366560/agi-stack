//! macOS native CoreGraphics display/window discovery, weak-linked
//! `ScreenCaptureKit` (`SCContentFilter` HUD exclusion), and Quartz fallback.

use std::ffi::{c_char, c_void, CStr};
use std::ptr;

use super::{
    encode_rgba_captured_frame, filter_and_map_windows, map_raw_displays,
    resolve_macos_capture_target, select_foreground_identity, MacOsCaptureTarget, RawMacDisplay,
    RawMacWindow,
};
use crate::driver::{
    CapturedFrame, ControlBounds, DisplayInfo, ForegroundWindowIdentity, WindowInfo,
};
use crate::driver_macos::cf::{
    dict_bool, dict_f64, dict_i32, dict_string, CFArrayCreate, CFArrayGetCount,
    CFArrayGetValueAtIndex, CFDictionaryGetValue, CFRef, CGPoint, CGRect, CGSize, OwnedCF,
};
use crate::driver_macos::perms::preflight_screen_capture;

const K_CG_WINDOW_LIST_ALL: u32 = 0;
const K_CG_WINDOW_LIST_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_INCLUDING_WINDOW: u32 = 1 << 3;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP: u32 = 1 << 4;
const K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
const K_CG_WINDOW_IMAGE_BEST_RESOLUTION: u32 = 1 << 3;
const K_CG_BITMAP_RGBA_PREMUL_BIG: u32 = (4 << 12) | 1;

extern "C" {
    static kCGWindowNumber: CFRef;
    static kCGWindowOwnerPID: CFRef;
    static kCGWindowLayer: CFRef;
    static kCGWindowAlpha: CFRef;
    static kCGWindowIsOnscreen: CFRef;
    static kCGWindowOwnerName: CFRef;
    static kCGWindowName: CFRef;
    static kCGWindowBounds: CFRef;

    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayIsMain(display: u32) -> u32;
    fn CGDisplayMirrorsDisplay(display: u32) -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayPixelsWide(display: u32) -> usize;
    fn CGDisplayPixelsHigh(display: u32) -> usize;
    fn CGDisplayCopyDisplayMode(display: u32) -> CFRef;
    fn CGDisplayModeGetPixelWidth(mode: CFRef) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: CFRef) -> usize;
    fn CGDisplayModeRelease(mode: CFRef);
    fn CGDisplayCreateImage(display: u32) -> CFRef;

    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFRef;
    fn CGWindowListCreate(option: u32, relative_to: u32) -> CFRef;
    fn CGWindowListCreateImage(
        bounds: CGRect,
        list_option: u32,
        window_id: u32,
        image_option: u32,
    ) -> CFRef;
    fn CGWindowListCreateImageFromArray(
        bounds: CGRect,
        window_array: CFRef,
        image_option: u32,
    ) -> CFRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFRef, rect: *mut CGRect) -> u8;

    fn CGImageGetWidth(image: CFRef) -> usize;
    fn CGImageGetHeight(image: CFRef) -> usize;
    fn CGColorSpaceCreateDeviceRGB() -> CFRef;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CFRef,
        bitmap_info: u32,
    ) -> CFRef;
    fn CGContextDrawImage(ctx: CFRef, rect: CGRect, image: CFRef);

    fn agistack_macos_sc_available() -> bool;
    fn agistack_macos_sc_capture(
        target_display_id: u32,
        target_window_id: u32,
        target_width: u32,
        target_height: u32,
        excluded_ids: *const u32,
        excluded_count: usize,
        out_image: *mut CFRef,
    ) -> i64;
    fn agistack_macos_bundle_id_for_pid(pid: i32, buf: *mut c_char, cap: usize) -> usize;
    fn agistack_macos_frontmost_app(
        out_pid: *mut i32,
        bundle_buf: *mut c_char,
        bundle_cap: usize,
        name_buf: *mut c_char,
        name_cap: usize,
    ) -> bool;
}

pub(crate) fn screen_capture_kit_available() -> bool {
    unsafe { agistack_macos_sc_available() }
}

fn raw_displays() -> Result<Vec<RawMacDisplay>, String> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if status != 0 {
        return Err(format!("CGGetActiveDisplayList failed ({status})"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for &id in &ids[..count.min(ids.len() as u32) as usize] {
        if unsafe { CGDisplayMirrorsDisplay(id) } != 0 {
            continue;
        }
        let bounds = unsafe { CGDisplayBounds(id) };
        let mode = unsafe { CGDisplayCopyDisplayMode(id) };
        let (pixel_width, pixel_height) = if !mode.is_null() {
            let pw = unsafe { CGDisplayModeGetPixelWidth(mode) } as u32;
            let ph = unsafe { CGDisplayModeGetPixelHeight(mode) } as u32;
            unsafe { CGDisplayModeRelease(mode) };
            (pw, ph)
        } else {
            (
                unsafe { CGDisplayPixelsWide(id) } as u32,
                unsafe { CGDisplayPixelsHigh(id) } as u32,
            )
        };
        out.push(RawMacDisplay {
            id,
            x: bounds.origin.x,
            y: bounds.origin.y,
            width_pt: bounds.size.width,
            height_pt: bounds.size.height,
            pixel_width,
            pixel_height,
            primary: unsafe { CGDisplayIsMain(id) } != 0,
        });
    }
    Ok(out)
}

pub(crate) fn native_list_displays() -> Result<Vec<DisplayInfo>, String> {
    Ok(map_raw_displays(&raw_displays()?))
}

fn bundle_id_for_pid(pid: i32) -> Option<String> {
    let mut buf = [0u8; 256];
    let len = unsafe {
        agistack_macos_bundle_id_for_pid(pid, buf.as_mut_ptr().cast::<c_char>(), buf.len())
    };
    (len > 0)
        .then(|| std::str::from_utf8(&buf[..len]).ok().map(str::to_owned))
        .flatten()
}

pub(crate) fn native_list_windows(
    excluded_hud_ids: &[u32],
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    let displays = native_list_displays().unwrap_or_default();
    let opt = if include_minimized {
        K_CG_WINDOW_LIST_ALL | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP
    } else {
        K_CG_WINDOW_LIST_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP
    };
    let Some(list) = OwnedCF::from_raw(unsafe { CGWindowListCopyWindowInfo(opt, 0) }) else {
        return Ok(Vec::new());
    };
    let count = unsafe { CFArrayGetCount(list.0) }.max(0);
    let mut windows = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(list.0, idx) };
        if dict.is_null() {
            continue;
        }
        let Some(wid) = dict_i32(dict, unsafe { kCGWindowNumber }).filter(|&n| n > 0) else {
            continue;
        };
        let Some(pid) = dict_i32(dict, unsafe { kCGWindowOwnerPID }).filter(|&n| n > 0) else {
            continue;
        };
        let bounds_dict = unsafe { CFDictionaryGetValue(dict, kCGWindowBounds) };
        let mut rect = CGRect::default();
        if bounds_dict.is_null()
            || unsafe { CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect) } == 0
        {
            continue;
        }
        windows.push(RawMacWindow {
            window_id: wid as u32,
            pid: pid as u32,
            layer: dict_i32(dict, unsafe { kCGWindowLayer }).unwrap_or(0),
            alpha: dict_f64(dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0),
            on_screen: dict_bool(dict, unsafe { kCGWindowIsOnscreen }).unwrap_or(false),
            owner_name: dict_string(dict, unsafe { kCGWindowOwnerName }).unwrap_or_default(),
            bundle_id: bundle_id_for_pid(pid),
            title: dict_string(dict, unsafe { kCGWindowName }).unwrap_or_default(),
            bounds: ControlBounds {
                x: rect.origin.x,
                y: rect.origin.y,
                width: rect.size.width,
                height: rect.size.height,
            },
        });
    }
    Ok(filter_and_map_windows(
        windows,
        excluded_hud_ids,
        include_minimized,
        &displays,
    ))
}

pub(crate) fn native_foreground_identity(
    excluded_hud_ids: &[u32],
) -> Result<ForegroundWindowIdentity, String> {
    let mut pid = 0i32;
    let mut bundle_buf = [0u8; 256];
    let mut name_buf = [0u8; 256];
    let ok = unsafe {
        agistack_macos_frontmost_app(
            &mut pid,
            bundle_buf.as_mut_ptr().cast::<c_char>(),
            bundle_buf.len(),
            name_buf.as_mut_ptr().cast::<c_char>(),
            name_buf.len(),
        )
    };
    let front_pid = (ok && pid > 0).then_some(pid as u32);
    let front_bundle = unsafe { CStr::from_ptr(bundle_buf.as_ptr().cast::<c_char>()) }
        .to_str()
        .ok()
        .filter(|s| !s.is_empty());
    let front_name = unsafe { CStr::from_ptr(name_buf.as_ptr().cast::<c_char>()) }
        .to_str()
        .ok()
        .filter(|s| !s.is_empty());
    let windows = native_list_windows(excluded_hud_ids, false)?;
    select_foreground_identity(front_pid, front_bundle, front_name, &windows)
        .ok_or_else(|| "macOS foreground window unavailable".into())
}

fn cgimage_to_rgba(image: &OwnedCF) -> Result<(Vec<u8>, u32, u32), String> {
    let width = unsafe { CGImageGetWidth(image.0) };
    let height = unsafe { CGImageGetHeight(image.0) };
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err("macOS CGImage has invalid dimensions".into());
    }
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| "CGImage stride overflow".to_string())?;
    let total = row_bytes
        .checked_mul(height)
        .ok_or_else(|| "CGImage buffer size overflow".to_string())?;
    let mut rgba = vec![0u8; total];
    let color_space = OwnedCF::from_raw(unsafe { CGColorSpaceCreateDeviceRGB() })
        .ok_or_else(|| "CGColorSpaceCreateDeviceRGB failed".to_string())?;
    let ctx = OwnedCF::from_raw(unsafe {
        CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            width,
            height,
            8,
            row_bytes,
            color_space.0,
            K_CG_BITMAP_RGBA_PREMUL_BIG,
        )
    })
    .ok_or_else(|| "CGBitmapContextCreate failed".to_string())?;
    let rect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: width as f64,
            height: height as f64,
        },
    };
    unsafe { CGContextDrawImage(ctx.0, rect, image.0) };
    Ok((rgba, width as u32, height as u32))
}

fn quartz_capture_image(
    target_display: Option<RawMacDisplay>,
    target_window_id: Option<u32>,
    excluded_hud_ids: &[u32],
) -> Result<OwnedCF, String> {
    if let Some(wid) = target_window_id {
        let null_rect = CGRect {
            origin: CGPoint {
                x: f64::INFINITY,
                y: f64::INFINITY,
            },
            size: CGSize {
                width: 0.0,
                height: 0.0,
            },
        };
        return OwnedCF::from_raw(unsafe {
            CGWindowListCreateImage(
                null_rect,
                K_CG_WINDOW_LIST_INCLUDING_WINDOW,
                wid,
                K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING | K_CG_WINDOW_IMAGE_BEST_RESOLUTION,
            )
        })
        .ok_or_else(|| format!("Quartz window capture failed for CGWindowID {wid}"));
    }

    let display = target_display.ok_or_else(|| "no active macOS display".to_string())?;
    if !excluded_hud_ids.is_empty() {
        let id_list =
            OwnedCF::from_raw(unsafe { CGWindowListCreate(K_CG_WINDOW_LIST_ON_SCREEN_ONLY, 0) })
                .ok_or_else(|| {
                    "CGWindowListCreate failed during HUD-excluded capture".to_string()
                })?;
        let count = unsafe { CFArrayGetCount(id_list.0) }.max(0);
        let mut kept: Vec<CFRef> = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let val = unsafe { CFArrayGetValueAtIndex(id_list.0, idx) };
            if !excluded_hud_ids.contains(&(val as usize as u32)) {
                kept.push(val);
            }
        }
        let filtered = OwnedCF::from_raw(unsafe {
            CFArrayCreate(ptr::null(), kept.as_ptr(), kept.len() as isize, ptr::null())
        })
        .ok_or_else(|| "CFArrayCreate failed during HUD-excluded capture".to_string())?;
        let rect = CGRect {
            origin: CGPoint {
                x: display.x,
                y: display.y,
            },
            size: CGSize {
                width: display.width_pt,
                height: display.height_pt,
            },
        };
        return OwnedCF::from_raw(unsafe {
            CGWindowListCreateImageFromArray(rect, filtered.0, K_CG_WINDOW_IMAGE_BEST_RESOLUTION)
        })
        .ok_or_else(|| {
            format!(
                "Quartz HUD-excluded capture failed for display {}",
                display.id
            )
        });
    }
    OwnedCF::from_raw(unsafe { CGDisplayCreateImage(display.id) })
        .ok_or_else(|| format!("CGDisplayCreateImage failed for display {}", display.id))
}

pub(crate) fn native_capture_frame(
    display_id: Option<&str>,
    effective_window_id: Option<&str>,
    max_width: Option<u32>,
    format: Option<&str>,
    excluded_hud_ids: &[u32],
) -> Result<CapturedFrame, String> {
    if !preflight_screen_capture() {
        return Err("macOS Screen Recording permission is not granted".into());
    }
    let displays = if effective_window_id.is_none() {
        raw_displays()?
    } else {
        Vec::new()
    };
    let target = resolve_macos_capture_target(display_id, effective_window_id, &displays)?;
    let (target_display, target_wid) = match target {
        MacOsCaptureTarget::Window(wid) => (None, Some(wid)),
        MacOsCaptureTarget::Display(d) => (Some(d), None),
    };

    let mut sc_img: CFRef = ptr::null();
    let cg_image = if screen_capture_kit_available() {
        let (did, tw, th) = if target_wid.is_some() {
            (0, 0, 0)
        } else {
            let d = target_display.ok_or_else(|| "no active macOS display".to_string())?;
            (d.id, d.pixel_width, d.pixel_height)
        };
        let status = unsafe {
            agistack_macos_sc_capture(
                did,
                target_wid.unwrap_or(0),
                tw,
                th,
                excluded_hud_ids.as_ptr(),
                excluded_hud_ids.len(),
                &mut sc_img,
            )
        };
        if status == 0 && !sc_img.is_null() {
            OwnedCF(sc_img)
        } else {
            quartz_capture_image(target_display, target_wid, excluded_hud_ids)?
        }
    } else {
        quartz_capture_image(target_display, target_wid, excluded_hud_ids)?
    };

    let (rgba, width, height) = cgimage_to_rgba(&cg_image)?;
    let out_display_id = if target_wid.is_some() {
        display_id.map(str::to_owned)
    } else {
        target_display.map(|d| d.id.to_string())
    };
    encode_rgba_captured_frame(
        &rgba,
        width,
        height,
        max_width,
        format,
        out_display_id,
        target_wid.map(|w| w.to_string()),
    )
}
