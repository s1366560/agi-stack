//! Linux Wayland surface backend (`zwlr_layer_shell_v1` + `wl_shm` +
//! `wl_region` input mask + `zwp_text_input_manager_v3` inline IME +
//! `xdg-desktop-portal` `GlobalShortcuts`).

pub mod input;
pub mod layer_shell;
pub mod portal;
pub mod shm;
mod worker;

use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, DisplayRect, NativeWindowHandle, UiSurfaceCapabilities,
};
use tiny_skia::Pixmap;
use tokio::sync::Notify;
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{delegate_noop, Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::ZwlrLayerShellV1;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, ZwlrLayerSurfaceV1,
};

use crate::i18n::UiStrings;
use crate::platform::{logical_display_dimensions, SurfaceBackend, SurfaceEvent};
use crate::render::approval::RenderedApproval;
use crate::render::panel::RenderedPanel;
use crate::render::pill::RenderedPill;
use crate::state::UiState;

use self::input::WaylandInputState;
use self::layer_shell::LayerSurfaceMeta;
use self::portal::PortalShortcutsBridge;
use self::worker::{run_wayland_worker, OwnedLayerFrame, WaylandCmd};

pub use self::layer_shell::probe_wlr_layer_shell;

pub(super) struct OutputEntry {
    global_name: u32,
    pub wl: WlOutput,
    phys_width: u32,
    phys_height: u32,
    pub display: DisplayRect,
}

impl OutputEntry {
    fn refresh_logical_size(&mut self) {
        let (lw, lh) = logical_display_dimensions(
            self.phys_width,
            self.phys_height,
            self.display.scale_factor,
        );
        self.display.width = lw;
        self.display.height = lh;
    }
}

/// Wayland client dispatch state owned exclusively by the Wayland worker thread.
pub struct WaylandState {
    pub(super) compositor: Option<WlCompositor>,
    pub(super) shm: Option<WlShm>,
    pub(super) layer_shell: Option<ZwlrLayerShellV1>,
    seat: Option<WlSeat>,
    text_input_mgr: Option<ZwpTextInputManagerV3>,
    pub(super) outputs: Vec<OutputEntry>,
    pub input: WaylandInputState,
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    shared_displays: Arc<Mutex<Vec<DisplayRect>>>,
}

impl WaylandState {
    fn new(
        events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
        waker: Arc<Mutex<Option<Arc<Notify>>>>,
        shared_displays: Arc<Mutex<Vec<DisplayRect>>>,
    ) -> Self {
        Self {
            compositor: None,
            shm: None,
            layer_shell: None,
            seat: None,
            text_input_mgr: None,
            outputs: Vec::new(),
            input: WaylandInputState::default(),
            events,
            waker,
            shared_displays,
        }
    }

    pub fn emit(&self, event: SurfaceEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(event);
        if let Some(waker) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            waker.notify_one();
        }
    }

    fn sync_shared_displays(&mut self) {
        let mut list: Vec<DisplayRect> = self.outputs.iter().map(|o| o.display.clone()).collect();
        if list.is_empty() {
            list.push(DisplayRect {
                display_id: "wayland-output-0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            });
        } else if !list.iter().any(|d| d.primary) {
            list[0].primary = true;
        }
        let primary_scale = list
            .iter()
            .find(|d| d.primary)
            .map(|d| d.scale_factor as f32)
            .unwrap_or(1.0)
            .clamp(1.0, 4.0);
        self.input.surface_scale = primary_scale;
        *self
            .shared_displays
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = list;
    }
}

delegate_noop!(WaylandState: ignore WlCompositor);
delegate_noop!(WaylandState: ignore WlSurface);
delegate_noop!(WaylandState: ignore WlRegion);
delegate_noop!(WaylandState: ignore WlShm);
delegate_noop!(WaylandState: ignore WlShmPool);
delegate_noop!(WaylandState: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandState: ignore ZwpTextInputManagerV3);

impl Dispatch<WlBuffer, Arc<AtomicBool>> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            released.store(true, Ordering::Release);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, Arc<LayerSurfaceMeta>> for WaylandState {
    fn event(
        _: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        meta: &Arc<LayerSurfaceMeta>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                meta.configured.store(true, Ordering::Release);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                meta.closed.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(7), qh, ()));
                }
                "zwp_text_input_manager_v3" => {
                    state.text_input_mgr = Some(registry.bind(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let wl = registry.bind(name, version.min(4), qh, name);
                    let primary = state.outputs.is_empty();
                    state.outputs.push(OutputEntry {
                        global_name: name,
                        wl,
                        phys_width: 1920,
                        phys_height: 1080,
                        display: DisplayRect {
                            display_id: format!("wl-output-{name}"),
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            scale_factor: 1.0,
                            primary,
                        },
                    });
                    state.sync_shared_displays();
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|o| o.global_name != name);
                state.sync_shared_displays();
                state.emit(SurfaceEvent::WindowHandlesChanged);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            state.input.on_seat_capabilities(seat, caps, qh);
        }
    }
}

