//! Unit tests for [`KdeWaylandDriver`] (`org.kde.KWin.ScreenShot2` mock capture,
//! QImage format decoding, honest actuation gating, AT-SPI2 wiring, and evdev counters).

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;

use super::*;
use crate::driver::ValidatedAppLaunch;
use crate::linux_detect::WAYLAND_CLIPBOARD_TEXT_MIME;

#[derive(Debug, Clone, PartialEq, Eq)]
enum MockKwinCall {
    Workspace,
    Screen(String),
    ActiveWindow,
}

struct MockKdeScreenshotBackend {
    available: bool,
    format: u32,
    width: u32,
    height: u32,
    extra_stride: u32,
    calls: StdMutex<Vec<MockKwinCall>>,
}

impl MockKdeScreenshotBackend {
    fn new(available: bool, format: u32, width: u32, height: u32, extra_stride: u32) -> Self {
        Self {
            available,
            format,
            width,
            height,
            extra_stride,
            calls: StdMutex::new(Vec::new()),
        }
    }

    fn make_raw(&self) -> KdeRawScreenshot {
        let row_bytes = self.width * 4;
        let stride = row_bytes + self.extra_stride;
        let mut pixels = vec![0u8; (stride * self.height) as usize];
        for y in 0..self.height {
            for x in 0..self.width {
                let offset = (y * stride + x * 4) as usize;
                match self.format {
                    // BGRA / BGRX (QImage::Format_RGB32 / ARGB32)
                    QIMAGE_FORMAT_RGB32 | QIMAGE_FORMAT_ARGB32 => {
                        pixels[offset] = 30; // B
                        pixels[offset + 1] = 120; // G
                        pixels[offset + 2] = 210; // R
                        pixels[offset + 3] = 255; // A
                    }
                    // Premultiplied BGRA (half alpha = 128 -> R=100, G=50, B=25)
                    QIMAGE_FORMAT_ARGB32_PREMULTIPLIED => {
                        pixels[offset] = 25;
                        pixels[offset + 1] = 50;
                        pixels[offset + 2] = 100;
                        pixels[offset + 3] = 128;
                    }
                    // RGBA / RGBX
                    _ => {
                        pixels[offset] = 210; // R
                        pixels[offset + 1] = 120; // G
                        pixels[offset + 2] = 30; // B
                        pixels[offset + 3] = 255; // A
                    }
                }
            }
        }
        KdeRawScreenshot {
            meta: KdeScreenshotMetadata {
                format: self.format,
                width: self.width,
                height: self.height,
                stride,
                scale: 1.0,
            },
            pixels,
        }
    }

