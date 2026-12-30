//! Native Windows [`SurfaceBackend`] running a dedicated Win32 message-pump
//! thread with layered `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE`
//! windows, verified `WDA_EXCLUDEFROMCAPTURE`, `WM_NCHITTEST` hit masking,
//! `DwmFlush` pacing, `WM_IME_COMPOSITION` IME, and `RegisterHotKey`.

pub mod hotkeys;
pub mod layered;
pub mod wndproc;

use std::collections::{HashMap, VecDeque};
use std::ptr::{null, null_mut};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, DisplayRect, NativeWindowHandle, UiSurfaceCapabilities, WindowRole,
};
use tiny_skia::Pixmap;
use tokio::sync::Notify;
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostMessageW, RegisterClassW, SetForegroundWindow,
    TranslateMessage, MSG, WM_CLOSE, WNDCLASSW,
};

use crate::i18n::UiStrings;
use crate::platform::{SurfaceBackend, SurfaceEvent};
use crate::render::approval::RenderedApproval;
use crate::render::panel::RenderedPanel;
use crate::render::pill::RenderedPill;
use crate::state::UiState;

use self::hotkeys::Win32HotkeyManager;
use self::layered::{
    dwm_flush, enable_per_monitor_dpi_awareness, query_displays, Win32Display, Win32LayeredWindow,
};
use self::wndproc::{
    opensky_wndproc, RoundedHitMask, WndProcState, WM_OPENSKY_WAKE, WNDPROC_STATE,
};

const LAYER_CLASS: windows_sys::core::PCWSTR = w!("AgiStack.OpenSky.Layer");

enum Win32Cmd {
    ApplyState {
        pill_visible: bool,
        panel_visible: bool,
        approval_open: bool,
        overlay_visible: bool,
        bound_hotkey: Option<(Option<String>, String)>,
        escape_armed: bool,
    },
    RenderPill {
        pixmap: Pixmap,
        corner_radius_px: f32,
    },
    RenderPanel {
        pixmap: Pixmap,
        corner_radius_px: f32,
        input_rect: crate::render::Rect,
    },
    RenderOverlay {
        display_id: String,
        pixmap: Pixmap,
    },
    RenderApproval {
        pixmap: Pixmap,
        corner_radius_px: f32,
    },
    ClearForRecordingSync {
        cleared_pill: Option<(Pixmap, f32)>,
        ack: mpsc::SyncSender<()>,
    },
    Shutdown,
}

/// Native Windows layered-window [`SurfaceBackend`].
pub struct Win32Backend {
    pill_hwnd: isize,
    cmd_tx: mpsc::Sender<Win32Cmd>,
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    displays: Arc<Mutex<Vec<DisplayRect>>>,
    handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
    capture_exclusion: CaptureExclusionMode,
    worker: Option<JoinHandle<()>>,
}

impl Win32Backend {
    pub fn connect() -> Result<Self, String> {
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let waker = Arc::new(Mutex::new(None));
        let displays = Arc::new(Mutex::new(Vec::new()));
        let handles = Arc::new(Mutex::new(Vec::new()));

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<(isize, CaptureExclusionMode), String>>(1);

        let ev_c = Arc::clone(&events);
        let wk_c = Arc::clone(&waker);
        let disp_c = Arc::clone(&displays);
        let hnd_c = Arc::clone(&handles);
        let worker = thread::Builder::new()
            .name("opensky-win32-ui".into())
            .spawn(move || {
                run_win32_thread(cmd_rx, init_tx, ev_c, wk_c, disp_c, hnd_c);
            })
            .map_err(|e| format!("spawn Win32 UI thread failed: {e}"))?;

        let (pill_hwnd, capture_exclusion) = init_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Win32 UI thread startup timed out".to_owned())??;

        Ok(Self {
            pill_hwnd,
            cmd_tx,
            events,
            waker,
            displays,
            handles,
            capture_exclusion,
            worker: Some(worker),
        })
    }

    fn send_cmd(&self, cmd: Win32Cmd) {
        let _ = self.cmd_tx.send(cmd);
        unsafe {
            let _ = PostMessageW(self.pill_hwnd as HWND, WM_OPENSKY_WAKE, 0, 0);
        }
    }
}

