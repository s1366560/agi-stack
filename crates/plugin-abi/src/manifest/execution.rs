//! Opt-in Wasm activation policies. Omitting both fields keeps existing runtimes unchanged.
use super::*;

/// Reject explicit null values instead of silently choosing the default execution policy.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum PluginExecution {
    Process,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum PluginActivation {
    OnRequest,
    OnTool,
}

/// Declarative Host-managed periodic interval tick (`[[runtime.intervals]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginIntervalSpec {
    pub id: String,
    pub topic: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub interval_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginRuntimeSpec {
    pub kind: PluginRuntimeKind,
    // A verified executable available only to this guest's bound desktop service.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::ui::deserialize_native_companion"
    )]
    #[cfg_attr(test, ts(optional))]
    pub desktop_helper: Option<PluginNativeCompanionSpec>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    #[cfg_attr(test, ts(optional))]
    pub execution: Option<PluginExecution>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    #[cfg_attr(test, ts(optional))]
    pub activation: Option<PluginActivation>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub parallel: bool,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bytecode_entry: Option<String>,
    #[serde(default)]
    pub tools: Vec<PluginToolSpec>,
    #[serde(default)]
    pub allowed_host_tools: Vec<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "Array<import('../json').Json>"))]
    pub mcp_servers: Vec<Value>,
    #[serde(default)]
    pub limits: PluginRuntimeLimits,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<PluginIntervalSpec>>", optional))]
    pub intervals: Vec<PluginIntervalSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub policy_retention: Option<PolicyRetentionSpec>,
}

impl PluginRuntimeSpec {
    pub fn is_process(&self) -> bool {
        self.execution == Some(PluginExecution::Process)
            && self.activation == Some(PluginActivation::OnRequest)
    }

    pub fn is_on_tool(&self) -> bool {
        self.execution.is_none() && self.activation == Some(PluginActivation::OnTool)
    }
}

impl PluginManifestV2 {
    /// Schema versions supporting portable package envelopes and compiled Wasm guests.
    pub fn supports_portable_runtime(&self) -> bool {
        matches!(
            self.schema_version.as_str(),
            PLUGIN_SCHEMA_VERSION_V2_1 | PLUGIN_SCHEMA_VERSION_V2_2 | PLUGIN_SCHEMA_VERSION_V3
        )
    }

    /// Returns `true` when this manifest uses Schema 2.2 `execution = "process"`
    /// features beyond v1 (GET-only stateless routes), requiring Host capability
    /// `"execution:process:v2"`.
    pub fn requires_process_v2(&self) -> bool {
        if !self.runtime.is_process() {
            return false;
        }
        let mut route_paths = BTreeSet::new();
        let non_v1_routes = self
            .routes
            .iter()
            .any(|route| route.method != "GET" || !route_paths.insert(route.path.as_str()));
        if non_v1_routes
            || !self.runtime.tools.is_empty()
            || !self.runtime.intervals.is_empty()
            || self.runtime.policy_retention.is_some()
            || self.events != PluginEventsSpec::default()
            || !self.permissions.declares.is_empty()
            || self.settings != PluginSettingsSpec::default()
            || self.ui.settings_view.is_some()
            || self.ui.commands.iter().any(|cmd| cmd.event_topic.is_some())
            || self.provides.iter().any(|p| !p.starts_with("capability:"))
        {
            return true;
        }
        let slots: BTreeSet<&str> = self.ui.slots.iter().map(|s| s.slot.as_str()).collect();
        self.permissions
            .required
            .iter()
            .any(|g| !process_v1_permission(g, &route_paths, &slots))
            || self
                .permissions
                .optional
                .iter()
                .any(|g| g != PERM_UI_NOTIFY && !process_v1_permission(g, &route_paths, &slots))
    }

