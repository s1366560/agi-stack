//! `xdg-desktop-portal` `GlobalShortcuts` D-Bus bridge for Linux Wayland.
//!
//! Synchronously probes portal availability (bounded timeout) during startup,
//! creates a portal session (`CreateSession`), dynamically binds the configured
//! accelerator via `BindShortcuts`, and listens for `(osta{sv})` `Activated`
//! signals with instant `Notify` wake.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures_util::TryStreamExt;
use tokio::sync::{watch, Notify};
use zbus::message::Type as MessageType;
use zbus::{
    Connection as DbusConnection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant,
};

use crate::platform::SurfaceEvent;

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PROBE_TIMEOUT: Duration = Duration::from_millis(300);

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("opensky_{prefix}_{}_{seq}", std::process::id())
}

/// Converts an AGI Stack / Electron accelerator string (for example
/// `"CommandOrControl+Shift+Space"` or `"Alt+O"`) into XDG GlobalShortcuts
/// `preferred_trigger` syntax (`"<Control><Shift>space"`, `"<Alt>o"`).
pub fn format_portal_preferred_trigger(accel: &str) -> String {
    let mut mods = String::new();
    let mut key: Option<String> = None;

    for raw in accel.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "commandorcontrol" | "cmdorctrl" => mods.push_str("<Control>"),
            "shift" => mods.push_str("<Shift>"),
            "alt" | "option" => mods.push_str("<Alt>"),
            "super" | "meta" | "command" | "cmd" | "win" => mods.push_str("<Super>"),
            "space" => key = Some("space".to_owned()),
            "enter" | "return" => key = Some("Return".to_owned()),
            "escape" | "esc" => key = Some("Escape".to_owned()),
            "tab" => key = Some("Tab".to_owned()),
            single if single.len() == 1 && single.as_bytes()[0].is_ascii_alphanumeric() => {
                key = Some(single.to_ascii_lowercase());
            }
            other if other.starts_with('f') => {
                if let Ok(n) = other[1..].parse::<u32>() {
                    if (1..=12).contains(&n) {
                        key = Some(format!("F{n}"));
                    }
                }
            }
            _ => return String::new(),
        }
    }

    match key {
        Some(k) => format!("{mods}{k}"),
        None => String::new(),
    }
}

/// Builds the `(shortcut_id, description, preferred_trigger)` tuple used by
/// `org.freedesktop.portal.GlobalShortcuts.BindShortcuts`.
pub fn build_bind_shortcut_spec(hotkey_id: &str, accel: &str) -> (String, String, String) {
    (
        hotkey_id.to_owned(),
        "Toggle AGI Stack OpenSky Quick Panel".to_owned(),
        format_portal_preferred_trigger(accel),
    )
}

/// Deserializes a portal `GlobalShortcuts::Activated` D-Bus signal body
/// (`(osta{sv})`) and returns `(session_handle, shortcut_id, timestamp)`.
pub fn parse_activated_body(body: &zbus::message::Body) -> Option<(OwnedObjectPath, String, u64)> {
    let (session_handle, shortcut_id, timestamp, _options) = body
        .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedVariant>)>()
        .ok()?;
    Some((session_handle, shortcut_id, timestamp))
}

fn extract_session_handle(mut results: HashMap<String, OwnedVariant>) -> Option<OwnedObjectPath> {
    let val = results.remove("session_handle")?;
    if let Ok(path) = OwnedObjectPath::try_from(val.clone()) {
        return Some(path);
    }
    String::try_from(val)
        .ok()
        .and_then(|s| OwnedObjectPath::try_from(s).ok())
}

/// Optional `xdg-desktop-portal` `GlobalShortcuts` listener and binder over D-Bus.
/// Gracefully degrades to unavailable when the session portal is absent.
pub struct PortalShortcutsBridge {
    available: Arc<AtomicBool>,
    hotkey_tx: Option<watch::Sender<Option<(String, String)>>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    thread: Option<JoinHandle<()>>,
}

