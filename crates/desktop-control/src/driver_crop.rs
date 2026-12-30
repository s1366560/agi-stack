//! Cropping helper for base64-encoded [`CapturedFrame`] payloads.

use std::io::Cursor;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use image::ImageFormat;

use super::{CapturedFrame, ControlBounds};

/// Crops a base64-encoded PNG/JPEG [`CapturedFrame`] to `region`.
pub fn crop_captured_frame(
    frame: &CapturedFrame,
    region: ControlBounds,
    format: Option<&str>,
) -> Result<CapturedFrame, String> {
    let ControlBounds {
        x,
        y,
        width,
        height,
    } = region;
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || x < 0.0
        || y < 0.0
        || width <= 0.0
        || height <= 0.0
    {
        return Err("crop rectangle must have finite non-negative origin and positive size".into());
    }
    let raw = BASE64_STANDARD
        .decode(frame.data_base64.trim())
        .map_err(|e| format!("invalid base64 image frame: {e}"))?;
    let img = image::load_from_memory(&raw)
        .map_err(|e| format!("failed to decode capture frame: {e}"))?;
    let cx = x.floor() as u32;
    let cy = y.floor() as u32;
    if cx >= img.width() || cy >= img.height() {
        return Err("crop origin lies outside captured frame bounds".into());
    }
    let cw = (width.round() as u32).min(img.width().saturating_sub(cx));
    let ch = (height.round() as u32).min(img.height().saturating_sub(cy));
    if cw == 0 || ch == 0 {
        return Err("cropped frame has zero area".into());
    }
    let cropped = img.crop_imm(cx, cy, cw, ch);
    let use_jpeg = matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    );
    let mut out = Cursor::new(Vec::new());
    let (img_fmt, mime_type) = if use_jpeg {
        (ImageFormat::Jpeg, "image/jpeg")
    } else {
        (ImageFormat::Png, "image/png")
    };
    cropped
        .write_to(&mut out, img_fmt)
        .map_err(|e| format!("failed to encode cropped frame: {e}"))?;
    Ok(CapturedFrame {
        mime_type: mime_type.into(),
        width: cw,
        height: ch,
        data_base64: BASE64_STANDARD.encode(out.into_inner()),
        display_id: frame.display_id.clone(),
        window_id: frame.window_id.clone(),
    })
}
