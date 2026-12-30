//! Linux X11 surface backend (`x11rb` 32-bit ARGB windows, XShape rounded-rect
//! scanline masks, per-monitor RandR click-through overlays, non-focus-stealing
//! Approval Card, `XGrabKey` hotkeys + dynamic Escape stop, and instant `Notify`
//! wake on events).

pub mod hotkeys;
pub mod input;
pub mod shape;
pub mod windows;

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, DisplayRect, NativeWindowHandle, UiSurfaceCapabilities, WindowRole,
};
use tiny_skia::Pixmap;
use tokio::sync::Notify;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::shape::ConnectionExt as _;
use x11rb::protocol::xproto::{
    ColormapAlloc, ConnectionExt as _, CreateGCAux, EventMask, Gcontext, InputFocus,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::i18n::UiStrings;
use crate::platform::{SurfaceBackend, SurfaceEvent};
use crate::render::approval::RenderedApproval;
use crate::render::panel::RenderedPanel;
use crate::render::pill::RenderedPill;
use crate::render::Rect;
use crate::state::UiState;

use self::hotkeys::X11HotkeyManager;
use self::input::{X11InputMapper, X11InputTargets};
use self::windows::{
    detect_capture_exclusion, find_argb32_visual, query_displays, X11Atoms, X11LayerWindow,
    X11ScreenContext,
};

struct SharedEventState {
    events: Mutex<VecDeque<SurfaceEvent>>,
    expose_windows: Mutex<Vec<u32>>,
    panel_focus_lost: AtomicBool,
    panel_focus_requested: AtomicBool,
    panel_input_rect: Mutex<Rect>,
    waker: Mutex<Option<Arc<Notify>>>,
    bound_match: Mutex<Option<(String, u8, x11rb::protocol::xproto::KeyButMask)>>,
    approval_open: AtomicBool,
    stop: AtomicBool,
}

fn should_focus_panel_on_render(was_mapped: bool, focus_requested: bool) -> bool {
    !was_mapped || focus_requested
}

impl SharedEventState {
    fn notify_waker(&self) {
        if let Some(waker) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            waker.notify_one();
        }
    }

    fn push_event(&self, ev: SurfaceEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ev);
        self.notify_waker();
    }

    fn push_expose(&self, window: u32) {
        let mut exposed = self
            .expose_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !exposed.contains(&window) {
            exposed.push(window);
        }
        drop(exposed);
        self.notify_waker();
    }
}

/// Native Linux X11 (and XWayland fallback) [`SurfaceBackend`].
pub struct X11Backend {
    conn: Arc<RustConnection>,
    screen_num: usize,
    screen_ctx: X11ScreenContext,
    gc: Gcontext,
    via_xwayland: bool,
    capture_exclusion: CaptureExclusionMode,
    displays: Vec<DisplayRect>,
    pill: X11LayerWindow,
    panel: X11LayerWindow,
    approval: X11LayerWindow,
    overlays: HashMap<String, X11LayerWindow>,
    mapper: X11InputMapper,
    hotkeys: X11HotkeyManager,
    shared: Arc<SharedEventState>,
    wake_tx: UnixStream,
    event_thread: Option<JoinHandle<()>>,
    panel_focused: bool,
}