impl Dispatch<WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(entry) = state
            .outputs
            .iter_mut()
            .find(|o| o.global_name == *global_name)
        {
            match event {
                wl_output::Event::Geometry { x, y, .. } => {
                    entry.display.x = x;
                    entry.display.y = y;
                }
                wl_output::Event::Mode { width, height, .. } => {
                    if width > 0 && height > 0 {
                        entry.phys_width = width as u32;
                        entry.phys_height = height as u32;
                        entry.refresh_logical_size();
                    }
                }
                wl_output::Event::Scale { factor } if factor > 0 => {
                    entry.display.scale_factor = f64::from(factor);
                    entry.refresh_logical_size();
                }
                wl_output::Event::Name { name } if !name.is_empty() => {
                    entry.display.display_id = name;
                }
                wl_output::Event::Done => {
                    state.sync_shared_displays();
                }
                _ => {}
            }
        }
    }
}

/// Native Linux Wayland (`zwlr_layer_shell_v1`) [`SurfaceBackend`].
pub struct WaylandBackend {
    cmd_tx: mpsc::Sender<WaylandCmd>,
    wake_tx: UnixStream,
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    displays: Arc<Mutex<Vec<DisplayRect>>>,
    handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
    has_inline_ime: bool,
    portal: PortalShortcutsBridge,
    worker: Option<JoinHandle<()>>,
}

impl WaylandBackend {
    pub fn connect() -> Result<Self, String> {
        let conn =
            Connection::connect_to_env().map_err(|e| format!("Wayland connect failed: {e}"))?;
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let waker = Arc::new(Mutex::new(None));
        let displays = Arc::new(Mutex::new(Vec::new()));
        let handles = Arc::new(Mutex::new(Vec::new()));

        let mut queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = WaylandState::new(
            Arc::clone(&events),
            Arc::clone(&waker),
            Arc::clone(&displays),
        );
        // Roundtrip 1: discover and bind globals (compositor, shm, layer-shell, outputs, seat).
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland initial roundtrip failed: {e}"))?;

        if state.layer_shell.is_none() || state.compositor.is_none() || state.shm.is_none() {
            return Err(
                "Wayland compositor lacks zwlr_layer_shell_v1 / wl_compositor / wl_shm".into(),
            );
        }

        if let (Some(seat), Some(mgr)) = (&state.seat, &state.text_input_mgr) {
            state.input.text_input = Some(mgr.get_text_input(seat, &qh, ()));
        }
        // Roundtrip 2: receive bound wl_output mode/scale/name and wl_seat capability events
        // so DisplayRect logical dimensions and scale_factor are populated before returning.
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland output/seat roundtrip failed: {e}"))?;
        state.sync_shared_displays();
        let has_inline_ime = state.input.text_input.is_some();

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (wake_rx, wake_tx) =
            UnixStream::pair().map_err(|e| format!("Wayland wakeup pipe failed: {e}"))?;
        let _ = wake_rx.set_nonblocking(true);
        let _ = wake_tx.set_nonblocking(true);

        let portal = PortalShortcutsBridge::start(Arc::clone(&events), Arc::clone(&waker));
        let handles_clone = Arc::clone(&handles);
        let worker = thread::Builder::new()
            .name("opensky-wayland-ui".into())
            .spawn(move || {
                run_wayland_worker(conn, queue, state, cmd_rx, wake_rx, handles_clone);
            })
            .map_err(|e| format!("spawn Wayland worker failed: {e}"))?;

        Ok(Self {
            cmd_tx,
            wake_tx,
            events,
            waker,
            displays,
            handles,
            has_inline_ime,
            portal,
            worker: Some(worker),
        })
    }

    fn send_cmd(&mut self, cmd: WaylandCmd) {
        let _ = self.cmd_tx.send(cmd);
        let _ = self.wake_tx.write(&[1]);
    }
}

