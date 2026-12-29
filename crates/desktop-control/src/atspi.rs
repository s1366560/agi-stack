//! Shared Linux AT-SPI2 (`zbus`) accessibility client and cross-platform
//! password-role / protected-entry classification helpers.
//!
//! Shared by both the X11 native driver (Task 12) and Linux Wayland drivers
//! (Task 13). Pure tree-conversion, password-role filtering, and protected-entry
//! classification compile and test on every platform.

use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", test))]
use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex as StdMutex};

#[cfg(any(target_os = "linux", test))]
use async_trait::async_trait;
use serde_json::Value;

use crate::driver::{filter_password_controls, ControlBounds, DesktopControlNode};
#[cfg(any(target_os = "linux", test))]
use crate::protected_entry::protected_entry_error;
use crate::protected_entry::ProtectedEntryState;

#[cfg(target_os = "linux")]
#[path = "atspi_dbus.rs"]
mod linux_impl;

// Canonical AtspiRole numeric values from `atspi-constants.h`.
pub const ATSPI_ROLE_HTML_CONTAINER: u32 = 25;
pub const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
pub const ATSPI_ROLE_PUSH_BUTTON: u32 = 43;
pub const ATSPI_ROLE_TEXT: u32 = 61;
pub const ATSPI_ROLE_APPLICATION: u32 = 75;
pub const ATSPI_ROLE_EMBEDDED: u32 = 78;
pub const ATSPI_ROLE_ENTRY: u32 = 79;
pub const ATSPI_ROLE_DOCUMENT_FRAME: u32 = 82;
pub const ATSPI_ROLE_DOCUMENT_WEB: u32 = 95;

// First word (`word0`) of AtspiStateType bitmask from `atspi-constants.h`.
pub const ATSPI_STATE_INVALID: u32 = 1;
pub const ATSPI_STATE_ACTIVE: u32 = 1 << 1;
pub const ATSPI_STATE_DEFUNCT: u32 = 1 << 6;
pub const ATSPI_STATE_EDITABLE: u32 = 1 << 7;
pub const ATSPI_STATE_ENABLED: u32 = 1 << 8;
pub const ATSPI_STATE_FOCUSED: u32 = 1 << 12;
pub const ATSPI_STATE_SHOWING: u32 = 1 << 25;
pub const ATSPI_STATE_STALE: u32 = 1 << 27;
pub const ATSPI_STATE_VISIBLE: u32 = 1 << 30;
pub const ATSPI_STATE_ON_SCREEN: u32 = ATSPI_STATE_VISIBLE | ATSPI_STATE_SHOWING;
pub const ATSPI_STATE_UNHEALTHY: u32 =
    ATSPI_STATE_INVALID | ATSPI_STATE_DEFUNCT | ATSPI_STATE_STALE;

const ATSPI_ID_PREFIX: &str = "atspi:";

/// Raw AT-SPI2 node snapshot collected prior to password stripping and wire
/// normalization.
#[derive(Debug, Clone, PartialEq)]
pub struct AtspiRawNode {
    pub id: String,
    pub role_id: u32,
    pub role_name: String,
    pub name: String,
    pub value: Option<String>,
    pub bounds: ControlBounds,
    pub state_word0: u32,
    pub attributes: BTreeMap<String, String>,
    pub actions: Vec<String>,
}

/// Formats a stable AT-SPI2 control identifier (`atspi:<bus_name>|<object_path>`).
pub fn format_atspi_control_id(destination: &str, object_path: &str) -> String {
    format!("{ATSPI_ID_PREFIX}{destination}|{object_path}")
}

/// Parses an AT-SPI2 control identifier back into `(bus_name, object_path)`.
pub fn parse_atspi_control_id(control_id: &str) -> Option<(&str, &str)> {
    let rest = control_id.strip_prefix(ATSPI_ID_PREFIX)?;
    let (destination, path) = rest.split_once('|')?;
    if destination.trim().is_empty() || !path.starts_with('/') {
        return None;
    }
    Some((destination, path))
}