impl PortalShortcutsBridge {
    pub fn start(
        events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
        waker: Arc<Mutex<Option<Arc<Notify>>>>,
    ) -> Self {
        let available = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let (hotkey_tx, hotkey_rx) = watch::channel(None);

        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return Self {
                available,
                hotkey_tx: Some(hotkey_tx),
                stop,
                stop_notify,
                thread: None,
            };
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
        let avail_clone = Arc::clone(&available);
        let stop_clone = Arc::clone(&stop);
        let notify_clone = Arc::clone(&stop_notify);
        let thread = thread::Builder::new()
            .name("opensky-portal-shortcuts".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = ready_tx.send(false);
                    return;
                };
                rt.block_on(run_portal_shortcuts(
                    avail_clone,
                    ready_tx,
                    stop_clone,
                    notify_clone,
                    hotkey_rx,
                    events,
                    waker,
                ));
            })
            .ok();

        if thread.is_some() {
            if let Ok(is_ready) = ready_rx.recv_timeout(PROBE_TIMEOUT) {
                available.store(is_ready, Ordering::Release);
            }
        }

        Self {
            available,
            hotkey_tx: Some(hotkey_tx),
            stop,
            stop_notify,
            thread,
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    /// Updates the desired shortcut bound in the active portal session.
    pub fn sync_hotkey(&self, desired: Option<&(Option<String>, String)>) {
        let next =
            desired.map(|(id, accel)| (id.clone().unwrap_or_else(|| accel.clone()), accel.clone()));
        if let Some(tx) = self.hotkey_tx.as_ref() {
            let _ = tx.send_if_modified(|current| {
                if *current == next {
                    false
                } else {
                    *current = next;
                    true
                }
            });
        }
    }
}

impl Drop for PortalShortcutsBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Drop the watch sender before joining so `hotkey_rx.changed()` resolves
        // immediately with `Err` even if `stop_notify` races with loop re-entry.
        self.hotkey_tx.take();
        // `notify_one()` stores a permit when no task is currently awaiting `notified()`.
        self.stop_notify.notify_one();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

async fn create_portal_session(bus: &DbusConnection) -> Option<OwnedObjectPath> {
    let handle_token = next_token("cs");
    let session_token = next_token("sess");
    let resp_rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(PORTAL_DEST)
        .interface(PORTAL_REQUEST_IFACE)
        .member("Response")
        .build()
        .ok()?;
    let mut resp_stream = MessageStream::for_match_rule(resp_rule, bus, None)
        .await
        .ok()?;

    let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
    options.insert("handle_token", Variant::from(handle_token.as_str()));
    options.insert(
        "session_handle_token",
        Variant::from(session_token.as_str()),
    );

    let reply = bus
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(PORTAL_SHORTCUTS_IFACE),
            "CreateSession",
            &(options,),
        )
        .await
        .ok()?;
    let request_path = reply.body().deserialize::<OwnedObjectPath>().ok()?;

    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let Ok(Ok(Some(msg))) = tokio::time::timeout(remaining, resp_stream.try_next()).await
        else {
            return None;
        };
        let header = msg.header();
        if header.path().map(|p| p.as_str()) != Some(request_path.as_str()) {
            continue;
        }
        let Ok((response_code, results)) = msg
            .body()
            .deserialize::<(u32, HashMap<String, OwnedVariant>)>()
        else {
            return None;
        };
        if response_code != 0 {
            return None;
        }
        return extract_session_handle(results);
    }
}

async fn bind_portal_shortcut(
    bus: &DbusConnection,
    session_handle: &OwnedObjectPath,
    hotkey: Option<&(String, String)>,
) {
    let token = next_token("bind");
    let mut options: HashMap<&str, Variant<'_>> = HashMap::new();
    options.insert("handle_token", Variant::from(token.as_str()));

    let specs: Vec<(String, String, String)> = hotkey
        .map(|(id, accel)| vec![build_bind_shortcut_spec(id, accel)])
        .unwrap_or_default();

    let shortcuts: Vec<(&str, HashMap<&str, Variant<'_>>)> = specs
        .iter()
        .map(|(id, desc, trigger)| {
            let mut props: HashMap<&str, Variant<'_>> = HashMap::new();
            props.insert("description", Variant::from(desc.as_str()));
            if !trigger.is_empty() {
                props.insert("preferred_trigger", Variant::from(trigger.as_str()));
            }
            (id.as_str(), props)
        })
        .collect();

    let _ = tokio::time::timeout(
        PROBE_TIMEOUT,
        bus.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(PORTAL_SHORTCUTS_IFACE),
            "BindShortcuts",
            &(session_handle.as_ref(), shortcuts, "", options),
        ),
    )
    .await;
}

