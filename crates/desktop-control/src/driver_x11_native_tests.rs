use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use agistack_desktop_surface_protocol::{CaptureExclusionMode, NativeWindowHandle, WindowRole};
#[cfg(target_os = "linux")]
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use super::composite::filter_excluded_x11_windows;
use super::xi2::{
    decode_xi2_valuator_delta, InputProvenance, MotionRing, XInputDeviceDescriptor, XInputSources,
};
#[cfg(target_os = "linux")]
use super::*;
use crate::atspi::{
    classify_atspi_protected_entry, convert_and_filter_atspi_nodes, is_atspi_node_protected,
    AtspiRawNode, ATSPI_ROLE_ENTRY, ATSPI_ROLE_PASSWORD_TEXT, ATSPI_ROLE_PUSH_BUTTON,
    ATSPI_ROLE_TEXT, ATSPI_STATE_EDITABLE, ATSPI_STATE_ENABLED, ATSPI_STATE_FOCUSED,
    ATSPI_STATE_SHOWING, ATSPI_STATE_VISIBLE,
};
use crate::driver::ControlBounds;
#[cfg(target_os = "linux")]
use crate::driver::{with_borrowed_cursor, CursorPoint, DesktopNativeDriver};
#[cfg(target_os = "linux")]
use crate::hud_exclusion::HudExclusionRegistry;
use crate::protected_entry::ProtectedEntryState;