    pub(super) fn validate_intervals(&self) -> Result<(), String> {
        let intervals = &self.runtime.intervals;
        if intervals.is_empty() {
            return Ok(());
        }
        if !self.supports_portable_runtime() || self.runtime.kind != PluginRuntimeKind::WasmModule {
            return Err("runtime.intervals requires a Schema 2.1+ wasm_module manifest".into());
        }
        if intervals.len() > 4 {
            return Err("runtime.intervals supports at most 4 declared intervals".into());
        }
        let mut ids = BTreeSet::new();
        for spec in intervals {
            if spec.id.is_empty()
                || spec.id.len() > 64
                || !spec
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !ids.insert(spec.id.as_str())
            {
                return Err(format!(
                    "runtime.intervals entry '{}' has invalid or duplicate id",
                    spec.id
                ));
            }
            if spec.interval_ms < 1000 {
                return Err(format!(
                    "runtime.intervals entry '{}' requires interval_ms >= 1000",
                    spec.id
                ));
            }
            if !external_topic(&spec.topic) {
                return Err(format!(
                    "runtime.intervals entry '{}' requires a non-host topic",
                    spec.id
                ));
            }
            if !self.events.handles.iter().any(|h| h.topic == spec.topic)
                || !self
                    .permissions
                    .required
                    .iter()
                    .any(|p| p == &format!("event:handle:{}", spec.topic))
            {
                return Err(format!(
                    "runtime.intervals entry '{}' topic '{}' must be declared in events.handles with event:handle grant",
                    spec.id, spec.topic
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_policy_retention(&self) -> Result<(), String> {
        let Some(spec) = &self.runtime.policy_retention else {
            return Ok(());
        };
        if !self.supports_portable_runtime()
            || self.runtime.kind != PluginRuntimeKind::WasmModule
            || !self.runtime.parallel
            || self.runtime.is_process()
        {
            return Err(
                "runtime.policy_retention requires an in-process parallel Schema 2.1+ wasm_module"
                    .into(),
            );
        }
        if !self
            .permissions
            .required
            .iter()
            .any(|p| p == "storage:journal:self")
        {
            return Err(
                "runtime.policy_retention requires 'storage:journal:self' in permissions.required"
                    .into(),
            );
        }
        let valid_ident = |s: &str| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        if !valid_ident(&spec.journal_category) {
            return Err("runtime.policy_retention.journal_category is invalid".into());
        }
        if spec.active_states.is_empty()
            || spec.active_states.len() > 16
            || spec.terminal_states.is_empty()
            || spec.terminal_states.len() > 16
        {
            return Err(
                "runtime.policy_retention requires 1..=16 active_states and 1..=16 terminal_states"
                    .into(),
            );
        }
        let mut active = BTreeSet::new();
        for s in &spec.active_states {
            if !valid_ident(s) || !active.insert(s.as_str()) {
                return Err(format!(
                    "runtime.policy_retention.active_states has invalid or duplicate entry '{s}'"
                ));
            }
        }
        let mut terminal = BTreeSet::new();
        for s in &spec.terminal_states {
            if !valid_ident(s) || !terminal.insert(s.as_str()) || active.contains(s.as_str()) {
                return Err(format!(
                    "runtime.policy_retention.terminal_states has invalid, duplicate, or overlapping entry '{s}'"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_execution(&self) -> Result<(), String> {
        let runtime = &self.runtime;
        if runtime.execution.is_none() && runtime.activation.is_none() {
            return Ok(());
        }
        // Portable package installation and recovery verify the publisher for parallel releases.
        if !matches!(
            self.schema_version.as_str(),
            PLUGIN_SCHEMA_VERSION_V2_2 | PLUGIN_SCHEMA_VERSION_V3
        ) || runtime.kind != PluginRuntimeKind::WasmModule
            || !runtime.parallel
        {
            return Err("activation policies require a Schema 2.2 parallel wasm_module".into());
        }
        if runtime.is_on_tool() {
            return self.validate_tool_activation();
        }
        if !runtime.is_process() {
            return Err("Schema 2.2 process execution requires on_request activation and a parallel wasm_module".into());
        }
        if !runtime.allowed_host_tools.is_empty()
            || !runtime.mcp_servers.is_empty()
            || !self.projections.is_empty()
            || self.assets.skills_dir.is_some()
            || self.assets.workflows_dir.is_some()
            || self.assets.rules_dir.is_some()
            || self.assets.patch_file.is_some()
            || self.ui.native_companion.is_some()
            || self
                .provides
                .iter()
                .any(|p| !p.starts_with("capability:") && !p.starts_with("tool:"))
        {
            return Err(
                "process execution does not support host tools, MCP servers, projections, asset bundles, or native companions"
                    .into(),
            );
        }

        let has_entry = !self.routes.is_empty()
            || !runtime.tools.is_empty()
            || !self.events.handles.is_empty()
            || !self.events.intercepts.is_empty()
            || !self.events.subscribes.is_empty();
        if !has_entry {
            return Err(
                "process execution requires at least one route, tool, or event contribution".into(),
            );
        }

        let mut method_paths = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for route in &self.routes {
            let valid_method = matches!(
                route.method.as_str(),
                "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
            );
            if !valid_method
                || route.auth != RouteAuthMode::Required
                || route.response_mode != RouteResponseMode::Unary
                || !method_paths.insert((route.method.as_str(), route.path.as_str()))
                || !self
                    .permissions
                    .required
                    .contains(&format!("route:register:{}", route.path))
            {
                return Err(
                    "process execution requires distinct authenticated unary CRUD routes with explicit registration grants"
                        .into(),
                );
            }
            paths.insert(route.path.as_str());
        }

        let grants = &self.permissions.required;
        let mut tool_names = BTreeSet::new();
        let mut handles: BTreeSet<String> = BTreeSet::new();
        let mut intercepts: BTreeSet<String> = BTreeSet::new();
        for tool in &runtime.tools {
            if tool.name.is_empty()
                || !tool
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                || !tool.input_schema.is_object()
                || !tool_names.insert(tool.name.as_str())
            {
                return Err("process tools require distinct names and object input schemas".into());
            }
            let topic = format!("tools.invoke.{}", tool.name);
            if !grants.iter().any(|g| g == "event:intercept:tools.catalog")
                || !grants.contains(&format!("event:handle:{topic}"))
            {
                return Err(
                    "process tools require event:intercept:tools.catalog and exact tools.invoke grants"
                        .into(),
                );
            }
            handles.insert(topic);
            intercepts.insert("tools.catalog".to_owned());
        }

        let mut publishes = BTreeSet::new();
        for spec in &self.events.publishes {
            if !external_topic(&spec.topic)
                || !grants.contains(&format!("event:publish:{}", spec.topic))
            {
                return Err(
                    "process events.publishes require valid non-host topics and explicit grants"
                        .into(),
                );
            }
            publishes.insert(spec.topic.as_str());
        }
        let mut subscribes = BTreeSet::new();
        for spec in &self.events.subscribes {
            if !external_topic(&spec.topic)
                || !grants.contains(&format!("event:subscribe:{}", spec.topic))
            {
                return Err(
                    "process events.subscribes require valid non-host topics and explicit grants"
                        .into(),
                );
            }
            subscribes.insert(spec.topic.as_str());
        }
        for spec in &self.events.handles {
            if !external_topic(&spec.topic)
                || !grants.contains(&format!("event:handle:{}", spec.topic))
            {
                return Err(
                    "process events.handles require valid non-host topics and explicit grants"
                        .into(),
                );
            }
            handles.insert(spec.topic.clone());
        }
        for spec in &self.events.intercepts {
            if !external_topic(&spec.topic)
                || !grants.contains(&format!("event:intercept:{}", spec.topic))
            {
                return Err(
                    "process events.intercepts require valid non-host topics and explicit grants"
                        .into(),
                );
            }
            intercepts.insert(spec.topic.clone());
        }

        let mut slots = BTreeSet::new();
        for slot in &self.ui.slots {
            if slot.renderer != PluginUiRenderer::ClientModule
                || slot.entry.is_none()
                || slot.action_event.is_some()
                || !grants.iter().any(|grant| grant == "ui:client_module")
                || !grants.contains(&format!("ui:slot:{}", slot.slot))
            {
                return Err("process slots require a client module and exact UI grants".into());
            }
            slots.insert(slot.slot.as_str());
        }
        if let Some(settings_view) = &self.ui.settings_view {
            if !grants.iter().any(|grant| grant == "ui:view")
                || (settings_view.renderer == PluginUiRenderer::ClientModule
                    && (settings_view.entry.is_none()
                        || !grants.iter().any(|grant| grant == "ui:client_module")))
            {
                return Err("process settings_view requires exact UI grants".into());
            }
        }
        let ctx = ProcessGrantContext {
            resource_grants: self.delivery.as_ref().map(|_| grants.as_slice()),
            paths: &paths,
            slots: &slots,
            publishes: &publishes,
            subscribes: &subscribes,
            handles: &handles,
            intercepts: &intercepts,
            has_ptc_eval: grants.iter().any(|g| g == "event:request:host.ptc.eval"),
        };
        if self
            .permissions
            .required
            .iter()
            .any(|grant| !process_permission(grant, &ctx))
            || self
                .permissions
                .optional
                .iter()
                .any(|grant| grant != PERM_UI_NOTIFY && !process_permission(grant, &ctx))
        {
            return Err("unsupported process permission".into());
        }
        Ok(())
    }

    fn validate_tool_activation(&self) -> Result<(), String> {
        let tools = &self.runtime.tools;
        if tools.is_empty()
            || !self.runtime.intervals.is_empty()
            || !self.runtime.allowed_host_tools.is_empty()
            || !self.runtime.mcp_servers.is_empty()
            || !self.routes.is_empty()
            || !self.projections.is_empty()
            || self.assets != PluginAssetsSpec::default()
            || self.settings != PluginSettingsSpec::default()
            || self.ui != PluginUiSpec::default()
            || !self.events.publishes.is_empty()
            || !self.events.subscribes.is_empty()
            || !matches!(self.events.intercepts.as_slice(), [i] if i.topic == "tools.catalog" && !i.short_circuit)
        {
            return Err("on_tool requires static tools with a single tools.catalog interceptor and no other contributions".into());
        }

        let mut providers = BTreeSet::new();
        let mut topics = BTreeSet::new();
        let mut grants = BTreeSet::from(["event:intercept:tools.catalog".to_owned()]);
        for tool in tools {
            if tool.name.is_empty()
                || !tool
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                || !tool.input_schema.is_object()
                || !providers.insert(format!("tool:{}", tool.name))
            {
                return Err("on_tool requires distinct tool names and object input schemas".into());
            }
            let topic = format!("tools.invoke.{}", tool.name);
            grants.insert(format!("event:handle:{topic}"));
            topics.insert(topic);
        }
        if self.provides.len() != tools.len()
            || self.provides.iter().any(|p| !providers.remove(p))
            || self.events.handles.len() != tools.len()
            || self.events.handles.iter().any(|h| !topics.remove(&h.topic))
        {
            return Err(
                "on_tool requires a matching tool provider and tools.invoke handler for every tool"
                    .into(),
            );
        }
        let required: BTreeSet<_> = self.permissions.required.iter().collect();
        if !grants.iter().all(|g| required.contains(g))
            || !self.permissions.declares.is_empty()
            || self
                .permissions
                .required
                .iter()
                .chain(&self.permissions.optional)
                .any(|grant| !grants.contains(grant) && !tool_permission(grant))
        {
            return Err("on_tool requires exact catalog and invocation grants and only supports scoped requests and management delegation".into());
        }
        Ok(())
    }
}

fn tool_permission(grant: &str) -> bool {
    use crate::management::{
        TOPIC_HOST_PLUGINS_MANAGE, TOPIC_HOST_PLUGINS_MARKET, TOPIC_HOST_PLUGINS_RUNTIME_INSPECT,
    };
    grant == "session:delegate:management"
        || grant.strip_prefix("event:request:").is_some_and(|topic| {
            external_topic(topic)
                || matches!(
                    topic,
                    TOPIC_HOST_PLUGINS_MANAGE
                        | TOPIC_HOST_PLUGINS_MARKET
                        | TOPIC_HOST_PLUGINS_RUNTIME_INSPECT
                        | "host.plugins.session_plugin"
                        | "host.plugins.recommend"
                )
        })
}

fn external_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic != "host"
        && !topic.starts_with("host.")
        && topic
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn allowed_process_host_port(topic: &str) -> bool {
    matches!(
        topic,
        "host.ptc.eval"
            | "host.memory"
            | "host.graph"
            | "host.task"
            | "host.workspace_fs"
            | "host.plugin_assets"
    )
}

fn process_v1_permission(grant: &str, paths: &BTreeSet<&str>, slots: &BTreeSet<&str>) -> bool {
    if grant.contains('*') {
        return false;
    }
    if let Some(path) = grant.strip_prefix("route:register:") {
        return paths.contains(path);
    }
    if let Some(slot) = grant.strip_prefix("ui:slot:") {
        return slots.contains(slot);
    }
    if let Some(topic) = grant.strip_prefix("event:request:") {
        return external_topic(topic);
    }
    matches!(grant, "ui:view" | "ui:client_module")
}

struct ProcessGrantContext<'a> {
    resource_grants: Option<&'a [String]>,
    paths: &'a BTreeSet<&'a str>,
    slots: &'a BTreeSet<&'a str>,
    publishes: &'a BTreeSet<&'a str>,
    subscribes: &'a BTreeSet<&'a str>,
    handles: &'a BTreeSet<String>,
    intercepts: &'a BTreeSet<String>,
    has_ptc_eval: bool,
}

fn process_permission(grant: &str, ctx: &ProcessGrantContext<'_>) -> bool {
    if ctx
        .resource_grants
        .is_some_and(|grants| resource_ports::permits(grant, grants))
    {
        return true;
    }
    if grant == "event:request:ptc.callback.*" {
        return ctx.has_ptc_eval;
    }
    if grant.contains('*') {
        return false;
    }
    if let Some(path) = grant.strip_prefix("route:register:") {
        return ctx.paths.contains(path);
    }
    if let Some(slot) = grant.strip_prefix("ui:slot:") {
        return ctx.slots.contains(slot);
    }
    if let Some(topic) = grant.strip_prefix("event:publish:") {
        return ctx.publishes.contains(topic);
    }
    if let Some(topic) = grant.strip_prefix("event:subscribe:") {
        return ctx.subscribes.contains(topic);
    }
    if let Some(topic) = grant.strip_prefix("event:handle:") {
        return ctx.handles.contains(topic);
    }
    if let Some(topic) = grant.strip_prefix("event:intercept:") {
        return ctx.intercepts.contains(topic);
    }
    if let Some(topic) = grant.strip_prefix("event:request:") {
        return external_topic(topic) || allowed_process_host_port(topic);
    }
    matches!(
        grant,
        "ui:view"
            | "ui:client_module"
            | "storage:kv:self"
            | "storage:journal:self"
            | SHARED_CATALOG_CAPABILITY
            | crate::TIMER_CAPABILITY
    )
}
