//! Wayland worker thread loop dispatching [`WaylandCmd`] renders, configure-gated
//! `zwlr_layer_surface_v1` presentation, and non-blocking `libc::poll` event reads.

use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc, Mutex};

use agistack_desktop_surface_protocol::{NativeWindowHandle, WindowRole};
use tiny_skia::Pixmap;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::{Connection, EventQueue, QueueHandle};

use super::layer_shell::{LayerFrame, LayerRole, LayerSurface};
use super::WaylandState;

pub(super) struct OwnedLayerFrame {
    pub pixmap: Pixmap,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_factor: f32,
    pub corner_radius_px: f32,
}

impl OwnedLayerFrame {
    fn as_frame(&self) -> LayerFrame<'_> {
        LayerFrame {
            pixmap: &self.pixmap,
            logical_width: self.logical_width,
            logical_height: self.logical_height,
            scale_factor: self.scale_factor,
            corner_radius_px: self.corner_radius_px,
        }
    }
}

pub(super) enum WaylandCmd {
    ApplyVisibility {
        pill_visible: bool,
        panel_visible: bool,
        approval_open: bool,
        overlay_visible: bool,
    },
    RenderPill(OwnedLayerFrame),
    RenderPanel(OwnedLayerFrame),
    RenderOverlay {
        display_id: String,
        frame: OwnedLayerFrame,
    },
    RenderApproval(OwnedLayerFrame),
    ClearForRecordingSync {
        cleared_pill: Option<OwnedLayerFrame>,
        ack: mpsc::SyncSender<()>,
    },
    Shutdown,
}

fn present_after_configure(
    surface: &mut LayerSurface,
    compositor: &WlCompositor,
    shm: &WlShm,
    qh: &QueueHandle<WaylandState>,
    queue: &mut EventQueue<WaylandState>,
    state: &mut WaylandState,
    frame: &OwnedLayerFrame,
) {
    if !surface.can_attach_buffer() {
        let _ = queue.roundtrip(state);
    }
    let _ = surface.present(compositor, shm, qh, &frame.as_frame());
}

