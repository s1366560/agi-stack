//! macOS native AppKit [`SurfaceBackend`] owning `NSPanel` windows,
//! `NSWindowSharingNone` (`CaptureExclusionMode::NativeVerified`),
//! `NSScreen.safeAreaInsets` layout, `input.m` `NSTextInputClient` inline IME,
//! and Carbon global hotkeys.

pub mod appkit;
pub mod hotkeys;
pub mod ime;
pub mod panel;

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, DisplayRect, NativeWindowHandle, UiSurfaceCapabilities, WindowRole,
};
use tiny_skia::Pixmap;
use tokio::sync::Notify;

use crate::i18n::UiStrings;
use crate::platform::{SurfaceBackend, SurfaceEvent};
use crate::render::approval::RenderedApproval;
use crate::render::panel::RenderedPanel;
use crate::render::pill::RenderedPill;
use crate::render::Rect;
use crate::state::UiState;

use self::appkit::{
    dispatch_main, dispatch_main_sync, has_gui_session, query_displays_on_main,
    register_teardown_hook, MacDisplay,
};
use self::hotkeys::MacHotkeyManager;
use self::ime::MacImeBridge;
use self::panel::{centered_safe_frame, top_center_safe_frame, MacPanel};

struct MainThreadSurfaces {
    // SAFETY: `ime` MUST be declared before `panel` so Rust drops `MacImeBridge`
    // (uninstalling OpenSkyInputView while `NSPanel` is still alive) before
    // `MacPanel::drop` closes and releases `panel.window`.
    ime: MacImeBridge,
    pill: MacPanel,
    panel: MacPanel,
    approval: MacPanel,
    overlays: HashMap<String, MacPanel>,
    hotkeys: MacHotkeyManager,
    displays: Vec<MacDisplay>,
    panel_input_rect: Rect,
}

impl MainThreadSurfaces {
    fn primary_display(&self) -> MacDisplay {
        self.displays
            .iter()
            .find(|d| d.rect.primary)
            .or_else(|| self.displays.first())
            .cloned()
            .unwrap_or_else(|| MacDisplay {
                rect: DisplayRect {
                    display_id: "macos-screen-0".into(),
                    x: 0,
                    y: 0,
                    width: 1440,
                    height: 900,
                    scale_factor: 2.0,
                    primary: true,
                },
                frame: appkit::CGRect::new(0.0, 0.0, 1440.0, 900.0),
                visible_frame: appkit::CGRect::new(0.0, 0.0, 1440.0, 875.0),
                safe_insets: appkit::NSEdgeInsets::default(),
            })
    }

    fn window_handles(&self) -> Vec<NativeWindowHandle> {
        let mut out = Vec::with_capacity(3 + self.overlays.len());
        let primary_id = self.displays.first().map(|d| d.rect.display_id.clone());
        let pill_id = self.pill.cg_window_id();
        if pill_id != 0 {
            out.push(NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: pill_id,
                display_id: primary_id.clone(),
            });
        }
        let panel_id = self.panel.cg_window_id();
        if panel_id != 0 {
            out.push(NativeWindowHandle {
                role: WindowRole::Panel,
                native_id: panel_id,
                display_id: primary_id.clone(),
            });
        }
        let approval_id = self.approval.cg_window_id();
        if approval_id != 0 {
            out.push(NativeWindowHandle {
                role: WindowRole::Approval,
                native_id: approval_id,
                display_id: primary_id,
            });
        }
        for (display_id, panel) in &self.overlays {
            let wid = panel.cg_window_id();
            if wid != 0 {
                out.push(NativeWindowHandle {
                    role: WindowRole::Canvas,
                    native_id: wid,
                    display_id: Some(display_id.clone()),
                });
            }
        }
        out
    }
}

thread_local! {
    static SURFACES: RefCell<Option<MainThreadSurfaces>> = const { RefCell::new(None) };
}

/// Native macOS AppKit [`SurfaceBackend`] dispatching all UI mutations safely
/// onto the process main thread.
pub struct MacosBackend {
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    displays: Arc<Mutex<Vec<DisplayRect>>>,
    handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
    capture_exclusion: CaptureExclusionMode,
}