#[tokio::test]
async fn x11_driver_excludes_hud_window_ids_via_xcomposite_and_filters_atspi_password_nodes() {
    // 1. Pure AT-SPI2 password filtering & protected-entry classification.
    let visible_enabled = ATSPI_STATE_ENABLED | ATSPI_STATE_VISIBLE | ATSPI_STATE_SHOWING;
    let submit_node = AtspiRawNode {
        id: "atspi::1.42|/org/a11y/atspi/accessible/10".into(),
        role_id: ATSPI_ROLE_PUSH_BUTTON,
        role_name: "push button".into(),
        name: "Sign In".into(),
        value: None,
        bounds: ControlBounds {
            x: 10.0,
            y: 80.0,
            width: 100.0,
            height: 32.0,
        },
        state_word0: visible_enabled,
        attributes: BTreeMap::new(),
        actions: vec!["click".into()],
    };
    let password_by_role = AtspiRawNode {
        id: "atspi::1.42|/org/a11y/atspi/accessible/11".into(),
        role_id: ATSPI_ROLE_PASSWORD_TEXT,
        role_name: "password text".into(),
        name: "Password".into(),
        value: Some("hunter2".into()),
        bounds: ControlBounds {
            x: 10.0,
            y: 40.0,
            width: 200.0,
            height: 28.0,
        },
        state_word0: visible_enabled | ATSPI_STATE_EDITABLE | ATSPI_STATE_FOCUSED,
        attributes: BTreeMap::new(),
        actions: Vec::new(),
    };
    let mut pw_type_attrs = BTreeMap::new();
    pw_type_attrs.insert("text-input-type".into(), "password".into());
    let password_by_attr = AtspiRawNode {
        id: "atspi::1.42|/org/a11y/atspi/accessible/12".into(),
        role_id: ATSPI_ROLE_TEXT,
        role_name: "text".into(),
        name: "PIN".into(),
        value: Some("9999".into()),
        bounds: ControlBounds {
            x: 10.0,
            y: 120.0,
            width: 120.0,
            height: 28.0,
        },
        state_word0: visible_enabled | ATSPI_STATE_EDITABLE,
        attributes: pw_type_attrs,
        actions: Vec::new(),
    };
    let mut protected_attrs = BTreeMap::new();
    protected_attrs.insert("protected".into(), "true".into());
    let password_by_protected_attr = AtspiRawNode {
        id: "atspi::1.42|/org/a11y/atspi/accessible/13".into(),
        role_id: ATSPI_ROLE_ENTRY,
        role_name: "entry".into(),
        name: "Passphrase".into(),
        value: Some("secret-pass".into()),
        bounds: ControlBounds {
            x: 10.0,
            y: 160.0,
            width: 180.0,
            height: 28.0,
        },
        state_word0: visible_enabled | ATSPI_STATE_EDITABLE,
        attributes: protected_attrs,
        actions: Vec::new(),
    };

    assert!(is_atspi_node_protected(
        ATSPI_ROLE_PASSWORD_TEXT,
        "password text",
        &BTreeMap::new()
    ));
    assert!(is_atspi_node_protected(
        ATSPI_ROLE_TEXT,
        "text",
        &password_by_attr.attributes
    ));
    assert!(is_atspi_node_protected(
        ATSPI_ROLE_ENTRY,
        "entry",
        &password_by_protected_attr.attributes
    ));
    assert!(!is_atspi_node_protected(
        ATSPI_ROLE_PUSH_BUTTON,
        "push button",
        &BTreeMap::new()
    ));

    let raw_nodes = vec![
        submit_node.clone(),
        password_by_role,
        password_by_attr,
        password_by_protected_attr,
    ];
    assert_eq!(
        classify_atspi_protected_entry(&raw_nodes, true),
        ProtectedEntryState::Protected
    );
    assert_eq!(
        classify_atspi_protected_entry(&raw_nodes, false),
        ProtectedEntryState::Unavailable
    );

    let mut clear_entry = submit_node.clone();
    clear_entry.state_word0 |= ATSPI_STATE_FOCUSED;
    assert_eq!(
        classify_atspi_protected_entry(&[clear_entry], true),
        ProtectedEntryState::Clear
    );
    assert_eq!(
        classify_atspi_protected_entry(std::slice::from_ref(&submit_node), true),
        ProtectedEntryState::UnknownFocus
    );

    let filtered = convert_and_filter_atspi_nodes(raw_nodes);
    assert_eq!(
        filtered.len(),
        1,
        "all password/protected AT-SPI2 nodes must be strictly filtered"
    );
    assert_eq!(filtered[0].name, "Sign In");
    assert!(!filtered[0].is_password);

    // Pure HUD window-ID stacking exclusion check.
    assert_eq!(
        filter_excluded_x11_windows(vec![101, 202, 303, 404], &[202, 404]),
        vec![101, 303]
    );

    // 2. Live Xvfb XComposite HUD exclusion proof (runs under xvfb-run -a).
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        let _xvfb_guard = super::lock_xvfb_display().await;
        use base64::Engine as _;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::composite::{self, ConnectionExt as _};
        use x11rb::protocol::xproto::{
            self, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Rectangle,
            WindowClass,
        };
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let (conn, screen_num) = RustConnection::connect(None).expect("connect to Xvfb DISPLAY");
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let _ = conn.composite_redirect_subwindows(root, composite::Redirect::AUTOMATIC);

        let bg_win = conn.generate_id().unwrap();
        conn.create_window(
            screen.root_depth,
            bg_win,
            root,
            0,
            0,
            320,
            240,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(0x0000_ff00)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(bg_win).unwrap().check().unwrap();

        let bg_gc = conn.generate_id().unwrap();
        conn.create_gc(bg_gc, bg_win, &CreateGCAux::new().foreground(0x0000_ff00))
            .unwrap()
            .check()
            .unwrap();
        conn.poly_fill_rectangle(
            bg_win,
            bg_gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
            }],
        )
        .unwrap()
        .check()
        .unwrap();

        let hud_win = conn.generate_id().unwrap();
        conn.create_window(
            screen.root_depth,
            hud_win,
            root,
            40,
            40,
            160,
            80,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(0x00ff_0000)
                .override_redirect(1)
                .event_mask(EventMask::EXPOSURE),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(hud_win).unwrap().check().unwrap();
        conn.configure_window(
            hud_win,
            &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
        )
        .unwrap()
        .check()
        .unwrap();

        let hud_gc = conn.generate_id().unwrap();
        conn.create_gc(hud_gc, hud_win, &CreateGCAux::new().foreground(0x00ff_0000))
            .unwrap()
            .check()
            .unwrap();
        conn.poly_fill_rectangle(
            hud_win,
            hud_gc,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 160,
                height: 80,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
        conn.sync().unwrap();

        let driver = X11DesktopDriver::new();
        let hud_registry = Arc::new(HudExclusionRegistry::new());
        driver.attach_hud_exclusion(Arc::clone(&hud_registry));

        // Control capture with empty HUD exclusion: HUD red pixels ARE visible.
        let unexcluded = driver
            .capture_frame(None, None, None, Some("png"))
            .await
            .expect("native x11rb capture with empty HUD registry must succeed");
        let unexcluded_bytes = BASE64_STANDARD.decode(&unexcluded.data_base64).unwrap();
        let unexcluded_img = image::load_from_memory(&unexcluded_bytes)
            .unwrap()
            .to_rgba8();
        assert_eq!(
            unexcluded_img.get_pixel(80, 70).0,
            [255, 0, 0, 255],
            "HUD window should be painted red before exclusion is registered"
        );

        // Register HUD window ID -> XComposite reconstruction must exclude HUD completely!
        hud_registry.update(
            vec![NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: u64::from(hud_win),
                display_id: None,
            }],
            CaptureExclusionMode::Composite,
        );

        let excluded = driver
            .capture_frame(None, None, None, Some("png"))
            .await
            .expect("native x11rb XComposite capture excluding HUD must succeed");
        let excluded_bytes = BASE64_STANDARD.decode(&excluded.data_base64).unwrap();
        let excluded_img = image::load_from_memory(&excluded_bytes).unwrap().to_rgba8();
        assert_eq!(
            excluded_img.get_pixel(80, 70).0,
            [0, 255, 0, 255],
            "XComposite capture must reveal green background window underneath excluded red HUD"
        );
        for y in 42..118 {
            for x in 42..198 {
                let p = excluded_img.get_pixel(x, y).0;
                assert_eq!(
                    p,
                    [0, 255, 0, 255],
                    "red HUD pixel leaked at ({x},{y}): {p:?}"
                );
            }
        }

        // HUD windows must also be hidden from list_windows().
        let listed = driver.list_windows(true).await.unwrap();
        let hud_hex = format!("0x{hud_win:x}");
        assert!(
            !listed.iter().any(|w| w.id == hud_hex),
            "excluded HUD window {hud_hex} must not appear in list_windows()"
        );

        let _ = conn.destroy_window(hud_win);
        let _ = conn.destroy_window(bg_win);
        let _ = conn.flush();
    }
}

