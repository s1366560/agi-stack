//! Window-scoped Linux Computer Use transport. The caller only sees opaque IDs.
#![cfg(unix)]

mod atspi;
mod controls;
mod input;
mod session;
#[cfg(test)]
mod tests;
mod window;
mod x11;

use atspi::Atspi;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use session::Session;
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::timeout;
use x11::Display;

const VERSION: &str = "AgiStackComputerUseIPC-4";
const FRAME_LIMIT: usize = 8 * 1024 * 1024;
const CONTROL_METHODS: &[&str] = &[
    "listApps",
    "findApps",
    "getApp",
    "listWindows",
    "getState",
    "listActions",
    "performAction",
    "invoke",
    "click",
    "setValue",
    "scroll",
    "getInputCapabilities",
];
const X_METHODS: &[&str] = &[
    "screenshot",
    "mouseMove",
    "drag",
    "toggleMouse",
    "typeText",
    "pressKey",
    "sendKeyEvent",
];

// Never relay desktop-provided diagnostics, paths or control values across IPC.
#[derive(Debug, Clone, Copy)]
struct Failure(&'static str, &'static str);
type Result<T> = std::result::Result<T, Failure>;
const UNSUPPORTED: Failure = Failure("unsupported", "use AT-SPI controls on this window");
const INVALID: Failure = Failure("invalid_value", "expected a supported value");
const STALE: Failure = Failure("stale_element", "refresh the window snapshot");
const SESSION: Failure = Failure("invalid_session", "missing or retired background session");
fn token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn text<'a>(p: &'a Value, k: &str) -> Result<&'a str> {
    p[k].as_str().ok_or(INVALID)
}
fn receipt(effect: &str) -> Value {
    json!({"dispatched":true,"systemPointerMoved":false,"effect":effect})
}

fn capabilities(accessible: bool, display: bool, reason: &str) -> Value {
    let x = accessible && display;
    let mut methods = vec!["getCapabilities", "getHeldInputs", "releaseHeldInputs"];
    if accessible {
        methods.extend_from_slice(CONTROL_METHODS);
    }
    if x {
        methods.extend_from_slice(X_METHODS);
    }
    let mut caps = json!({"protocol_version":VERSION,"platform":"linux","methods":methods,
        "accessibility":if accessible{json!(true)}else{json!("unavailable")},
        "screenRecording":if x{json!(true)}else{json!("unsupported")},
        "keyboard":if x{vec!["window"]}else{vec![]},
        "systemInput":false,"captureAvailable":x,"captureRegion":x,
        "coordinateSpace":if x{"screenshot"}else{"none"},
        "appLevelAccessibility":false,"rootElementId":accessible,
        "responsibleProcess":{"name":"agistack-cua-helper","pid":std::process::id()}});
    if !reason.is_empty() {
        caps["recoveryGuidance"] = json!(reason);
    }
    caps
}

#[derive(Default)]
struct Server {
    ready: bool,
    sessions: HashMap<String, Session>,
    api: Option<Atspi>,
    display: Option<Display>,
}