impl MacosBackend {
    pub fn connect() -> Result<Self, String> {
        if !has_gui_session() {
            return Err("macOS WindowServer GUI session unavailable".into());
        }
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let waker = Arc::new(Mutex::new(None));
        let ev_clone = Arc::clone(&events);
        let wk_clone = Arc::clone(&waker);

        let ev_mouse = Arc::clone(&events);
        let wk_mouse = Arc::clone(&waker);

        let (initial_displays, initial_handles, excluded) = dispatch_main_sync(move || {
            let displays = query_displays_on_main();
            let pill = MacPanel::new(false, false)?;
            let panel = MacPanel::new(false, true)?;
            let approval = MacPanel::new(false, false)?;
            let excluded = pill.is_capture_excluded()
                && panel.is_capture_excluded()
                && approval.is_capture_excluded();
            let ime =
                MacImeBridge::install(panel.window, Arc::clone(&ev_clone), Arc::clone(&wk_clone));
            let hotkeys = MacHotkeyManager::install(ev_clone, wk_clone);

            let surfaces = MainThreadSurfaces {
                pill,
                panel,
                approval,
                overlays: HashMap::new(),
                ime,
                hotkeys,
                displays,
                panel_input_rect: Rect::default(),
            };
            let rects: Vec<DisplayRect> =
                surfaces.displays.iter().map(|d| d.rect.clone()).collect();
            let handles = surfaces.window_handles();
            SURFACES.with(|slot| {
                *slot.borrow_mut() = Some(surfaces);
            });
            appkit::set_event_interceptor(Some(Box::new(move |ns_event| {
                handle_macos_panel_event(ns_event, &ev_mouse, &wk_mouse)
            })));
            register_teardown_hook(|| {
                appkit::set_event_interceptor(None);
                SURFACES.with(|slot| {
                    slot.borrow_mut().take();
                });
            });
            Ok::<_, String>((rects, handles, excluded))
        })??;

        Ok(Self {
            events,
            waker,
            displays: Arc::new(Mutex::new(initial_displays)),
            handles: Arc::new(Mutex::new(initial_handles)),
            capture_exclusion: if excluded {
                CaptureExclusionMode::NativeVerified
            } else {
                CaptureExclusionMode::HideFallback
            },
        })
    }
}

impl Drop for MacosBackend {
    fn drop(&mut self) {
        let _ = dispatch_main(|| {
            SURFACES.with(|slot| {
                slot.borrow_mut().take();
            });
        });
    }
}