impl X11Backend {
    pub fn connect(via_xwayland: bool) -> Result<Self, String> {
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("X11 connect failed: {e}"))?;
        let conn = Arc::new(conn);
        let root = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| "missing X11 screen root".to_owned())?
            .root;

        let shape_ver = conn
            .shape_query_version()
            .map_err(|e| format!("shape_query_version: {e}"))?
            .reply()
            .map_err(|e| format!("shape_query_version reply: {e}"))?;
        if (shape_ver.major_version, shape_ver.minor_version) < (1, 1) {
            return Err("X11 XShape >= 1.1 required for input masking".into());
        }

        let _ = conn.randr_select_input(
            root,
            NotifyMask::SCREEN_CHANGE
                | NotifyMask::OUTPUT_CHANGE
                | NotifyMask::CRTC_CHANGE
                | NotifyMask::RESOURCE_CHANGE,
        );

        let visual = find_argb32_visual(&conn, screen_num)?;
        let colormap = conn
            .generate_id()
            .map_err(|e| format!("generate colormap id: {e}"))?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)
            .map_err(|e| format!("create_colormap: {e}"))?
            .check()
            .map_err(|e| format!("create_colormap check: {e}"))?;

        let atoms = X11Atoms::intern(&conn, screen_num)?;
        let screen_ctx = X11ScreenContext {
            root,
            visual,
            colormap,
            atoms,
        };
        let capture_exclusion = detect_capture_exclusion(&conn, atoms, via_xwayland);
        let displays = query_displays(&conn, screen_num);
        let primary_id = displays.first().map(|d| d.display_id.clone());

        let interactive_mask = EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::KEY_PRESS
            | EventMask::FOCUS_CHANGE;

        let pill = X11LayerWindow::create(
            &conn,
            screen_ctx,
            interactive_mask,
            false,
            primary_id.clone(),
        )?;
        let panel = X11LayerWindow::create(
            &conn,
            screen_ctx,
            interactive_mask,
            false,
            primary_id.clone(),
        )?;
        let approval =
            X11LayerWindow::create(&conn, screen_ctx, interactive_mask, false, primary_id)?;

        let mut overlays = HashMap::new();
        for disp in &displays {
            if let Ok(win) = X11LayerWindow::create(
                &conn,
                screen_ctx,
                EventMask::NO_EVENT,
                true,
                Some(disp.display_id.clone()),
            ) {
                overlays.insert(disp.display_id.clone(), win);
            }
        }

        let gc = conn
            .generate_id()
            .map_err(|e| format!("generate gc id: {e}"))?;
        conn.create_gc(gc, pill.window, &CreateGCAux::new().graphics_exposures(0))
            .map_err(|e| format!("create_gc: {e}"))?
            .check()
            .map_err(|e| format!("create_gc check: {e}"))?;

        let mapper = X11InputMapper::from_connection(&conn);
        let thread_mapper = X11InputMapper::from_connection(&conn);
        let targets = X11InputTargets {
            root,
            pill: pill.window,
            panel: panel.window,
            approval: approval.window,
        };

        let shared = Arc::new(SharedEventState {
            events: Mutex::new(VecDeque::new()),
            expose_windows: Mutex::new(Vec::new()),
            panel_focus_lost: AtomicBool::new(false),
            panel_focus_requested: AtomicBool::new(false),
            panel_input_rect: Mutex::new(Rect::default()),
            waker: Mutex::new(None),
            bound_match: Mutex::new(None),
            approval_open: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });

        let (wake_rx, wake_tx) =
            UnixStream::pair().map_err(|e| format!("create X11 wakeup pipe: {e}"))?;
        let _ = wake_rx.set_nonblocking(true);
        let _ = wake_tx.set_nonblocking(true);

        let thread_conn = Arc::clone(&conn);
        let thread_shared = Arc::clone(&shared);
        let event_thread = thread::Builder::new()
            .name("opensky-x11-events".into())
            .spawn(move || {
                run_x11_event_loop(thread_conn, thread_mapper, targets, thread_shared, wake_rx);
            })
            .ok();

        Ok(Self {
            conn,
            screen_num,
            screen_ctx,
            gc,
            via_xwayland,
            capture_exclusion,
            displays,
            pill,
            panel,
            approval,
            overlays,
            mapper,
            hotkeys: X11HotkeyManager::default(),
            shared,
            wake_tx,
            event_thread,
            panel_focused: false,
        })
    }

    fn primary_display(&self) -> DisplayRect {
        self.displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| self.displays.first())
            .cloned()
            .unwrap_or(DisplayRect {
                display_id: format!("x11-screen-{}", self.screen_num),
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                primary: true,
            })
    }

    fn sync_server_barrier(&self) {
        let _ = self.conn.flush();
        let _ = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.wake_tx.write(&[1]);
        if let Some(handle) = self.event_thread.take() {
            let _ = handle.join();
        }
        self.hotkeys.ungrab_all(&self.conn, self.screen_ctx.root);
        self.pill.destroy(&self.conn);
        self.panel.destroy(&self.conn);
        self.approval.destroy(&self.conn);
        for (_, mut ov) in self.overlays.drain() {
            ov.destroy(&self.conn);
        }
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.free_colormap(self.screen_ctx.colormap);
        let _ = self.conn.flush();
    }
}

