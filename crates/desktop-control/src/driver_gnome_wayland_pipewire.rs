//! Real async `zbus` `org.freedesktop.portal.ScreenCast` session flow
//! (`CreateSession` -> `SelectSources` -> `Start` -> `OpenPipeWireRemote`) and
//! fixed-path `gst-launch-1.0` PipeWire single-frame PNG capture helper.
//!
//! Zero C-header build dependencies: communicates with xdg-desktop-portal over
//! pure-Rust `zbus` and reads one self-framed PNG frame from `pipewiresrc`.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt as _;
use std::time::Duration;

use futures::StreamExt;
use serde::Serialize;
use tokio::time::timeout;
use zbus::address::transport::UnixSocket;
use zbus::address::Transport;
use zbus::connection::Builder;
use zbus::{
    Address, Connection, DynamicType, MatchRule, MessageStream, OwnedFd as ZbusOwnedFd,
    OwnedObjectPath, OwnedVariant, Variant,
};

#[path = "driver_gnome_wayland_pipewire_frame.rs"]
mod frame;

pub(crate) use self::frame::capture_single_pipewire_frame;
#[cfg(test)]
pub(crate) use self::frame::{
    build_gst_pipewire_capture_args, format_pipewire_capture_error, read_single_png_frame,
    MAX_GST_STDERR_BYTES,
};

use super::{PORTAL_BUS_NAME, PORTAL_OBJECT_PATH, SCREEN_CAST_IFACE};
use crate::linux_detect::EnvSnapshot;

const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const PORTAL_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const PORTAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PORTAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const PIPEWIRE_REMOTE_TIMEOUT: Duration = Duration::from_secs(5);
const MONITOR_SOURCE_TYPE: u32 = 1;
const PERSIST_MODE_UNTIL_REVOKED: u32 = 2;

/// Parsed ScreenCast grant metadata returned by `org.freedesktop.portal.ScreenCast.Start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PipeWireStreamGrant {
    pub session_handle: OwnedObjectPath,
    pub node_id: u32,
    pub pipewire_serial: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub restore_token: Option<String>,
}

/// Pure parsed result from a ScreenCast `Start` `Response` property dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedScreenCastStart {
    pub node_id: u32,
    pub pipewire_serial: Option<u64>,
    pub width: u32,
    pub height: u32,
    pub restore_token: Option<String>,
}

pub(crate) fn session_bus_likely_available(env: &EnvSnapshot) -> bool {
    let endpoint = match env
        .dbus_session_bus_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<Address>() {
            Ok(addr) => addr,
            Err(_) => return false,
        },
        None => match Address::session() {
            Ok(addr) => addr,
            Err(_) => return false,
        },
    };
    if let Transport::Unix(unix) = endpoint.transport() {
        if let UnixSocket::File(path) = unix.path() {
            return path
                .metadata()
                .ok()
                .is_some_and(|m| m.file_type().is_socket());
        }
    }
    true
}

async fn connect_session_bus(env: &EnvSnapshot) -> Result<Connection, String> {
    if !session_bus_likely_available(env) {
        return Err("GNOME Wayland D-Bus session bus socket is unavailable".into());
    }
    if let Some(raw) = env
        .dbus_session_bus_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let addr: Address = raw
            .parse()
            .map_err(|e| format!("invalid GNOME D-Bus session bus address: {e}"))?;
        Builder::address(addr)
            .build()
            .await
            .map_err(|e| format!("failed connecting to GNOME session D-Bus: {e}"))
    } else {
        Connection::session()
            .await
            .map_err(|e| format!("failed connecting to GNOME session D-Bus: {e}"))
    }
}