#[tokio::test]
async fn x11_mit_shm_capture_and_xi2_takeover_detection() {
    // 1. Pure unit tests for MotionRing, XInputSources, valuator decoding, and sealed memfd.
    let mut ring = MotionRing::new();
    let t0 = Instant::now();
    assert!(!ring.record_motion(1.5, 0.5, t0, Some(100), 4.0));
    assert!(!ring.record_motion(-0.5, 1.0, t0 + Duration::from_millis(10), Some(110), 4.0));
    // Cumulative net displacement now reaches (5.0, 2.5) > 4.0 px deadband -> takeover!
    assert!(ring.record_motion(4.0, 1.0, t0 + Duration::from_millis(20), Some(120), 4.0));
    // After >250ms window gap, stale motion expires and sub-deadband jitter does NOT fire.
    assert!(!ring.record_motion(1.0, 0.0, t0 + Duration::from_millis(400), Some(500), 4.0));

    let sources = XInputSources::from_descriptors(&[
        XInputDeviceDescriptor {
            device_id: 4,
            is_slave_pointer: true,
            is_slave_keyboard: false,
            enabled: true,
            name: b"Virtual core XTEST pointer".to_vec(),
        },
        XInputDeviceDescriptor {
            device_id: 5,
            is_slave_pointer: false,
            is_slave_keyboard: true,
            enabled: true,
            name: b"Virtual core XTEST keyboard".to_vec(),
        },
        XInputDeviceDescriptor {
            device_id: 9,
            is_slave_pointer: true,
            is_slave_keyboard: false,
            enabled: true,
            name: b"USB Optical Mouse".to_vec(),
        },
        XInputDeviceDescriptor {
            device_id: 10,
            is_slave_pointer: false,
            is_slave_keyboard: true,
            enabled: true,
            name: b"AT Translated Set 2 keyboard".to_vec(),
        },
    ]);
    assert_eq!(sources.classify(4), InputProvenance::Synthetic);
    assert_eq!(sources.classify(5), InputProvenance::Synthetic);
    assert_eq!(sources.classify(9), InputProvenance::Physical);
    assert_eq!(sources.classify(10), InputProvenance::Physical);
    assert_eq!(sources.classify(99), InputProvenance::Physical);
    assert!(sources.has_physical_devices());

    // Sparse XI 2.1 Fp3232 decoding (Y-only mask=2 -> axisvalues[0] is Y).
    let (dx, dy) = decode_xi2_valuator_delta(2, &[(-2, 1 << 31)]);
    assert_eq!((dx, dy), (0.0, -1.5));

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let file = super::capture::create_sealed_shm_memfd(4096)
            .expect("sealed memfd_create must succeed on Linux");
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
        assert_eq!(seals, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW);
        assert_eq!(seals & libc::F_SEAL_WRITE, 0);
        assert!(file.set_len(4095).is_err());
        assert!(file.set_len(4097).is_err());
    }

    // 2. Live Xvfb integration assertions (MIT-SHM, XRender downscale, XTest, XI 2.1, RandR, clipboard).
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_some() {
        let _xvfb_guard = super::lock_xvfb_display().await;
        use base64::Engine as _;

        let driver = X11DesktopDriver::new();

        // Warm up connection, then verify native capture + timing.
        let frame = driver
            .capture_frame(None, None, None, Some("png"))
            .await
            .expect("native x11rb MIT-SHM capture must succeed on Xvfb");
        assert_eq!(frame.mime_type, "image/png");
        assert!(frame.width > 0 && frame.height > 0);
        let raw = BASE64_STANDARD.decode(&frame.data_base64).unwrap();
        let decoded = image::load_from_memory(&raw).unwrap();
        assert_eq!(decoded.width(), frame.width);
        assert_eq!(decoded.height(), frame.height);

        // Scaled capture via XRender downscale.
        let scaled = driver
            .capture_frame(None, None, Some(320), Some("png"))
            .await
            .expect("native x11rb scaled capture must succeed");
        assert!(
            scaled.width <= 320,
            "max_width=320 must downscale capture (got {})",
            scaled.width
        );

        // XTest pointer movement + XI 2.1 synthetic filtering via with_borrowed_cursor.
        driver
            .mouse_move(120.0, 90.0)
            .await
            .expect("native XTest mouse_move must succeed");
        let counters_before = driver
            .hardware_activity_counters()
            .await
            .expect("native query_pointer must succeed");
        assert_eq!(counters_before.cursor, CursorPoint { x: 120.0, y: 90.0 });
        assert_eq!(
            counters_before.mouse_events, 0,
            "synthetic XTest moves must NOT be misclassified as physical takeover"
        );

        let ((), borrow) =
            with_borrowed_cursor(&driver, CursorPoint { x: 240.0, y: 180.0 }, || async {
                driver
                    .mouse_click_in_place(agistack_runtime::DesktopMouseButton::Left, 1, &[])
                    .await
            })
            .await
            .expect("borrowed cursor click over XTest must succeed");
        assert!(
            !borrow.human_takeover,
            "synthetic XTest click must not trigger false human takeover"
        );
        assert_eq!(borrow.restored_to, CursorPoint { x: 120.0, y: 90.0 });

        // Physical XI 2.1 takeover event increments hardware_activity_counters -> yields takeover.
        let counters_ref = Arc::clone(driver.xi2_counters());
        let ((), takeover_borrow) =
            with_borrowed_cursor(&driver, CursorPoint { x: 260.0, y: 190.0 }, || async move {
                counters_ref.record_physical_motion_takeover();
                Ok(())
            })
            .await
            .expect("borrowed cursor with physical takeover completes");
        assert!(
            takeover_borrow.human_takeover,
            "physical XI 2.1 motion takeover must trigger human_takeover in with_borrowed_cursor"
        );

        // Diagnostics report native x11rb transport and active extensions (zero subprocesses).
        let diag = driver.diagnostics().await.unwrap();
        assert_eq!(diag.permissions["transport"], "x11rb");
        assert_eq!(diag.permissions["mit_shm"], true);
        assert_eq!(diag.permissions["xtest"], true);
        assert_eq!(diag.permissions["xcomposite"], true);
        assert_eq!(diag.permissions["xrender"], true);
        assert_eq!(diag.permissions["xi2"], true);
        eprintln!(
            "[x11-xvfb-diag] mit_shm={} xrender={} xcomposite={} xtest={} xi2={} atspi2={}",
            diag.permissions["mit_shm"],
            diag.permissions["xrender"],
            diag.permissions["xcomposite"],
            diag.permissions["xtest"],
            diag.permissions["xi2"],
            diag.permissions["atspi2"],
        );

        // Measure direct MIT-SHM raw readback latency and full PNG turnaround.
        let mut raw_engine = super::capture::X11CaptureEngine::connect().unwrap();
        let _ = raw_engine.capture_region(None, None, &[], None).unwrap();
        let shm_start = Instant::now();
        let raw_img = raw_engine.capture_region(None, None, &[], None).unwrap();
        let shm_ms = shm_start.elapsed().as_secs_f64() * 1000.0;
        let warm_start = Instant::now();
        let warm_frame = driver
            .capture_frame(None, None, None, Some("png"))
            .await
            .expect("warm native x11rb capture must succeed");
        let warm_ms = warm_start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "[x11-xvfb-capture] {}x{} raw_mit_shm={:.2}ms png_total={:.2}ms",
            raw_img.width(),
            raw_img.height(),
            shm_ms,
            warm_ms
        );
        assert_eq!(warm_frame.width, raw_img.width());
        assert_eq!(warm_frame.height, raw_img.height());

        // Native XTest keyboard and scroll injection succeed without subprocesses.
        driver
            .type_text("hi")
            .await
            .expect("native XTest type_text must succeed on Xvfb");
        driver
            .key_press("Return", &[])
            .await
            .expect("native XTest key_press must succeed on Xvfb");
        driver
            .key_combo(&["Control".into(), "a".into()])
            .await
            .expect("native XTest key_combo must succeed on Xvfb");
        driver
            .mouse_scroll(120.0, 90.0, 0.0, 2.0)
            .await
            .expect("native XTest mouse_scroll must succeed on Xvfb");
        driver
            .release_all_modifiers()
            .await
            .expect("native XTest release_all_modifiers must succeed on Xvfb");

        // RandR/root display enumeration returns at least 1 display.
        let displays = driver.list_displays().await.unwrap();
        assert!(
            !displays.is_empty(),
            "native RandR/root display enumeration must return at least 1 display on Xvfb"
        );

        // Native foreground_identity resolves a focused X11 window with WM_CLASS/WM_NAME/_NET_WM_PID.
        {
            use x11rb::connection::Connection as _;
            use x11rb::protocol::xproto::{
                AtomEnum, ConnectionExt as _, CreateWindowAux, InputFocus, PropMode, WindowClass,
            };
            use x11rb::rust_connection::RustConnection;
            use x11rb::wrapper::ConnectionExt as _;

            let (conn, screen_num) = RustConnection::connect(None).unwrap();
            let screen = &conn.setup().roots[screen_num];
            let focus_win = conn.generate_id().unwrap();
            conn.create_window(
                screen.root_depth,
                focus_win,
                screen.root,
                10,
                10,
                200,
                120,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                focus_win,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"OpenSky Test Window",
            )
            .unwrap();
            conn.change_property8(
                PropMode::REPLACE,
                focus_win,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"opensky\0OpenSkyApp\0",
            )
            .unwrap();
            let pid_atom = conn
                .intern_atom(false, b"_NET_WM_PID")
                .unwrap()
                .reply()
                .unwrap()
                .atom;
            conn.change_property32(
                PropMode::REPLACE,
                focus_win,
                pid_atom,
                AtomEnum::CARDINAL,
                &[std::process::id()],
            )
            .unwrap();
            conn.map_window(focus_win).unwrap().check().unwrap();
            conn.set_input_focus(InputFocus::PARENT, focus_win, x11rb::CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();
            conn.sync().unwrap();

            let fg = driver
                .foreground_identity()
                .await
                .expect("native EWMH foreground_identity must resolve focused window");
            assert_eq!(fg.window_id, format!("0x{focus_win:x}"));
            assert_eq!(fg.title, "OpenSky Test Window");
            assert_eq!(fg.app_id, "OpenSkyApp");
            assert_eq!(fg.pid, std::process::id());

            let _ = conn.destroy_window(focus_win);
            let _ = conn.flush();
        }

        // Native ICCCM clipboard write + read roundtrip (zero xclip).
        driver
            .clipboard_write_with_marker("agistack-native-x11-clip", Some("marker-x11-native"))
            .await
            .expect("native ICCCM clipboard write must succeed on Xvfb");
        let snap = driver
            .clipboard_read_snapshot()
            .await
            .expect("native ICCCM clipboard read must succeed on Xvfb");
        assert_eq!(snap.text.as_deref(), Some("agistack-native-x11-clip"));
        assert_eq!(snap.ownership_marker.as_deref(), Some("marker-x11-native"));
    }

    // 3. AT-SPI2 client degrades cleanly on unreachable socket without panicking or hanging.
    let unreachable_atspi =
        crate::atspi::AtspiClient::with_address("unix:path=/nonexistent/agistack-atspi-test.sock");
    assert!(!unreachable_atspi.probe_available().await);
    assert_eq!(
        unreachable_atspi.focused_protected_entry_state().await,
        ProtectedEntryState::Unavailable
    );
    assert!(unreachable_atspi
        .active_controls(None, None, Some(4))
        .await
        .unwrap()
        .is_empty());
    assert!(unreachable_atspi
        .direct_invoke("malformed-id", "click", None)
        .await
        .is_err());
    assert!(unreachable_atspi
        .direct_invoke("atspi::1.9|/org/a11y/atspi/accessible/1", "rm_rf", None)
        .await
        .is_err());
}
