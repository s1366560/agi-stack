//! Async `zbus` client for `org.kde.KWin.ScreenShot2` over a sealed `pipe2`
//! file descriptor plus QImage pixel-format decoding and encoding helpers.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::fs::FileTypeExt as _;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use image::{DynamicImage, ImageFormat, RgbaImage};
use tokio::time::timeout;
use zbus::address::transport::UnixSocket;
use zbus::address::Transport;
use zbus::connection::Builder;
use zbus::{Address, Connection, Fd, OwnedVariant, Variant};

use super::{
    KdeRawScreenshot, KdeScreenshotBackend, KdeScreenshotMetadata, KWIN_SCREENSHOT2_INTERFACE,
    KWIN_SCREENSHOT2_PATH, KWIN_SCREENSHOT2_SERVICE, QIMAGE_FORMAT_ARGB32,
    QIMAGE_FORMAT_ARGB32_PREMULTIPLIED, QIMAGE_FORMAT_RGB32, QIMAGE_FORMAT_RGBA8888,
    QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED, QIMAGE_FORMAT_RGBX8888,
};
use crate::driver::CapturedFrame;
use crate::linux_detect::EnvSnapshot;

const KWIN_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const KWIN_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_KWIN_FRAME_BYTES: usize = 128 * 1024 * 1024;
const PIPE_POLL_SLICE_MS: libc::c_int = 50;

pub(crate) fn validate_kwin_layout(
    meta: &KdeScreenshotMetadata,
) -> Result<(usize, usize, usize), String> {
    if !meta.scale.is_finite() || meta.scale <= 0.0 {
        return Err(format!(
            "KWin ScreenShot2 returned invalid scale {}",
            meta.scale
        ));
    }
    let width = usize::try_from(meta.width).map_err(|_| "KWin frame width overflow".to_string())?;
    let height =
        usize::try_from(meta.height).map_err(|_| "KWin frame height overflow".to_string())?;
    let stride =
        usize::try_from(meta.stride).map_err(|_| "KWin frame stride overflow".to_string())?;
    if width == 0 || height == 0 {
        return Err(format!(
            "KWin ScreenShot2 returned empty geometry {}x{}",
            meta.width, meta.height
        ));
    }
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| "KWin frame row size overflow".to_string())?;
    if stride < row_bytes {
        return Err(format!(
            "KWin ScreenShot2 stride {stride} is smaller than row width {row_bytes}"
        ));
    }
    let total = stride
        .checked_mul(height)
        .ok_or_else(|| "KWin frame byte length overflow".to_string())?;
    if total > MAX_KWIN_FRAME_BYTES {
        return Err(format!(
            "KWin ScreenShot2 frame exceeds cap ({total} > {MAX_KWIN_FRAME_BYTES} bytes)"
        ));
    }
    Ok((row_bytes, stride, total))
}

