//! Bounded calls on the local accessibility bus. Never accept a D-Bus name or path from IPC.
use crate::{Failure, Result, STALE};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::timeout;
use zbus::address::Transport;
use zbus::{Address, Connection, DynamicType, OwnedObjectPath, OwnedVariant, Type};

pub const AX: &str = "org.a11y.atspi.Accessible";
pub const ACTION: &str = "org.a11y.atspi.Action";
pub const TEXT: &str = "org.a11y.atspi.Text";
pub const EDIT: &str = "org.a11y.atspi.EditableText";
pub const VALUE: &str = "org.a11y.atspi.Value";
pub const PROPS: &str = "org.freedesktop.DBus.Properties";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const BUS_ERR: Failure = Failure(
    "ax_unavailable",
    "Check your graphical session and local D-Bus session bus.",
);
const SPI_ERR: Failure = Failure(
    "ax_unavailable",
    "Enable desktop accessibility and start the AT-SPI2 registry, then recheck.",
);
const NATIVE: Failure = Failure(
    "native_failure",
    "AT-SPI call failed. Check the result before retrying.",
);
const INCOMPLETE: Failure = Failure("ax_unavailable", "incomplete protection scan");

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Node(pub String, pub String);
pub type Bounds = (i32, i32, i32, i32);
pub type Mask = (u32, u32, u32, u32);
#[derive(Clone, PartialEq, Eq)]
pub struct App {
    pub root: Node,
    pub pid: u32,
    pub id: String,
    pub name: String,
}

impl App {
    pub fn row(&self) -> Value {
        json!({"id":self.id,"name":self.name,"pid":self.pid,"isRunning":true})
    }
}

pub struct Atspi {
    bus: Connection,
    bus_id: String,
    uid: u32,
}

pub fn has(words: &[u32], bit: usize) -> bool {
    words
        .get(bit / 32)
        .is_some_and(|w| w & (1 << (bit % 32)) != 0)
}

impl Atspi {
    pub fn closed(&self) -> bool {
        self.bus.is_closed()
    }
    pub async fn connect() -> Result<Self> {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
            && std::env::var_os("XDG_RUNTIME_DIR").is_none()
        {
            return Err(Failure(
                "ax_unavailable",
                "Start the client in your signed-in graphical desktop session.",
            ));
        }
        let addr = Address::session().map_err(|_| BUS_ERR)?;
        if !matches!(addr.transport(), Transport::Unix(_)) {
            return Err(BUS_ERR);
        }
        let session = zbus::connection::Builder::address(addr)
            .build()
            .await
            .map_err(|_| BUS_ERR)?;
        let reply = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .await
            .map_err(|_| SPI_ERR)?;
        let raw: String = reply.body().deserialize().map_err(|_| SPI_ERR)?;
        let address: Address = raw.parse().map_err(|_| SPI_ERR)?;
        if !matches!(address.transport(), Transport::Unix(_)) {
            return Err(SPI_ERR);
        }
        let bus = zbus::connection::Builder::address(address)
            .build()
            .await
            .map_err(|_| SPI_ERR)?;
        let mut api = Self {
            bus,
            bus_id: String::new(),
            uid: 0,
        };
        api.bus_id = api.dbus("GetId", &()).await.map_err(|_| SPI_ERR)?;
        let own = api.bus.unique_name().ok_or(SPI_ERR)?;
        api.uid = api
            .dbus("GetConnectionUnixUser", &own.as_str())
            .await
            .map_err(|_| SPI_ERR)?;
        api.probe().await?;
        Ok(api)
    }

    pub async fn probe(&self) -> Result<()> {
        let count: i32 = self
            .prop(&Node(REGISTRY.into(), ROOT.into()), AX, "ChildCount")
            .await
            .map_err(|_| SPI_ERR)?;
        if count < 0 {
            return Err(SPI_ERR);
        }
        Ok(())
    }

    async fn dbus<T: DeserializeOwned + Type>(
        &self,
        method: &str,
        args: &(impl Serialize + DynamicType),
    ) -> Result<T> {
        self.call(&Node(DBUS.into(), DBUS_PATH.into()), DBUS, method, args)
            .await
    }

