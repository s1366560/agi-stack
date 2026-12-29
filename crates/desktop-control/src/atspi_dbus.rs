//! Linux async `zbus` implementation backing [`crate::atspi::AtspiClient`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::FileTypeExt as _;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::time::timeout;
use zbus::address::transport::UnixSocket;
use zbus::address::Transport;
use zbus::connection::Builder;
use zbus::{Address, Connection, DynamicType, OwnedObjectPath, OwnedVariant, Type};

use super::*;
use crate::driver::{ControlBounds, DesktopControlNode};
use crate::protected_entry::ProtectedEntryState;

const ACCESSIBLE_IFACE: &str = "org.a11y.atspi.Accessible";
const ACTION_IFACE: &str = "org.a11y.atspi.Action";
const COMPONENT_IFACE: &str = "org.a11y.atspi.Component";
const TEXT_IFACE: &str = "org.a11y.atspi.Text";
const EDITABLE_TEXT_IFACE: &str = "org.a11y.atspi.EditableText";
const REGISTRY_DEST: &str = "org.a11y.atspi.Registry";
const REGISTRY_ROOT: &str = "/org/a11y/atspi/accessible/root";

const DEFAULT_MAX_DEPTH: u32 = 6;
const HARD_MAX_DEPTH: u32 = 12;
const MAX_WALK_NODES: usize = 256;
const MAX_TEXT_PREVIEW_CHARS: i32 = 256;
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const PROTECTED_TIMEOUT: Duration = Duration::from_millis(300);
const WALK_TIMEOUT: Duration = Duration::from_millis(2000);
const INVOKE_TIMEOUT: Duration = Duration::from_millis(1000);

type CachedBus = StdMutex<Option<Connection>>;

#[derive(Clone)]
struct AccessibleRef {
    bus: Connection,
    destination: String,
    path: OwnedObjectPath,
}

impl AccessibleRef {
    async fn call<T: DeserializeOwned + Type>(
        &self,
        interface: &str,
        method: &str,
        args: &(impl Serialize + DynamicType),
    ) -> zbus::Result<T> {
        self.bus
            .call_method(
                Some(self.destination.as_str()),
                self.path.as_str(),
                Some(interface),
                method,
                args,
            )
            .await?
            .body()
            .deserialize()
    }

    async fn prop<T: TryFrom<OwnedVariant, Error = zbus::Error>>(
        &self,
        iface: &str,
        name: &str,
    ) -> zbus::Result<T> {
        self.call("org.freedesktop.DBus.Properties", "Get", &(iface, name))
            .await
            .and_then(T::try_from)
    }

