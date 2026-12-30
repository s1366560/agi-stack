//! Linux native system tray backed by async `zbus` implementing
//! `org.kde.StatusNotifierItem` and `com.canonical.dbusmenu` with `tiny-skia`
//! 32x32 ARGB32 state icons and automatic `StatusNotifierWatcher` re-registration.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use agistack_desktop_surface_protocol::{HudMode, LifecycleSnapshot};
use futures_util::TryStreamExt;
use tokio::sync::{oneshot, watch, Notify};
use zbus::connection::Builder;
use zbus::message::Type as MessageType;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, MatchRule, MessageStream, ObjectPath, Variant};

use crate::i18n::UiStrings;
use crate::tray::{build_tray_menu, menu_ids, render_tray_icon_rgba, TrayBackend, TrayMenuItem};

const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/Menu";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const DBUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_PROPS: &str = "org.freedesktop.DBus.Properties";

type IconPixmap = Vec<(i32, i32, Vec<u8>)>;
type MenuProps = HashMap<&'static str, Variant<'static>>;
type MenuNode = (i32, MenuProps, Vec<Variant<'static>>);

/// Maps a semantic `menu_ids::*` constant to a fixed, never-reused dbusmenu
/// integer ID so stale clicks on an older menu revision cannot invert voice
/// or plugin enable state.
pub fn fixed_dbusmenu_id(menu_id: &str) -> Option<i32> {
    match menu_id {
        menu_ids::SHOW_HIDE_PILL => Some(10),
        menu_ids::VOICE_START => Some(20),
        menu_ids::VOICE_STOP => Some(21),
        menu_ids::EMERGENCY_STOP => Some(30),
        menu_ids::TOGGLE_ENABLE => Some(40),
        menu_ids::TOGGLE_DISABLE => Some(41),
        menu_ids::OPEN_MAIN => Some(50),
        menu_ids::OPEN_WORKBENCH => Some(51),
        menu_ids::OPEN_SETTINGS => Some(52),
        menu_ids::QUIT_STANDBY => Some(60),
        menu_ids::QUIT_APP => Some(61),
        _ => None,
    }
}

/// Inverse lookup from fixed dbusmenu integer ID back to canonical `menu_ids::*`.
pub fn menu_id_from_dbusmenu_id(id: i32) -> Option<&'static str> {
    match id {
        10 => Some(menu_ids::SHOW_HIDE_PILL),
        20 => Some(menu_ids::VOICE_START),
        21 => Some(menu_ids::VOICE_STOP),
        30 => Some(menu_ids::EMERGENCY_STOP),
        40 => Some(menu_ids::TOGGLE_ENABLE),
        41 => Some(menu_ids::TOGGLE_DISABLE),
        50 => Some(menu_ids::OPEN_MAIN),
        51 => Some(menu_ids::OPEN_WORKBENCH),
        52 => Some(menu_ids::OPEN_SETTINGS),
        60 => Some(menu_ids::QUIT_STANDBY),
        61 => Some(menu_ids::QUIT_APP),
        _ => None,
    }
}

/// Converts straight RGBA8888 pixels into SNI network-byte-order ARGB32 bytes.
pub fn rgba_to_sni_argb32(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for &[r, g, b, a] in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

#[derive(Clone, PartialEq, Eq)]
struct TrayUpdate {
    title: String,
    tooltip: String,
    status: &'static str,
    menu: Vec<TrayMenuItem>,
    icon_w: i32,
    icon_h: i32,
    icon_argb: Vec<u8>,
}

impl TrayUpdate {
    fn initial() -> Self {
        let (w, h, rgba) = render_tray_icon_rgba(HudMode::Idle, true);
        Self {
            title: "Opensky".into(),
            tooltip: "Opensky".into(),
            status: "Active",
            menu: Vec::new(),
            icon_w: w as i32,
            icon_h: h as i32,
            icon_argb: rgba_to_sni_argb32(&rgba),
        }
    }
}

struct SharedTrayQueue {
    actions: Mutex<VecDeque<String>>,
    waker: Mutex<Option<Arc<Notify>>>,
}

impl SharedTrayQueue {
    fn push(&self, menu_id: &str) {
        self.actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(menu_id.to_owned());
        if let Some(w) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            w.notify_one();
        }
    }
}

