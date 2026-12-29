//! Covering tests for Task 12 Review Round 1 fixes:
//! - WM-reparented HUD window exclusion & empty/occluded `XShape` handling
//! - Unmapped HUD windows not punching black holes in `safe_root_rects`
//! - Pre-resolved leak-proof modified click cleanup on partial error
//! - 32-bit ARGB single-window capture preserving `MIT-SHM` + `border_width` + HUD exclusion
//! - Concurrent runtime initialization preserving `Xi2SharedCounters::is_active()`

use std::sync::Mutex as StdMutex;

use super::composite::{clip_shape_rectangles, expand_excluded_with_parent_fn, IntRect};
use super::input::{execute_modified_click_ops, ModifiedClickOps};

#[test]
fn x11_excluded_ancestor_expansion_and_empty_or_occluded_xshape() {
    // 1. Reparented HUD window: root=1 -> wm_frame=10 -> inner_frame=15 -> hud_client=20.
    let expanded = expand_excluded_with_parent_fn(1, &[20], |w| match w {
        20 => Some(15),
        15 => Some(10),
        10 => Some(1),
        _ => None,
    });
    assert!(expanded.contains(&20), "raw HUD XID must be excluded");
    assert!(
        expanded.contains(&15),
        "intermediate wrapper XID must be excluded"
    );
    assert!(
        expanded.contains(&10),
        "top-level WM frame XID must be excluded"
    );
    assert!(!expanded.contains(&1), "root window must never be excluded");

    let area = IntRect::from_xywh(10, 10, 100, 100).unwrap();
    let region = IntRect::from_xywh(0, 0, 200, 200).unwrap();

    // 2. Empty XShape bounding list must yield zero rects (never fallback to full area).
    let empty_shape = clip_shape_rectangles(&[], area, 0, region, &[region]);
    assert!(
        empty_shape.is_empty(),
        "empty XShape bounding list must return empty, not full bounding box"
    );

    // 3. Shaped window whose rects are all occluded by higher windows must yield zero rects.
    let remaining_gap = IntRect::from_xywh(150, 150, 50, 50).unwrap();
    let occluded = clip_shape_rectangles(&[(0, 0, 50, 50)], area, 0, region, &[remaining_gap]);
    assert!(
        occluded.is_empty(),
        "fully occluded XShape rects must return empty, not fallback to full area"
    );

    // 4. Visible shaped rect with border_width offset clips accurately.
    let visible = clip_shape_rectangles(&[(4, 6, 30, 20)], area, 2, region, &[region]);
    assert_eq!(visible, vec![IntRect::from_xywh(16, 18, 30, 20).unwrap()]);
}

struct FailingClickOps {
    log: StdMutex<Vec<String>>,
    fail_resolve: Option<&'static str>,
    fail_key_down: Option<u8>,
    fail_button_down: bool,
    fail_button_up: bool,
}

impl FailingClickOps {
    fn new() -> Self {
        Self {
            log: StdMutex::new(Vec::new()),
            fail_resolve: None,
            fail_key_down: None,
            fail_button_down: false,
            fail_button_up: false,
        }
    }