    async fn child_count(&self) -> zbus::Result<i32> {
        let count = self.prop::<i32>(ACCESSIBLE_IFACE, "ChildCount").await?;
        if count < 0 {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(count)
    }

    async fn child_at(&self, index: i32) -> zbus::Result<Self> {
        let (destination, path): (String, OwnedObjectPath) = self
            .call(ACCESSIBLE_IFACE, "GetChildAtIndex", &index)
            .await?;
        if destination.is_empty() {
            return Err(zbus::Error::InvalidReply);
        }
        Ok(Self {
            bus: self.bus.clone(),
            destination,
            path,
        })
    }

    async fn state_word0(&self) -> zbus::Result<u32> {
        let words: Vec<u32> = self.call(ACCESSIBLE_IFACE, "GetState", &()).await?;
        words.first().copied().ok_or(zbus::Error::InvalidReply)
    }

    async fn role_id(&self) -> zbus::Result<u32> {
        self.call(ACCESSIBLE_IFACE, "GetRole", &()).await
    }

    async fn role_name(&self) -> zbus::Result<String> {
        self.call(ACCESSIBLE_IFACE, "GetRoleName", &()).await
    }

    async fn attributes(&self) -> BTreeMap<String, String> {
        self.call::<HashMap<String, String>>(ACCESSIBLE_IFACE, "GetAttributes", &())
            .await
            .map(|m| m.into_iter().collect())
            .unwrap_or_default()
    }

    async fn attributes_checked(&self) -> Result<BTreeMap<String, String>, String> {
        match self
            .call::<HashMap<String, String>>(ACCESSIBLE_IFACE, "GetAttributes", &())
            .await
        {
            Ok(map) => Ok(map.into_iter().collect()),
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.NotSupported"
                ) =>
            {
                Ok(BTreeMap::new())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    async fn name(&self) -> String {
        self.prop::<String>(ACCESSIBLE_IFACE, "Name")
            .await
            .unwrap_or_default()
    }

    async fn owner_pid(&self) -> Option<u32> {
        self.bus
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetConnectionUnixProcessID",
                &self.destination,
            )
            .await
            .ok()?
            .body()
            .deserialize()
            .ok()
    }

    async fn bounds(&self) -> ControlBounds {
        match self
            .call::<(i32, i32, i32, i32)>(COMPONENT_IFACE, "GetExtents", &0u32)
            .await
        {
            Ok((x, y, w, h)) if x != i32::MIN && y != i32::MIN && w > 0 && h > 0 => ControlBounds {
                x: f64::from(x),
                y: f64::from(y),
                width: f64::from(w),
                height: f64::from(h),
            },
            _ => ControlBounds {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            },
        }
    }

    async fn action_names(&self) -> Vec<String> {
        let Ok(count) = self.prop::<i32>(ACTION_IFACE, "NActions").await else {
            return Vec::new();
        };
        let capped = count.clamp(0, 16);
        let mut out = Vec::with_capacity(capped as usize);
        for idx in 0..capped {
            if let Ok(name) = self.call::<String>(ACTION_IFACE, "GetName", &idx).await {
                if !name.trim().is_empty() {
                    out.push(name);
                }
            }
        }
        out
    }

    async fn text_preview(&self) -> Option<String> {
        let count = self.prop::<i32>(TEXT_IFACE, "CharacterCount").await.ok()?;
        if count <= 0 {
            return None;
        }
        let end = count.min(MAX_TEXT_PREVIEW_CHARS);
        let text: String = self.call(TEXT_IFACE, "GetText", &(0i32, end)).await.ok()?;
        (!text.is_empty()).then_some(text)
    }
}

#[async_trait]
impl AtspiFocusedProbeNode for AccessibleRef {
    fn visit_key(&self) -> (String, String) {
        (self.destination.clone(), self.path.to_string())
    }

    async fn state_word0(&self) -> Result<u32, String> {
        AccessibleRef::state_word0(self)
            .await
            .map_err(|e| e.to_string())
    }

    async fn role_id(&self) -> Result<u32, String> {
        AccessibleRef::role_id(self)
            .await
            .map_err(|e| e.to_string())
    }

    async fn role_name(&self) -> Result<String, String> {
        AccessibleRef::role_name(self)
            .await
            .map_err(|e| e.to_string())
    }

    async fn attributes(&self) -> Result<BTreeMap<String, String>, String> {
        self.attributes_checked().await
    }

    async fn child_count(&self) -> Result<i32, String> {
        AccessibleRef::child_count(self)
            .await
            .map_err(|e| e.to_string())
    }

    async fn child_at(&self, index: i32) -> Result<Self, String> {
        AccessibleRef::child_at(self, index)
            .await
            .map_err(|e| e.to_string())
    }
}

pub(super) fn endpoint_likely_available(address_override: Option<&str>) -> bool {
    let explicit = address_override
        .map(str::to_owned)
        .or_else(|| std::env::var("AT_SPI_BUS_ADDRESS").ok())
        .filter(|s| !s.trim().is_empty());
    let endpoint = match explicit {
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

async fn connect_fresh(address_override: Option<&str>) -> zbus::Result<Connection> {
    let address: Address = if let Some(raw) = address_override
        .map(str::to_owned)
        .or_else(|| std::env::var("AT_SPI_BUS_ADDRESS").ok())
        .filter(|s| !s.trim().is_empty())
    {
        raw.parse()?
    } else {
        let session = Connection::session().await?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .await?;
        let raw_addr: String = reply.body().deserialize()?;
        if raw_addr.trim().is_empty() {
            return Err(zbus::Error::InvalidReply);
        }
        raw_addr.parse()?
    };
    Builder::address(address).build().await
}

fn read_cached_bus(cache: &CachedBus) -> Option<Connection> {
    cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn store_cached_bus(cache: &CachedBus, conn: Connection) {
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn);
}

fn invalidate_cached_bus(cache: &CachedBus) {
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

async fn get_or_connect(
    cache: &CachedBus,
    address_override: Option<&str>,
) -> zbus::Result<(Connection, bool)> {
    if let Some(existing) = read_cached_bus(cache) {
        return Ok((existing, true));
    }
    let fresh = connect_fresh(address_override).await?;
    store_cached_bus(cache, fresh.clone());
    Ok((fresh, false))
}

fn is_transport_error(err: &zbus::Error) -> bool {
    !matches!(err, zbus::Error::MethodError(_, _, _))
}

async fn with_cached_zbus<T, F, Fut>(
    cache: &CachedBus,
    address_override: Option<&str>,
    mut op: F,
) -> zbus::Result<T>
where
    F: FnMut(Connection) -> Fut,
    Fut: std::future::Future<Output = zbus::Result<T>>,
{
    let (bus, from_cache) = get_or_connect(cache, address_override).await?;
    match op(bus).await {
        Ok(val) => Ok(val),
        Err(err) if from_cache && is_transport_error(&err) => {
            invalidate_cached_bus(cache);
            let fresh = connect_fresh(address_override).await?;
            store_cached_bus(cache, fresh.clone());
            op(fresh).await
        }
        Err(err) => {
            if is_transport_error(&err) {
                invalidate_cached_bus(cache);
            }
            Err(err)
        }
    }
}

fn registry_root(bus: Connection) -> zbus::Result<AccessibleRef> {
    Ok(AccessibleRef {
        bus,
        destination: REGISTRY_DEST.into(),
        path: REGISTRY_ROOT.try_into()?,
    })
}

pub(super) async fn probe_available(cache: &CachedBus, address_override: Option<&str>) -> bool {
    if !endpoint_likely_available(address_override) {
        return false;
    }
    timeout(
        PROBE_TIMEOUT,
        with_cached_zbus(cache, address_override, |bus| async move {
            let root = registry_root(bus)?;
            let _ = root.child_count().await?;
            Ok(())
        }),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

async fn match_window_in_app(
    app: &AccessibleRef,
    window_id: Option<&str>,
    target_pid: Option<u32>,
    require_active: bool,
) -> Option<AccessibleRef> {
    let win_count = app.child_count().await.unwrap_or(0).min(32);
    for win_idx in 0..win_count {
        let Ok(win) = app.child_at(win_idx).await else {
            continue;
        };
        let Ok(flags) = win.state_word0().await else {
            continue;
        };
        if flags & ATSPI_STATE_UNHEALTHY != 0 {
            continue;
        }
        if require_active
            && flags & (ATSPI_STATE_ACTIVE | ATSPI_STATE_ON_SCREEN)
                != (ATSPI_STATE_ACTIVE | ATSPI_STATE_ON_SCREEN)
        {
            continue;
        }
        if let Some(wid) = window_id {
            let wid_trimmed = wid.trim();
            if !wid_trimmed.is_empty() && target_pid.is_none() {
                let win_name = win.name().await;
                let formatted = format_atspi_control_id(&win.destination, win.path.as_str());
                if formatted != wid_trimmed && !win_name.eq_ignore_ascii_case(wid_trimmed) {
                    continue;
                }
            }
        }
        return Some(win);
    }
    None
}

async fn select_target_window(
    root: &AccessibleRef,
    window_id: Option<&str>,
    target_pid: Option<u32>,
    require_active: bool,
) -> zbus::Result<Option<AccessibleRef>> {
    if let Some(wid) = window_id {
        if let Some((dest, path)) = parse_atspi_control_id(wid) {
            return Ok(Some(AccessibleRef {
                bus: root.bus.clone(),
                destination: dest.to_owned(),
                path: path.try_into()?,
            }));
        }
    }
    let app_count = root.child_count().await?.min(64);
    let mut deferred_apps = Vec::new();
    for app_idx in 0..app_count {
        let Ok(app) = root.child_at(app_idx).await else {
            continue;
        };
        if let Some(expected_pid) = target_pid {
            if app.owner_pid().await != Some(expected_pid) {
                if require_active && window_id.is_none() {
                    deferred_apps.push(app);
                }
                continue;
            }
        }
        if let Some(win) = match_window_in_app(&app, window_id, target_pid, require_active).await {
            return Ok(Some(win));
        }
    }
    // Fallback for sandboxed / PID-namespaced active apps whose X11 _NET_WM_PID
    // differs from the AT-SPI2 peer PID.
    for app in deferred_apps {
        if let Some(win) = match_window_in_app(&app, None, None, true).await {
            return Ok(Some(win));
        }
    }
    Ok(None)
}

async fn walk_subtree(
    root_win: AccessibleRef,
    max_depth: u32,
    require_on_screen: bool,
) -> Vec<AtspiRawNode> {
    let mut stack: Vec<(AccessibleRef, u32)> = vec![(root_win, 0)];
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut nodes = Vec::new();
    let mut remaining = MAX_WALK_NODES;

    while let Some((node, depth)) = stack.pop() {
        if remaining == 0 {
            break;
        }
        let visit_key = (node.destination.clone(), node.path.to_string());
        if !visited.insert(visit_key) {
            continue;
        }
        remaining -= 1;

        let Ok(state_word0) = node.state_word0().await else {
            continue;
        };
        if state_word0 & ATSPI_STATE_UNHEALTHY != 0 {
            continue;
        }
        if require_on_screen
            && depth > 0
            && state_word0 & ATSPI_STATE_ON_SCREEN != ATSPI_STATE_ON_SCREEN
        {
            continue;
        }
        let role_id = node.role_id().await.unwrap_or(0);
        let role_name = node.role_name().await.unwrap_or_default();
        let attributes = node.attributes().await;
        let protected = is_atspi_node_protected(role_id, &role_name, &attributes);
        let name = if protected {
            String::new()
        } else {
            node.name().await
        };
        let value = if protected || state_word0 & ATSPI_STATE_EDITABLE == 0 {
            None
        } else {
            node.text_preview().await
        };
        let bounds = node.bounds().await;
        let actions = if protected {
            Vec::new()
        } else {
            node.action_names().await
        };

        nodes.push(AtspiRawNode {
            id: format_atspi_control_id(&node.destination, node.path.as_str()),
            role_id,
            role_name,
            name,
            value,
            bounds,
            state_word0,
            attributes,
            actions,
        });

        if depth < max_depth && !protected {
            if let Ok(count) = node.child_count().await {
                let capped = count.min(64);
                for idx in (0..capped).rev() {
                    if let Ok(child) = node.child_at(idx).await {
                        stack.push((child, depth + 1));
                    }
                }
            }
        }
    }
    nodes
}

async fn collect_controls_once(
    conn: Connection,
    window_id: Option<&str>,
    target_pid: Option<u32>,
    depth: u32,
    require_active: bool,
) -> zbus::Result<Vec<AtspiRawNode>> {
    let root = registry_root(conn)?;
    let Some(win) = select_target_window(&root, window_id, target_pid, require_active).await?
    else {
        return Ok(Vec::new());
    };
    Ok(walk_subtree(win, depth, require_active).await)
}

pub(super) async fn collect_controls(
    cache: &CachedBus,
    address_override: Option<&str>,
    window_id: Option<&str>,
    target_pid: Option<u32>,
    max_depth: Option<u32>,
    require_active: bool,
) -> Result<Vec<DesktopControlNode>, String> {
    if !endpoint_likely_available(address_override) {
        return Ok(Vec::new());
    }
    let depth = max_depth
        .unwrap_or(DEFAULT_MAX_DEPTH)
        .clamp(1, HARD_MAX_DEPTH);
    let walked = timeout(
        WALK_TIMEOUT,
        with_cached_zbus(cache, address_override, |bus| async move {
            collect_controls_once(bus, window_id, target_pid, depth, require_active).await
        }),
    )
    .await
    .map_err(|_| "AT-SPI2 tree walk timed out".to_string())?
    .map_err(|e| format!("AT-SPI2 tree walk failed: {e}"))?;

    Ok(convert_and_filter_atspi_nodes(walked))
}

async fn focused_state_once(
    conn: Connection,
    target_pid: Option<u32>,
) -> zbus::Result<ProtectedEntryState> {
    let root = registry_root(conn)?;
    let Some(win) = select_target_window(&root, None, target_pid, true).await? else {
        return Ok(ProtectedEntryState::UnknownFocus);
    };
    Ok(fast_walk_focused_protected_state(win, HARD_MAX_DEPTH, MAX_WALK_NODES).await)
}

pub(super) async fn focused_protected_entry_state(
    cache: &CachedBus,
    address_override: Option<&str>,
    target_pid: Option<u32>,
) -> ProtectedEntryState {
    if !endpoint_likely_available(address_override) {
        return ProtectedEntryState::Unavailable;
    }
    match timeout(
        PROTECTED_TIMEOUT,
        with_cached_zbus(cache, address_override, |bus| async move {
            focused_state_once(bus, target_pid).await
        }),
    )
    .await
    {
        Ok(Ok(state)) => state,
        _ => ProtectedEntryState::Unavailable,
    }
}

async fn direct_invoke_once(
    conn: Connection,
    destination: &str,
    object_path: &str,
    action_norm: &str,
    value: Option<&Value>,
) -> Result<Value, (String, bool)> {
    let node = AccessibleRef {
        bus: conn,
        destination: destination.to_owned(),
        path: object_path
            .try_into()
            .map_err(|e| (format!("invalid AT-SPI2 object path: {e}"), false))?,
    };
    let state_res = node.state_word0().await;
    let state_transport = state_res.as_ref().err().is_some_and(is_transport_error);
    let state = state_res.map_err(|e| e.to_string());
    if state.is_err() {
        return Err((
            verify_direct_invoke_target_safe(state, Ok(0), Ok(String::new()), Ok(BTreeMap::new()))
                .unwrap_err(),
            state_transport,
        ));
    }
    let role_id_res = node.role_id().await;
    let role_id_transport = role_id_res.as_ref().err().is_some_and(is_transport_error);
    let role_name_res = node.role_name().await;
    let role_name_transport = role_name_res.as_ref().err().is_some_and(is_transport_error);
    let attrs_res = node.attributes_checked().await;
    let state = verify_direct_invoke_target_safe(
        state,
        role_id_res.map_err(|e| e.to_string()),
        role_name_res.map_err(|e| e.to_string()),
        attrs_res,
    )
    .map_err(|e| (e, role_id_transport || role_name_transport))?;

    if action_norm == "set_text" || action_norm == "set_value" {
        if state & ATSPI_STATE_EDITABLE == 0 {
            return Err(("AT-SPI2 target control is not editable".into(), false));
        }
        let text = value
            .and_then(Value::as_str)
            .ok_or_else(|| ("set_text requires a string value".to_string(), false))?;
        let ok: bool = node
            .call(EDITABLE_TEXT_IFACE, "SetTextContents", &text)
            .await
            .map_err(|e| {
                (
                    format!("AT-SPI2 EditableText::SetTextContents failed: {e}"),
                    is_transport_error(&e),
                )
            })?;
        return Ok(json!({
            "invoked": ok,
            "backend": "atspi2",
            "action": action_norm,
        }));
    }

    let count = node
        .prop::<i32>(ACTION_IFACE, "NActions")
        .await
        .map_err(|e| {
            (
                format!("AT-SPI2 Action::NActions failed: {e}"),
                is_transport_error(&e),
            )
        })?;
    let mut matched_idx = None;
    for idx in 0..count.clamp(0, 16) {
        let Ok(name) = node.call::<String>(ACTION_IFACE, "GetName", &idx).await else {
            continue;
        };
        let lowered = name.trim().to_ascii_lowercase();
        let matches_primary = matches!(action_norm, "click" | "press" | "activate" | "invoke")
            && matches!(lowered.as_str(), "click" | "press" | "activate");
        if lowered == action_norm || matches_primary {
            matched_idx = Some((idx, name));
            break;
        }
    }
    let Some((idx, resolved_name)) = matched_idx else {
        return Err((
            format!("AT-SPI2 target control does not expose action '{action_norm}'"),
            false,
        ));
    };
    let ok: bool = node
        .call(ACTION_IFACE, "DoAction", &idx)
        .await
        .map_err(|e| {
            (
                format!("AT-SPI2 Action::DoAction failed: {e}"),
                is_transport_error(&e),
            )
        })?;
    Ok(json!({
        "invoked": ok,
        "backend": "atspi2",
        "action": resolved_name,
        "action_index": idx,
    }))
}

pub(super) async fn direct_invoke(
    cache: &CachedBus,
    address_override: Option<&str>,
    destination: &str,
    object_path: &str,
    action: &str,
    value: Option<Value>,
) -> Result<Value, String> {
    if !endpoint_likely_available(address_override) {
        return Err("AT-SPI2 accessibility bus is unavailable".into());
    }
    let dest_owned = destination.to_owned();
    let path_owned = object_path.to_owned();
    let action_norm = action.trim().to_ascii_lowercase();
    timeout(INVOKE_TIMEOUT, async move {
        let (bus, from_cache) = get_or_connect(cache, address_override)
            .await
            .map_err(|e| format!("AT-SPI2 bus connect failed: {e}"))?;
        match direct_invoke_once(bus, &dest_owned, &path_owned, &action_norm, value.as_ref()).await
        {
            Ok(val) => Ok(val),
            Err((_, true)) if from_cache => {
                invalidate_cached_bus(cache);
                let fresh = connect_fresh(address_override)
                    .await
                    .map_err(|e| format!("AT-SPI2 bus reconnect failed: {e}"))?;
                store_cached_bus(cache, fresh.clone());
                direct_invoke_once(
                    fresh,
                    &dest_owned,
                    &path_owned,
                    &action_norm,
                    value.as_ref(),
                )
                .await
                .map_err(|(e, _)| e)
            }
            Err((err, transport)) => {
                if transport {
                    invalidate_cached_bus(cache);
                }
                Err(err)
            }
        }
    })
    .await
    .map_err(|_| "AT-SPI2 direct_invoke timed out".to_string())?
}
