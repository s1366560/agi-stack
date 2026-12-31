//! macOS capture pixel encoding (PNG/JPEG with optional downscaling) and
//! `/usr/sbin/screencapture` CLI fallback helper.

use std::io::Cursor;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use image::{DynamicImage, ImageFormat, RgbaImage};

use super::{build_screencapture_args, SCREENCAPTURE_BIN};
use crate::driver::CapturedFrame;
use crate::process_guard::run_clean_command_output;

pub(crate) fn is_jpeg_format(format: Option<&str>) -> bool {
    matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    )
}

pub(crate) async fn capture_via_screencapture_cli(
    display_id: Option<&str>,
    effective_window_id: Option<String>,
    format: Option<&str>,
) -> Result<CapturedFrame, String> {
    let use_jpeg = is_jpeg_format(format);
    let ext = if use_jpeg { "jpg" } else { "png" };
    let tmp = std::env::temp_dir().join(format!("agistack-cap-{}.{ext}", uuid::Uuid::new_v4()));
    let tmp_str = tmp.to_string_lossy().to_string();
    let args =
        build_screencapture_args(display_id, effective_window_id.as_deref(), format, &tmp_str)?;
    let path = Path::new(SCREENCAPTURE_BIN);
    let available = tokio::fs::metadata(path)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false);
    if !available {
        return Err("screencapture unavailable".into());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_clean_command_output(path, &arg_refs).await?;
    let bytes = tokio::fs::read(&tmp).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    if !output.status.success() {
        return Err("screencapture failed".into());
    }
    let bytes = bytes.map_err(|e| format!("failed reading capture output: {e}"))?;
    let img = image::load_from_memory(&bytes)
        .map_err(|e| format!("failed decoding macOS capture frame: {e}"))?;
    Ok(CapturedFrame {
        mime_type: if use_jpeg { "image/jpeg" } else { "image/png" }.into(),
        width: img.width(),
        height: img.height(),
        data_base64: BASE64_STANDARD.encode(bytes),
        display_id: display_id.map(str::to_owned),
        window_id: effective_window_id,
    })
}

/// Encodes packed RGBA8888 pixels into a [`CapturedFrame`] (PNG or JPEG),
/// optionally downscaling to `max_width` while preserving aspect ratio.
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
        .ok_or_else(|| "invalid macOS RGBA pixel buffer dimensions".to_string())?;
    let mut dyn_img = DynamicImage::ImageRgba8(raw_img);
    if let Some(mw) = max_width.filter(|&w| w > 0 && w < width) {
        let new_h = ((u64::from(height) * u64::from(mw)) / u64::from(width)).max(1) as u32;
        dyn_img = dyn_img.resize(mw, new_h, image::imageops::FilterType::Triangle);
    }
    let out_w = dyn_img.width();
    let out_h = dyn_img.height();
    let use_jpeg = is_jpeg_format(format);
    let mut buf = Cursor::new(Vec::new());
    let mime_type = if use_jpeg {
        DynamicImage::ImageRgb8(dyn_img.to_rgb8())
            .write_to(&mut buf, ImageFormat::Jpeg)
            .map_err(|e| format!("failed encoding macOS JPEG capture: {e}"))?;
        "image/jpeg"
    } else {
        dyn_img
            .write_to(&mut buf, ImageFormat::Png)
            .map_err(|e| format!("failed encoding macOS PNG capture: {e}"))?;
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
