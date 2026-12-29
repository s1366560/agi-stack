//! `zwlr_layer_shell_v1` probe, layer-surface lifecycle, and `wl_region`
//! rounded-rectangle / click-through input masking.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_callback;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::platform::x11::shape::rounded_rect_scanlines;

use super::shm::ShmDoubleBuffer;
use super::WaylandState;

/// Per-surface configure acknowledgement tracking shared with the Wayland
/// `Dispatch<ZwlrLayerSurfaceV1, Arc<LayerSurfaceMeta>>` handler.
#[derive(Debug, Default)]
pub struct LayerSurfaceMeta {
    pub configured: AtomicBool,
    pub closed: AtomicBool,
}

/// Anchoring and interactivity role for a Wayland layer-shell surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerRole {
    Pill,
    Panel,
    Approval,
    Canvas,
}

/// Initial logical size `(width, height)` passed to `zwlr_layer_surface_v1.set_size`
/// before the initial commit.
///
/// Per `zwlr_layer_shell_v1`, `(0, 0)` is only valid when opposite edges are
/// anchored (`LayerRole::Canvas`); unanchored or single-edge surfaces MUST set
/// a non-zero initial size to avoid a fatal `invalid_size` protocol error.
pub const fn initial_layer_size(role: LayerRole) -> (u32, u32) {
    match role {
        LayerRole::Pill => (440, 48),
        LayerRole::Panel => (480, 260),
        LayerRole::Approval => (420, 240),
        LayerRole::Canvas => (0, 0),
    }
}

/// Returns `true` only when the layer surface has acknowledged its initial
/// `zwlr_layer_surface_v1.configure` event and has not been closed.
pub const fn can_attach_buffer_state(configured: bool, closed: bool) -> bool {
    configured && !closed
}

/// Managed `wl_surface` + `zwlr_layer_surface_v1` + double-buffered `wl_shm`.
pub struct LayerSurface {
    pub role: LayerRole,
    pub surface: WlSurface,
    pub layer: ZwlrLayerSurfaceV1,
    pub meta: Arc<LayerSurfaceMeta>,
    buffers: Option<ShmDoubleBuffer>,
    pub mapped: bool,
    logical_size: (u32, u32),
    buffer_size: (u32, u32),
    buffer_scale: i32,
}

/// Frame payload and HiDPI geometry for [`LayerSurface::present`].
pub struct LayerFrame<'a> {
    pub pixmap: &'a Pixmap,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub corner_radius_px: f32,
}

impl LayerSurface {
    pub fn create(
        compositor: &WlCompositor,
        layer_shell: &ZwlrLayerShellV1,
        qh: &QueueHandle<WaylandState>,
        role: LayerRole,
        output: Option<&WlOutput>,
    ) -> Self {
        let surface = compositor.create_surface(qh, ());
        let namespace = match role {
            LayerRole::Pill => "agistack-opensky-pill",
            LayerRole::Panel => "agistack-opensky-panel",
            LayerRole::Approval => "agistack-opensky-approval",
            LayerRole::Canvas => "agistack-opensky-canvas",
        };
        let meta = Arc::new(LayerSurfaceMeta::default());
        let layer = layer_shell.get_layer_surface(
            &surface,
            output,
            Layer::Overlay,
            namespace.to_owned(),
            qh,
            Arc::clone(&meta),
        );

        let on_demand = if layer_shell.version() >= 4 {
            KeyboardInteractivity::OnDemand
        } else {
            KeyboardInteractivity::None
        };

        match role {
            LayerRole::Pill => {
                layer.set_anchor(Anchor::Top);
                layer.set_margin(18, 0, 0, 0);
                layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            }
            LayerRole::Panel => {
                layer.set_anchor(Anchor::Top);
                layer.set_margin(74, 0, 0, 0);
                layer.set_keyboard_interactivity(on_demand);
            }
            LayerRole::Approval => {
                // Unanchored layer surface is centered by wlr-layer-shell compositors.
                // OnDemand lets Approval receive Escape / Ctrl+Shift+Enter without stealing focus.
                layer.set_anchor(Anchor::empty());
                layer.set_keyboard_interactivity(on_demand);
            }
            LayerRole::Canvas => {
                layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            }
        }

        let initial_size = initial_layer_size(role);
        if initial_size != (0, 0) {
            layer.set_size(initial_size.0, initial_size.1);
        }

        if role == LayerRole::Canvas {
            let empty_region = compositor.create_region(qh, ());
            surface.set_input_region(Some(&empty_region));
            empty_region.destroy();
        }

        surface.commit();

        Self {
            role,
            surface,
            layer,
            meta,
            buffers: None,
            mapped: false,
            logical_size: initial_size,
            buffer_size: (0, 0),
            buffer_scale: 1,
        }
    }