/// Returns `true` when an AT-SPI2 role ID, role name, or object attribute map
/// identifies a password / protected entry control.
pub fn is_atspi_node_protected(
    role_id: u32,
    role_name: &str,
    attributes: &BTreeMap<String, String>,
) -> bool {
    if role_id == ATSPI_ROLE_PASSWORD_TEXT {
        return true;
    }
    let normalized_role = role_name
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_");
    if matches!(
        normalized_role.as_str(),
        "password_text"
            | "passwordtext"
            | "password"
            | "password_entry"
            | "password_box"
            | "secure_text_field"
            | "securetextfield"
    ) {
        return true;
    }
    if attributes
        .get("text-input-type")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("password"))
    {
        return true;
    }
    for attr in ["protected", "is-password", "password"] {
        if let Some(val) = attributes.get(attr) {
            let trimmed = val.trim();
            if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
                return true;
            }
            if trimmed != "0" && !trimmed.eq_ignore_ascii_case("false") && !trimmed.is_empty() {
                return true;
            }
        }
    }
    false
}

/// Classifies the current [`ProtectedEntryState`] from a snapshot of AT-SPI2
/// nodes belonging to the active window.
pub fn classify_atspi_protected_entry(
    nodes: &[AtspiRawNode],
    bus_available: bool,
) -> ProtectedEntryState {
    if !bus_available {
        return ProtectedEntryState::Unavailable;
    }
    let mut saw_healthy_focus = false;
    for node in nodes {
        if node.state_word0 & ATSPI_STATE_UNHEALTHY != 0 {
            continue;
        }
        if node.state_word0 & ATSPI_STATE_FOCUSED != 0 {
            if is_atspi_node_protected(node.role_id, &node.role_name, &node.attributes) {
                return ProtectedEntryState::Protected;
            }
            saw_healthy_focus = true;
        }
    }
    if saw_healthy_focus {
        ProtectedEntryState::Clear
    } else {
        ProtectedEntryState::UnknownFocus
    }
}

/// Converts a raw AT-SPI2 node into a [`DesktopControlNode`], redacting any
/// password value unconditionally.
pub fn convert_atspi_node(raw: AtspiRawNode) -> DesktopControlNode {
    let is_password = is_atspi_node_protected(raw.role_id, &raw.role_name, &raw.attributes);
    let enabled = raw.state_word0 & ATSPI_STATE_ENABLED != 0;
    let focused = raw.state_word0 & ATSPI_STATE_FOCUSED != 0;
    DesktopControlNode {
        id: raw.id,
        role: raw.role_name,
        name: if is_password { String::new() } else { raw.name },
        value: if is_password { None } else { raw.value },
        bounds: raw.bounds,
        enabled,
        focused,
        is_password,
        actions: if is_password { Vec::new() } else { raw.actions },
    }
}

/// Converts raw AT-SPI2 nodes and strictly strips every password / protected
/// control via [`filter_password_controls`].
pub fn convert_and_filter_atspi_nodes(raw_nodes: Vec<AtspiRawNode>) -> Vec<DesktopControlNode> {
    let converted: Vec<DesktopControlNode> =
        raw_nodes.into_iter().map(convert_atspi_node).collect();
    filter_password_controls(converted)
}

/// Returns `true` for allowlisted AT-SPI2 direct invocation actions.
pub fn is_safe_direct_invoke_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "click"
            | "press"
            | "activate"
            | "invoke"
            | "toggle"
            | "select"
            | "focus"
            | "set_text"
            | "set_value"
    )
}