impl Server {
    async fn status(&mut self) -> Value {
        if let Some(api) = &self.api {
            if api.closed() || api.probe().await.is_err() {
                self.api = None;
                for session in self.sessions.values_mut() {
                    session.clear();
                    session.inputs.maps.clear();
                }
            }
        }
        if self.api.is_none() {
            match timeout(Duration::from_secs(3), Atspi::connect()).await {
                Ok(Ok(api)) => self.api = Some(api),
                Ok(Err(err)) => return capabilities(false, false, err.1),
                Err(_) => {
                    return capabilities(
                        false,
                        false,
                        "AT-SPI did not respond. Check desktop accessibility and retry.",
                    )
                }
            }
        }
        if self.display.as_ref().is_some_and(|x| !x.connected()) {
            self.display = None;
            for session in self.sessions.values_mut() {
                session.inputs.maps.clear();
            }
        }
        // Do not route a release from a lost display to a new server with recycled XIDs.
        if self.display.is_none() {
            if self.sessions.values().any(|s| s.inputs.is_held()) {
                return capabilities(true,false,"Input release could not be confirmed on the original X11 display. Check the application before continuing.");
            }
            self.display = Display::connect().ok();
        }
        let hint = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "Use AT-SPI controls on native Wayland. Capture and targeted keyboard or pointer input require a verified XWayland window."
        } else if self.display.is_none() {
            "AT-SPI controls available. Window capture and input require local X11 with X-Resource, Composite and Shape."
        } else {
            ""
        };
        capabilities(true, self.display.is_some(), hint)
    }

    async fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value> {
        if !self.ready {
            let valid = |s: &str| {
                s.len() == 64
                    && s.bytes()
                        .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
            };
            let secret = p["secret"].as_str().unwrap_or_default();
            let nonce = p["nonce"].as_str().unwrap_or_default();
            if method != "initialize"
                || p["client_api_version"] != VERSION
                || !valid(secret)
                || !valid(nonce)
            {
                return Err(Failure(
                    "incompatible_client_version",
                    "incompatible client",
                ));
            }
            let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| INVALID)?;
            mac.update(nonce.as_bytes());
            self.ready = true;
            return Ok(
                json!({"server_api_version":VERSION,"nonce":nonce,"proof":format!("{:x}",mac.finalize().into_bytes())}),
            );
        }
        match method {
            "capabilities" | "requestPermission" => return Ok(self.status().await),
            "openSettings" => return Ok(json!({"opened":false})),
            _ => {}
        }
        let sid = p["session_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .ok_or(SESSION)?;
        if p["input_mode"] != "background" {
            return Err(SESSION);
        }
        if method == "begin_session"
            && self.sessions.len() < 256
            && !self.sessions.contains_key(sid)
        {
            let session = Session::new();
            let reply = json!({"input_mode":"background","input_generation":session.generation});
            self.sessions.insert(sid.into(), session);
            return Ok(reply);
        }
        let s = self
            .sessions
            .get_mut(sid)
            .filter(|s| p["input_generation"] == s.generation)
            .ok_or(SESSION)?;
        match method {
            "stop_session" | "end_session" => {
                s.inputs.release(self.display.as_mut())?;
                s.clear();
                if method == "end_session" {
                    self.sessions.remove(sid);
                }
                return Ok(json!({"stopped":true}));
            }
            "getCapabilities" => return Ok(self.status().await),
            "getHeldInputs" => return Ok(s.inputs.rows()),
            "releaseHeldInputs" => return s.inputs.release(self.display.as_mut()),
            "applicationIcons" => return Ok(json!({})),
            _ => {}
        }
        if p["useSystemInput"] == true
            || !(CONTROL_METHODS.contains(&method)
                || X_METHODS.contains(&method)
                || method == "list_apps")
        {
            return Err(UNSUPPORTED);
        }
        if self.api.as_ref().is_none_or(Atspi::closed) {
            self.status().await;
        }
        let api = self.api.as_ref().ok_or(Failure(
            "ax_unavailable",
            "check AT-SPI and refresh capabilities",
        ))?;
        self.sessions
            .get_mut(sid)
            .ok_or(SESSION)?
            .dispatch(api, self.display.as_mut(), method, p)
            .await
    }

    async fn reply(&mut self, req: &Value) -> Option<Value> {
        if req["jsonrpc"] != "2.0"
            || !req["params"].is_object()
            || !req["id"].is_number()
            || req["id"].is_f64()
        {
            return None;
        }
        let mut reply = json!({"jsonrpc":"2.0","id":req["id"]});
        match self.dispatch(req["method"].as_str()?, &req["params"]).await {
            Ok(value) => reply["result"] = value,
            Err(Failure(kind, message)) => {
                reply["error"] = json!({"code":-32000,"message":message,
                "data":{"kind":kind,"server_api_version":VERSION}})
            }
        }
        Some(reply)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for session in self.sessions.values_mut() {
            let _ = session.inputs.release(self.display.as_mut());
        }
    }
}

fn read_request(source: &mut impl Read) -> Option<Value> {
    let mut header = [0; 4];
    source.read_exact(&mut header).ok()?;
    let size = u32::from_le_bytes(header) as usize;
    if !(1..=FRAME_LIMIT).contains(&size) {
        return None;
    }
    let mut frame = vec![0; size];
    source.read_exact(&mut frame).ok()?;
    serde_json::from_slice(&frame).ok()
}

async fn serve() -> io::Result<()> {
    let mut server = Server::default();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    // A detached blocking reader keeps EOF and SIGTERM independent of a partial frame.
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        while let Some(request) = read_request(&mut input) {
            if tx.blocking_send(request).is_err() {
                break;
            }
        }
    });
    let mut out = io::stdout().lock();
    loop {
        let deadline = server.display.as_ref().and_then(Display::deadline);
        let request = tokio::select! {
            biased;
            _=terminate.recv()=>break,
            _=interrupt.recv()=>break,
            _=async{if let Some(at)=deadline{tokio::time::sleep_until(at.into()).await}}, if deadline.is_some()=>{
                if let Some(x)=server.display.as_mut(){x.hide();}
                continue;
            }
            msg=rx.recv()=>match msg{Some(msg)=>msg,None=>break}
        };
        let Some(reply) = server.reply(&request).await else {
            break;
        };
        let frame = serde_json::to_vec(&reply)?;
        if frame.len() > FRAME_LIMIT {
            break;
        }
        out.write_all(&(frame.len() as u32).to_le_bytes())?;
        out.write_all(&frame)?;
        out.flush()?;
    }
    Ok(())
}

pub fn run() -> io::Result<()> {
    if std::env::args_os().skip(1).ne(["--stdio"]) {
        std::process::exit(2);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}