    pub fn object_id(&self) -> ObjectId {
        self.surface.id()
    }

    pub fn numeric_id(&self) -> u64 {
        u64::from(self.surface.id().protocol_id())
    }

    pub fn can_attach_buffer(&self) -> bool {
        can_attach_buffer_state(
            self.meta.configured.load(Ordering::Acquire),
            self.meta.closed.load(Ordering::Acquire),
        )
    }

    pub fn present(
        &mut self,
        compositor: &WlCompositor,
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        frame: &LayerFrame<'_>,
    ) -> Result<bool, String> {
        if self.meta.closed.load(Ordering::Acquire) {
            self.mapped = false;
            return Ok(false);
        }
        if !self.can_attach_buffer() {
            // Protocol invariant: never attach a wl_buffer prior to initial configure.
            return Ok(false);
        }

        let buf_w = frame.pixmap.width().max(1);
        let buf_h = frame.pixmap.height().max(1);
        let scale_i32 = frame.scale_factor.round().clamp(1.0, 4.0) as i32;
        let log_w = frame.logical_width.max(1);
        let log_h = frame.logical_height.max(1);

        if self.role != LayerRole::Canvas && self.logical_size != (log_w, log_h) {
            self.layer.set_size(log_w, log_h);
            self.logical_size = (log_w, log_h);
        }
        if self.buffer_scale != scale_i32 {
            self.surface.set_buffer_scale(scale_i32);
            self.buffer_scale = scale_i32;
        }
        if self.buffer_size != (buf_w, buf_h) {
            self.buffers = Some(ShmDoubleBuffer::create(shm, qh, buf_w, buf_h)?);
            self.buffer_size = (buf_w, buf_h);
        }

        // Apply exact wl_region input mask in logical surface coordinates
        // (empty for click-through Canvas; rounded-rect scanlines for Pill/Panel/Approval).
        let region = compositor.create_region(qh, ());
        if self.role != LayerRole::Canvas {
            let logical_radius = frame.corner_radius_px / (scale_i32 as f32);
            for rect in rounded_rect_scanlines(log_w, log_h, logical_radius) {
                region.add(
                    i32::from(rect.x),
                    i32::from(rect.y),
                    i32::from(rect.width),
                    i32::from(rect.height),
                );
            }
        }
        self.surface.set_input_region(Some(&region));
        region.destroy();

        if let Some(buffers) = self.buffers.as_mut() {
            if let Some(buffer) = buffers.upload(frame.pixmap)? {
                self.surface.attach(Some(buffer), 0, 0);
                self.surface.damage_buffer(0, 0, buf_w as i32, buf_h as i32);
            }
        }
        self.surface.commit();
        self.mapped = true;
        Ok(true)
    }

    pub fn hide(&mut self) {
        if self.mapped {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            self.mapped = false;
        }
    }
}

impl Drop for LayerSurface {
    fn drop(&mut self) {
        self.layer.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
struct ProbeState {
    has_layer_shell: bool,
    synced: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            if interface == "zwlr_layer_shell_v1" {
                state.has_layer_shell = true;
            }
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for ProbeState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}

/// Probes the active Wayland compositor for the `zwlr_layer_shell_v1` global.
/// Returns `false` on GNOME Wayland (which does not advertise layer-shell) or
/// when no Wayland compositor is reachable.
pub fn probe_wlr_layer_shell() -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let mut queue = conn.new_event_queue::<ProbeState>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let _sync = conn.display().sync(&qh, ());
    let mut state = ProbeState::default();

    let deadline = Instant::now() + Duration::from_millis(300);
    while !state.synced && Instant::now() < deadline {
        if queue.roundtrip(&mut state).is_err() {
            return false;
        }
    }
    state.has_layer_shell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_surface_initial_sizes_avoid_unanchored_zero_size() {
        for role in [LayerRole::Pill, LayerRole::Panel, LayerRole::Approval] {
            let (w, h) = initial_layer_size(role);
            assert!(
                w > 0 && h > 0,
                "non-4-edge-anchored role {role:?} must declare non-zero initial size"
            );
        }
        assert_eq!(initial_layer_size(LayerRole::Canvas), (0, 0));
    }

    #[test]
    fn layer_surface_configure_gate_blocks_buffer_attach_until_configured() {
        assert!(!can_attach_buffer_state(false, false));
        assert!(!can_attach_buffer_state(false, true));
        assert!(!can_attach_buffer_state(true, true));
        assert!(can_attach_buffer_state(true, false));
    }
}
