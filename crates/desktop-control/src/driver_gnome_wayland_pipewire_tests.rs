//! Unit tests for GNOME Wayland ScreenCast+PipeWire helpers, shared AT-SPI2
//! wiring, `EvdevPhysicalMonitor` counter forwarding, and cancelled drag cleanup.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::os::fd::FromRawFd;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use image::{ImageFormat, Rgba, RgbaImage};
use tokio::sync::Notify;
use zbus::{OwnedVariant, Variant};

use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::portal::pipewire::{
    build_gst_pipewire_capture_args, format_pipewire_capture_error, parse_screencast_start_results,
    read_single_png_frame, MAX_GST_STDERR_BYTES,
};
use super::*;
use crate::arbiter::DesktopHardwareArbiter;
use crate::driver::ValidatedAppLaunch;
use crate::linux_evdev::{EV_KEY, EV_REL, KEY_ESC};

struct DragCancelPortalBackend {
    motion_count: StdMutex<usize>,
    second_motion_entered: Arc<Notify>,
    second_motion_release: Arc<Notify>,
    button_events: StdMutex<Vec<(i32, bool)>>,
}

#[async_trait]
impl GnomePortalBackend for DragCancelPortalBackend {
    async fn portal_capabilities(&self) -> GnomePortalCapabilities {
        GnomePortalCapabilities {
            remote_desktop: true,
            screen_cast: true,
            pipewire_capture: true,
            idle_monitor: true,
        }
    }
    async fn open_session(
        &self,
        _restore_token: Option<&str>,
    ) -> Result<GnomePortalSessionInfo, String> {
        Ok(GnomePortalSessionInfo {
            session_handle: "/session/drag-1".into(),
            pipewire_node_id: Some(7),
            stream_width: 1920,
            stream_height: 1080,
            restore_token: None,
        })
    }
    async fn close_session(&self, _session_handle: &str) -> Result<(), String> {
        Ok(())
    }
    async fn notify_pointer_motion_absolute(
        &self,
        _session_handle: &str,
        _stream_node_id: u32,
        _x: f64,
        _y: f64,
    ) -> Result<(), String> {
        let count = {
            let mut g = self.motion_count.lock().unwrap();
            *g += 1;
            *g
        };
        if count == 2 {
            self.second_motion_entered.notify_one();
            self.second_motion_release.notified().await;
        }
        Ok(())
    }
    async fn notify_pointer_button(
        &self,
        _session_handle: &str,
        button_code: i32,
        pressed: bool,
    ) -> Result<(), String> {
        self.button_events
            .lock()
            .unwrap()
            .push((button_code, pressed));
        Ok(())
    }
    async fn notify_pointer_axis(
        &self,
        _session_handle: &str,
        _dx: f64,
        _dy: f64,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn notify_keyboard_keysym(
        &self,
        _session_handle: &str,
        _keysym: u32,
        _pressed: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn mutter_idle_time_ms(&self) -> Result<u64, String> {
        Ok(0)
    }
    async fn active_xkb_layout(&self) -> Result<XkbLayoutInfo, String> {
        Ok(XkbLayoutInfo::xkb("us"))
    }
    async fn capture_pipewire_frame(
        &self,
        _node_id: u32,
        _display_id: Option<&str>,
        _window_id: Option<&str>,
        _format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        Err("unused".into())
    }
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(Vec::new())
    }
    async fn list_windows(&self, _include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        Ok(Vec::new())
    }
    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        Err("unused".into())
    }
    async fn clipboard_read(&self) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn clipboard_write(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    async fn clipboard_clear(&self) -> Result<(), String> {
        Ok(())
    }
    fn spawn_allowlisted(&self, _validated: &ValidatedAppLaunch) -> Result<u32, String> {
        Ok(1)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gnome_wayland_cancelled_drag_releases_pressed_pointer_button_before_unlock() {
    let data_dir =
        std::env::temp_dir().join(format!("agistack-gnome-drag-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&data_dir).unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let backend = Arc::new(DragCancelPortalBackend {
        motion_count: StdMutex::new(0),
        second_motion_entered: Arc::clone(&entered),
        second_motion_release: Arc::clone(&release),
        button_events: StdMutex::new(Vec::new()),
    });
    let driver = Arc::new(GnomeWaylandDriver::with_backend_and_clock(
        data_dir.clone(),
        Arc::clone(&backend) as Arc<dyn GnomePortalBackend>,
        Arc::new(SystemMonotonicClock::new()),
    ));
    let arbiter = Arc::new(DesktopHardwareArbiter::new());

    let drv_op = Arc::clone(&driver);
    let drv_rel = Arc::clone(&driver);
    let arb_task = Arc::clone(&arbiter);
    let handle = tokio::spawn(async move {
        arb_task
            .run_with_epoch_guard(
                move |_epoch| async move {
                    drv_op
                        .mouse_drag(10.0, 10.0, 200.0, 200.0, DesktopMouseButton::Left, None)
                        .await
                },
                move || async move {
                    let _ = drv_rel.release_all_modifiers().await;
                },
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("drag should enter second motion after button press");
    arbiter.bump_epoch();
    let res = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("cancelled drag should return promptly")
        .unwrap();
    assert!(res.is_err());

    let events = backend.button_events.lock().unwrap().clone();
    assert_eq!(
        events,
        vec![(BTN_LEFT, true), (BTN_LEFT, false)],
        "cancelled drag must release pressed pointer button before unlocking arbiter"
    );
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn gnome_portal_pipewire_parses_screencast_results_and_frames_png_safely() {
    let mut stream_props: HashMap<String, OwnedVariant> = HashMap::new();
    stream_props.insert(
        "source_type".into(),
        OwnedVariant::try_from(Variant::from(1u32)).unwrap(),
    );
    stream_props.insert(
        "pipewire-serial".into(),
        OwnedVariant::try_from(Variant::from(987654u64)).unwrap(),
    );
    stream_props.insert(
        "size".into(),
        OwnedVariant::try_from(Variant::from((1920i32, 1080i32))).unwrap(),
    );
    let streams = vec![(42u32, stream_props)];
    let mut reply: HashMap<String, OwnedVariant> = HashMap::new();
    reply.insert(
        "streams".into(),
        OwnedVariant::try_from(Variant::from(streams)).unwrap(),
    );
    reply.insert(
        "restore_token".into(),
        OwnedVariant::try_from(Variant::from("tok-pipewire-1")).unwrap(),
    );

    let parsed = parse_screencast_start_results(&mut reply).unwrap();
    assert_eq!(parsed.node_id, 42);
    assert_eq!(parsed.pipewire_serial, Some(987654));
    assert_eq!((parsed.width, parsed.height), (1920, 1080));
    assert_eq!(parsed.restore_token.as_deref(), Some("tok-pipewire-1"));

    let mut bad_props: HashMap<String, OwnedVariant> = HashMap::new();
    bad_props.insert(
        "source_type".into(),
        OwnedVariant::try_from(Variant::from(2u32)).unwrap(),
    );
    let mut bad_reply: HashMap<String, OwnedVariant> = HashMap::new();
    bad_reply.insert(
        "streams".into(),
        OwnedVariant::try_from(Variant::from(vec![(7u32, bad_props)])).unwrap(),
    );
    assert!(parse_screencast_start_results(&mut bad_reply).is_err());

    let args_serial = build_gst_pipewire_capture_args(42, Some(987654));
    assert!(args_serial.contains(&"pipewiresrc".to_string()));
    assert!(args_serial.contains(&"fd=0".to_string()));
    assert!(args_serial.contains(&"target-object=987654".to_string()));
    assert!(args_serial.contains(&"num-buffers=1".to_string()));

    let args_node = build_gst_pipewire_capture_args(42, None);
    assert!(args_node.contains(&"path=42".to_string()));

    let mut img = RgbaImage::new(6, 4);
    for px in img.pixels_mut() {
        *px = Rgba([12, 34, 56, 255]);
    }
    let mut png_buf = Cursor::new(Vec::new());
    img.write_to(&mut png_buf, ImageFormat::Png).unwrap();
    let png_exact = png_buf.into_inner();
    let mut with_trailing = png_exact.clone();
    with_trailing.extend_from_slice(b"trailing-second-frame-data");

    let mut slice_reader = with_trailing.as_slice();
    let (decoded_bytes, w, h) = read_single_png_frame(&mut slice_reader).await.unwrap();
    assert_eq!((w, h), (6, 4));
    assert_eq!(decoded_bytes, png_exact);

    let mut bad_sig = b"NOT_A_PNG_STREAM".as_slice();
    assert!(read_single_png_frame(&mut bad_sig).await.is_err());
    let mut truncated = &png_exact[..12];
    assert!(read_single_png_frame(&mut truncated).await.is_err());
}

#[tokio::test]
async fn gnome_wayland_wires_atspi_and_evdev_physical_counters() {
    let data_dir =
        std::env::temp_dir().join(format!("agistack-gnome-atspi-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&data_dir).unwrap();

    let mut fds = [0i32; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2`.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: Setting O_NONBLOCK on pipe read end.
    assert_eq!(
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    // SAFETY: Taking ownership of pipe fds.
    let read_file = unsafe { fs::File::from_raw_fd(fds[0]) };
    let mut write_file = unsafe { fs::File::from_raw_fd(fds[1]) };
    let evdev = Arc::new(EvdevPhysicalMonitor::start_from_files(vec![read_file]));

    let encode = |ev_type: u16, code: u16, value: i32| {
        let ev = libc::input_event {
            time: libc::timeval {
                tv_sec: 1,
                tv_usec: 10,
            },
            type_: ev_type,
            code,
            value,
        };
        // SAFETY: `ev` is an initialized POD `libc::input_event` struct.
        unsafe {
            std::slice::from_raw_parts(
                (&ev as *const libc::input_event).cast::<u8>(),
                std::mem::size_of::<libc::input_event>(),
            )
            .to_vec()
        }
    };
    write_file.write_all(&encode(EV_REL, 0, 4)).unwrap();
    write_file.write_all(&encode(EV_KEY, KEY_ESC, 1)).unwrap();
    write_file.flush().unwrap();

    let backend = Arc::new(DragCancelPortalBackend {
        motion_count: StdMutex::new(0),
        second_motion_entered: Arc::new(Notify::new()),
        second_motion_release: Arc::new(Notify::new()),
        button_events: StdMutex::new(Vec::new()),
    });
    let driver = GnomeWaylandDriver::with_full_backends(
        data_dir.clone(),
        backend,
        Arc::new(SystemMonotonicClock::new()),
        Duration::from_secs(60),
        AtspiClient::with_address("unix:path=/nonexistent/agistack-gnome-atspi"),
        Arc::clone(&evdev),
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let hw = driver.hardware_activity_counters().await.unwrap();
        if hw.mouse_events >= 1 && hw.key_events >= 1 {
            break;
        }
        assert!(Instant::now() < deadline, "timed out awaiting evdev counts");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        driver.protected_entry_state().await,
        ProtectedEntryState::Unavailable
    );
    let diag = driver.diagnostics().await.unwrap();
    assert_eq!(
        diag.permissions.get("evdev_monitor_active"),
        Some(&json!(true))
    );
    assert_eq!(
        diag.permissions.get("evdev_escape_presses"),
        Some(&json!(1))
    );
    assert_eq!(diag.permissions.get("atspi_available"), Some(&json!(false)));

    drop(driver);
    drop(evdev);
    drop(write_file);
    let _ = fs::remove_dir_all(&data_dir);
}

struct ScreenCastOnlyPortalBackend {
    open_calls: AtomicUsize,
    notify_calls: AtomicUsize,
    clipboard_write_calls: AtomicUsize,
    capture_calls: AtomicUsize,
}

impl ScreenCastOnlyPortalBackend {
    fn new() -> Self {
        Self {
            open_calls: AtomicUsize::new(0),
            notify_calls: AtomicUsize::new(0),
            clipboard_write_calls: AtomicUsize::new(0),
            capture_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl GnomePortalBackend for ScreenCastOnlyPortalBackend {
    async fn portal_capabilities(&self) -> GnomePortalCapabilities {
        GnomePortalCapabilities {
            remote_desktop: false,
            screen_cast: true,
            pipewire_capture: true,
            idle_monitor: true,
        }
    }
    async fn open_session(
        &self,
        _restore_token: Option<&str>,
    ) -> Result<GnomePortalSessionInfo, String> {
        self.open_calls.fetch_add(1, Ordering::SeqCst);
        Ok(GnomePortalSessionInfo {
            session_handle: "/org/freedesktop/portal/desktop/session/u/sc1".into(),
            pipewire_node_id: Some(77),
            stream_width: 4,
            stream_height: 4,
            restore_token: Some("tok-sc-only".into()),
        })
    }
    async fn close_session(&self, _session_handle: &str) -> Result<(), String> {
        Ok(())
    }
    async fn notify_pointer_motion_absolute(
        &self,
        _session_handle: &str,
        _stream_node_id: u32,
        _x: f64,
        _y: f64,
    ) -> Result<(), String> {
        self.notify_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn notify_pointer_button(
        &self,
        _session_handle: &str,
        _button_code: i32,
        _pressed: bool,
    ) -> Result<(), String> {
        self.notify_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn notify_pointer_axis(
        &self,
        _session_handle: &str,
        _dx: f64,
        _dy: f64,
    ) -> Result<(), String> {
        self.notify_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn notify_keyboard_keysym(
        &self,
        _session_handle: &str,
        _keysym: u32,
        _pressed: bool,
    ) -> Result<(), String> {
        self.notify_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn mutter_idle_time_ms(&self) -> Result<u64, String> {
        Ok(0)
    }
    async fn active_xkb_layout(&self) -> Result<XkbLayoutInfo, String> {
        Ok(XkbLayoutInfo::xkb("us"))
    }
    async fn capture_pipewire_frame(
        &self,
        node_id: u32,
        display_id: Option<&str>,
        window_id: Option<&str>,
        _format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        assert_eq!(node_id, 77);
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CapturedFrame {
            mime_type: "image/png".into(),
            width: 4,
            height: 4,
            data_base64: "iVBORw0KGgo=".into(),
            display_id: display_id.map(str::to_owned),
            window_id: window_id.map(str::to_owned),
        })
    }
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(Vec::new())
    }
    async fn list_windows(&self, _include_minimized: bool) -> Result<Vec<WindowInfo>, String> {
        Ok(Vec::new())
    }
    async fn foreground_identity(&self) -> Result<ForegroundWindowIdentity, String> {
        Err("unused".into())
    }
    async fn clipboard_read(&self) -> Result<Option<String>, String> {
        Ok(Some("preserve-me".into()))
    }
    async fn clipboard_write(&self, _text: &str) -> Result<(), String> {
        self.clipboard_write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn clipboard_clear(&self) -> Result<(), String> {
        Ok(())
    }
    fn spawn_allowlisted(&self, _validated: &ValidatedAppLaunch) -> Result<u32, String> {
        Ok(1)
    }
}

#[tokio::test]
async fn gnome_wayland_screencast_only_allows_capture_and_gates_actuation_without_opening_session()
{
    let tmp = tempfile::tempdir().unwrap();
    let backend = Arc::new(ScreenCastOnlyPortalBackend::new());
    let driver = GnomeWaylandDriver::with_full_backends(
        tmp.path().to_path_buf(),
        Arc::clone(&backend) as Arc<dyn GnomePortalBackend>,
        Arc::new(SystemMonotonicClock::new()),
        Duration::from_secs(60),
        AtspiClient::with_address("unix:path=/nonexistent/agistack-gnome-sc-atspi"),
        Arc::new(EvdevPhysicalMonitor::disabled()),
    );

    let caps = driver.capabilities().await.unwrap();
    assert!(!caps.input_available);
    assert!(caps.capture_available);

    let gated_results = vec![
        driver.mouse_move(10.0, 20.0).await,
        driver
            .mouse_click(10.0, 20.0, DesktopMouseButton::Left, 1, &[])
            .await,
        driver
            .mouse_click_in_place(DesktopMouseButton::Left, 1, &[])
            .await,
        driver
            .mouse_drag(1.0, 2.0, 3.0, 4.0, DesktopMouseButton::Left, None)
            .await,
        driver.mouse_scroll(1.0, 2.0, 0.0, -3.0).await,
        driver.mouse_scroll_in_place(0.0, -3.0).await,
        driver.type_text("hello").await,
        driver.type_text("non-ascii-测试").await,
        driver.key_press("a", &["ctrl".into()]).await,
        driver.key_combo(&["ctrl".into(), "c".into()]).await,
    ];
    for res in gated_results {
        let err = res.expect_err("actuation must fail closed on ScreenCast-only backend");
        assert!(
            err.contains(GNOME_WAYLAND_ACTUATION_GATED),
            "expected gated error prefix, got: {err}"
        );
    }
    assert_eq!(
        backend.open_calls.load(Ordering::SeqCst),
        0,
        "gated actuation must never call open_session()"
    );
    assert_eq!(backend.notify_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.clipboard_write_calls.load(Ordering::SeqCst), 0);
    assert!(!driver.is_session_active());
    assert!(!driver.restore_token_path().exists());

    // Capture still works through ScreenCast + PipeWire.
    let frame = driver
        .capture_frame(None, None, None, Some("png"))
        .await
        .unwrap();
    assert_eq!(frame.mime_type, "image/png");
    assert_eq!((frame.width, frame.height), (4, 4));
    assert_eq!(backend.open_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.capture_calls.load(Ordering::SeqCst), 1);
    assert!(driver.is_session_active());

    // Even with an active ScreenCast session, actuation and release_all_modifiers never fire RemoteDesktop calls.
    assert!(driver
        .mouse_click(5.0, 5.0, DesktopMouseButton::Left, 1, &[])
        .await
        .is_err());
    assert!(driver.type_text("non-ascii-测试").await.is_err());
    driver.release_all_modifiers().await.unwrap();
    assert_eq!(backend.notify_calls.load(Ordering::SeqCst), 0);
    assert_eq!(backend.clipboard_write_calls.load(Ordering::SeqCst), 0);
}

struct PipeWireProbeRunner {
    has_gst_launch: bool,
    has_gst_inspect: bool,
    inspect_result: Result<Vec<u8>, String>,
    inspect_calls: AtomicUsize,
}

#[async_trait]
impl LinuxCommandRunner for PipeWireProbeRunner {
    fn binary_available(&self, program: &str) -> bool {
        match program {
            "gst-launch-1.0" => self.has_gst_launch,
            "gst-inspect-1.0" => self.has_gst_inspect,
            _ => false,
        }
    }
    async fn run(
        &self,
        program: &str,
        args: &[String],
        _env: &[(String, String)],
        _timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        assert_eq!(program, "gst-inspect-1.0");
        assert_eq!(args, &["pipewiresrc".to_string()]);
        self.inspect_calls.fetch_add(1, Ordering::SeqCst);
        self.inspect_result.clone()
    }
    async fn run_with_stdin(
        &self,
        _program: &str,
        _args: &[String],
        _stdin_bytes: &[u8],
        _env: &[(String, String)],
        _timeout: Duration,
    ) -> Result<(), String> {
        Err("unused".into())
    }
    fn spawn_allowlisted(&self, _validated: &ValidatedAppLaunch) -> Result<u32, String> {
        Err("unused".into())
    }
}

#[tokio::test]
async fn dbus_gnome_portal_verifies_pipewiresrc_caches_probe_and_formats_bounded_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("fake-gnome-bus.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    listener.set_nonblocking(true).unwrap();

    let env = EnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        dbus_session_bus_address: Some(format!("unix:path={}", sock_path.display())),
        xdg_runtime_dir: Some(tmp.path().display().to_string()),
        ..EnvSnapshot::default()
    };

    // 1) Missing gst-launch-1.0 fails closed before probing or connecting to D-Bus.
    let no_launch_runner = Arc::new(PipeWireProbeRunner {
        has_gst_launch: false,
        has_gst_inspect: true,
        inspect_result: Ok(b"keepalive-time".to_vec()),
        inspect_calls: AtomicUsize::new(0),
    });
    let no_launch = DbusGnomePortalBackend::new(env.clone(), no_launch_runner.clone());
    let err = no_launch.open_session(None).await.unwrap_err();
    assert!(err.contains("gst-launch-1.0"), "unexpected error: {err}");
    assert_eq!(no_launch_runner.inspect_calls.load(Ordering::SeqCst), 0);

    // 2) Missing gst-inspect-1.0 fails closed before connecting to D-Bus.
    let no_inspect_runner = Arc::new(PipeWireProbeRunner {
        has_gst_launch: true,
        has_gst_inspect: false,
        inspect_result: Ok(b"keepalive-time".to_vec()),
        inspect_calls: AtomicUsize::new(0),
    });
    let no_inspect = DbusGnomePortalBackend::new(env.clone(), no_inspect_runner.clone());
    let err = no_inspect.open_session(None).await.unwrap_err();
    assert!(err.contains("gst-inspect-1.0"), "unexpected error: {err}");

    // 3) Missing pipewiresrc plugin fails closed and caches probe result.
    let missing_plugin_runner = Arc::new(PipeWireProbeRunner {
        has_gst_launch: true,
        has_gst_inspect: true,
        inspect_result: Err("No such element or plugin 'pipewiresrc'".into()),
        inspect_calls: AtomicUsize::new(0),
    });
    let missing_plugin = DbusGnomePortalBackend::new(env.clone(), missing_plugin_runner.clone());
    let err = missing_plugin.open_session(None).await.unwrap_err();
    assert!(err.contains("pipewiresrc"), "unexpected error: {err}");
    assert!(missing_plugin.probe_pipewire_capture_tools().await.is_err());
    assert_eq!(
        missing_plugin_runner.inspect_calls.load(Ordering::SeqCst),
        1,
        "gst-inspect-1.0 probe result must be cached"
    );

    // 4) pipewiresrc without keepalive-time property fails closed cleanly.
    let old_plugin_runner = Arc::new(PipeWireProbeRunner {
        has_gst_launch: true,
        has_gst_inspect: true,
        inspect_result: Ok(b"Element Properties:\n  fd : The fd\n".to_vec()),
        inspect_calls: AtomicUsize::new(0),
    });
    let old_plugin = DbusGnomePortalBackend::new(env.clone(), old_plugin_runner.clone());
    let err = old_plugin.open_session(None).await.unwrap_err();
    assert!(err.contains("keepalive-time"), "unexpected error: {err}");
    assert_eq!(old_plugin_runner.inspect_calls.load(Ordering::SeqCst), 1);

    // None of the failing tool checks above should have touched the D-Bus socket.
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    // 5) Valid pipewiresrc output succeeds and caches positive result across repeated probes.
    let ok_runner = Arc::new(PipeWireProbeRunner {
        has_gst_launch: true,
        has_gst_inspect: true,
        inspect_result: Ok(b"Element Properties:\n  fd\n  keepalive-time\n".to_vec()),
        inspect_calls: AtomicUsize::new(0),
    });
    let ok_backend = DbusGnomePortalBackend::new(env, ok_runner.clone());
    ok_backend.probe_pipewire_capture_tools().await.unwrap();
    ok_backend.probe_pipewire_capture_tools().await.unwrap();
    assert_eq!(ok_runner.inspect_calls.load(Ordering::SeqCst), 1);

    // 6) Bounded gst-launch-1.0 stderr formatting surfaces diagnostics without unbounded growth.
    assert_eq!(format_pipewire_capture_error("early eof", b""), "early eof");
    let with_diag = format_pipewire_capture_error(
        "PipeWire PNG signature read failed: early eof",
        b"ERROR: no element \"pipewiresrc\"\n",
    );
    assert!(with_diag.contains("gst-launch-1.0 stderr:"));
    assert!(with_diag.contains("no element \"pipewiresrc\""));

    let huge_stderr = vec![b'E'; MAX_GST_STDERR_BYTES * 2];
    let bounded = format_pipewire_capture_error("timeout", &huge_stderr);
    assert!(
        bounded.len() <= "timeout (gst-launch-1.0 stderr: )".len() + MAX_GST_STDERR_BYTES,
        "stderr formatting must stay bounded at <= 4 KiB"
    );
}