impl Drop for Win32Backend {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Win32Cmd::Shutdown);
        unsafe {
            let _ = PostMessageW(self.pill_hwnd as HWND, WM_CLOSE, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl SurfaceBackend for Win32Backend {
    fn platform_name(&self) -> &'static str {
        "windows-win32"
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
        self.send_cmd(Win32Cmd::ApplyState {
            pill_visible: state.pill_visible,
            panel_visible: state.panel_expanded && state.snapshot.enabled,
            approval_open: state.approval.is_some() && state.snapshot.enabled,
            overlay_visible: state.snapshot.enabled
                && state.snapshot.show_overlay_marks
                && !state.overlay.primitives().is_empty(),
            bound_hotkey: state.bound_hotkey.clone(),
            escape_armed: state.escape_stop_armed,
        });
    }

    fn render_pill(&mut self, rendered: &RenderedPill) {
        self.send_cmd(Win32Cmd::RenderPill {
            pixmap: rendered.pixmap.clone(),
            corner_radius_px: rendered.corner_radius_px,
        });
    }

    fn render_panel(&mut self, rendered: &RenderedPanel) {
        self.send_cmd(Win32Cmd::RenderPanel {
            pixmap: rendered.pixmap.clone(),
            corner_radius_px: rendered.corner_radius_px,
            input_rect: rendered.hits.input_box,
        });
    }

    fn render_overlay(&mut self, display_id: &str, pixmap: &Pixmap) {
        self.send_cmd(Win32Cmd::RenderOverlay {
            display_id: display_id.to_owned(),
            pixmap: pixmap.clone(),
        });
    }

    fn render_approval(&mut self, rendered: &RenderedApproval) {
        self.send_cmd(Win32Cmd::RenderApproval {
            pixmap: rendered.pixmap.clone(),
            corner_radius_px: rendered.corner_radius_px,
        });
    }

    fn clear_hud_for_recording_sync(&mut self, cleared_pill: Option<&RenderedPill>) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let cleared = cleared_pill.map(|p| (p.pixmap.clone(), p.corner_radius_px));
        self.send_cmd(Win32Cmd::ClearForRecordingSync {
            cleared_pill: cleared,
            ack: ack_tx,
        });
        let _ = ack_rx.recv_timeout(Duration::from_millis(400));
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

fn register_layer_class() -> Result<(), String> {
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(opensky_wndproc),
            hInstance: GetModuleHandleW(null()),
            lpszClassName: LAYER_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!(
                "RegisterClassW failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn run_win32_thread(
    cmd_rx: mpsc::Receiver<Win32Cmd>,
    init_tx: mpsc::SyncSender<Result<(isize, CaptureExclusionMode), String>>,
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
    shared_displays: Arc<Mutex<Vec<DisplayRect>>>,
    shared_handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
) {
    enable_per_monitor_dpi_awareness();
    if let Err(err) = register_layer_class() {
        let _ = init_tx.send(Err(err));
        return;
    }

    let displays = query_displays();
    let primary_id = displays.first().map(|d| d.rect.display_id.clone());
    *shared_displays.lock().unwrap_or_else(|e| e.into_inner()) =
        displays.iter().map(|d| d.rect.clone()).collect();

    let Ok(pill) = Win32LayeredWindow::create(LAYER_CLASS, false, false, primary_id.clone()) else {
        let _ = init_tx.send(Err("failed creating Win32 pill window".into()));
        return;
    };
    let Ok(panel) = Win32LayeredWindow::create(LAYER_CLASS, false, true, primary_id.clone()) else {
        let _ = init_tx.send(Err("failed creating Win32 panel window".into()));
        return;
    };
    let Ok(approval) = Win32LayeredWindow::create(LAYER_CLASS, false, false, primary_id) else {
        let _ = init_tx.send(Err("failed creating Win32 approval window".into()));
        return;
    };

    let excluded = pill.capture_excluded && panel.capture_excluded && approval.capture_excluded;
    let mode = if excluded {
        CaptureExclusionMode::NativeVerified
    } else {
        CaptureExclusionMode::HideFallback
    };

    let overlays: HashMap<String, Win32LayeredWindow> = HashMap::new();
    let hotkeys = Win32HotkeyManager::default();
    publish_handles(&shared_handles, &pill, &panel, &approval, &overlays);

    WNDPROC_STATE.with(|slot| {
        *slot.borrow_mut() = Some(WndProcState {
            pill: pill.hwnd,
            panel: panel.hwnd,
            approval: approval.hwnd,
            pill_mask: RoundedHitMask::default(),
            panel_mask: RoundedHitMask::default(),
            approval_mask: RoundedHitMask::default(),
            panel_input_rect: crate::render::Rect::default(),
            main_hotkey_id: String::new(),
            approval_open: false,
            high_surrogate: None,
            last_escape: None,
            events,
            waker,
        });
    });

    if init_tx.send(Ok((pill.hwnd as isize, mode))).is_err() {
        WNDPROC_STATE.with(|slot| {
            slot.borrow_mut().take();
        });
        return;
    }

    let mut worker = Win32WorkerState {
        displays,
        shared_displays,
        shared_handles,
        pill,
        panel,
        approval,
        overlays,
        hotkeys,
    };

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if worker.drain_commands(&cmd_rx) {
            break;
        }
    }

    worker.hotkeys.unregister_all(worker.pill.hwnd);
    WNDPROC_STATE.with(|slot| {
        slot.borrow_mut().take();
    });
}

struct Win32WorkerState {
    displays: Vec<Win32Display>,
    shared_displays: Arc<Mutex<Vec<DisplayRect>>>,
    shared_handles: Arc<Mutex<Vec<NativeWindowHandle>>>,
    pill: Win32LayeredWindow,
    panel: Win32LayeredWindow,
    approval: Win32LayeredWindow,
    overlays: HashMap<String, Win32LayeredWindow>,
    hotkeys: Win32HotkeyManager,
}

impl Win32WorkerState {
    fn drain_commands(&mut self, cmd_rx: &mpsc::Receiver<Win32Cmd>) -> bool {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Win32Cmd::ApplyState {
                    pill_visible,
                    panel_visible,
                    approval_open,
                    overlay_visible,
                    bound_hotkey,
                    escape_armed,
                } => {
                    if !pill_visible {
                        self.pill.hide();
                    }
                    if !panel_visible {
                        self.panel.hide();
                    }
                    if !approval_open {
                        self.approval.hide();
                    }
                    if !overlay_visible {
                        for ov in self.overlays.values_mut() {
                            ov.hide();
                        }
                    }
                    let hk_id = self
                        .hotkeys
                        .sync_hotkey(self.pill.hwnd, bound_hotkey.as_ref());
                    self.hotkeys.sync_escape_stop(self.pill.hwnd, escape_armed);
                    self.hotkeys
                        .sync_approval_hotkey(self.pill.hwnd, approval_open);
                    WNDPROC_STATE.with(|slot| {
                        if let Some(s) = slot.borrow_mut().as_mut() {
                            s.approval_open = approval_open;
                            if let Some(id) = hk_id {
                                s.main_hotkey_id = id;
                            }
                        }
                    });
                }
                Win32Cmd::RenderPill {
                    pixmap,
                    corner_radius_px,
                } => {
                    let primary = primary_of(&self.displays);
                    let (wx, wy, ww, _) = primary.work_rect;
                    let x = wx + ((ww.saturating_sub(pixmap.width())) / 2) as i32;
                    let y = wy + 18;
                    self.pill.present(&pixmap, x, y, corner_radius_px);
                    WNDPROC_STATE.with(|slot| {
                        if let Some(s) = slot.borrow_mut().as_mut() {
                            s.pill_mask = RoundedHitMask {
                                width: pixmap.width(),
                                height: pixmap.height(),
                                radius_px: corner_radius_px,
                            };
                        }
                    });
                    dwm_flush();
                }
                Win32Cmd::RenderPanel {
                    pixmap,
                    corner_radius_px,
                    input_rect,
                } => {
                    let primary = primary_of(&self.displays);
                    let (wx, wy, ww, _) = primary.work_rect;
                    let x = wx + ((ww.saturating_sub(pixmap.width())) / 2) as i32;
                    let y = wy + 74;
                    let was_visible = self.panel.visible;
                    self.panel.present(&pixmap, x, y, corner_radius_px);
                    WNDPROC_STATE.with(|slot| {
                        if let Some(s) = slot.borrow_mut().as_mut() {
                            s.panel_mask = RoundedHitMask {
                                width: pixmap.width(),
                                height: pixmap.height(),
                                radius_px: corner_radius_px,
                            };
                            s.panel_input_rect = input_rect;
                        }
                    });
                    if !was_visible {
                        unsafe {
                            let _ = SetForegroundWindow(self.panel.hwnd);
                            let _ = SetFocus(self.panel.hwnd);
                        }
                    }
                    dwm_flush();
                }
                Win32Cmd::RenderOverlay { display_id, pixmap } => {
                    let has_ink = pixmap.pixels().iter().any(|p| p.alpha() > 0);
                    if !has_ink {
                        if let Some(ov) = self.overlays.get_mut(&display_id) {
                            ov.hide();
                        }
                    } else {
                        self.displays = query_displays();
                        *self
                            .shared_displays
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) =
                            self.displays.iter().map(|d| d.rect.clone()).collect();
                        let target = self
                            .displays
                            .iter()
                            .find(|d| d.rect.display_id == display_id)
                            .cloned()
                            .unwrap_or_else(|| primary_of(&self.displays));
                        if !self.overlays.contains_key(&display_id) {
                            if let Ok(ov) = Win32LayeredWindow::create(
                                LAYER_CLASS,
                                true,
                                false,
                                Some(display_id.clone()),
                            ) {
                                self.overlays.insert(display_id.clone(), ov);
                                publish_handles(
                                    &self.shared_handles,
                                    &self.pill,
                                    &self.panel,
                                    &self.approval,
                                    &self.overlays,
                                );
                            }
                        }
                        if let Some(ov) = self.overlays.get_mut(&display_id) {
                            let (px, py) = target.physical_origin;
                            ov.present(&pixmap, px, py, 0.0);
                        }
                        dwm_flush();
                    }
                }
                Win32Cmd::RenderApproval {
                    pixmap,
                    corner_radius_px,
                } => {
                    let primary = primary_of(&self.displays);
                    let (wx, wy, ww, wh) = primary.work_rect;
                    let x = wx + ((ww.saturating_sub(pixmap.width())) / 2) as i32;
                    let y = wy + ((wh.saturating_sub(pixmap.height())) / 2) as i32;
                    self.approval.present(&pixmap, x, y, corner_radius_px);
                    WNDPROC_STATE.with(|slot| {
                        if let Some(s) = slot.borrow_mut().as_mut() {
                            s.approval_mask = RoundedHitMask {
                                width: pixmap.width(),
                                height: pixmap.height(),
                                radius_px: corner_radius_px,
                            };
                        }
                    });
                    dwm_flush();
                }
                Win32Cmd::ClearForRecordingSync { cleared_pill, ack } => {
                    self.panel.hide();
                    if let Some((pixmap, radius)) = cleared_pill {
                        let primary = primary_of(&self.displays);
                        let (wx, wy, ww, _) = primary.work_rect;
                        let x = wx + ((ww.saturating_sub(pixmap.width())) / 2) as i32;
                        let y = wy + 18;
                        self.pill.present(&pixmap, x, y, radius);
                    } else {
                        self.pill.hide();
                    }
                    dwm_flush();
                    let _ = ack.send(());
                }
                Win32Cmd::Shutdown => return true,
            }
        }
        false
    }
}