impl SurfaceBackend for X11Backend {
    fn platform_name(&self) -> &'static str {
        if self.via_xwayland {
            "linux-xwayland"
        } else {
            "linux-x11"
        }
    }

    fn capabilities(&self) -> UiSurfaceCapabilities {
        UiSurfaceCapabilities {
            pill: true,
            overlay: true,
            approval: true,
            tray: super::has_linux_dbus_session(),
            global_hotkeys: !self.via_xwayland,
            inline_ime: true,
            capture_exclusion: self.capture_exclusion,
        }
    }

    fn displays(&self) -> Vec<DisplayRect> {
        self.displays.clone()
    }

    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        *self.shared.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn apply_state(&mut self, state: &UiState, _strings: &UiStrings) {
        if !state.pill_visible {
            self.pill.unmap(&self.conn);
        }
        if !(state.panel_expanded && state.snapshot.enabled) {
            self.panel.unmap(&self.conn);
            self.panel_focused = false;
        }
        let has_approval = state.approval.is_some() && state.snapshot.enabled;
        self.shared
            .approval_open
            .store(has_approval, Ordering::Release);
        if !has_approval {
            self.approval.unmap(&self.conn);
        }
        if !state.snapshot.enabled
            || !state.snapshot.show_overlay_marks
            || state.overlay.primitives().is_empty()
        {
            for ov in self.overlays.values_mut() {
                ov.unmap(&self.conn);
            }
        }

        self.hotkeys.sync_hotkey(
            &self.conn,
            self.screen_ctx.root,
            &self.mapper,
            state.bound_hotkey.as_ref(),
        );
        self.hotkeys.sync_escape_stop(
            &self.conn,
            self.screen_ctx.root,
            &self.mapper,
            state.escape_stop_armed,
        );
        self.hotkeys.sync_approval_hotkey(
            &self.conn,
            self.screen_ctx.root,
            &self.mapper,
            has_approval,
        );
        let next_match = self
            .hotkeys
            .bound_match()
            .map(|(id, kc, km)| (id.to_owned(), kc, km));
        *self
            .shared
            .bound_match
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = next_match;
    }

    fn render_pill(&mut self, rendered: &RenderedPill) {
        let primary = self.primary_display();
        let w = rendered.pixmap.width();
        let x = primary.x + ((primary.width.saturating_sub(w)) / 2) as i32;
        let y = primary.y + 18;
        let _ = self.pill.present(
            &self.conn,
            self.gc,
            &rendered.pixmap,
            x,
            y,
            rendered.corner_radius_px,
        );
    }

    fn render_panel(&mut self, rendered: &RenderedPanel) {
        let primary = self.primary_display();
        let w = rendered.pixmap.width();
        let x = primary.x + ((primary.width.saturating_sub(w)) / 2) as i32;
        let y = primary.y + 74;
        let was_mapped = self.panel.mapped;
        *self
            .shared
            .panel_input_rect
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = rendered.hits.input_box;
        let _ = self.panel.present(
            &self.conn,
            self.gc,
            &rendered.pixmap,
            x,
            y,
            rendered.corner_radius_px,
        );
        let focus_requested = self
            .shared
            .panel_focus_requested
            .swap(false, Ordering::AcqRel);
        if should_focus_panel_on_render(was_mapped, focus_requested) {
            let _ = self.conn.set_input_focus(
                InputFocus::POINTER_ROOT,
                self.panel.window,
                x11rb::CURRENT_TIME,
            );
            let _ = self.conn.flush();
            self.panel_focused = true;
        }
    }

    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap) {
        let display = self
            .displays
            .iter()
            .find(|d| d.display_id == display_id)
            .cloned()
            .unwrap_or_else(|| self.primary_display());

        let has_ink = pixmap.pixels().iter().any(|p| p.alpha() > 0);
        if !has_ink {
            if let Some(win) = self.overlays.get_mut(display_id) {
                win.unmap(&self.conn);
            }
            return;
        }

        if !self.overlays.contains_key(display_id) {
            if let Ok(win) = X11LayerWindow::create(
                &self.conn,
                self.screen_ctx,
                EventMask::NO_EVENT,
                true,
                Some(display_id.to_owned()),
            ) {
                self.overlays.insert(display_id.to_owned(), win);
            }
        }
        if let Some(win) = self.overlays.get_mut(display_id) {
            let _ = win.present(&self.conn, self.gc, pixmap, display.x, display.y, 0.0);
        }
    }

    fn render_approval(&mut self, rendered: &RenderedApproval) {
        let primary = self.primary_display();
        let w = rendered.pixmap.width();
        let h = rendered.pixmap.height();
        let x = primary.x + ((primary.width.saturating_sub(w)) / 2) as i32;
        let y = primary.y + ((primary.height.saturating_sub(h)) / 2) as i32;
        let _ = self.approval.present(
            &self.conn,
            self.gc,
            &rendered.pixmap,
            x,
            y,
            rendered.corner_radius_px,
        );
    }

    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>) {
        self.panel.unmap(&self.conn);
        self.panel_focused = false;
        if let Some(pill) = cleared_pill {
            self.render_pill(pill);
        } else {
            self.pill.unmap(&self.conn);
        }
        self.sync_server_barrier();
    }

    fn window_handles(&self) -> Vec<NativeWindowHandle> {
        let mut handles = Vec::with_capacity(3 + self.overlays.len());
        handles.push(NativeWindowHandle {
            role: WindowRole::Pill,
            native_id: u64::from(self.pill.window),
            display_id: self.pill.display_id.clone(),
        });
        handles.push(NativeWindowHandle {
            role: WindowRole::Panel,
            native_id: u64::from(self.panel.window),
            display_id: self.panel.display_id.clone(),
        });
        handles.push(NativeWindowHandle {
            role: WindowRole::Approval,
            native_id: u64::from(self.approval.window),
            display_id: self.approval.display_id.clone(),
        });
        for ov in self.overlays.values() {
            handles.push(NativeWindowHandle {
                role: WindowRole::Canvas,
                native_id: u64::from(ov.window),
                display_id: ov.display_id.clone(),
            });
        }
        handles
    }

    fn capture_exclusion_mode(&self) -> CaptureExclusionMode {
        self.capture_exclusion
    }

    fn poll_events(&mut self) -> Vec<SurfaceEvent> {
        if self.shared.panel_focus_lost.swap(false, Ordering::AcqRel) {
            self.panel_focused = false;
        }
        let exposed: Vec<u32> = self
            .shared
            .expose_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for wid in exposed {
            if wid == self.pill.window && self.pill.mapped {
                self.pill.repair_expose(&self.conn, self.gc);
            } else if wid == self.panel.window && self.panel.mapped {
                self.panel.repair_expose(&self.conn, self.gc);
            } else if wid == self.approval.window && self.approval.mapped {
                self.approval.repair_expose(&self.conn, self.gc);
            } else {
                for ov in self.overlays.values() {
                    if ov.window == wid && ov.mapped {
                        ov.repair_expose(&self.conn, self.gc);
                        break;
                    }
                }
            }
        }

        let mut queue = self.shared.events.lock().unwrap_or_else(|e| e.into_inner());
        let events: Vec<SurfaceEvent> = queue.drain(..).collect();
        drop(queue);

        let mut out = Vec::with_capacity(events.len());
        for ev in events {
            match ev {
                SurfaceEvent::WindowHandlesChanged => {
                    self.displays = query_displays(&self.conn, self.screen_num);
                    out.push(SurfaceEvent::WindowHandlesChanged);
                }
                other => out.push(other),
            }
        }
        out
    }
}