impl SurfaceBackend for MacosBackend {
    fn platform_name(&self) -> &'static str {
        "macos-appkit"
    }

    fn capabilities(&self) -> UiSurfaceCapabilities {
        UiSurfaceCapabilities {
            pill: true,
            overlay: true,
            approval: true,
            tray: true,
            global_hotkeys: true,
            inline_ime: true,
            capture_exclusion: self.capture_exclusion,
        }
    }

    fn scale_factor(&self) -> f32 {
        self.displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|d| d.primary)
            .map(|d| d.scale_factor as f32)
            .unwrap_or(2.0)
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
        let pill_visible = state.pill_visible;
        let panel_visible = state.panel_expanded && state.snapshot.enabled;
        let approval_open = state.approval.is_some() && state.snapshot.enabled;
        let overlay_visible = state.snapshot.enabled
            && state.snapshot.show_overlay_marks
            && !state.overlay.primitives().is_empty();
        let bound_hotkey = state.bound_hotkey.clone();
        let escape_armed = state.escape_stop_armed;
        let input_doc = state.input.display_text();
        let preedit_len = state.input.preedit().encode_utf16().count();

        let _ = dispatch_main(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(surfaces) = guard.as_mut() else {
                    return;
                };
                if !pill_visible {
                    surfaces.pill.hide();
                }
                if !panel_visible {
                    surfaces.panel.hide();
                    surfaces.ime.set_focus(false, false);
                } else {
                    surfaces.ime.sync_document(&input_doc, preedit_len);
                }
                if !approval_open {
                    surfaces.approval.hide();
                }
                if !overlay_visible {
                    for ov in surfaces.overlays.values_mut() {
                        ov.hide();
                    }
                }
                surfaces.hotkeys.sync_hotkey(bound_hotkey.as_ref());
                surfaces.hotkeys.sync_escape_stop(escape_armed);
                surfaces.hotkeys.sync_approval_hotkey(approval_open);
            });
        });
    }

    fn render_pill(&mut self, rendered: &RenderedPill) {
        let pixmap = rendered.pixmap.clone();
        let lw = f64::from(rendered.logical_width);
        let lh = f64::from(rendered.logical_height);
        let handles_ref = Arc::clone(&self.handles);
        let _ = dispatch_main(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                if let Some(surfaces) = guard.as_mut() {
                    let primary = surfaces.primary_display();
                    let frame = top_center_safe_frame(&primary, lw, lh, 12.0);
                    surfaces.pill.present(&pixmap, frame);
                    *handles_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                        surfaces.window_handles();
                }
            });
        });
    }

    fn render_panel(&mut self, rendered: &RenderedPanel) {
        let pixmap = rendered.pixmap.clone();
        let lw = f64::from(rendered.logical_width);
        let lh = f64::from(rendered.logical_height);
        let input_rect = rendered.hits.input_box;
        let _ = dispatch_main(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                if let Some(surfaces) = guard.as_mut() {
                    let primary = surfaces.primary_display();
                    let frame = top_center_safe_frame(&primary, lw, lh, 68.0);
                    let was_visible = surfaces.panel.visible;
                    surfaces.panel_input_rect = input_rect;
                    surfaces.panel.present(&pixmap, frame);
                    let scale = primary.rect.scale_factor.max(1.0);
                    let local_y = lh - f64::from(input_rect.y + input_rect.height) / scale;
                    surfaces.ime.set_anchor(
                        f64::from(input_rect.x) / scale,
                        local_y.max(0.0),
                        f64::from(input_rect.width) / scale,
                        f64::from(input_rect.height) / scale,
                    );
                    if !was_visible {
                        surfaces.ime.set_focus(true, false);
                    }
                }
            });
        });
    }

    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap) {
        let id = display_id.to_owned();
        let pix = pixmap.clone();
        let handles_ref = Arc::clone(&self.handles);
        let _ = dispatch_main(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(surfaces) = guard.as_mut() else {
                    return;
                };
                let has_ink = pix.pixels().iter().any(|p| p.alpha() > 0);
                if !has_ink {
                    if let Some(ov) = surfaces.overlays.get_mut(&id) {
                        ov.hide();
                    }
                    return;
                }
                let display = surfaces
                    .displays
                    .iter()
                    .find(|d| d.rect.display_id == id)
                    .cloned()
                    .unwrap_or_else(|| surfaces.primary_display());
                if !surfaces.overlays.contains_key(&id) {
                    if let Ok(ov) = MacPanel::new(true, false) {
                        surfaces.overlays.insert(id.clone(), ov);
                    }
                }
                if let Some(ov) = surfaces.overlays.get_mut(&id) {
                    ov.present(&pix, display.frame);
                    *handles_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                        surfaces.window_handles();
                }
            });
        });
    }

    fn render_approval(&mut self, rendered: &RenderedApproval) {
        let pixmap = rendered.pixmap.clone();
        let lw = f64::from(rendered.logical_width);
        let lh = f64::from(rendered.logical_height);
        let handles_ref = Arc::clone(&self.handles);
        let _ = dispatch_main(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                if let Some(surfaces) = guard.as_mut() {
                    let primary = surfaces.primary_display();
                    let frame = centered_safe_frame(&primary, lw, lh);
                    surfaces.approval.present(&pixmap, frame);
                    *handles_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                        surfaces.window_handles();
                }
            });
        });
    }

    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>) {
        let pill_payload = cleared_pill.map(|p| {
            (
                p.pixmap.clone(),
                f64::from(p.logical_width),
                f64::from(p.logical_height),
            )
        });
        let _ = dispatch_main_sync(move || {
            SURFACES.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(surfaces) = guard.as_mut() else {
                    return;
                };
                surfaces.panel.hide();
                surfaces.ime.set_focus(false, true);
                if let Some((pix, lw, lh)) = pill_payload {
                    let primary = surfaces.primary_display();
                    let frame = top_center_safe_frame(&primary, lw, lh, 12.0);
                    surfaces.pill.present(&pix, frame);
                    surfaces.pill.flush();
                } else {
                    surfaces.pill.hide();
                }
            });
        });
    }

    fn window_handles(&self) -> Vec<NativeWindowHandle> {
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn capture_exclusion_mode(&self) -> CaptureExclusionMode {
        self.capture_exclusion
    }

    fn poll_events(&mut self) -> Vec<SurfaceEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}