fn unpremultiply_rgba(pixel: &mut [u8]) {
    let alpha = u16::from(pixel[3]);
    if alpha == 0 {
        pixel[..3].fill(0);
    } else if alpha != 255 {
        for ch in &mut pixel[..3] {
            *ch = ((u16::from(*ch) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

/// Decodes a raw KWin `ScreenShot2` QImage buffer (with arbitrary row stride)
/// into a tightly packed straight-alpha [`RgbaImage`].
pub(crate) fn decode_kwin_raw_frame(raw: KdeRawScreenshot) -> Result<RgbaImage, String> {
    let KdeRawScreenshot { meta, mut pixels } = raw;
    let (row_bytes, stride, expected_len) = validate_kwin_layout(&meta)?;
    if pixels.len() != expected_len {
        return Err(format!(
            "KWin ScreenShot2 frame byte count mismatch: got {}, expected {expected_len}",
            pixels.len()
        ));
    }
    if stride != row_bytes {
        let height = meta.height as usize;
        let mut packed = Vec::with_capacity(row_bytes * height);
        for y in 0..height {
            let start = y * stride;
            packed.extend_from_slice(&pixels[start..start + row_bytes]);
        }
        pixels = packed;
    }

    match meta.format {
        QIMAGE_FORMAT_RGB32 => {
            for px in pixels.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                px[3] = 255;
            }
        }
        QIMAGE_FORMAT_ARGB32 => {
            for px in pixels.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        QIMAGE_FORMAT_ARGB32_PREMULTIPLIED => {
            for px in pixels.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                unpremultiply_rgba(px);
            }
        }
        QIMAGE_FORMAT_RGBX8888 => {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        QIMAGE_FORMAT_RGBA8888 => {}
        QIMAGE_FORMAT_RGBA8888_PREMULTIPLIED => {
            for px in pixels.as_chunks_mut::<4>().0 {
                unpremultiply_rgba(px);
            }
        }
        other => {
            return Err(format!(
                "KWin ScreenShot2 returned unsupported QImage pixel format {other}"
            ));
        }
    }

    RgbaImage::from_raw(meta.width, meta.height, pixels)
        .ok_or_else(|| "failed assembling RgbaImage from KWin ScreenShot2 pixels".into())
}

/// Encodes an [`RgbaImage`] (with optional aspect-preserving `max_width`
/// downscaling) into a base64 PNG or JPEG [`CapturedFrame`].
pub(crate) fn encode_kwin_captured_frame(
    mut img: RgbaImage,
    max_width: Option<u32>,
    format: Option<&str>,
    display_id: Option<&str>,
    window_id: Option<&str>,
) -> Result<CapturedFrame, String> {
    if let Some(mw) = max_width.filter(|&w| w > 0 && img.width() > w) {
        let new_h =
            ((u64::from(img.height()) * u64::from(mw)) / u64::from(img.width())).max(1) as u32;
        img = image::imageops::resize(&img, mw, new_h, image::imageops::FilterType::Triangle);
    }
    let width = img.width();
    let height = img.height();
    let use_jpeg = matches!(
        format.map(str::to_ascii_lowercase).as_deref(),
        Some("jpeg" | "jpg")
    );
    let mut out = Cursor::new(Vec::new());
    let mime_type = if use_jpeg {
        DynamicImage::ImageRgba8(img)
            .to_rgb8()
            .write_to(&mut out, ImageFormat::Jpeg)
            .map_err(|e| format!("failed encoding KDE Wayland JPEG frame: {e}"))?;
        "image/jpeg"
    } else {
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| format!("failed encoding KDE Wayland PNG frame: {e}"))?;
        "image/png"
    };
    Ok(CapturedFrame {
        mime_type: mime_type.into(),
        width,
        height,
        data_base64: BASE64_STANDARD.encode(out.into_inner()),
        display_id: display_id.map(str::to_owned),
        window_id: window_id.map(str::to_owned),
    })
}

pub(crate) fn parse_kwin_screenshot_metadata(
    results: &HashMap<String, OwnedVariant>,
) -> Result<KdeScreenshotMetadata, String> {
    if let Some(kind) = results.get("type") {
        let kind_str: &str = kind
            .try_into()
            .map_err(|_| "KWin ScreenShot2 reply has invalid 'type' field".to_string())?;
        if kind_str != "raw" {
            return Err(format!(
                "KWin ScreenShot2 returned unsupported image type '{kind_str}'"
            ));
        }
    }
    let read_u32 = |key: &str| -> Result<u32, String> {
        let val = results
            .get(key)
            .ok_or_else(|| format!("KWin ScreenShot2 reply missing '{key}'"))?;
        u32::try_from(val).map_err(|_| format!("KWin ScreenShot2 reply has invalid '{key}'"))
    };
    let scale = match results.get("scale") {
        Some(v) => f64::try_from(v)
            .map_err(|_| "KWin ScreenShot2 reply has invalid 'scale'".to_string())?,
        None => 1.0,
    };
    let meta = KdeScreenshotMetadata {
        format: read_u32("format")?,
        width: read_u32("width")?,
        height: read_u32("height")?,
        stride: read_u32("stride")?,
        scale,
    };
    validate_kwin_layout(&meta)?;
    Ok(meta)
}

fn create_sealed_pipe() -> Result<(File, File), String> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element output array for `pipe2`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!(
            "failed creating KWin ScreenShot2 pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `fds[0]` is our newly created pipe read descriptor.
    let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: Closing both descriptors on setup failure.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return Err(format!("failed configuring non-blocking KWin pipe: {err}"));
    }
    // SAFETY: Taking sole ownership of both pipe descriptors.
    let read_file = unsafe { File::from_raw_fd(fds[0]) };
    let write_file = unsafe { File::from_raw_fd(fds[1]) };
    Ok((read_file, write_file))
}

fn drain_pipe_bounded(
    mut read_file: File,
    deadline: Instant,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("KWin ScreenShot2 pipe read timed out".into());
        }
        let mut pfd = libc::pollfd {
            fd: read_file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let slice_ms = (remaining.as_millis().min(PIPE_POLL_SLICE_MS as u128)) as libc::c_int;
        // SAFETY: `pfd` is a valid single-element pollfd pointer.
        let rc = unsafe { libc::poll(&mut pfd, 1, slice_ms.max(1)) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("KWin ScreenShot2 pipe poll failed: {err}"));
        }
        if rc == 0 {
            continue;
        }
        loop {
            match read_file.read(&mut chunk) {
                Ok(0) => return Ok(out),
                Ok(n) => {
                    if out.len().saturating_add(n) > max_bytes {
                        return Err(format!(
                            "KWin ScreenShot2 pipe output exceeded {max_bytes} byte cap"
                        ));
                    }
                    out.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(format!("KWin ScreenShot2 pipe read failed: {err}")),
            }
        }
        if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Ok(out);
        }
    }
}

fn session_bus_likely_available(env: &EnvSnapshot) -> bool {
    let endpoint = match env
        .dbus_session_bus_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<Address>() {
            Ok(addr) => addr,
            Err(_) => return false,
        },
        None => match Address::session() {
            Ok(addr) => addr,
            Err(_) => return false,
        },
    };
    if let Transport::Unix(unix) = endpoint.transport() {
        if let UnixSocket::File(path) = unix.path() {
            return path
                .metadata()
                .ok()
                .is_some_and(|m| m.file_type().is_socket());
        }
    }
    true
}

