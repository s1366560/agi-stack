//! Native X11 runtime lifecycle, blocking worker dispatch, input operations,
//! clipboard delegation, and capture/diagnostics orchestration for
//! [`crate::driver_x11::X11DesktopDriver`].

#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex as StdMutex};

use agistack_runtime::DesktopMouseButton;
#[cfg(target_os = "linux")]
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
#[cfg(target_os = "linux")]
use base64::Engine as _;
use serde_json::json;

#[cfg(target_os = "linux")]
use super::capture::encode_rgba_frame;
use super::composite::IntRect;
use super::input::{x11_button_code, x11_keysym_for_key_token};
use super::windows::{parse_x11_window_id_u32, resolve_x11_capture_window};
use super::X11DesktopDriver;
use crate::clipboard::ClipboardSnapshot;
#[cfg(any(target_os = "linux", test))]
use crate::driver::CursorPoint;
use crate::driver::{
    CapturedFrame, DesktopNativeDriver, DriverDiagnostics, HardwareActivityCounters,
};

#[cfg(target_os = "linux")]
pub(super) struct X11NativeRuntime {
    pub(super) capture: StdMutex<super::capture::X11CaptureEngine>,
    pub(super) input: StdMutex<super::input::X11InputEngine>,
    pub(super) clipboard: StdMutex<Option<super::clipboard::X11ClipboardEngine>>,
    pub(super) _xi2_monitor: Option<super::xi2::Xi2Monitor>,
}

#[cfg(target_os = "linux")]
fn ensure_runtime_blocking(
    runtime: &StdMutex<Option<Arc<X11NativeRuntime>>>,
    runtime_init: &StdMutex<()>,
    xi2_counters: &Arc<super::xi2::Xi2SharedCounters>,
) -> Result<Arc<X11NativeRuntime>, String> {
    {
        let guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.as_ref() {
            return Ok(Arc::clone(rt));
        }
    }
    let _init_guard = runtime_init.lock().unwrap_or_else(|e| e.into_inner());
    {
        let guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = guard.as_ref() {
            return Ok(Arc::clone(rt));
        }
    }
    let capture = super::capture::X11CaptureEngine::connect()?;
    let input = super::input::X11InputEngine::connect()?;
    let xi2_monitor = super::xi2::Xi2Monitor::start(Arc::clone(xi2_counters)).ok();
    let created = Arc::new(X11NativeRuntime {
        capture: StdMutex::new(capture),
        input: StdMutex::new(input),
        clipboard: StdMutex::new(None),
        _xi2_monitor: xi2_monitor,
    });
    let mut guard = runtime.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Arc::clone(&created));
    Ok(created)
}