/// Probes whether `org.freedesktop.portal.Desktop` exposes `ScreenCast` on the session bus.
pub(crate) async fn probe_screencast_portal(env: &EnvSnapshot) -> bool {
    if !session_bus_likely_available(env) {
        return false;
    }
    timeout(PORTAL_PROBE_TIMEOUT, async {
        let conn = connect_session_bus(env).await.ok()?;
        let owned: bool = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &PORTAL_BUS_NAME,
            )
            .await
            .ok()?
            .body()
            .deserialize()
            .ok()?;
        if !owned {
            return Some(false);
        }
        let version_ok = conn
            .call_method(
                Some(PORTAL_BUS_NAME),
                PORTAL_OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(SCREEN_CAST_IFACE, "version"),
            )
            .await
            .is_ok();
        Some(version_ok)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or(false)
}

async fn portal_request(
    conn: &Connection,
    responses: &mut MessageStream,
    interface: &str,
    method: &str,
    body: &(impl Serialize + DynamicType),
) -> Result<HashMap<String, OwnedVariant>, String> {
    let reply = timeout(
        PORTAL_REQUEST_TIMEOUT,
        conn.call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(interface),
            method,
            body,
        ),
    )
    .await
    .map_err(|_| format!("GNOME ScreenCast.{method} timed out"))?
    .map_err(|e| format!("GNOME ScreenCast.{method} failed: {e}"))?;

    let req_path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| format!("GNOME ScreenCast.{method} returned invalid request path: {e}"))?;
    let expected_sender = reply.header().sender().cloned();

    timeout(PORTAL_REQUEST_TIMEOUT, async {
        while let Some(msg) = responses.next().await {
            let msg = msg.map_err(|e| format!("GNOME portal Response stream error: {e}"))?;
            let header = msg.header();
            if header.path() != Some(&req_path) || header.sender() != expected_sender.as_ref() {
                continue;
            }
            let (code, props): (u32, HashMap<String, OwnedVariant>) = msg
                .body()
                .deserialize()
                .map_err(|e| format!("GNOME portal Response decode failed: {e}"))?;
            return match code {
                0 => Ok(props),
                1 => Err(format!("GNOME ScreenCast.{method} cancelled by user")),
                other => Err(format!(
                    "GNOME ScreenCast.{method} denied with portal response code {other}"
                )),
            };
        }
        Err("GNOME portal D-Bus connection closed awaiting Response".into())
    })
    .await
    .map_err(|_| format!("GNOME ScreenCast.{method} timed out awaiting portal Response"))?
}