/// Minimal async node interface used by [`fast_walk_focused_protected_state`]
/// so unfocused nodes incur only a single `GetState` query (never `Name`,
/// `GetText`, `GetExtents`, or `NActions`).
#[cfg(any(target_os = "linux", test))]
#[async_trait]
pub(crate) trait AtspiFocusedProbeNode: Sized + Send + Sync {
    fn visit_key(&self) -> (String, String);
    async fn state_word0(&self) -> Result<u32, String>;
    async fn role_id(&self) -> Result<u32, String>;
    async fn role_name(&self) -> Result<String, String>;
    async fn attributes(&self) -> Result<BTreeMap<String, String>, String>;
    async fn child_count(&self) -> Result<i32, String>;
    async fn child_at(&self, index: i32) -> Result<Self, String>;
}

/// Fast focused-node walk for `focused_protected_entry_state()`: queries ONLY
/// `GetState` while descending, inspects role/attributes strictly on focused
/// nodes, and returns immediately once the focused control is classified.
#[cfg(any(target_os = "linux", test))]
pub(crate) async fn fast_walk_focused_protected_state<N: AtspiFocusedProbeNode>(
    root_win: N,
    max_depth: u32,
    max_nodes: usize,
) -> ProtectedEntryState {
    let mut stack: Vec<(N, u32)> = vec![(root_win, 0)];
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut remaining = max_nodes;
    let mut saw_clear_focus = false;

    while let Some((node, depth)) = stack.pop() {
        if remaining == 0 {
            break;
        }
        if !visited.insert(node.visit_key()) {
            continue;
        }
        remaining -= 1;

        let Ok(state_word0) = node.state_word0().await else {
            continue;
        };
        if state_word0 & ATSPI_STATE_UNHEALTHY != 0 {
            continue;
        }
        if depth > 0 && state_word0 & ATSPI_STATE_ON_SCREEN != ATSPI_STATE_ON_SCREEN {
            continue;
        }

        if state_word0 & ATSPI_STATE_FOCUSED != 0 {
            let role_id_res = node.role_id().await;
            let role_name_res = node.role_name().await;
            let attrs = node.attributes().await.unwrap_or_default();
            let role_id = role_id_res.as_ref().copied().unwrap_or(0);
            let role_name = role_name_res.as_deref().unwrap_or("");
            if is_atspi_node_protected(role_id, role_name, &attrs) {
                return ProtectedEntryState::Protected;
            }
            let metadata_ok = role_id_res.is_ok() || role_name_res.is_ok();
            let child_count = if depth < max_depth {
                node.child_count().await.unwrap_or(0).clamp(0, 64)
            } else {
                0
            };
            if child_count == 0 {
                if metadata_ok {
                    return ProtectedEntryState::Clear;
                }
                continue;
            }
            if metadata_ok {
                saw_clear_focus = true;
            }
            // Focused container (e.g. DOCUMENT_WEB): inspect its descendants
            // immediately before returning Clear so a focused nested password
            // input is never missed.
            for idx in (0..child_count).rev() {
                if let Ok(child) = node.child_at(idx).await {
                    stack.push((child, depth + 1));
                }
            }
            continue;
        }

        if depth < max_depth {
            if let Ok(count) = node.child_count().await {
                let capped = count.clamp(0, 64);
                for idx in (0..capped).rev() {
                    if let Ok(child) = node.child_at(idx).await {
                        stack.push((child, depth + 1));
                    }
                }
            }
        }
    }

    if saw_clear_focus {
        ProtectedEntryState::Clear
    } else {
        ProtectedEntryState::UnknownFocus
    }
}

/// Fail-closed pre-invocation verification for AT-SPI2 `direct_invoke`:
/// any state, role_id, role_name, or attributes transport error refuses the
/// invocation instead of silently falling back to non-password defaults.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn verify_direct_invoke_target_safe(
    state_word0: Result<u32, String>,
    role_id: Result<u32, String>,
    role_name: Result<String, String>,
    attributes: Result<BTreeMap<String, String>, String>,
) -> Result<u32, String> {
    let state = state_word0.map_err(|e| format!("AT-SPI2 GetState failed (fail-closed): {e}"))?;
    if state & ATSPI_STATE_UNHEALTHY != 0 {
        return Err("AT-SPI2 target control is stale or defunct".into());
    }
    let role_id = role_id.map_err(|e| format!("AT-SPI2 GetRole failed (fail-closed): {e}"))?;
    let role_name =
        role_name.map_err(|e| format!("AT-SPI2 GetRoleName failed (fail-closed): {e}"))?;
    let attrs =
        attributes.map_err(|e| format!("AT-SPI2 GetAttributes failed (fail-closed): {e}"))?;
    if is_atspi_node_protected(role_id, &role_name, &attrs) {
        return Err(protected_entry_error("direct_invoke"));
    }
    Ok(state)
}