struct SniItem {
    current: TrayUpdate,
    queue: Arc<SharedTrayQueue>,
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl SniItem {
    fn activate(&self, _x: i32, _y: i32) {
        self.queue.push(menu_ids::SHOW_HIDE_PILL);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        self.queue.push(menu_ids::SHOW_HIDE_PILL);
    }

    fn context_menu(&self, _x: i32, _y: i32) {
        self.queue.push(menu_ids::SHOW_HIDE_PILL);
    }

    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "agistack-opensky"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        &self.current.title
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        self.current.status
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> IconPixmap {
        vec![(
            self.current.icon_w,
            self.current.icon_h,
            self.current.icon_argb.clone(),
        )]
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_accessible_desc(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str(MENU_PATH).expect("static dbus menu path")
    }

    #[zbus(property)]
    fn tool_tip(&self) -> (&str, IconPixmap, &str, &str) {
        ("", Vec::new(), self.title(), &self.current.tooltip)
    }

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;
}

struct DbusMenu {
    items: Vec<TrayMenuItem>,
    revision: u32,
    queue: Arc<SharedTrayQueue>,
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    fn get_layout(&self, parent: i32, depth: i32, _names: Vec<String>) -> (u32, MenuNode) {
        let mut children = Vec::new();
        let mut sep_id = 1000_i32;

        for item in &self.items {
            let (id, props) = if item.is_separator {
                let id = sep_id;
                sep_id += 1;
                (id, HashMap::from([("type", Variant::from("separator"))]))
            } else if let Some(menu_id) = item.id {
                let Some(id) = fixed_dbusmenu_id(menu_id) else {
                    continue;
                };
                (
                    id,
                    HashMap::from([
                        ("label", Variant::from(item.label.clone())),
                        ("enabled", Variant::from(item.enabled)),
                    ]),
                )
            } else {
                // Header row (disabled informational item).
                (
                    1_i32,
                    HashMap::from([
                        ("label", Variant::from(item.label.clone())),
                        ("enabled", Variant::from(false)),
                    ]),
                )
            };
            let node: MenuNode = (id, props, Vec::new());
            if parent == id {
                return (self.revision, node);
            }
            if parent == 0 && depth != 0 {
                children.push(Variant::from(node));
            }
        }

        let root = HashMap::from([("children-display", Variant::from("submenu"))]);
        (self.revision, (0, root, children))
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn event(&self, id: i32, event_id: &str, _data: Variant<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            if let Some(menu_id) = menu_id_from_dbusmenu_id(id) {
                self.queue.push(menu_id);
            }
        }
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}

/// Native Linux D-Bus SNI + `dbusmenu` [`TrayBackend`].
pub struct LinuxTrayBackend {
    queue: Arc<SharedTrayQueue>,
    updates_tx: watch::Sender<TrayUpdate>,
    current: TrayUpdate,
    shutdown_tx: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl LinuxTrayBackend {
    pub fn start() -> Self {
        let queue = Arc::new(SharedTrayQueue {
            actions: Mutex::new(VecDeque::new()),
            waker: Mutex::new(None),
        });
        let initial = TrayUpdate::initial();
        let (updates_tx, updates_rx) = watch::channel(initial.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let worker = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            let q = Arc::clone(&queue);
            thread::Builder::new()
                .name("opensky-linux-tray".into())
                .spawn(move || run_sni_thread(q, updates_rx, shutdown_rx))
                .ok()
        } else {
            None
        };

        Self {
            queue,
            updates_tx,
            current: initial,
            shutdown_tx: Some(shutdown_tx),
            worker,
        }
    }
}

impl Drop for LinuxTrayBackend {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl TrayBackend for LinuxTrayBackend {
    fn set_event_waker(&mut self, waker: Arc<Notify>) {
        *self.queue.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn sync_menu(&mut self, snapshot: &LifecycleSnapshot, strings: &UiStrings) {
        let title = strings.tray_header(snapshot.mode, snapshot.enabled);
        let status = if !snapshot.enabled {
            "Passive"
        } else if matches!(snapshot.mode, HudMode::Reviewing | HudMode::Trouble) {
            "NeedsAttention"
        } else {
            "Active"
        };
        let menu = build_tray_menu(snapshot, strings);
        if self.current.title != title || self.current.status != status || self.current.menu != menu
        {
            self.current.title = title.clone();
            self.current.tooltip = title;
            self.current.status = status;
            self.current.menu = menu;
            self.updates_tx.send_replace(self.current.clone());
        }
    }

    fn set_icon_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        let argb = rgba_to_sni_argb32(rgba);
        let (w, h) = (width as i32, height as i32);
        if self.current.icon_w != w || self.current.icon_h != h || self.current.icon_argb != argb {
            self.current.icon_w = w;
            self.current.icon_h = h;
            self.current.icon_argb = argb;
            self.updates_tx.send_replace(self.current.clone());
        }
    }

    fn poll_action(&mut self) -> Option<String> {
        self.queue
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
}

fn run_sni_thread(
    queue: Arc<SharedTrayQueue>,
    updates_rx: watch::Receiver<TrayUpdate>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async move {
        let initial = updates_rx.borrow().clone();
        let builder = Builder::session()
            .serve_at(
                MENU_PATH,
                DbusMenu {
                    items: initial.menu.clone(),
                    revision: 1,
                    queue: Arc::clone(&queue),
                },
            )
            .serve_at(
                ITEM_PATH,
                SniItem {
                    current: initial,
                    queue,
                },
            )
            .method_timeout(Duration::from_secs(3));

        tokio::select! {
            _ = &mut shutdown_rx => {}
            _ = serve_sni(builder, updates_rx) => {}
        }
    });
}

async fn serve_sni(
    builder: Builder<'static>,
    mut updates: watch::Receiver<TrayUpdate>,
) -> zbus::Result<()> {
    let bus = builder.build().await?;
    let mut names = MessageStream::for_match_rule(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DBUS_NAME)
            .interface(DBUS_NAME)
            .member("NameOwnerChanged")
            .add_arg(WATCHER)
            .build()?,
        &bus,
        None,
    )
    .await?;

    let mut watcher_owner = query_watcher_owner(&bus).await;
    let mut needs_register = !watcher_owner.is_empty();

    loop {
        if needs_register && !watcher_owner.is_empty() {
            let _ = register_with_watcher(&bus, &watcher_owner).await;
            let next = updates.borrow_and_update().clone();
            let _ = apply_sni_update(&bus, next, true).await;
            needs_register = false;
        }

        tokio::select! {
            biased;
            msg = names.try_next() => {
                let Some(change) = msg? else { return Ok(()) };
                if let Ok((_, _, new_owner)) = change.body().deserialize::<(&str, &str, String)>() {
                    watcher_owner = new_owner;
                    needs_register = !watcher_owner.is_empty();
                }
            }
            changed = updates.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let next = updates.borrow_and_update().clone();
                let _ = apply_sni_update(&bus, next, false).await;
            }
        }
    }
}

async fn query_watcher_owner(bus: &Connection) -> String {
    match bus
        .call_method(
            Some(DBUS_NAME),
            "/org/freedesktop/DBus",
            Some(DBUS_NAME),
            "GetNameOwner",
            &WATCHER,
        )
        .await
    {
        Ok(reply) => reply.body().deserialize::<String>().unwrap_or_default(),
        Err(_) => String::new(),
    }
}

async fn register_with_watcher(bus: &Connection, owner: &str) -> zbus::Result<()> {
    let Some(unique) = bus.unique_name() else {
        return Ok(());
    };
    let _ = bus
        .call_method(
            Some(owner),
            WATCHER_PATH,
            Some(WATCHER),
            "RegisterStatusNotifierItem",
            &unique.as_str(),
        )
        .await?;
    let _ = bus
        .call_method(
            Some(owner),
            WATCHER_PATH,
            Some(DBUS_PROPS),
            "Get",
            &(WATCHER, "IsStatusNotifierHostRegistered"),
        )
        .await;
    Ok(())
}

async fn apply_sni_update(bus: &Connection, next: TrayUpdate, force: bool) -> zbus::Result<()> {
    let item_iface = bus
        .object_server()
        .interface::<_, SniItem>(ITEM_PATH)
        .await?;
    let emitter = item_iface.signal_emitter();
    let mut state = item_iface.get_mut().await;
    let prev = std::mem::replace(&mut state.current, next);

    if prev.menu != state.current.menu || force {
        let menu_iface = bus
            .object_server()
            .interface::<_, DbusMenu>(MENU_PATH)
            .await?;
        let mut menu_state = menu_iface.get_mut().await;
        menu_state.items.clone_from(&state.current.menu);
        menu_state.revision = menu_state.revision.wrapping_add(1);
        DbusMenu::layout_updated(menu_iface.signal_emitter(), menu_state.revision, 0).await?;
    }
    if prev.title != state.current.title || force {
        state.title_changed(emitter).await?;
        SniItem::new_title(emitter).await?;
        state.tool_tip_changed(emitter).await?;
        SniItem::new_tool_tip(emitter).await?;
    }
    if prev.icon_argb != state.current.icon_argb || force {
        state.icon_pixmap_changed(emitter).await?;
        SniItem::new_icon(emitter).await?;
    }
    if prev.status != state.current.status || force {
        state.status_changed(emitter).await?;
        SniItem::new_status(emitter, state.current.status).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbusmenu_ids_are_distinct_and_roundtrip() {
        let all = [
            menu_ids::SHOW_HIDE_PILL,
            menu_ids::VOICE_START,
            menu_ids::VOICE_STOP,
            menu_ids::EMERGENCY_STOP,
            menu_ids::TOGGLE_ENABLE,
            menu_ids::TOGGLE_DISABLE,
            menu_ids::OPEN_MAIN,
            menu_ids::OPEN_WORKBENCH,
            menu_ids::OPEN_SETTINGS,
            menu_ids::QUIT_STANDBY,
            menu_ids::QUIT_APP,
        ];
        let mut seen = std::collections::HashSet::new();
        for id in all {
            let num = fixed_dbusmenu_id(id).expect("fixed dbusmenu id");
            assert!(seen.insert(num), "duplicate dbusmenu id for {id}");
            assert_eq!(menu_id_from_dbusmenu_id(num), Some(id));
        }
        assert_ne!(
            fixed_dbusmenu_id(menu_ids::VOICE_START),
            fixed_dbusmenu_id(menu_ids::VOICE_STOP)
        );
        assert_ne!(
            fixed_dbusmenu_id(menu_ids::TOGGLE_ENABLE),
            fixed_dbusmenu_id(menu_ids::TOGGLE_DISABLE)
        );
    }

    #[test]
    fn rgba_to_sni_argb32_reorders_channels() {
        let argb = rgba_to_sni_argb32(&[0x11, 0x22, 0x33, 0xFF, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(argb, vec![0xFF, 0x11, 0x22, 0x33, 0x00, 0x00, 0x00, 0x00]);
    }
}