    pub async fn call<T: DeserializeOwned + Type>(
        &self,
        node: &Node,
        iface: &str,
        method: &str,
        args: &(impl Serialize + DynamicType),
    ) -> Result<T> {
        let message = timeout(
            Duration::from_secs(1),
            self.bus.call_method(
                Some(node.0.as_str()),
                node.1.as_str(),
                Some(iface),
                method,
                args,
            ),
        )
        .await
        .map_err(|_| NATIVE)?
        .map_err(|_| NATIVE)?;
        message.body().deserialize().map_err(|_| NATIVE)
    }

    pub async fn prop<T: TryFrom<OwnedVariant>>(
        &self,
        node: &Node,
        iface: &str,
        key: &str,
    ) -> Result<T> {
        let val: OwnedVariant = self.call(node, PROPS, "Get", &(iface, key)).await?;
        T::try_from(val).map_err(|_| NATIVE)
    }

    async fn app(&self, node: Node) -> Result<App> {
        let owner = node.0.as_str();
        let user: u32 = self.dbus("GetConnectionUnixUser", &owner).await?;
        if user != self.uid {
            return Err(NATIVE);
        }
        let pid: u32 = self.dbus("GetConnectionUnixProcessID", &owner).await?;
        let name: String = self.prop(&node, AX, "Name").await?;
        if pid == 0 || name.is_empty() || name.chars().count() > 256 {
            return Err(NATIVE);
        }
        let hash = Sha256::digest(format!("{}{owner}", self.bus_id));
        Ok(App {
            root: node,
            pid,
            id: format!("linux.{pid}.{hash:x}"),
            name,
        })
    }

    pub async fn applications(&self, owner: Option<&str>) -> Result<Vec<App>> {
        let root = Node(REGISTRY.into(), ROOT.into());
        let children: Vec<(String, OwnedObjectPath)> =
            self.call(&root, AX, "GetChildren", &()).await?;
        let mut apps = vec![];
        for (name, path) in children.into_iter().take(512) {
            if !name.starts_with(':') || owner.is_some_and(|v| v != name) {
                continue;
            }
            if let Ok(app) = self.app(Node(name, path.to_string())).await {
                apps.push(app);
            }
        }
        Ok(apps)
    }

    pub async fn check_parent(&self, node: &Node, parent: &Node) -> Result<()> {
        let (owner, path): (String, OwnedObjectPath) = self.prop(node, AX, "Parent").await?;
        if owner != parent.0 || path.as_str() != parent.1 {
            return Err(STALE);
        }
        Ok(())
    }

    pub async fn children(&self, node: &Node, limit: usize) -> Result<(Vec<Node>, bool)> {
        let count: i32 = self.prop(node, AX, "ChildCount").await?;
        let count = usize::try_from(count).map_err(|_| INCOMPLETE)?;
        let mut children = Vec::new();
        for i in 0..limit.min(count) {
            let (owner, path): (String, OwnedObjectPath) =
                self.call(node, AX, "GetChildAtIndex", &(i as i32)).await?;
            if owner == node.0 && path.as_str() != "/org/a11y/atspi/null" {
                let child = Node(owner, path.to_string());
                self.check_parent(&child, node).await?;
                children.push(child);
            }
        }
        let clipped = children.len() != count;
        Ok((children, clipped))
    }

    pub async fn windows(&self, app: &App) -> Result<Vec<(Node, String)>> {
        let mut windows = Vec::new();
        for node in self.children(&app.root, 128).await?.0 {
            let role: String = self.call(&node, AX, "GetRoleName", &()).await?;
            if matches!(
                role.as_str(),
                "window" | "frame" | "dialog" | "alert" | "file chooser"
            ) {
                let title: String = self.prop(&node, AX, "Name").await?;
                windows.push((node, title));
            }
        }
        Ok(windows)
    }

    // Older accessibility bridges may omit optional metadata. A timeout, malformed
    // reply or access denial must never be treated as an unprotected control.
    async fn metadata<T: DeserializeOwned + Type>(
        &self,
        node: &Node,
        method: &str,
    ) -> Result<Option<T>> {
        let response = timeout(
            Duration::from_secs(1),
            self.bus.call_method(
                Some(node.0.as_str()),
                node.1.as_str(),
                Some(AX),
                method,
                &(),
            ),
        )
        .await
        .map_err(|_| INCOMPLETE)?;
        match response {
            Ok(message) => message
                .body()
                .deserialize()
                .map(Some)
                .map_err(|_| INCOMPLETE),
            Err(zbus::Error::MethodError(name, _, _))
                if matches!(
                    name.as_str(),
                    "org.freedesktop.DBus.Error.UnknownMethod"
                        | "org.freedesktop.DBus.Error.NotSupported"
                ) =>
            {
                Ok(None)
            }
            Err(_) => Err(INCOMPLETE),
        }
    }