/// Parses the `streams` and optional `restore_token` fields from a ScreenCast `Start` reply.
pub(crate) fn parse_screencast_start_results(
    results: &mut HashMap<String, OwnedVariant>,
) -> Result<ParsedScreenCastStart, String> {
    let restore_token = results
        .remove("restore_token")
        .and_then(|v| String::try_from(v).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let streams_val = results
        .remove("streams")
        .ok_or_else(|| "GNOME ScreenCast.Start reply missing 'streams'".to_string())?;
    let streams: Vec<(u32, HashMap<String, OwnedVariant>)> = streams_val
        .try_into()
        .map_err(|_| "GNOME ScreenCast.Start reply has invalid 'streams' format".to_string())?;
    if streams.is_empty() {
        return Err("GNOME ScreenCast.Start returned zero PipeWire streams".into());
    }

    let (node_id, mut props) = streams.into_iter().next().unwrap();
    if let Some(kind_val) = props.remove("source_type") {
        let kind = u32::try_from(kind_val)
            .map_err(|_| "GNOME ScreenCast stream has invalid 'source_type'".to_string())?;
        if kind != MONITOR_SOURCE_TYPE {
            return Err(format!(
                "GNOME ScreenCast returned unsupported source_type {kind} (expected monitor)"
            ));
        }
    }

    let pipewire_serial = props
        .remove("pipewire-serial")
        .map(u64::try_from)
        .transpose()
        .map_err(|_| "GNOME ScreenCast stream has invalid 'pipewire-serial'".to_string())?;

    let (width, height) = match props.remove("size") {
        Some(size_val) => {
            let (w, h): (i32, i32) = size_val
                .try_into()
                .map_err(|_| "GNOME ScreenCast stream has invalid 'size'".to_string())?;
            (w.max(0) as u32, h.max(0) as u32)
        }
        None => (0, 0),
    };

    Ok(ParsedScreenCastStart {
        node_id,
        pipewire_serial,
        width,
        height,
        restore_token,
    })
}

/// Runs `CreateSession` -> `SelectSources` -> `Start` over `zbus` on `ScreenCast`.
pub(crate) async fn open_screencast_session(
    env: &EnvSnapshot,
    restore_token: Option<&str>,
) -> Result<(Connection, PipeWireStreamGrant), String> {
    let conn = timeout(PORTAL_REQUEST_TIMEOUT, connect_session_bus(env))
        .await
        .map_err(|_| "GNOME session D-Bus connection timed out".to_string())??;

    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_BUS_NAME)
        .interface(PORTAL_REQUEST_IFACE)
        .member("Response")
        .build()
        .map_err(|e| format!("invalid portal match rule: {e}"))?;
    let mut responses = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(|e| format!("failed subscribing to GNOME portal Response signals: {e}"))?;

    let mk_token = || format!("agistack_{}", uuid::Uuid::new_v4().simple());

    let create_opts: HashMap<&str, Variant<'_>> = HashMap::from([
        ("handle_token", Variant::from(mk_token())),
        ("session_handle_token", Variant::from(mk_token())),
    ]);
    let mut created = portal_request(
        &conn,
        &mut responses,
        SCREEN_CAST_IFACE,
        "CreateSession",
        &create_opts,
    )
    .await?;

    let handle_raw = created.remove("session_handle").ok_or_else(|| {
        "GNOME ScreenCast.CreateSession reply missing 'session_handle'".to_string()
    })?;
    let handle_str = String::try_from(handle_raw).map_err(|_| {
        "GNOME ScreenCast.CreateSession returned non-string session_handle".to_string()
    })?;
    let session_handle = OwnedObjectPath::try_from(handle_str)
        .map_err(|e| format!("invalid GNOME ScreenCast session_handle path: {e}"))?;

    let setup_res = async {
        let mut select_opts: HashMap<&str, Variant<'_>> = HashMap::from([
            ("handle_token", Variant::from(mk_token())),
            ("types", Variant::from(MONITOR_SOURCE_TYPE)),
            ("multiple", Variant::from(false)),
            ("persist_mode", Variant::from(PERSIST_MODE_UNTIL_REVOKED)),
        ]);
        if let Some(tok) = restore_token.map(str::trim).filter(|s| !s.is_empty()) {
            select_opts.insert("restore_token", Variant::from(tok));
        }
        portal_request(
            &conn,
            &mut responses,
            SCREEN_CAST_IFACE,
            "SelectSources",
            &(&session_handle, select_opts),
        )
        .await?;

        let start_opts: HashMap<&str, Variant<'_>> =
            HashMap::from([("handle_token", Variant::from(mk_token()))]);
        let mut started = portal_request(
            &conn,
            &mut responses,
            SCREEN_CAST_IFACE,
            "Start",
            &(&session_handle, "", start_opts),
        )
        .await?;
        parse_screencast_start_results(&mut started)
    }
    .await;

    let parsed = match setup_res {
        Ok(p) => p,
        Err(err) => {
            let _ = close_screencast_session(&conn, &session_handle).await;
            return Err(err);
        }
    };

    Ok((
        conn,
        PipeWireStreamGrant {
            session_handle,
            node_id: parsed.node_id,
            pipewire_serial: parsed.pipewire_serial,
            width: parsed.width,
            height: parsed.height,
            restore_token: parsed.restore_token,
        },
    ))
}

/// Calls `ScreenCast.OpenPipeWireRemote` to obtain a fresh PipeWire socket `OwnedFd`.
pub(crate) async fn open_pipewire_remote(
    conn: &Connection,
    session_handle: &OwnedObjectPath,
) -> Result<OwnedFd, String> {
    let empty_opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let reply = timeout(
        PIPEWIRE_REMOTE_TIMEOUT,
        conn.call_method(
            Some(PORTAL_BUS_NAME),
            PORTAL_OBJECT_PATH,
            Some(SCREEN_CAST_IFACE),
            "OpenPipeWireRemote",
            &(session_handle, empty_opts),
        ),
    )
    .await
    .map_err(|_| "GNOME ScreenCast.OpenPipeWireRemote timed out".to_string())?
    .map_err(|e| format!("GNOME ScreenCast.OpenPipeWireRemote failed: {e}"))?;
    let zfd: ZbusOwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("invalid OpenPipeWireRemote file descriptor reply: {e}"))?;
    Ok(zfd.into())
}

/// Closes an active portal session via `org.freedesktop.portal.Session.Close`.
pub(crate) async fn close_screencast_session(
    conn: &Connection,
    session_handle: &OwnedObjectPath,
) -> Result<(), String> {
    timeout(
        PORTAL_CLOSE_TIMEOUT,
        conn.call_method(
            Some(PORTAL_BUS_NAME),
            session_handle,
            Some(PORTAL_SESSION_IFACE),
            "Close",
            &(),
        ),
    )
    .await
    .map_err(|_| "GNOME portal Session.Close timed out".to_string())?
    .map(|_| ())
    .map_err(|e| format!("GNOME portal Session.Close failed: {e}"))
}