fn primary_of(displays: &[Win32Display]) -> Win32Display {
    displays
        .iter()
        .find(|d| d.rect.primary)
        .or_else(|| displays.first())
        .cloned()
        .unwrap_or_else(|| Win32Display {
            rect: DisplayRect {
                display_id: "win32-monitor-0".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                primary: true,
            },
            physical_origin: (0, 0),
            work_rect: (0, 0, 1920, 1040),
        })
}

fn publish_handles(
    target: &Mutex<Vec<NativeWindowHandle>>,
    pill: &Win32LayeredWindow,
    panel: &Win32LayeredWindow,
    approval: &Win32LayeredWindow,
    overlays: &HashMap<String, Win32LayeredWindow>,
) {
    let mut out = vec![
        NativeWindowHandle {
            role: WindowRole::Pill,
            native_id: pill.hwnd_id(),
            display_id: pill.display_id.clone(),
        },
        NativeWindowHandle {
            role: WindowRole::Panel,
            native_id: panel.hwnd_id(),
            display_id: panel.display_id.clone(),
        },
        NativeWindowHandle {
            role: WindowRole::Approval,
            native_id: approval.hwnd_id(),
            display_id: approval.display_id.clone(),
        },
    ];
    for ov in overlays.values() {
        out.push(NativeWindowHandle {
            role: WindowRole::Canvas,
            native_id: ov.hwnd_id(),
            display_id: ov.display_id.clone(),
        });
    }
    *target.lock().unwrap_or_else(|e| e.into_inner()) = out;
}
