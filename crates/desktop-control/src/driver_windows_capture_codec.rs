//! RGBA8888 PNG/JPEG frame encoding with aspect-preserving `max_width` resize
//! and async blocking dispatchers for Windows WGC/GDI screen and window capture.

use std::io::Cursor;

use agistack_desktop_surface_protocol::CaptureExclusionMode;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use image::{DynamicImage, ImageFormat, RgbaImage};

#[cfg(target_os = "windows")]
use super::{
    native_capture_frame, native_foreground_identity, native_list_displays, native_list_windows,
};
use crate::driver::{CapturedFrame, DisplayInfo, ForegroundWindowIdentity, WindowInfo};

/// Encodes packed RGBA8888 pixels into a base64 PNG/JPEG [`CapturedFrame`] with
/// optional aspect-preserving `max_width` downscale.
pub fn encode_rgba_captured_frame(
    rgba: &[u8],
    width: u32,
    height: u32,
    max_width: Option<u32>,
    format: Option<&str>,
    display_id: Option<String>,
    window_id: Option<String>,
) -> Result<CapturedFrame, String> {
    let raw_img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "invalid Windows RGBA pixel buffer dimensions".to_string())?;
    let mut dyn_img = DynamicImage::ImageRgba8(raw_img);
    if let Some(mw) = max_width.filter(|&w| w > 0 && w < width) {
        let new_h = ((u64::from(height) * u64::from(mw)) / u64::from(width)).max(1) as u32;
        dyn_img = dyn_img.resize(mw, new_h, image::imageops::FilterType::Triangle);
    }
    let out_w = dyn_img.width();
    let out_h = dyn_img.height();
    let use_jpeg = matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    );
    let mut buf = Cursor::new(Vec::new());
    let mime_type = if use_jpeg {
        DynamicImage::ImageRgb8(dyn_img.to_rgb8())
            .write_to(&mut buf, ImageFormat::Jpeg)
            .map_err(|e| format!("failed encoding Windows JPEG capture: {e}"))?;
        "image/jpeg"
    } else {
        dyn_img
            .write_to(&mut buf, ImageFormat::Png)
            .map_err(|e| format!("failed encoding Windows PNG capture: {e}"))?;
        "image/png"
    };
    Ok(CapturedFrame {
        mime_type: mime_type.into(),
        width: out_w,
        height: out_h,
        data_base64: BASE64_STANDARD.encode(buf.into_inner()),
        display_id,
        window_id,
    })
}

pub(crate) async fn dispatch_list_displays() -> Result<Vec<DisplayInfo>, String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(native_list_displays)
            .await
            .map_err(|e| format!("Windows display enumeration task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(Vec::new())
    }
}

pub(crate) async fn dispatch_list_windows(
    excluded_hud_hwnds: Vec<u64>,
    include_minimized: bool,
) -> Result<Vec<WindowInfo>, String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || {
            native_list_windows(&excluded_hud_hwnds, include_minimized)
        })
        .await
        .map_err(|e| format!("Windows window enumeration task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (excluded_hud_hwnds, include_minimized);
        Ok(Vec::new())
    }
}

pub(crate) async fn dispatch_foreground_identity(
    excluded_hud_hwnds: Vec<u64>,
) -> Result<ForegroundWindowIdentity, String> {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || native_foreground_identity(&excluded_hud_hwnds))
            .await
            .map_err(|e| format!("Windows foreground identity task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = excluded_hud_hwnds;
        Err("Windows foreground identity unavailable on non-Windows target".into())
    }
}

pub(crate) async fn dispatch_capture_frame(
    display_id: Option<&str>,
    window_id: Option<String>,
    max_width: Option<u32>,
    format: Option<&str>,
    excluded_hud_hwnds: Vec<u64>,
    exclusion_mode: CaptureExclusionMode,
) -> Result<CapturedFrame, String> {
    #[cfg(target_os = "windows")]
    {
        let disp = display_id.map(str::to_owned);
        let fmt = format.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            native_capture_frame(
                disp.as_deref(),
                window_id.as_deref(),
                max_width,
                fmt.as_deref(),
                &excluded_hud_hwnds,
                exclusion_mode,
            )
        })
        .await
        .map_err(|e| format!("Windows screen capture task failed: {e}"))?
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            display_id,
            window_id,
            max_width,
            format,
            excluded_hud_hwnds,
            exclusion_mode,
        );
        Err("Windows native capture unavailable on non-Windows target".into())
    }
}