fn run_x11_event_loop(
    conn: Arc<RustConnection>,
    mut mapper: X11InputMapper,
    targets: X11InputTargets,
    shared: Arc<SharedEventState>,
    mut wake_rx: UnixStream,
) {
    let conn_fd = conn.stream().as_raw_fd();
    let wake_fd = wake_rx.as_raw_fd();
    let mut drain = [0_u8; 64];

    while !shared.stop.load(Ordering::Acquire) {
        let mut fds = [
            libc::pollfd {
                fd: conn_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` points to 2 valid initialized `pollfd` entries for the call.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
        if rc < 0 {
            continue;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let _ = wake_rx.read(&mut drain);
        }
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => handle_raw_x11_event(&event, &mut mapper, targets, &shared),
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
}

fn handle_raw_x11_event(
    event: &Event,
    mapper: &mut X11InputMapper,
    targets: X11InputTargets,
    shared: &SharedEventState,
) {
    match event {
        Event::ButtonPress(ev) => {
            if let Some(se) = mapper.map_button_press(ev, targets) {
                if let SurfaceEvent::PanelClick { x, y } = &se {
                    let in_input = shared
                        .panel_input_rect
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains(*x, *y);
                    if in_input {
                        shared.panel_focus_requested.store(true, Ordering::Release);
                    }
                }
                shared.push_event(se);
            }
        }
        Event::KeyPress(ev) => {
            let bound = shared
                .bound_match
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let bound_ref = bound.as_ref().map(|(id, kc, km)| (id.as_str(), *kc, *km));
            let approval_open = shared.approval_open.load(Ordering::Acquire);
            if let Some(se) = mapper.map_key_press(ev, targets, bound_ref, approval_open) {
                shared.push_event(se);
            }
        }
        Event::Expose(ev) if ev.count == 0 => {
            shared.push_expose(ev.window);
        }
        Event::FocusOut(ev) if ev.event == targets.panel => {
            shared.panel_focus_lost.store(true, Ordering::Release);
        }
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            shared.push_event(SurfaceEvent::WindowHandlesChanged);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use agistack_desktop_surface_protocol::{BootstrapConfig, WindowRole};
    use x11rb::protocol::xproto::{ExposeEvent, FocusOutEvent, NotifyDetail, NotifyMode};

    use super::*;
    use crate::i18n::strings_for;
    use crate::render::pill::render_pill;
    use crate::render::RenderContext;

    #[test]
    fn x11_raw_events_track_expose_and_panel_focus_out() {
        let shared = SharedEventState {
            events: Mutex::new(VecDeque::new()),
            expose_windows: Mutex::new(Vec::new()),
            panel_focus_lost: AtomicBool::new(false),
            panel_focus_requested: AtomicBool::new(false),
            panel_input_rect: Mutex::new(Rect::default()),
            waker: Mutex::new(None),
            bound_match: Mutex::new(None),
            approval_open: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        };
        let targets = X11InputTargets {
            root: 1,
            pill: 10,
            panel: 20,
            approval: 30,
        };
        let mut mapper = X11InputMapper::from_test_empty();

        // Non-zero count Expose is coalesced; count == 0 queues window for repair.
        handle_raw_x11_event(
            &Event::Expose(ExposeEvent {
                response_type: 12,
                sequence: 1,
                window: targets.approval,
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                count: 2,
            }),
            &mut mapper,
            targets,
            &shared,
        );
        assert!(shared.expose_windows.lock().unwrap().is_empty());

        handle_raw_x11_event(
            &Event::Expose(ExposeEvent {
                response_type: 12,
                sequence: 2,
                window: targets.approval,
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                count: 0,
            }),
            &mut mapper,
            targets,
            &shared,
        );
        assert_eq!(
            *shared.expose_windows.lock().unwrap(),
            vec![targets.approval]
        );

        // FocusOut records lost focus without forcing background repaints to steal focus back.
        handle_raw_x11_event(
            &Event::FocusOut(FocusOutEvent {
                response_type: 10,
                detail: NotifyDetail::NONLINEAR,
                sequence: 3,
                event: targets.panel,
                mode: NotifyMode::NORMAL,
            }),
            &mut mapper,
            targets,
            &shared,
        );
        assert!(shared.panel_focus_lost.load(Ordering::Acquire));
        assert!(!should_focus_panel_on_render(true, false));
        assert!(should_focus_panel_on_render(false, false));
        assert!(should_focus_panel_on_render(true, true));
    }

    #[test]
    fn x11_backend_maps_argb_pill_reports_window_handle_and_flushes_clear() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let mut backend = X11Backend::connect(false).expect("connect to X11 display");
        let bootstrap = BootstrapConfig {
            protocol_version: 1,
            endpoint: "/tmp/test.sock".into(),
            nonce: "0".repeat(64),
            plugin_id: "agistack.opensky".into(),
            locale: "en".into(),
            initial_enabled: true,
        };
        let state = UiState::from_bootstrap(&bootstrap);
        let strings = strings_for("en");
        let mut ctx = RenderContext::new();
        let pill = render_pill(&mut ctx, &state, strings, backend.scale_factor());

        backend.apply_state(&state, strings);
        backend.render_pill(&pill);

        let handles = backend.window_handles();
        let pill_handle = handles
            .iter()
            .find(|h| h.role == WindowRole::Pill)
            .expect("pill native window handle must be reported");
        assert_ne!(pill_handle.native_id, 0, "X11 window ID must be non-zero");

        backend.clear_hud_for_recording_sync(Some(&pill));
        assert!(backend.pill.mapped);
    }
}