pub(super) fn run_wayland_worker(
    conn: Connection,
    mut queue: EventQueue<WaylandState>,
    mut state: WaylandState,
    cmd_rx: mpsc::Receiver<WaylandCmd>,
    mut wake_rx: UnixStream,
    shared_handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
) {
    let qh = queue.handle();
    let Some(compositor) = state.compositor.clone() else {
        return;
    };
    let Some(shm) = state.shm.clone() else {
        return;
    };
    let Some(layer_shell) = state.layer_shell.clone() else {
        return;
    };

    let mut pill = LayerSurface::create(&compositor, &layer_shell, &qh, LayerRole::Pill, None);
    let mut panel = LayerSurface::create(&compositor, &layer_shell, &qh, LayerRole::Panel, None);
    let mut approval =
        LayerSurface::create(&compositor, &layer_shell, &qh, LayerRole::Approval, None);
    let mut canvases: HashMap<String, LayerSurface> = HashMap::new();

    state.input.surfaces.pill = Some(pill.object_id());
    state.input.surfaces.panel = Some(panel.object_id());
    state.input.surfaces.approval = Some(approval.object_id());

    publish_wayland_handles(&shared_handles, &pill, &panel, &approval, &canvases);
    // Receive and ack initial configure events before any surface can attach a wl_buffer.
    let _ = queue.roundtrip(&mut state);

    let wake_fd = wake_rx.as_raw_fd();
    let mut drain = [0_u8; 64];

    loop {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WaylandCmd::ApplyVisibility {
                    pill_visible,
                    panel_visible,
                    approval_open,
                    overlay_visible,
                } => {
                    if !pill_visible {
                        pill.hide();
                    }
                    if !panel_visible {
                        panel.hide();
                    }
                    state.input.set_panel_editing(panel_visible);
                    state.input.approval_open = approval_open;
                    if !approval_open {
                        approval.hide();
                    }
                    if !overlay_visible {
                        for c in canvases.values_mut() {
                            c.hide();
                        }
                    }
                }
                WaylandCmd::RenderPill(frame) => {
                    present_after_configure(
                        &mut pill,
                        &compositor,
                        &shm,
                        &qh,
                        &mut queue,
                        &mut state,
                        &frame,
                    );
                }
                WaylandCmd::RenderPanel(frame) => {
                    present_after_configure(
                        &mut panel,
                        &compositor,
                        &shm,
                        &qh,
                        &mut queue,
                        &mut state,
                        &frame,
                    );
                    state.input.set_panel_editing(true);
                }
                WaylandCmd::RenderOverlay { display_id, frame } => {
                    let has_ink = frame.pixmap.pixels().iter().any(|p| p.alpha() > 0);
                    if !has_ink {
                        if let Some(c) = canvases.get_mut(&display_id) {
                            c.hide();
                        }
                    } else {
                        if !canvases.contains_key(&display_id) {
                            let out = state
                                .outputs
                                .iter()
                                .find(|o| o.display.display_id == display_id)
                                .map(|o| &o.wl);
                            let layer = LayerSurface::create(
                                &compositor,
                                &layer_shell,
                                &qh,
                                LayerRole::Canvas,
                                out,
                            );
                            canvases.insert(display_id.clone(), layer);
                            let _ = queue.roundtrip(&mut state);
                            publish_wayland_handles(
                                &shared_handles,
                                &pill,
                                &panel,
                                &approval,
                                &canvases,
                            );
                        }
                        if let Some(surface) = canvases.get_mut(&display_id) {
                            present_after_configure(
                                surface,
                                &compositor,
                                &shm,
                                &qh,
                                &mut queue,
                                &mut state,
                                &frame,
                            );
                        }
                    }
                }
                WaylandCmd::RenderApproval(frame) => {
                    present_after_configure(
                        &mut approval,
                        &compositor,
                        &shm,
                        &qh,
                        &mut queue,
                        &mut state,
                        &frame,
                    );
                }
                WaylandCmd::ClearForRecordingSync { cleared_pill, ack } => {
                    panel.hide();
                    state.input.set_panel_editing(false);
                    if let Some(frame) = cleared_pill {
                        present_after_configure(
                            &mut pill,
                            &compositor,
                            &shm,
                            &qh,
                            &mut queue,
                            &mut state,
                            &frame,
                        );
                    } else {
                        pill.hide();
                    }
                    let _ = queue.roundtrip(&mut state);
                    let _ = ack.send(());
                }
                WaylandCmd::Shutdown => return,
            }
        }

        let _ = conn.flush();
        if let Some(guard) = conn.prepare_read() {
            let mut fds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` points to 2 valid initialized `pollfd` entries.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, 100) };
            if rc > 0 {
                if fds[1].revents & libc::POLLIN != 0 {
                    let _ = wake_rx.read(&mut drain);
                }
                if fds[0].revents & libc::POLLIN != 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            } else {
                drop(guard);
            }
        }
        if queue.dispatch_pending(&mut state).is_err() {
            return;
        }
    }
}

fn publish_wayland_handles(
    target: &Mutex<Vec<NativeWindowHandle>>,
    pill: &LayerSurface,
    panel: &LayerSurface,
    approval: &LayerSurface,
    canvases: &HashMap<String, LayerSurface>,
) {
    let mut list = vec![
        NativeWindowHandle {
            role: WindowRole::Pill,
            native_id: pill.numeric_id(),
            display_id: None,
        },
        NativeWindowHandle {
            role: WindowRole::Panel,
            native_id: panel.numeric_id(),
            display_id: None,
        },
        NativeWindowHandle {
            role: WindowRole::Approval,
            native_id: approval.numeric_id(),
            display_id: None,
        },
    ];
    for (display_id, surface) in canvases {
        list.push(NativeWindowHandle {
            role: WindowRole::Canvas,
            native_id: surface.numeric_id(),
            display_id: Some(display_id.clone()),
        });
    }
    *target.lock().unwrap_or_else(|e| e.into_inner()) = list;
}