fn handle_macos_panel_event(
    ns_event: appkit::Id,
    events: &Mutex<VecDeque<SurfaceEvent>>,
    waker: &Mutex<Option<Arc<Notify>>>,
) -> bool {
    const NS_EVENT_LEFT_MOUSE_DOWN: usize = 1;
    const NS_EVENT_SCROLL_WHEEL: usize = 22;

    let (ev_type, win_num) = unsafe {
        (
            appkit::msg!(ns_event, c"type", usize),
            appkit::msg!(ns_event, c"windowNumber", isize),
        )
    };
    if ev_type != NS_EVENT_LEFT_MOUSE_DOWN && ev_type != NS_EVENT_SCROLL_WHEEL {
        return false;
    }
    let Ok(win_id) = u64::try_from(win_num) else {
        return false;
    };

    let mapped: Option<(SurfaceEvent, bool, bool)> = SURFACES.with(|slot| {
        let guard = slot.try_borrow().ok()?;
        let surfaces = guard.as_ref()?;
        let (target_window, role) = if surfaces.pill.cg_window_id() == win_id {
            (surfaces.pill.window, WindowRole::Pill)
        } else if surfaces.panel.cg_window_id() == win_id {
            (surfaces.panel.window, WindowRole::Panel)
        } else if surfaces.approval.cg_window_id() == win_id {
            (surfaces.approval.window, WindowRole::Approval)
        } else {
            return None;
        };

        if ev_type == NS_EVENT_SCROLL_WHEEL {
            if role == WindowRole::Approval {
                let dy = unsafe { appkit::msg!(ns_event, c"scrollingDeltaY", f64) };
                return Some((
                    SurfaceEvent::ApprovalScroll {
                        delta_y: (-dy) as f32,
                    },
                    true,
                    false,
                ));
            }
            return None;
        }

        let (loc, frame, scale) = unsafe {
            let loc: appkit::CGPoint = appkit::get_struct_property(
                ns_event,
                appkit::sel_registerName(c"locationInWindow".as_ptr()),
            );
            let frame: appkit::CGRect = appkit::get_struct_property(
                target_window,
                appkit::sel_registerName(c"frame".as_ptr()),
            );
            let scale = appkit::msg!(target_window, c"backingScaleFactor", f64).clamp(1.0, 4.0);
            (loc, frame, scale)
        };
        // Convert AppKit bottom-left window points to top-left physical pixels.
        let px_x = (loc.x * scale) as f32;
        let px_y = ((frame.size.height - loc.y) * scale) as f32;

        match role {
            WindowRole::Pill => Some((SurfaceEvent::PillClick { x: px_x, y: px_y }, true, false)),
            WindowRole::Panel => Some((
                SurfaceEvent::PanelClick { x: px_x, y: px_y },
                false,
                surfaces.panel_input_rect.contains(px_x, px_y),
            )),
            WindowRole::Approval => Some((
                SurfaceEvent::ApprovalClick { x: px_x, y: px_y },
                true,
                false,
            )),
            WindowRole::Canvas => None,
        }
    });

    if let Some((ev, consume, focus_panel)) = mapped {
        if focus_panel {
            SURFACES.with(|slot| {
                if let Ok(guard) = slot.try_borrow() {
                    if let Some(surfaces) = guard.as_ref() {
                        surfaces.ime.set_focus(true, false);
                    }
                }
            });
        }
        events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ev);
        if let Some(w) = waker.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            w.notify_one();
        }
        return consume;
    }
    false
}