async fn run_portal_shortcuts(
    available: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<bool>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    mut hotkey_rx: watch::Receiver<Option<(String, String)>>,
    events: Arc<Mutex<VecDeque<SurfaceEvent>>>,
    waker: Arc<Mutex<Option<Arc<Notify>>>>,
) {
    let Ok(Ok(bus)) = tokio::time::timeout(PROBE_TIMEOUT, DbusConnection::session()).await else {
        let _ = ready_tx.send(false);
        return;
    };
    let version_ok = tokio::time::timeout(
        PROBE_TIMEOUT,
        bus.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(PORTAL_SHORTCUTS_IFACE, "version"),
        ),
    )
    .await
    .is_ok_and(|res| res.is_ok());

    if !version_ok {
        let _ = ready_tx.send(false);
        return;
    }

    let Some(session_handle) = create_portal_session(&bus).await else {
        let _ = ready_tx.send(false);
        return;
    };

    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(PORTAL_DEST)
        .interface(PORTAL_SHORTCUTS_IFACE)
        .member("Activated")
        .build()
    else {
        let _ = ready_tx.send(false);
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &bus, None).await else {
        let _ = ready_tx.send(false);
        return;
    };

    available.store(true, Ordering::Release);
    let _ = ready_tx.send(true);

    if let Some(initial) = hotkey_rx.borrow().clone() {
        bind_portal_shortcut(&bus, &session_handle, Some(&initial)).await;
    }

    while !stop.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            changed = hotkey_rx.changed() => {
                if changed.is_err() || stop.load(Ordering::Acquire) {
                    break;
                }
                let next = hotkey_rx.borrow().clone();
                bind_portal_shortcut(&bus, &session_handle, next.as_ref()).await;
            }
            next = stream.try_next() => {
                match next {
                    Ok(Some(msg)) => {
                        if let Some((sig_session, shortcut_id, _ts)) = parse_activated_body(&msg.body()) {
                            if sig_session == session_handle {
                                events
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push_back(SurfaceEvent::HotkeyTriggered(shortcut_id));
                                if let Some(w) = waker.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                                    w.notify_one();
                                }
                            }
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_trigger_formats_xdg_accelerators_and_bind_payload() {
        assert_eq!(
            format_portal_preferred_trigger("CommandOrControl+Shift+Space"),
            "<Control><Shift>space"
        );
        assert_eq!(format_portal_preferred_trigger("Alt+O"), "<Alt>o");
        assert_eq!(
            format_portal_preferred_trigger("Super+Ctrl+Return"),
            "<Super><Control>Return"
        );
        assert_eq!(
            format_portal_preferred_trigger("Ctrl+Alt+F9"),
            "<Control><Alt>F9"
        );
        assert_eq!(format_portal_preferred_trigger("Ctrl+UnknownKey"), "");

        let (id, desc, trigger) =
            build_bind_shortcut_spec("opensky.toggle", "CommandOrControl+Shift+Space");
        assert_eq!(id, "opensky.toggle");
        assert!(!desc.is_empty());
        assert_eq!(trigger, "<Control><Shift>space");
    }

    #[test]
    fn portal_activated_body_deserializes_osta_sv_signature() {
        let session = OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/s1/t1")
            .expect("valid object path");
        let opts: HashMap<&str, Variant<'_>> =
            HashMap::from([("activation_token", Variant::from("tok-1"))]);
        let msg = zbus::message::Message::signal(PORTAL_PATH, PORTAL_SHORTCUTS_IFACE, "Activated")
            .build(&(session.as_ref(), "opensky.toggle", 42_u64, opts))
            .expect("build signal message");

        let (parsed_session, shortcut_id, ts) =
            parse_activated_body(&msg.body()).expect("deserializes (osta{sv})");
        assert_eq!(parsed_session, session);
        assert_eq!(shortcut_id, "opensky.toggle");
        assert_eq!(ts, 42);
    }

    #[test]
    fn portal_bridge_drop_exits_without_deadlock_even_when_signaled_before_select() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let (hotkey_tx, mut hotkey_rx) = watch::channel(None);
        let (entered_loop_tx, entered_loop_rx) = mpsc::sync_channel::<()>(1);
        let (release_before_select_tx, release_before_select_rx) = mpsc::sync_channel::<()>(1);

        let worker_stop = Arc::clone(&stop);
        let worker_notify = Arc::clone(&stop_notify);
        let thread = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test rt");
            rt.block_on(async move {
                // Simulate the exact race window: thread passed `!stop.load(...)`
                // and paused BEFORE polling `stop_notify.notified()` in `select!`.
                assert!(!worker_stop.load(Ordering::Acquire));
                let _ = entered_loop_tx.send(());
                let _ = release_before_select_rx.recv();

                tokio::select! {
                    biased;
                    _ = worker_notify.notified() => {}
                    changed = hotkey_rx.changed() => {
                        assert!(changed.is_err() || worker_stop.load(Ordering::Acquire));
                    }
                }
            });
        });

        let bridge = PortalShortcutsBridge {
            available: Arc::new(AtomicBool::new(true)),
            hotkey_tx: Some(hotkey_tx),
            stop,
            stop_notify,
            thread: Some(thread),
        };

        entered_loop_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker reached pre-select race window");

        // Release worker immediately after drop begins signaling.
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            let _ = release_before_select_tx.send(());
        });

        let start = std::time::Instant::now();
        drop(bridge);
        releaser.join().expect("releaser joined");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "PortalShortcutsBridge::drop must wake stored permit and watch close without deadlocking"
        );
    }
}