    fn push(&self, entry: impl Into<String>) {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry.into());
    }

    fn events(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ModifiedClickOps for FailingClickOps {
    fn resolve_stroke(&self, token: &str) -> Result<(Option<u8>, u8), String> {
        if self.fail_resolve == Some(token) {
            return Err(format!("resolve failed for {token}"));
        }
        match token {
            "Control" => Ok((None, 37)),
            "Shift" => Ok((None, 50)),
            "Alt" => Ok((None, 64)),
            _ => Err(format!("unknown {token}")),
        }
    }

    fn key_down(&self, code: u8) -> Result<(), String> {
        if self.fail_key_down == Some(code) {
            return Err(format!("key_down failed for {code}"));
        }
        self.push(format!("kd:{code}"));
        Ok(())
    }

    fn key_up(&self, code: u8) -> Result<(), String> {
        self.push(format!("ku:{code}"));
        Ok(())
    }

    fn button_down(&self, btn: u8) -> Result<(), String> {
        if self.fail_button_down {
            return Err("button_down failed".into());
        }
        self.push(format!("bd:{btn}"));
        Ok(())
    }

    fn button_up(&self, btn: u8) -> Result<(), String> {
        if self.fail_button_up {
            self.push(format!("bu_err:{btn}"));
            return Err("button_up failed".into());
        }
        self.push(format!("bu:{btn}"));
        Ok(())
    }
}

#[test]
fn x11_modified_click_pre_resolves_and_unwinds_modifiers_on_partial_error() {
    let mods = vec!["Control".to_string(), "Shift".to_string()];

    // 1. Failure while resolving 2nd modifier presses ZERO keys.
    let mut ops1 = FailingClickOps::new();
    ops1.fail_resolve = Some("Shift");
    assert!(execute_modified_click_ops(&ops1, &mods, 1, 1).is_err());
    assert!(
        ops1.events().is_empty(),
        "resolve failure on 2nd modifier must emit zero key_down events: {:?}",
        ops1.events()
    );

    // 2. Failure on 2nd modifier key_down unwinds 1st modifier.
    let mut ops2 = FailingClickOps::new();
    ops2.fail_key_down = Some(50);
    assert!(execute_modified_click_ops(&ops2, &mods, 1, 1).is_err());
    assert_eq!(ops2.events(), vec!["kd:37", "ku:37"]);

    // 3. Failure on button_down unwinds all pressed modifiers in reverse order.
    let mut ops3 = FailingClickOps::new();
    ops3.fail_button_down = true;
    assert!(execute_modified_click_ops(&ops3, &mods, 1, 1).is_err());
    assert_eq!(ops3.events(), vec!["kd:37", "kd:50", "ku:50", "ku:37"]);

    // 4. Failure on button_up retries button_up cleanup and unwinds all modifiers.
    let mut ops4 = FailingClickOps::new();
    ops4.fail_button_up = true;
    assert!(execute_modified_click_ops(&ops4, &mods, 1, 1).is_err());
    assert_eq!(
        ops4.events(),
        vec!["kd:37", "kd:50", "bd:1", "bu_err:1", "bu_err:1", "ku:50", "ku:37"]
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn x11_reparented_hud_empty_shape_and_unmapped_hud_composite() {
    if std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let _xvfb_guard = super::lock_xvfb_display().await;
    use std::sync::Arc;

    use agistack_desktop_surface_protocol::{CaptureExclusionMode, NativeWindowHandle, WindowRole};
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine as _;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::composite::{self, ConnectionExt as _};
    use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
    use x11rb::protocol::xproto::{
        self, AtomEnum, ClipOrdering, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
        PropMode, Rectangle, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::X11DesktopDriver;
    use crate::driver::DesktopNativeDriver;
    use crate::hud_exclusion::HudExclusionRegistry;

    let (conn, screen_num) = RustConnection::connect(None).expect("connect Xvfb");
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let _ = conn.composite_redirect_subwindows(root, composite::Redirect::AUTOMATIC);

    // 1. Solid green background window (0,0)-(400,300).
    let bg_win = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        bg_win,
        root,
        0,
        0,
        400,
        300,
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
            width: 400,
            height: 300,
        }],
    )
    .unwrap()
    .check()
    .unwrap();

    // 2. Simulated WM reparenting frame (red) containing child HUD window (red) at (30,30)-(170,110).
    let wm_frame = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        wm_frame,
        root,
        30,
        30,
        140,
        80,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x00ff_0000)
            .override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        wm_frame,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"WM HUD Frame",
    )
    .unwrap()
    .check()
    .unwrap();

    let hud_child = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        hud_child,
        wm_frame,
        0,
        0,
        140,
        80,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new().background_pixel(0x00ff_0000),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(hud_child).unwrap().check().unwrap();
    conn.map_window(wm_frame).unwrap().check().unwrap();
    conn.configure_window(
        wm_frame,
        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    )
    .unwrap()
    .check()
    .unwrap();
    let hud_gc = conn.generate_id().unwrap();
    conn.create_gc(
        hud_gc,
        hud_child,
        &CreateGCAux::new().foreground(0x00ff_0000),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.poly_fill_rectangle(
        hud_child,
        hud_gc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: 140,
            height: 80,
        }],
    )
    .unwrap()
    .check()
    .unwrap();

    // 3. Blue overlay window at (200,30)-(320,110) with an EMPTY XShape bounding region.
    let shaped_win = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        shaped_win,
        root,
        200,
        30,
        120,
        80,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x0000_00ff)
            .override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.shape_rectangles(
        SO::SET,
        SK::BOUNDING,
        ClipOrdering::UNSORTED,
        shaped_win,
        0,
        0,
        &[],
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(shaped_win).unwrap().check().unwrap();
    conn.configure_window(
        shaped_win,
        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    )
    .unwrap()
    .check()
    .unwrap();

    // 4. Paint a yellow rectangle directly on the root window at (420, 40)-(520, 140)
    // outside bg_win, then create an UNMAPPED HUD window covering that exact rect.
    // Without the VIEWABLE check on excluded_rects, safe_root_rects would leave a black hole!
    let root_gc = conn.generate_id().unwrap();
    conn.create_gc(root_gc, root, &CreateGCAux::new().foreground(0x00ff_ff00))
        .unwrap()
        .check()
        .unwrap();
    conn.poly_fill_rectangle(
        root,
        root_gc,
        &[Rectangle {
            x: 420,
            y: 40,
            width: 100,
            height: 100,
        }],
    )
    .unwrap()
    .check()
    .unwrap();
    let unmapped_hud = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        unmapped_hud,
        root,
        420,
        40,
        100,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x00ff_0000)
            .override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    // Intentionally NOT mapped!

    conn.sync().unwrap();

    let driver = X11DesktopDriver::new();
    let hud_registry = Arc::new(HudExclusionRegistry::new());
    driver.attach_hud_exclusion(Arc::clone(&hud_registry));

    // Register ONLY inner reparented hud_child + unmapped_hud (NOT wm_frame directly!).
    hud_registry.update(
        vec![
            NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: u64::from(hud_child),
                display_id: None,
            },
            NativeWindowHandle {
                role: WindowRole::Panel,
                native_id: u64::from(unmapped_hud),
                display_id: None,
            },
        ],
        CaptureExclusionMode::Composite,
    );

    let frame = driver
        .capture_frame(None, None, None, Some("png"))
        .await
        .expect("XComposite capture with reparented HUD + empty shape + unmapped HUD");
    let bytes = BASE64_STANDARD.decode(&frame.data_base64).unwrap();
    let img = image::load_from_memory(&bytes).unwrap().to_rgba8();

    // Reparented WM frame + child HUD excluded -> pure green at (80, 60).
    assert_eq!(
        img.get_pixel(80, 60).0,
        [0, 255, 0, 255],
        "reparented WM HUD frame must be excluded via root-child ancestor resolution"
    );
    // Empty-shaped blue window must paint NOTHING -> pure green at (250, 60).
    assert_eq!(
        img.get_pixel(250, 60).0,
        [0, 255, 0, 255],
        "empty XShape bounding window must not paint its bounding box"
    );
    // Unmapped HUD window over root yellow must NOT punch a black hole -> pure yellow at (470, 90).
    assert_eq!(
        img.get_pixel(470, 90).0,
        [255, 255, 0, 255],
        "unmapped HUD window must not punch a black hole in safe_root_rects"
    );

    // list_windows(true) must hide the WM frame ancestor when only hud_child is registered.
    let listed = driver.list_windows(true).await.unwrap();
    let frame_hex = format!("0x{wm_frame:x}");
    assert!(
        !listed.iter().any(|w| w.id == frame_hex),
        "WM reparenting frame {frame_hex} of excluded HUD child must be omitted from list_windows"
    );

    let _ = conn.destroy_window(unmapped_hud);
    let _ = conn.destroy_window(shaped_win);
    let _ = conn.destroy_window(wm_frame);
    let _ = conn.destroy_window(bg_win);
    let _ = conn.flush();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn x11_argb32_single_window_border_width_and_hud_exclusion_preserve_shm() {
    if std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let _xvfb_guard = super::lock_xvfb_display().await;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::composite::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        self, ColormapAlloc, ConnectionExt as _, CreateGCAux, CreateWindowAux, Rectangle,
        VisualClass, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::capture::X11CaptureEngine;

    let (conn, screen_num) = RustConnection::connect(None).expect("connect Xvfb");
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let _ = conn.composite_redirect_subwindows(root, composite::Redirect::AUTOMATIC);

    let mut engine = X11CaptureEngine::connect().expect("X11CaptureEngine connect");
    assert!(
        engine.diagnostics().mit_shm,
        "MIT-SHM must be active before 32-bit ARGB capture"
    );

    // 1. 32-bit ARGB bordered window capture must succeed AND keep MIT-SHM segment alive.
    let argb_visual = screen
        .allowed_depths
        .iter()
        .find(|d| d.depth == 32)
        .and_then(|d| {
            d.visuals
                .iter()
                .find(|v| v.class == VisualClass::TRUE_COLOR)
                .map(|v| v.visual_id)
        });
    if let Some(vis32) = argb_visual {
        let cmap = conn.generate_id().unwrap();
        conn.create_colormap(ColormapAlloc::NONE, cmap, root, vis32)
            .unwrap()
            .check()
            .unwrap();
        let argb_win = conn.generate_id().unwrap();
        conn.create_window(
            32,
            argb_win,
            root,
            20,
            20,
            120,
            80,
            6, // non-zero border_width
            WindowClass::INPUT_OUTPUT,
            vis32,
            &CreateWindowAux::new()
                .background_pixel(0xff00_ffff)
                .border_pixel(0xffff_0000)
                .colormap(cmap)
                .override_redirect(1),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(argb_win).unwrap().check().unwrap();
        let gc32 = conn.generate_id().unwrap();
        conn.create_gc(gc32, argb_win, &CreateGCAux::new().foreground(0xff00_ffff))
            .unwrap()
            .check()
            .unwrap();
        conn.poly_fill_rectangle(
            argb_win,
            gc32,
            &[Rectangle {
                x: 0,
                y: 0,
                width: 120,
                height: 80,
            }],
        )
        .unwrap()
        .check()
        .unwrap();
        conn.sync().unwrap();

        let img32 = engine
            .capture_region(None, Some(argb_win), &[], None)
            .expect("32-bit ARGB single-window capture must succeed");
        assert_eq!((img32.width(), img32.height()), (120, 80));
        assert_eq!(
            img32.get_pixel(0, 0).0,
            [0, 255, 255, 255],
            "border_width must be skipped so (0,0) is cyan client interior, not red border"
        );
        assert_eq!(img32.get_pixel(60, 40).0, [0, 255, 255, 255]);
        assert!(
            engine.diagnostics().mit_shm,
            "MIT-SHM segment must remain alive after 32-bit ARGB window capture"
        );

        let _ = conn.destroy_window(argb_win);
        let _ = conn.free_colormap(cmap);
    }

    // 2. Single-window capture of a bordered 24-bit window overlapped by an excluded red HUD.
    let target_win = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        target_win,
        root,
        30,
        30,
        160,
        100,
        5,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x0000_ff00)
            .border_pixel(0x0000_00ff)
            .override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(target_win).unwrap().check().unwrap();
    let tgc = conn.generate_id().unwrap();
    conn.create_gc(tgc, target_win, &CreateGCAux::new().foreground(0x0000_ff00))
        .unwrap()
        .check()
        .unwrap();
    conn.poly_fill_rectangle(
        target_win,
        tgc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: 160,
            height: 100,
        }],
    )
    .unwrap()
    .check()
    .unwrap();

    let hud_overlay = conn.generate_id().unwrap();
    conn.create_window(
        screen.root_depth,
        hud_overlay,
        root,
        50,
        50,
        80,
        40,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(0x00ff_0000)
            .override_redirect(1),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.map_window(hud_overlay).unwrap().check().unwrap();
    conn.configure_window(
        hud_overlay,
        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    )
    .unwrap()
    .check()
    .unwrap();
    let hgc = conn.generate_id().unwrap();
    conn.create_gc(
        hgc,
        hud_overlay,
        &CreateGCAux::new().foreground(0x00ff_0000),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.poly_fill_rectangle(
        hud_overlay,
        hgc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: 80,
            height: 40,
        }],
    )
    .unwrap()
    .check()
    .unwrap();
    conn.sync().unwrap();

    let single = engine
        .capture_region(None, Some(target_win), &[u64::from(hud_overlay)], None)
        .expect("single-window capture with overlapping excluded HUD");
    assert_eq!((single.width(), single.height()), (160, 100));
    assert_eq!(single.get_pixel(0, 0).0, [0, 255, 0, 255]);
    assert_eq!(
        single.get_pixel(40, 30).0,
        [0, 255, 0, 255],
        "overlapping excluded HUD must never leak into single-window capture"
    );

    let _ = conn.destroy_window(hud_overlay);
    let _ = conn.destroy_window(target_win);
    let _ = conn.flush();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn x11_concurrent_runtime_init_preserves_xi2_active_state() {
    if std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let _xvfb_guard = super::lock_xvfb_display().await;
    use std::sync::Arc;

    use super::X11DesktopDriver;
    use crate::driver::DesktopNativeDriver;

    let driver = Arc::new(X11DesktopDriver::new());
    let mut handles = Vec::new();
    for idx in 0..8 {
        let drv = Arc::clone(&driver);
        handles.push(tokio::spawn(async move {
            match idx % 4 {
                0 => drv.capabilities().await.map(|_| ()),
                1 => drv.diagnostics().await.map(|_| ()),
                2 => drv.hardware_activity_counters().await.map(|_| ()),
                _ => drv
                    .capture_frame(None, None, Some(160), Some("png"))
                    .await
                    .map(|_| ()),
            }
        }));
    }
    for h in handles {
        h.await
            .expect("concurrent X11 init task joined")
            .expect("concurrent X11 init call succeeded");
    }
    assert!(
        driver.xi2_counters().is_active(),
        "concurrent runtime init must serialize Xi2Monitor creation and keep xi2 active"
    );
}