impl Drop for WaylandBackend {
    fn drop(&mut self) {
        self.send_cmd(WaylandCmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl SurfaceBackend for WaylandBackend {
    fn platform_name(&self) -> &'static str {
        "linux-wayland-layer-shell"
    }

    fn capabilities(&self) -> UiSurfaceCapabilities {
        UiSurfaceCapabilities {
            pill: true,
            overlay: true,
            approval: true,
            tray: super::has_linux_dbus_session(),
            global_hotkeys: self.portal.is_available(),
            inline_ime: self.has_inline_ime,
            capture_exclusion: CaptureExclusionMode::HideFallback,
        }
    }

    fn scale_factor(&self) -> f32 {
        self.displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|d| d.primary)
            .map(|d| d.scale_factor as f32)
            .unwrap_or(1.0)
            .clamp(1.0, 4.0)
    }

    fn displays(&self) -> Vec<DisplayRect> {
        self.displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn apply_state(&mut self, state: &UiState, _strings: &UiStrings) {
        self.portal.sync_hotkey(state.bound_hotkey.as_ref());
        self.send_cmd(WaylandCmd::ApplyVisibility {
            pill_visible: state.pill_visible,
            panel_visible: state.panel_expanded && state.snapshot.enabled,
            approval_open: state.approval.is_some() && state.snapshot.enabled,
            overlay_visible: state.snapshot.enabled
                && state.snapshot.show_overlay_marks
                && !state.overlay.primitives().is_empty(),
        });
    }

    fn render_pill(&mut self, rendered: &RenderedPill) {
        let scale_factor = self.scale_factor();
        self.send_cmd(WaylandCmd::RenderPill(OwnedLayerFrame {
            pixmap: rendered.pixmap.clone(),
            logical_width: rendered.logical_width,
            logical_height: rendered.logical_height,
            scale_factor,
            corner_radius_px: rendered.corner_radius_px,
        }));
    }

    fn render_panel(&mut self, rendered: &RenderedPanel) {
        let scale_factor = self.scale_factor();
        self.send_cmd(WaylandCmd::RenderPanel(OwnedLayerFrame {
            pixmap: rendered.pixmap.clone(),
            logical_width: rendered.logical_width,
            logical_height: rendered.logical_height,
            scale_factor,
            corner_radius_px: rendered.corner_radius_px,
        }));
    }

    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap) {
        let (logical_width, logical_height, scale_factor) = {
            let guard = self.displays.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|d| d.display_id == display_id)
                .or_else(|| guard.iter().find(|d| d.primary))
                .or_else(|| guard.first())
                .map(|d| (d.width, d.height, (d.scale_factor as f32).clamp(1.0, 4.0)))
                .unwrap_or((pixmap.width(), pixmap.height(), 1.0))
        };
        self.send_cmd(WaylandCmd::RenderOverlay {
            display_id: display_id.to_owned(),
            frame: OwnedLayerFrame {
                pixmap: pixmap.clone(),
                logical_width,
                logical_height,
                scale_factor,
                corner_radius_px: 0.0,
            },
        });
    }

    fn render_approval(&mut self, rendered: &RenderedApproval) {
        let scale_factor = self.scale_factor();
        self.send_cmd(WaylandCmd::RenderApproval(OwnedLayerFrame {
            pixmap: rendered.pixmap.clone(),
            logical_width: rendered.logical_width,
            logical_height: rendered.logical_height,
            scale_factor,
            corner_radius_px: rendered.corner_radius_px,
        }));
    }

    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let scale_factor = self.scale_factor();
        let cleared = cleared_pill.map(|p| OwnedLayerFrame {
            pixmap: p.pixmap.clone(),
            logical_width: p.logical_width,
            logical_height: p.logical_height,
            scale_factor,
            corner_radius_px: p.corner_radius_px,
        });
        self.send_cmd(WaylandCmd::ClearForRecordingSync {
            cleared_pill: cleared,
            ack: ack_tx,
        });
        let _ = ack_rx.recv_timeout(std::time::Duration::from_millis(400));
    }

    fn window_handles(&self) -> Vec<NativeWindowHandle> {
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn capture_exclusion_mode(&self) -> CaptureExclusionMode {
        CaptureExclusionMode::HideFallback
    }

    fn poll_events(&mut self) -> Vec<SurfaceEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}