    pub async fn role(&self, node: &Node) -> Result<Option<String>> {
        let role: String = self.call(node, AX, "GetRoleName", &()).await?;
        match role
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-'], "_")
            .as_str()
        {
            "" | "invalid" | "unknown" => return Err(INCOMPLETE),
            "password_text" | "passwordtext" | "password" | "password_entry" | "password_box"
            | "secure_text_field" | "securetextfield" => return Ok(None),
            _ => {}
        }
        const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
        if self.metadata::<u32>(node, "GetRole").await? == Some(ATSPI_ROLE_PASSWORD_TEXT) {
            return Ok(None);
        }
        if let Some(attrs) = self
            .metadata::<HashMap<String, String>>(node, "GetAttributes")
            .await?
        {
            if attrs
                .get("text-input-type")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("password"))
            {
                return Ok(None);
            }
            for key in ["protected", "is-password", "password"] {
                if let Some(value) = attrs.get(key) {
                    let v = value.trim();
                    if !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false") {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(role))
    }

    pub async fn bounds(&self, node: &Node) -> Result<Bounds> {
        let bounds: Bounds = self
            .call(node, "org.a11y.atspi.Component", "GetExtents", &0u32)
            .await?;
        if bounds.2 <= 0 || bounds.3 <= 0 {
            return Err(INCOMPLETE);
        }
        Ok(bounds)
    }

    /// Without a complete inspection there can be no capture or synthetic input.
    pub async fn scan(
        &self,
        root: &Node,
        frame: Bounds,
        collect_editors: bool,
    ) -> Result<(Vec<Mask>, Vec<Node>)> {
        let mut seen = HashSet::new();
        let mut pending = vec![(root.clone(), 0)];
        let mut masks = vec![];
        let mut editors = HashMap::new();
        while let Some((node, depth)) = pending.pop() {
            if seen.len() >= 1500 || depth > 30 || !seen.insert(node.clone()) {
                return Err(INCOMPLETE);
            }
            if self.role(&node).await?.is_none() {
                masks.push(mask(frame, self.bounds(&node).await?)?);
                continue;
            }
            if collect_editors {
                let state: Vec<u32> = self.call(&node, AX, "GetState", &()).await?;
                if has(&state, 7) || has(&state, 12) {
                    editors.insert(node.clone(), has(&state, 12));
                }
            }
            let (children, clipped) = self
                .children(&node, 1500 - seen.len() - pending.len())
                .await?;
            if clipped {
                return Err(INCOMPLETE);
            }
            pending.extend(children.into_iter().map(|child| (child, depth + 1)));
        }
        let focused = editors.values().any(|v| *v);
        Ok((
            masks,
            editors
                .into_iter()
                .filter_map(|(n, f)| (f == focused).then_some(n))
                .collect(),
        ))
    }
}

fn mask((fx, fy, w, h): Bounds, (x, y, width, height): Bounds) -> Result<Mask> {
    let left = i64::from(x) - i64::from(fx);
    let top = i64::from(y) - i64::from(fy);
    let right = left + i64::from(width);
    let bottom = top + i64::from(height);
    if width <= 0
        || height <= 0
        || right <= 0
        || bottom <= 0
        || left >= i64::from(w)
        || top >= i64::from(h)
    {
        return Err(INCOMPLETE);
    }
    Ok((
        (left - 3).max(0) as u32,
        (top - 3).max(0) as u32,
        (right + 3).min(i64::from(w)) as u32,
        (bottom + 3).min(i64::from(h)) as u32,
    ))
}

#[test]
fn password_bounds_are_expanded_and_clipped() {
    assert_eq!(
        mask((5, 8, 100, 100), (4, 9, 50, 101)).unwrap(),
        (0, 0, 52, 100)
    );
    assert!(mask((0, 0, 10, 10), (i32::MIN, 0, 50, 10)).is_err());
}