/// Production `zbus` backend calling `org.kde.KWin.ScreenShot2` over a sealed `pipe2` fd.
pub struct DbusKdeScreenshotBackend {
    env: EnvSnapshot,
}

impl DbusKdeScreenshotBackend {
    pub fn new(env: EnvSnapshot) -> Self {
        Self { env }
    }

    async fn connect_session(&self) -> Result<Connection, String> {
        if !session_bus_likely_available(&self.env) {
            return Err("KDE Wayland D-Bus session bus socket is unavailable".into());
        }
        if let Some(raw) = self
            .env
            .dbus_session_bus_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let addr: Address = raw
                .parse()
                .map_err(|e| format!("invalid D-Bus session bus address: {e}"))?;
            Builder::address(addr)
                .build()
                .await
                .map_err(|e| format!("failed connecting to KDE session D-Bus: {e}"))
        } else {
            Connection::session()
                .await
                .map_err(|e| format!("failed connecting to KDE session D-Bus: {e}"))
        }
    }

    async fn call_screenshot2(
        &self,
        method: &str,
        screen_name: Option<&str>,
    ) -> Result<KdeRawScreenshot, String> {
        let conn = timeout(KWIN_CAPTURE_TIMEOUT, self.connect_session())
            .await
            .map_err(|_| "KDE session D-Bus connection timed out".to_string())??;
        let (read_file, write_file) = create_sealed_pipe()?;
        let deadline = Instant::now() + KWIN_CAPTURE_TIMEOUT;
        let reader_handle = tokio::task::spawn_blocking(move || {
            drain_pipe_bounded(read_file, deadline, MAX_KWIN_FRAME_BYTES)
        });

        let options: HashMap<&str, Variant<'_>> = HashMap::from([
            ("include-cursor", Variant::from(false)),
            ("native-resolution", Variant::from(true)),
        ]);

        let call_res = match screen_name {
            Some(screen) => {
                let body = (screen, options, Fd::from(write_file.as_fd()));
                timeout(
                    KWIN_CAPTURE_TIMEOUT,
                    conn.call_method(
                        Some(KWIN_SCREENSHOT2_SERVICE),
                        KWIN_SCREENSHOT2_PATH,
                        Some(KWIN_SCREENSHOT2_INTERFACE),
                        method,
                        &body,
                    ),
                )
                .await
            }
            None => {
                let body = (options, Fd::from(write_file.as_fd()));
                timeout(
                    KWIN_CAPTURE_TIMEOUT,
                    conn.call_method(
                        Some(KWIN_SCREENSHOT2_SERVICE),
                        KWIN_SCREENSHOT2_PATH,
                        Some(KWIN_SCREENSHOT2_INTERFACE),
                        method,
                        &body,
                    ),
                )
                .await
            }
        };
        // Drop local write end immediately so the reader observes EOF once KWin finishes writing.
        drop(write_file);

        let reply = call_res
            .map_err(|_| format!("KWin ScreenShot2.{method} timed out"))?
            .map_err(|e| format!("KWin ScreenShot2.{method} failed: {e}"))?;
        let results: HashMap<String, OwnedVariant> = reply
            .body()
            .deserialize()
            .map_err(|e| format!("invalid KWin ScreenShot2.{method} reply: {e}"))?;
        let meta = parse_kwin_screenshot_metadata(&results)?;

        let pixels = timeout(KWIN_CAPTURE_TIMEOUT, reader_handle)
            .await
            .map_err(|_| format!("KWin ScreenShot2.{method} pipe drain timed out"))?
            .map_err(|e| format!("KWin ScreenShot2 pipe reader task failed: {e}"))??;
        Ok(KdeRawScreenshot { meta, pixels })
    }
}