/// Async Linux AT-SPI2 (`zbus`) accessibility client.
///
/// Safe to instantiate in headless CI environments without a D-Bus session bus:
/// probes return `false` / `Unavailable` cleanly without blocking or panicking.
/// Reuses a cached AT-SPI2 `zbus::Connection` across probes on Linux.
#[derive(Debug, Clone, Default)]
pub struct AtspiClient {
    #[cfg(target_os = "linux")]
    address_override: Option<String>,
    #[cfg(target_os = "linux")]
    cached_bus: Arc<StdMutex<Option<zbus::Connection>>>,
}

impl AtspiClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_address(address: impl Into<String>) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                address_override: Some(address.into()),
                cached_bus: Arc::new(StdMutex::new(None)),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = address;
            Self {}
        }
    }

    /// Fast non-blocking check indicating whether a local AT-SPI2 or D-Bus
    /// session socket endpoint exists on this host.
    pub fn endpoint_likely_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_impl::endpoint_likely_available(self.address_override.as_deref())
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Actively probes the AT-SPI2 accessibility bus with a bounded timeout.
    pub async fn probe_available(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_impl::probe_available(&self.cached_bus, self.address_override.as_deref()).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Walks the active window's bounded AT-SPI2 tree and returns strictly
    /// password-filtered [`DesktopControlNode`] entries.
    pub async fn active_controls(
        &self,
        window_id: Option<&str>,
        target_pid: Option<u32>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        #[cfg(target_os = "linux")]
        {
            linux_impl::collect_controls(
                &self.cached_bus,
                self.address_override.as_deref(),
                window_id,
                target_pid,
                max_depth,
                true,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (window_id, target_pid, max_depth);
            Ok(Vec::new())
        }
    }

    /// Walks a background (non-active) window's bounded AT-SPI2 tree and
    /// returns strictly password-filtered [`DesktopControlNode`] entries.
    pub async fn background_controls(
        &self,
        window_id: &str,
        target_pid: Option<u32>,
        max_depth: Option<u32>,
    ) -> Result<Vec<DesktopControlNode>, String> {
        #[cfg(target_os = "linux")]
        {
            linux_impl::collect_controls(
                &self.cached_bus,
                self.address_override.as_deref(),
                Some(window_id),
                target_pid,
                max_depth,
                false,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (window_id, target_pid, max_depth);
            Ok(Vec::new())
        }
    }

    /// Probes whether the currently focused AT-SPI2 control is a password /
    /// protected entry field.
    pub async fn focused_protected_entry_state(&self) -> ProtectedEntryState {
        self.focused_protected_entry_state_for_pid(None).await
    }

    /// Probes whether the currently focused AT-SPI2 control is a password /
    /// protected entry field, prioritizing the foreground application matching
    /// `target_pid` when known.
    pub async fn focused_protected_entry_state_for_pid(
        &self,
        target_pid: Option<u32>,
    ) -> ProtectedEntryState {
        #[cfg(target_os = "linux")]
        {
            linux_impl::focused_protected_entry_state(
                &self.cached_bus,
                self.address_override.as_deref(),
                target_pid,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = target_pid;
            ProtectedEntryState::Unavailable
        }
    }

    /// Invokes a safe non-password AT-SPI2 `Action::DoAction` or
    /// `EditableText::SetTextContents` directly on `control_id`.
    pub async fn direct_invoke(
        &self,
        control_id: &str,
        action: &str,
        value: Option<Value>,
    ) -> Result<Value, String> {
        if !is_safe_direct_invoke_action(action) {
            return Err(format!(
                "unsupported AT-SPI2 direct_invoke action '{action}'"
            ));
        }
        let Some((destination, object_path)) = parse_atspi_control_id(control_id) else {
            return Err(format!(
                "invalid AT-SPI2 control_id '{control_id}'; expected 'atspi:<bus>|<path>'"
            ));
        };
        #[cfg(target_os = "linux")]
        {
            linux_impl::direct_invoke(
                &self.cached_bus,
                self.address_override.as_deref(),
                destination,
                object_path,
                action,
                value,
            )
            .await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (destination, object_path, value);
            Err("AT-SPI2 direct invoke is only supported on Linux".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::protected_entry::PROTECTED_ENTRY_MANUAL_HANDOFF;

    #[derive(Clone)]
    struct MockProbeNode {
        path: String,
        state: u32,
        role_id: u32,
        role_name: String,
        attrs: BTreeMap<String, String>,
        children: Vec<MockProbeNode>,
        state_calls: Arc<AtomicUsize>,
        role_calls: Arc<AtomicUsize>,
    }

    impl MockProbeNode {
        fn new(
            path: &str,
            state: u32,
            role_id: u32,
            role_name: &str,
            state_calls: &Arc<AtomicUsize>,
            role_calls: &Arc<AtomicUsize>,
        ) -> Self {
            Self {
                path: path.into(),
                state,
                role_id,
                role_name: role_name.into(),
                attrs: BTreeMap::new(),
                children: Vec::new(),
                state_calls: Arc::clone(state_calls),
                role_calls: Arc::clone(role_calls),
            }
        }
    }

    #[async_trait]
    impl AtspiFocusedProbeNode for MockProbeNode {
        fn visit_key(&self) -> (String, String) {
            (":1.99".into(), self.path.clone())
        }

        async fn state_word0(&self) -> Result<u32, String> {
            self.state_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.state)
        }

        async fn role_id(&self) -> Result<u32, String> {
            self.role_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.role_id)
        }

        async fn role_name(&self) -> Result<String, String> {
            self.role_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.role_name.clone())
        }

        async fn attributes(&self) -> Result<BTreeMap<String, String>, String> {
            Ok(self.attrs.clone())
        }

        async fn child_count(&self) -> Result<i32, String> {
            Ok(self.children.len() as i32)
        }

        async fn child_at(&self, index: i32) -> Result<Self, String> {
            self.children
                .get(index as usize)
                .cloned()
                .ok_or_else(|| "oob".into())
        }
    }

    #[tokio::test]
    async fn fast_focused_walk_skips_role_queries_on_unfocused_nodes_and_catches_nested_password() {
        let on_screen = ATSPI_STATE_ENABLED | ATSPI_STATE_ON_SCREEN;
        let state_calls = Arc::new(AtomicUsize::new(0));
        let role_calls = Arc::new(AtomicUsize::new(0));

        // Focused web document hosting an unfocused toolbar + a focused password input.
        let mut root = MockProbeNode::new(
            "/win",
            on_screen | ATSPI_STATE_ACTIVE,
            ATSPI_ROLE_APPLICATION,
            "frame",
            &state_calls,
            &role_calls,
        );
        let unfocused_toolbar = MockProbeNode::new(
            "/toolbar",
            on_screen,
            ATSPI_ROLE_PUSH_BUTTON,
            "panel",
            &state_calls,
            &role_calls,
        );
        let mut web_doc = MockProbeNode::new(
            "/doc",
            on_screen | ATSPI_STATE_FOCUSED,
            ATSPI_ROLE_DOCUMENT_WEB,
            "document web",
            &state_calls,
            &role_calls,
        );
        let pw_leaf = MockProbeNode::new(
            "/doc/pw",
            on_screen | ATSPI_STATE_FOCUSED | ATSPI_STATE_EDITABLE,
            ATSPI_ROLE_PASSWORD_TEXT,
            "password text",
            &state_calls,
            &role_calls,
        );
        let later_sibling = MockProbeNode::new(
            "/doc/after",
            on_screen,
            ATSPI_ROLE_TEXT,
            "text",
            &state_calls,
            &role_calls,
        );
        web_doc.children = vec![pw_leaf, later_sibling];
        root.children = vec![unfocused_toolbar, web_doc];

        let state = fast_walk_focused_protected_state(root, 12, 256).await;
        assert_eq!(state, ProtectedEntryState::Protected);
        // Only the 2 focused nodes (/doc and /doc/pw) should have queried role_id+role_name (4 calls);
        // unfocused /win and /toolbar must incur zero role queries, and /doc/after must never be visited.
        assert_eq!(role_calls.load(Ordering::SeqCst), 4);
        assert_eq!(state_calls.load(Ordering::SeqCst), 4);

        // Leaf clear focus returns immediately without visiting later siblings.
        let sc2 = Arc::new(AtomicUsize::new(0));
        let rc2 = Arc::new(AtomicUsize::new(0));
        let mut root2 = MockProbeNode::new(
            "/win2",
            on_screen | ATSPI_STATE_ACTIVE,
            ATSPI_ROLE_APPLICATION,
            "frame",
            &sc2,
            &rc2,
        );
        let focused_entry = MockProbeNode::new(
            "/entry",
            on_screen | ATSPI_STATE_FOCUSED | ATSPI_STATE_EDITABLE,
            ATSPI_ROLE_ENTRY,
            "entry",
            &sc2,
            &rc2,
        );
        let skipped_sibling = MockProbeNode::new(
            "/skipped",
            on_screen,
            ATSPI_ROLE_PUSH_BUTTON,
            "push button",
            &sc2,
            &rc2,
        );
        root2.children = vec![focused_entry, skipped_sibling];
        let clear = fast_walk_focused_protected_state(root2, 12, 256).await;
        assert_eq!(clear, ProtectedEntryState::Clear);
        assert_eq!(sc2.load(Ordering::SeqCst), 2);
        assert_eq!(rc2.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn direct_invoke_verifier_fails_closed_on_role_state_and_attribute_errors() {
        let healthy = ATSPI_STATE_ENABLED | ATSPI_STATE_ON_SCREEN | ATSPI_STATE_EDITABLE;
        assert!(verify_direct_invoke_target_safe(
            Err("dbus timeout".into()),
            Ok(ATSPI_ROLE_ENTRY),
            Ok("entry".into()),
            Ok(BTreeMap::new()),
        )
        .is_err());
        assert!(verify_direct_invoke_target_safe(
            Ok(healthy),
            Err("GetRole failed".into()),
            Ok("entry".into()),
            Ok(BTreeMap::new()),
        )
        .is_err());
        assert!(verify_direct_invoke_target_safe(
            Ok(healthy),
            Ok(ATSPI_ROLE_ENTRY),
            Err("GetRoleName failed".into()),
            Ok(BTreeMap::new()),
        )
        .is_err());
        assert!(verify_direct_invoke_target_safe(
            Ok(healthy),
            Ok(ATSPI_ROLE_ENTRY),
            Ok("entry".into()),
            Err("transport disconnect".into()),
        )
        .is_err());
        let pw_err = verify_direct_invoke_target_safe(
            Ok(healthy),
            Ok(ATSPI_ROLE_PASSWORD_TEXT),
            Ok("password text".into()),
            Ok(BTreeMap::new()),
        )
        .expect_err("password node must be blocked");
        assert!(pw_err.contains(PROTECTED_ENTRY_MANUAL_HANDOFF));
        assert_eq!(
            verify_direct_invoke_target_safe(
                Ok(healthy),
                Ok(ATSPI_ROLE_ENTRY),
                Ok("entry".into()),
                Ok(BTreeMap::new()),
            )
            .expect("healthy non-password entry passes"),
            healthy
        );
    }
}