    fn calls(&self) -> Vec<MockKwinCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl KdeScreenshotBackend for MockKdeScreenshotBackend {
    async fn probe_available(&self) -> bool {
        self.available
    }

    async fn capture_workspace(&self) -> Result<KdeRawScreenshot, String> {
        self.calls.lock().unwrap().push(MockKwinCall::Workspace);
        Ok(self.make_raw())
    }

    async fn capture_screen(&self, screen_name: &str) -> Result<KdeRawScreenshot, String> {
        self.calls
            .lock()
            .unwrap()
            .push(MockKwinCall::Screen(screen_name.to_string()));
        Ok(self.make_raw())
    }

    async fn capture_active_window(&self) -> Result<KdeRawScreenshot, String> {
        self.calls.lock().unwrap().push(MockKwinCall::ActiveWindow);
        Ok(self.make_raw())
    }
}

struct MockKdeRunner {
    clipboard: StdMutex<Option<String>>,
    calls: StdMutex<Vec<(String, Vec<String>)>>,
}

impl MockKdeRunner {
    fn new() -> Self {
        Self {
            clipboard: StdMutex::new(None),
            calls: StdMutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl LinuxCommandRunner for MockKdeRunner {
    async fn run(
        &self,
        program: &str,
        args: &[String],
        _env: &[(String, String)],
        _timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        self.calls
            .lock()
            .unwrap()
            .push((program.to_string(), args.to_vec()));
        if program == "wl-paste" {
            Ok(self
                .clipboard
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default()
                .into_bytes())
        } else {
            Ok(Vec::new())
        }
    }

    async fn run_with_stdin(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
        _env: &[(String, String)],
        _timeout: Duration,
    ) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push((program.to_string(), args.to_vec()));
        if program == "wl-copy" {
            let mut cb = self.clipboard.lock().unwrap();
            if args.iter().any(|a| a == "--clear") {
                *cb = None;
            } else {
                *cb = Some(String::from_utf8_lossy(stdin).to_string());
            }
        }
        Ok(())
    }

    fn binary_available(&self, _program: &str) -> bool {
        true
    }

    fn spawn_allowlisted(&self, _validated: &ValidatedAppLaunch) -> Result<u32, String> {
        Ok(7777)
    }
}

fn kde_env() -> EnvSnapshot {
    EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_current_desktop: Some("KDE".into()),
        xdg_session_desktop: Some("plasma".into()),
        dbus_session_bus_address: Some("unix:path=/nonexistent/agistack-kde-bus".into()),
        xdg_runtime_dir: Some("/run/user/1000".into()),
        ..EnvSnapshot::default()
    }
}

#[tokio::test]
async fn kde_wayland_driver_captures_via_kwin_screenshot2_mock_and_gates_actuation() {
    let backend = Arc::new(MockKdeScreenshotBackend::new(
        true,
        QIMAGE_FORMAT_RGB32,
        16,
        12,
        8, // non-trivial stride padding
    ));
    let runner = Arc::new(MockKdeRunner::new());
    let atspi = AtspiClient::with_address("unix:path=/nonexistent/agistack-atspi");
    let evdev = Arc::new(EvdevPhysicalMonitor::disabled());

    let driver = KdeWaylandDriver::with_backends(
        kde_env(),
        Arc::clone(&backend) as Arc<dyn KdeScreenshotBackend>,
        Arc::clone(&runner) as Arc<dyn LinuxCommandRunner>,
        atspi,
        evdev,
    );

    assert_eq!(driver.platform(), "linux");
    assert_eq!(driver.driver_kind(), "kde-wayland");
    assert!(!driver.supports_cursor_borrow());

    let caps = driver.capabilities().await.unwrap();
    assert_eq!(caps.driver_kind, "kde-wayland");
    assert!(
        !caps.input_available,
        "KDE Wayland input actuation must remain capability-gated"
    );
    assert!(caps.capture_available);
    assert!(!caps.accessibility_available);
    assert!(caps.window_lock_supported);
    assert!(caps.app_launcher_supported);

    // 1) Workspace capture decodes QImage::Format_RGB32 (BGRX -> RGBA) + stride padding.
    let ws = driver
        .capture_frame(None, None, None, Some("png"))
        .await
        .unwrap();
    assert_eq!(ws.mime_type, "image/png");
    assert_eq!((ws.width, ws.height), (16, 12));
    let raw_png = BASE64_STANDARD.decode(&ws.data_base64).unwrap();
    let img = image::load_from_memory(&raw_png).unwrap().into_rgba8();
    assert_eq!(img.get_pixel(0, 0).0, [210, 120, 30, 255]);

    // 2) Per-screen capture + max_width downscaling + JPEG encoding.
    let screen = driver
        .capture_frame(Some("DP-1"), None, Some(8), Some("jpeg"))
        .await
        .unwrap();
    assert_eq!(screen.mime_type, "image/jpeg");
    assert_eq!(screen.width, 8);
    assert_eq!(screen.height, 6);
    assert_eq!(screen.display_id.as_deref(), Some("DP-1"));

    // 3) Active window capture.
    let active = driver
        .capture_frame(None, Some("active"), None, Some("png"))
        .await
        .unwrap();
    assert_eq!(active.window_id.as_deref(), Some("active"));

    assert_eq!(
        backend.calls(),
        vec![
            MockKwinCall::Workspace,
            MockKwinCall::Screen("DP-1".into()),
            MockKwinCall::ActiveWindow,
        ]
    );

    // 4) All pointer & keyboard actuation methods MUST fail closed with KDE_WAYLAND_ACTUATION_GATED.
    for err in [
        driver.mouse_move(10.0, 20.0).await.unwrap_err(),
        driver
            .mouse_click(10.0, 20.0, DesktopMouseButton::Left, 1, &[])
            .await
            .unwrap_err(),
        driver
            .mouse_drag(1.0, 2.0, 30.0, 40.0, DesktopMouseButton::Left, None)
            .await
            .unwrap_err(),
        driver
            .mouse_scroll(10.0, 20.0, 0.0, -3.0)
            .await
            .unwrap_err(),
        driver.type_text("hello").await.unwrap_err(),
        driver.key_press("Return", &[]).await.unwrap_err(),
        driver
            .key_combo(&["Control".into(), "c".into()])
            .await
            .unwrap_err(),
    ] {
        assert!(
            err.contains(KDE_WAYLAND_ACTUATION_GATED),
            "expected gated actuation error, got: {err}"
        );
    }

    // 5) Honest diagnostics report input_available=false & kwin_screenshot2=true.
    let diag = driver.diagnostics().await.unwrap();
    assert_eq!(diag.driver_kind, "kde-wayland");
    assert_eq!(diag.permissions.get("input_available"), Some(&json!(false)));
    assert_eq!(diag.permissions.get("kwin_screenshot2"), Some(&json!(true)));
    assert_eq!(
        diag.permissions.get("evdev_monitor_active"),
        Some(&json!(false))
    );

    // 6) Clipboard uses explicit UTF-8 MIME type via wl-copy/wl-paste.
    driver
        .clipboard_write_with_marker("kde-clip", Some("marker-1"))
        .await
        .unwrap();
    let snap = driver.clipboard_read_snapshot().await.unwrap();
    assert_eq!(snap.text.as_deref(), Some("kde-clip"));
    assert_eq!(snap.ownership_marker.as_deref(), Some("marker-1"));
    assert!(runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(bin, args)| bin == "wl-copy" && args == &["--type", WAYLAND_CLIPBOARD_TEXT_MIME]));