#[async_trait]
impl KdeScreenshotBackend for DbusKdeScreenshotBackend {
    async fn probe_available(&self) -> bool {
        if !session_bus_likely_available(&self.env) {
            return false;
        }
        timeout(KWIN_PROBE_TIMEOUT, async {
            let conn = self.connect_session().await.ok()?;
            let owned: bool = conn
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &KWIN_SCREENSHOT2_SERVICE,
                )
                .await
                .ok()?
                .body()
                .deserialize()
                .ok()?;
            if !owned {
                return Some(false);
            }
            let version_ok = conn
                .call_method(
                    Some(KWIN_SCREENSHOT2_SERVICE),
                    KWIN_SCREENSHOT2_PATH,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &(KWIN_SCREENSHOT2_INTERFACE, "Version"),
                )
                .await
                .is_ok();
            Some(version_ok)
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
    }

    async fn capture_workspace(&self) -> Result<KdeRawScreenshot, String> {
        self.call_screenshot2("CaptureWorkspace", None).await
    }

    async fn capture_screen(&self, screen_name: &str) -> Result<KdeRawScreenshot, String> {
        let trimmed = screen_name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err("invalid KDE screen identifier".into());
        }
        self.call_screenshot2("CaptureScreen", Some(trimmed)).await
    }

    async fn capture_active_window(&self) -> Result<KdeRawScreenshot, String> {
        self.call_screenshot2("CaptureActiveWindow", None).await
    }
}
