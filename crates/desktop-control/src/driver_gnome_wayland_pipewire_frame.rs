//! Fixed-path `gst-launch-1.0` PipeWire single-frame capture, bounded stderr
//! diagnostics, and strict self-framing PNG stream reader for GNOME Wayland `ScreenCast`.

use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::process::Stdio;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use image::ImageFormat;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::timeout;

use crate::driver::CapturedFrame;
use crate::linux_detect::{EnvSnapshot, SystemLinuxCommandRunner, GNOME_WAYLAND_ENV_ALLOWLIST};

const PIPEWIRE_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(150);
pub(crate) const MAX_PIPEWIRE_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_GST_STDERR_BYTES: usize = 4 * 1024;

/// Builds the exact fixed-argument `gst-launch-1.0` PipeWire single-frame PNG pipeline.
pub(crate) fn build_gst_pipewire_capture_args(
    node_id: u32,
    pipewire_serial: Option<u64>,
) -> Vec<String> {
    let target = match pipewire_serial {
        Some(serial) => format!("target-object={serial}"),
        None => format!("path={node_id}"),
    };
    [
        "-q",
        "pipewiresrc",
        "fd=0",
        &target,
        "num-buffers=1",
        "keepalive-time=250",
        "!",
        "videoconvert",
        "!",
        "pngenc",
        "compression-level=1",
        "!",
        "fdsink",
        "fd=1",
        "sync=false",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Formats a PipeWire capture error with bounded `gst-launch-1.0` stderr context when available.
pub(crate) fn format_pipewire_capture_error(base: &str, stderr_bytes: &[u8]) -> String {
    let bounded = &stderr_bytes[..stderr_bytes.len().min(MAX_GST_STDERR_BYTES)];
    let detail = String::from_utf8_lossy(bounded).trim().to_string();
    if detail.is_empty() {
        base.to_string()
    } else {
        format!("{base} (gst-launch-1.0 stderr: {detail})")
    }
}

/// Reads exactly one self-framed PNG image from an async stream with strict
/// signature, `IHDR`, and byte-cap validation.
pub(crate) async fn read_single_png_frame(
    input: &mut (impl AsyncRead + Unpin),
) -> Result<(Vec<u8>, u32, u32), String> {
    let mut bytes = vec![0u8; 8];
    input
        .read_exact(&mut bytes)
        .await
        .map_err(|e| format!("PipeWire PNG signature read failed: {e}"))?;
    if bytes != b"\x89PNG\r\n\x1a\n" {
        return Err("PipeWire stream emitted invalid PNG signature".into());
    }
    let (mut width, mut height) = (0u32, 0u32);
    loop {
        let mut hdr = [0u8; 8];
        input
            .read_exact(&mut hdr)
            .await
            .map_err(|e| format!("PipeWire PNG chunk header read failed: {e}"))?;
        let chunk_len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let tag = &hdr[4..8];
        if (bytes.len() == 8) != (tag == b"IHDR") || (tag == b"IHDR" && chunk_len != 13) {
            return Err("PipeWire PNG stream has invalid IHDR header".into());
        }
        let end = bytes
            .len()
            .checked_add(8)
            .and_then(|n| n.checked_add(chunk_len))
            .and_then(|n| n.checked_add(4))
            .filter(|&n| n <= MAX_PIPEWIRE_FRAME_BYTES)
            .ok_or_else(|| "PipeWire PNG frame exceeded maximum byte cap".to_string())?;
        bytes.extend_from_slice(&hdr);
        let payload_start = bytes.len();
        bytes.resize(end, 0);
        input
            .read_exact(&mut bytes[payload_start..])
            .await
            .map_err(|e| format!("PipeWire PNG chunk payload read failed: {e}"))?;
        if tag == b"IHDR" {
            width = u32::from_be_bytes([
                bytes[payload_start],
                bytes[payload_start + 1],
                bytes[payload_start + 2],
                bytes[payload_start + 3],
            ]);
            height = u32::from_be_bytes([
                bytes[payload_start + 4],
                bytes[payload_start + 5],
                bytes[payload_start + 6],
                bytes[payload_start + 7],
            ]);
            if width == 0
                || height == 0
                || u64::from(width) * u64::from(height) > (MAX_PIPEWIRE_FRAME_BYTES / 4) as u64
            {
                return Err(format!(
                    "PipeWire PNG frame has invalid geometry {width}x{height}"
                ));
            }
        }
        if tag == b"IEND" {
            return Ok((bytes, width, height));
        }
    }
}

fn encode_pipewire_frame_blocking(
    png_bytes: Vec<u8>,
    width: u32,
    height: u32,
    display_id: Option<String>,
    window_id: Option<String>,
    format: Option<String>,
) -> Result<CapturedFrame, String> {
    let use_jpeg = matches!(
        format.as_deref().map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    );
    if use_jpeg {
        let img = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png)
            .map_err(|e| format!("failed decoding PipeWire PNG frame for JPEG: {e}"))?;
        let mut out = Cursor::new(Vec::new());
        img.to_rgb8()
            .write_to(&mut out, ImageFormat::Jpeg)
            .map_err(|e| format!("failed encoding PipeWire JPEG frame: {e}"))?;
        Ok(CapturedFrame {
            mime_type: "image/jpeg".into(),
            width,
            height,
            data_base64: BASE64_STANDARD.encode(out.into_inner()),
            display_id,
            window_id,
        })
    } else {
        Ok(CapturedFrame {
            mime_type: "image/png".into(),
            width,
            height,
            data_base64: BASE64_STANDARD.encode(png_bytes),
            display_id,
            window_id,
        })
    }
}

/// Captures a single frame from an authorized PipeWire remote fd via fixed-path
/// `gst-launch-1.0` with `env_clear()`, bounded stderr diagnostics, and blocking
/// pool transcoding.
pub(crate) async fn capture_single_pipewire_frame(
    env: &EnvSnapshot,
    remote_fd: OwnedFd,
    node_id: u32,
    pipewire_serial: Option<u64>,
    display_id: Option<&str>,
    window_id: Option<&str>,
    format: Option<&str>,
) -> Result<CapturedFrame, String> {
    let gst_path =
        SystemLinuxCommandRunner::resolve_fixed_binary("gst-launch-1.0").map_err(|_| {
            "PipeWire single-frame capture requires fixed-path 'gst-launch-1.0' with pipewiresrc"
                .to_string()
        })?;
    let args = build_gst_pipewire_capture_args(node_id, pipewire_serial);
    let mut cmd = tokio::process::Command::new(gst_path);
    cmd.env_clear();
    for (k, v) in env.allowlisted_env(GNOME_WAYLAND_ENV_ALLOWLIST) {
        cmd.env(k, v);
    }
    cmd.args(&args)
        .stdin(Stdio::from(remote_fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed spawning PipeWire capture helper 'gst-launch-1.0': {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "PipeWire capture helper missing stdout pipe".to_string())?;
    let stderr_task = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let mut kept = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let remaining = MAX_GST_STDERR_BYTES.saturating_sub(kept.len());
                        if remaining > 0 {
                            kept.extend_from_slice(&chunk[..n.min(remaining)]);
                        }
                    }
                }
            }
            kept
        })
    });

    let frame_res = timeout(PIPEWIRE_FRAME_TIMEOUT, read_single_png_frame(&mut stdout)).await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    let stderr_bytes = match stderr_task {
        Some(handle) => timeout(STDERR_DRAIN_TIMEOUT, handle)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        None => Vec::new(),
    };

    let (png_bytes, width, height) = match frame_res {
        Ok(Ok(frame)) => frame,
        Ok(Err(err)) => return Err(format_pipewire_capture_error(&err, &stderr_bytes)),
        Err(_) => {
            return Err(format_pipewire_capture_error(
                "PipeWire single-frame capture timed out",
                &stderr_bytes,
            ));
        }
    };

    let display_owned = display_id.map(str::to_owned);
    let window_owned = window_id.map(str::to_owned);
    let format_owned = format.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        encode_pipewire_frame_blocking(
            png_bytes,
            width,
            height,
            display_owned,
            window_owned,
            format_owned,
        )
    })
    .await
    .map_err(|e| format!("PipeWire frame encode worker failed: {e}"))?
}