impl X11DesktopDriver {
    #[cfg(target_os = "linux")]
    pub(super) async fn run_blocking<T, F>(&self, op: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(Arc<X11NativeRuntime>) -> Result<T, String> + Send + 'static,
    {
        if !Self::has_display() {
            return Err("X11 DISPLAY is not set".into());
        }
        let runtime = Arc::clone(&self.runtime);
        let runtime_init = Arc::clone(&self.runtime_init);
        let xi2_counters = Arc::clone(&self.xi2_counters);
        tokio::task::spawn_blocking(move || {
            let rt = ensure_runtime_blocking(&runtime, &runtime_init, &xi2_counters)?;
            op(rt)
        })
        .await
        .map_err(|e| format!("X11 blocking worker failed: {e}"))?
    }

    pub(super) async fn native_mouse_move(&self, x: f64, y: f64) -> Result<(), String> {
        if !x.is_finite() || !y.is_finite() {
            return Err("mouse_move coordinates must be finite".into());
        }
        #[cfg(test)]
        if let Some(sink) = self.test_input_sink.as_ref() {
            sink.mouse_move(x, y).await?;
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_cursor = CursorPoint { x, y };
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            self.run_blocking(move |rt| {
                let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                eng.mouse_move(x, y)
            })
            .await?;
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_cursor = CursorPoint { x, y };
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    pub(super) async fn native_mouse_click_in_place(
        &self,
        button: DesktopMouseButton,
        clicks: u8,
        modifiers: &[String],
    ) -> Result<(), String> {
        let repeat = clicks.clamp(1, 3);
        let btn = x11_button_code(button);
        for m in modifiers {
            let _ = x11_keysym_for_key_token(m)?;
        }

        #[cfg(test)]
        if let Some(sink) = self.test_input_sink.as_ref() {
            let mut pressed_mods: Vec<String> = Vec::with_capacity(modifiers.len());
            for m in modifiers {
                if let Err(err) = sink.key_down(m).await {
                    for held in pressed_mods.iter().rev() {
                        let _ = sink.key_up(held).await;
                    }
                    return Err(err);
                }
                {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !st.held_modifiers.contains(m) {
                        st.held_modifiers.push(m.clone());
                    }
                }
                pressed_mods.push(m.clone());
            }
            self.set_button_held(btn, true);
            let res = sink.button_click(btn, repeat).await;
            if res.is_ok() {
                self.set_button_held(btn, false);
            }
            for m in pressed_mods.iter().rev() {
                let _ = sink.key_up(m).await;
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.held_modifiers.retain(|existing| existing != m);
            }
            return res;
        }

        #[cfg(target_os = "linux")]
        {
            let mods_owned = modifiers.to_vec();
            self.set_button_held(btn, true);
            let res = self
                .run_blocking(move |rt| {
                    let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                    eng.click_with_modifiers(btn, repeat, &mods_owned)
                })
                .await;
            if res.is_ok() {
                self.set_button_held(btn, false);
            }
            res
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (repeat, btn);
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    pub(super) async fn native_mouse_drag(
        &self,
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        button: DesktopMouseButton,
    ) -> Result<(), String> {
        let btn = x11_button_code(button);
        self.native_mouse_move(from_x, from_y).await?;
        self.set_button_held(btn, true);

        #[cfg(test)]
        if let Some(sink) = self.test_input_sink.as_ref() {
            if let Err(err) = sink.button_down(btn).await {
                self.set_button_held(btn, false);
                return Err(err);
            }
            let move_res = self.native_mouse_move(to_x, to_y).await;
            let up_res = sink.button_up(btn).await;
            if up_res.is_ok() {
                self.set_button_held(btn, false);
            }
            move_res?;
            return up_res;
        }

        #[cfg(target_os = "linux")]
        {
            if let Err(err) = self
                .run_blocking(move |rt| {
                    let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                    eng.mouse_button_down(btn)
                })
                .await
            {
                self.set_button_held(btn, false);
                return Err(err);
            }
            let move_res = self.native_mouse_move(to_x, to_y).await;
            let up_res = self
                .run_blocking(move |rt| {
                    let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                    eng.mouse_button_up(btn)
                })
                .await;
            if up_res.is_ok() {
                self.set_button_held(btn, false);
            }
            move_res?;
            up_res
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (to_x, to_y);
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    pub(super) async fn native_release_all_modifiers(&self) -> Result<(), String> {
        let (buttons, keycodes, mods) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                std::mem::take(&mut st.held_buttons),
                std::mem::take(&mut st.held_keycodes),
                std::mem::take(&mut st.held_modifiers),
            )
        };

        #[cfg(test)]
        if let Some(sink) = self.test_input_sink.as_ref() {
            for btn in buttons.into_iter().rev() {
                let _ = sink.button_up(btn).await;
            }
            for m in mods.into_iter().rev() {
                let _ = sink.key_up(&m).await;
            }
            return Ok(());
        }

        let _ = mods;
        #[cfg(target_os = "linux")]
        if Self::has_display() {
            let _ = self
                .run_blocking(move |rt| {
                    let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                    eng.release_all_held(&buttons, &keycodes);
                    Ok(())
                })
                .await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (buttons, keycodes);
        Ok(())
    }

    pub(super) async fn native_hardware_activity_counters(
        &self,
    ) -> Result<HardwareActivityCounters, String> {
        #[cfg(target_os = "linux")]
        if Self::has_display() {
            if let Ok(cursor) = self
                .run_blocking(|rt| {
                    let eng = rt.input.lock().unwrap_or_else(|e| e.into_inner());
                    eng.query_pointer()
                })
                .await
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_cursor = cursor;
            }
        }
        let cursor = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_cursor;
        let (mouse_events, key_events) = self.xi2_counters.snapshot();
        Ok(HardwareActivityCounters {
            mouse_events,
            key_events,
            cursor,
        })
    }

    pub(super) async fn native_clipboard_read_snapshot(&self) -> Result<ClipboardSnapshot, String> {
        #[cfg(target_os = "linux")]
        let text = if Self::has_display() {
            self.run_blocking(|rt| {
                let mut clip_guard = rt.clipboard.lock().unwrap_or_else(|e| e.into_inner());
                if clip_guard.is_none() {
                    *clip_guard = Some(super::clipboard::X11ClipboardEngine::start()?);
                }
                clip_guard.as_ref().unwrap().read_text()
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let text: Option<String> = None;

        let ownership_marker = self.resolve_clipboard_ownership(text.as_deref());
        Ok(ClipboardSnapshot {
            text,
            ownership_marker,
        })
    }

    pub(super) async fn native_capture_frame(
        &self,
        display_id: Option<&str>,
        window_id: Option<&str>,
        max_width: Option<u32>,
        format: Option<&str>,
    ) -> Result<CapturedFrame, String> {
        let locked_window_id = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_window_id
            .clone();
        let effective_window_id =
            resolve_x11_capture_window(locked_window_id.as_deref(), window_id)?;

        let target_window = match effective_window_id.as_deref() {
            Some(raw_wid) => Some(parse_x11_window_id_u32(raw_wid).ok_or_else(|| {
                "X11 native capture requires numeric/hex window_id; delegate to scoped bridge"
                    .to_string()
            })?),
            None => None,
        };

        let mut region: Option<IntRect> = None;
        if target_window.is_none() {
            if let Some(raw_did) = display_id {
                let did = raw_did.trim();
                if did.is_empty() {
                    return Err("invalid empty X11 display_id".into());
                }
                let displays = self.list_displays().await.unwrap_or_default();
                let Some(matched) = displays.iter().find(|d| d.id == did || d.name == did) else {
                    return Err(format!(
                        "X11 display_id '{did}' not found on native RandR; delegate to scoped bridge"
                    ));
                };
                region = IntRect::from_xywh(matched.x, matched.y, matched.width, matched.height);
            }
        }

        #[cfg(target_os = "linux")]
        {
            let excluded_ids = self.excluded_window_ids();
            let format_owned = format.map(str::to_owned);
            let (mime_type, width, height, bytes) = self
                .run_blocking(move |rt| {
                    let img = {
                        let mut cap = rt.capture.lock().unwrap_or_else(|e| e.into_inner());
                        cap.capture_region(region, target_window, &excluded_ids, max_width)?
                    };
                    let (mime, encoded) = encode_rgba_frame(&img, format_owned.as_deref())?;
                    Ok((mime, img.width(), img.height(), encoded))
                })
                .await?;
            Ok(CapturedFrame {
                mime_type,
                width,
                height,
                data_base64: BASE64_STANDARD.encode(bytes),
                display_id: display_id.map(str::to_owned),
                window_id: effective_window_id,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (region, max_width, format);
            Err("X11 native driver is only supported on Linux".into())
        }
    }

    pub(super) async fn native_diagnostics(&self) -> Result<DriverDiagnostics, String> {
        let displays = self.list_displays().await.unwrap_or_default();
        let (locked_window_id, held_modifiers) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (st.locked_window_id.clone(), st.held_modifiers.clone())
        };
        let atspi_available = self.atspi.probe_available().await;
        let protected_state = self.protected_entry_state().await;
        let excluded_count = self.excluded_window_ids().len();

        #[cfg(target_os = "linux")]
        let (mit_shm, xrender, xcomposite, xtest_ok) = if Self::has_display() {
            match self
                .run_blocking(|rt| {
                    Ok(rt
                        .capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .diagnostics())
                })
                .await
            {
                Ok(d) => (d.mit_shm, d.xrender, d.xcomposite, true),
                Err(_) => (false, false, false, false),
            }
        } else {
            (false, false, false, false)
        };
        #[cfg(not(target_os = "linux"))]
        let (mit_shm, xrender, xcomposite, xtest_ok) = (false, false, false, false);

        Ok(DriverDiagnostics {
            platform: "linux".into(),
            driver_kind: "x11".into(),
            display_count: displays.len(),
            locked_window_id,
            held_modifiers,
            permissions: json!({
                "transport": "x11rb",
                "display_env": Self::has_display(),
                "mit_shm": mit_shm,
                "xrender": xrender,
                "xcomposite": xcomposite,
                "xtest": xtest_ok,
                "xi2": self.xi2_counters.is_active(),
                "atspi2": atspi_available,
                "protected_entry_state": protected_state.as_str(),
                "hud_excluded_windows": excluded_count,
            }),
            notes: vec![
                "Native Linux X11 x11rb driver (MIT-SHM + XComposite HUD exclusion + XTest + XI 2.1 + zbus AT-SPI2; zero subprocesses)"
                    .into(),
            ],
        })
    }
}