    // 7) AT-SPI2 protected_entry_state degrades cleanly to Unavailable when bus absent.
    assert_eq!(
        driver.protected_entry_state().await,
        ProtectedEntryState::Unavailable
    );
    assert!(driver
        .direct_invoke(
            "atspi::1.9|/org/a11y/atspi/accessible/1",
            "click",
            None,
            None
        )
        .await
        .is_err());
}

#[tokio::test]
async fn kde_wayland_driver_decodes_premultiplied_qimage_validates_metadata_and_forwards_evdev() {
    use std::collections::HashMap;
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use std::time::Instant;
    use zbus::{OwnedVariant, Variant};

    use crate::linux_evdev::{EV_KEY, EV_REL, KEY_ESC};

    // Verify premultiplied ARGB32 decoding (alpha=128, R=100, G=50, B=25 -> unpremultiplied).
    let backend = Arc::new(MockKdeScreenshotBackend::new(
        true,
        QIMAGE_FORMAT_ARGB32_PREMULTIPLIED,
        4,
        4,
        0,
    ));

    // Feed real input_event records through a pipe into EvdevPhysicalMonitor.
    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: Configuring O_NONBLOCK on our newly created read fd.
    assert_eq!(
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    // SAFETY: Taking sole ownership of pipe descriptors.
    let read_file = unsafe { File::from_raw_fd(fds[0]) };
    let mut write_file = unsafe { File::from_raw_fd(fds[1]) };
    let evdev = Arc::new(EvdevPhysicalMonitor::start_from_files(vec![read_file]));

    let encode = |ev_type: u16, code: u16, value: i32| {
        let mut out = Vec::with_capacity(std::mem::size_of::<libc::input_event>());
        out.extend_from_slice(&(1 as libc::c_long).to_ne_bytes());
        out.extend_from_slice(&(50 as libc::c_long).to_ne_bytes());
        out.extend_from_slice(&ev_type.to_ne_bytes());
        out.extend_from_slice(&code.to_ne_bytes());
        out.extend_from_slice(&value.to_ne_bytes());
        out
    };
    write_file.write_all(&encode(EV_REL, 1, -3)).unwrap();
    write_file.write_all(&encode(EV_KEY, KEY_ESC, 1)).unwrap();
    write_file.flush().unwrap();

    let driver = KdeWaylandDriver::with_backends(
        kde_env(),
        backend,
        Arc::new(MockKdeRunner::new()),
        AtspiClient::with_address("unix:path=/nonexistent/agistack-kde-atspi"),
        Arc::clone(&evdev),
    );

    let frame = driver
        .capture_frame(None, None, None, Some("png"))
        .await
        .unwrap();
    let png = BASE64_STANDARD.decode(&frame.data_base64).unwrap();
    let img = image::load_from_memory(&png).unwrap().into_rgba8();
    let px = img.get_pixel(0, 0).0;
    assert_eq!(px[3], 128);
    assert!(
        (198..=200).contains(&px[0]),
        "expected unpremultiplied R ~199, got {}",
        px[0]
    );
    assert!(
        (99..=101).contains(&px[1]),
        "expected unpremultiplied G ~100, got {}",
        px[1]
    );
    assert!(
        (49..=51).contains(&px[2]),
        "expected unpremultiplied B ~50, got {}",
        px[2]
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let hw = driver.hardware_activity_counters().await.unwrap();
        if hw.mouse_events >= 1 && hw.key_events >= 1 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out awaiting KDE evdev counts"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let diag = driver.diagnostics().await.unwrap();
    assert_eq!(
        diag.permissions.get("evdev_monitor_active"),
        Some(&json!(true))
    );
    assert_eq!(
        diag.permissions.get("evdev_escape_presses"),
        Some(&json!(1))
    );

    // Verify metadata parser accepts valid KWin reply and rejects invalid stride/type.
    let mut valid_meta: HashMap<String, OwnedVariant> = HashMap::new();
    valid_meta.insert(
        "type".into(),
        OwnedVariant::try_from(Variant::from("raw")).unwrap(),
    );
    valid_meta.insert(
        "format".into(),
        OwnedVariant::try_from(Variant::from(4u32)).unwrap(),
    );
    valid_meta.insert(
        "width".into(),
        OwnedVariant::try_from(Variant::from(10u32)).unwrap(),
    );
    valid_meta.insert(
        "height".into(),
        OwnedVariant::try_from(Variant::from(8u32)).unwrap(),
    );
    valid_meta.insert(
        "stride".into(),
        OwnedVariant::try_from(Variant::from(40u32)).unwrap(),
    );
    valid_meta.insert(
        "scale".into(),
        OwnedVariant::try_from(Variant::from(1.25f64)).unwrap(),
    );
    let parsed = super::dbus::parse_kwin_screenshot_metadata(&valid_meta).unwrap();
    assert_eq!((parsed.width, parsed.height, parsed.stride), (10, 8, 40));

    let mut bad_stride = valid_meta.clone();
    bad_stride.insert(
        "stride".into(),
        OwnedVariant::try_from(Variant::from(12u32)).unwrap(),
    );
    assert!(super::dbus::parse_kwin_screenshot_metadata(&bad_stride).is_err());

    // DbusKdeScreenshotBackend fails closed cleanly when session bus socket is absent.
    let dbus_backend = DbusKdeScreenshotBackend::new(kde_env());
    assert!(!dbus_backend.probe_available().await);
    assert!(dbus_backend.capture_workspace().await.is_err());

    drop(driver);
    drop(evdev);
    drop(write_file);
}
