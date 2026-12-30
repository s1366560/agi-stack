//! Zero-privilege `agistack.skills-rules` plugin:
//! - Discovers layered workspace/runtime/provider/plugin/user skills & project rules.
//! - Injects workspace project rules via `prompt.assemble` (never mutating `messages[0]` with skills).
//! - Publishes durable KV-cache-safe `skill-catalog` and resolves `/name` via `agent.pre_step`.
//! - Exposes the single `skill` tool, tenant-persisted toggles, and CRUD/detail routes.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use agistack_agent_runtime_contracts::TOPIC_PROMPT_ASSEMBLE;
use agistack_dev_workspace_contracts::WorkspaceAccess;
use agistack_plugin_sdk::native::{
    route_handler, PluginFactory, PluginHttpResponse, PluginManifestV2, PrincipalContext,
    RuntimeError, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use agistack_skills_rules_contracts::{
    SkillDetailDto, ToggleSkillRequest, TOPIC_SKILLS_CHANGED, TOPIC_WORKSPACE_FILE_MUTATED,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

#[path = "legacy.rs"]
mod legacy;
#[cfg(test)]
#[path = "legacy_tests.rs"]
mod legacy_tests;
#[path = "mounts.rs"]
pub(crate) mod mounts;
#[path = "provider.rs"]
pub(crate) mod provider;
#[path = "roots.rs"]
mod roots;

use crate::dynamic_providers::DynamicSkillHub;
use crate::overrides::{OverrideError, SkillOverrides};
use crate::skills::SkillOrigin;
use crate::watcher::SkillWatchManager;
use crate::{ProjectRulesCatalog, SkillCatalog};
use mounts::Mounts;
use roots::resolve_skill_roots;

pub const SKILLS_PLUGIN_ID: &str = "agistack.skills-rules";

#[derive(Debug, Default, Deserialize)]
struct ReloadWorkspaceRequest {
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    roots: Vec<String>,
}

pub struct SkillsRulesPlugin {
    pub(crate) mounts: Mounts,
    pub(crate) hub: DynamicSkillHub,
    pub(crate) watcher: SkillWatchManager,
    access: Arc<dyn WorkspaceAccess>,
    pub(crate) skills: SkillCatalog,
    pub(crate) rules: ProjectRulesCatalog,
}

impl SkillsRulesPlugin {
    pub fn new(workspace_root: PathBuf, access: Arc<dyn WorkspaceAccess>) -> Self {
        let skills = SkillCatalog::for_profile(&workspace_root, false);
        let rules = ProjectRulesCatalog::discover(&workspace_root);
        let watcher = SkillWatchManager::default();
        watcher.watch_project(&workspace_root);
        Self {
            mounts: Mounts::default(),
            hub: DynamicSkillHub::default(),
            watcher,
            skills,
            rules,
            access,
        }
    }

    pub fn build_manifest() -> PluginManifestV2 {
        let mut manifest = crate::manifest();
        manifest.runtime.parallel = false;
        manifest.runtime.intervals.clear();
        for perm in [
            "event:request:workspace.snapshot",
            "event:subscribe:host.plugin.activated",
            "event:subscribe:host.plugin.deactivated",
        ] {
            if !manifest.permissions.required.iter().any(|p| p == perm) {
                manifest.permissions.required.push(perm.into());
            }
        }
        for topic in ["host.plugin.activated", "host.plugin.deactivated"] {
            if !manifest.events.subscribes.iter().any(|s| s.topic == topic) {
                if let Ok(spec) = serde_json::from_value(json!({
                    "topic": topic,
                    "description": "Reconcile the workspace provider lifecycle",
                })) {
                    manifest.events.subscribes.push(spec);
                }
            }
        }
        manifest
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for SkillsRulesPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        Self::build_manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let is_cloud = host.runtime_profile().eq_ignore_ascii_case("cloud");
        self.skills.set_cloud_mode(is_cloud);

        let legacy = legacy::enabled(host.manifest())?;
        {
            let skills = self.skills.clone();
            let rules = self.rules.clone();
            let api = host.clone();
            let mounts = self.mounts.clone();
            host.events_intercept(
                TOPIC_PROMPT_ASSEMBLE,
                15,
                Arc::new(move |mut env, next| {
                    let r = rules.clone();
                    let skills = skills.clone();
                    let api = api.clone();
                    let mounts = mounts.clone();
                    Box::pin(async move {
                        let phase = env
                            .payload
                            .get("phase")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let mut sections = env
                            .payload
                            .get("sections")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if phase == "workspace" {
                            let principal = env.to_principal();
                            let session_id = env
                                .payload
                                .get("session_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let (rule_sections, index) = if api.sandbox_uses_remote_fs(session_id) {
                                let mut combined = crate::remote_sandbox::discover_remote_rules(
                                    &api, &principal, session_id,
                                )
                                .await;
                                // Merge plugin-mounted rules only (never Host Pod local `--workspace`).
                                combined.extend(mounts.rules(&api, &r, &[]).sections());
                                (combined, Vec::new())
                            } else {
                                let roots = agistack_harness::event_bridge::resolve_call_roots(
                                    &env,
                                    r.workspace_roots(),
                                    is_cloud,
                                )?;
                                let rule_sections = mounts.rules(&api, &r, &roots).sections();
                                let index = if legacy {
                                    legacy::prompt_skills(
                                        &api, &skills, &mounts, &principal, &roots,
                                    )
                                    .await
                                } else {
                                    Vec::new()
                                };
                                (rule_sections, index)
                            };
                            let result = provider::policy(
                                &api,
                                &principal,
                                "skills.sections",
                                json!({ "rules": rule_sections, "skills": index }),
                            )
                            .await?;
                            let values = result
                                .as_array()
                                .filter(|items| {
                                    items.len() <= 2 && items.iter().all(Value::is_string)
                                })
                                .ok_or_else(|| {
                                    RuntimeError::Other("invalid workspace prompt".into())
                                })?;
                            sections.extend_from_slice(values);
                        }
                        env.payload["sections"] = Value::Array(sections);
                        next(env).await
                    })
                }),
            )?;
        }

        self.mounts.register(host)?;
        if legacy {
            self.register_legacy_tools(host, is_cloud)?;
        } else {
            self.watcher.watch_user_roots(is_cloud);
            self.register_tools(host, is_cloud)?;
            self.register_pre_step(host, is_cloud)?;
            self.hub.register_handlers(host)?;
            let watcher = self.watcher.clone();
            let skills = self.skills.clone();
            let api = host.clone();
            host.events_subscribe(
                TOPIC_WORKSPACE_FILE_MUTATED,
                "*",
                Arc::new(move |env| {
                    let watcher = watcher.clone();
                    let skills = skills.clone();
                    let api = api.clone();
                    Box::pin(async move {
                        let path = env
                            .payload
                            .get("path")
                            .or_else(|| env.payload.get("raw_path"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if watcher.observe_host_mutation(path) {
                            skills.reload();
                            let _ = api
                                .events_publish(
                                    &env.to_principal(),
                                    TOPIC_SKILLS_CHANGED,
                                    json!({ "reason": "file_mutated", "path": path }),
                                )
                                .await;
                        }
                    })
                }),
            )?;
        }

        // Subscribe to `workspace.switched` and `workspace.reload` + background watcher.
        let skills = self.skills.clone();
        let rules = self.rules.clone();
        let watcher = self.watcher.clone();
        let revision = Arc::new(AtomicU32::new(0));
        let updated = revision.clone();
        self.access
            .subscribe(
                host,
                Arc::new(move |roots, version| {
                    for r in &roots {
                        watcher.watch_project(r);
                    }
                    skills.set_workspace_roots(&roots);
                    rules.set_workspace_roots(&roots);
                    updated.store(version, Ordering::Release);
                }),
            )
            .await?;
        if !legacy {
            self.watcher
                .start_background_loop(host.clone(), self.skills.clone());
        }

        // Isolated HTTP routes `/api/v1/p/agistack.skills-rules/*`.
        self.register_routes(host, is_cloud, revision, legacy)?;
        Ok(())
    }
}

impl SkillsRulesPlugin {
    fn register_routes(
        &self,
        host: &ScopedHostApi,
        is_cloud: bool,
        revision: Arc<AtomicU32>,
        legacy: bool,
    ) -> RuntimeResult<()> {
        // GET /skills
        {
            let skills = self.skills.clone();
            let access = self.access.clone();
            let catalog = self.rules.clone();
            let api = host.clone();
            let version = revision.clone();
            let mounts = self.mounts.clone();
            let hub = self.hub.clone();
            host.routes_register(
                "GET",
                "/skills",
                route_handler(move |req| {
                    let s = skills.clone();
                    let mounts = mounts.clone();
                    let hub = hub.clone();
                    let api = api.clone();
                    let catalog = catalog.clone();
                    let access = access.clone();
                    let revision = version.load(Ordering::Acquire);
                    async move {
                        let roots = match resolve_skill_roots(
                            &api,
                            &access,
                            catalog.workspace_roots(),
                            &req,
                            true,
                        )
                        .await
                        {
                            Ok(roots) => roots,
                            Err(resp) => return resp,
                        };
                        let (view, _) = Self::materialize_for_principal(
                            &api,
                            &s,
                            &mounts,
                            &hub,
                            &req.principal,
                            &roots,
                            is_cloud,
                        )
                        .await;
                        let profile_allows_writes =
                            !is_cloud || req.principal.is_platform_superadmin();
                        let token = roots
                            .first()
                            .filter(|root| {
                                !legacy
                                    && profile_allows_writes
                                    && Some(*root) == catalog.workspace_roots().first()
                            })
                            .and_then(|root| crate::skill_write::workspace_token(root));
                        view.page(&req, revision, token, profile_allows_writes)
                    }
                }),
            )?;
        }

        // POST /skills (create/edit workspace skill)
        if !legacy {
            let skills = self.skills.clone();
            let access = self.access.clone();
            let catalog = self.rules.clone();
            let api = host.clone();
            let mounts = self.mounts.clone();
            let hub = self.hub.clone();
            let watcher = self.watcher.clone();
            host.routes_register(
                "POST",
                "/skills",
                route_handler(move |req| {
                    let s = skills.clone();
                    let access = access.clone();
                    let catalog = catalog.clone();
                    let api = api.clone();
                    let mounts = mounts.clone();
                    let hub = hub.clone();
                    let watcher = watcher.clone();
                    async move {
                        if is_cloud && !req.principal.is_platform_superadmin() {
                            return PluginHttpResponse::error(
                                403,
                                "forbidden: editing host workspace skills requires platform superadmin in cloud profile",
                            );
                        }
                        let body: crate::skill_write::Request = match req.json_body() {
                            Ok(v) => v,
                            Err(e) => return PluginHttpResponse::error(400, e),
                        };
                        let dynamic = matches!(api.runtime_profile(), "desktop" | "test");
                        let crate::skill_write::Intent {name, content, expected, workspace_token} = match body.into_write(dynamic) {
                            Ok(v) => v,
                            Err((status, msg)) => return PluginHttpResponse::error(status, msg),
                        };
                        let name = name.trim().to_owned();
                        let available = catalog.workspace_roots();
                        let roots = match resolve_skill_roots(
                            &api, &access, available.clone(), &req, false
                        ).await {
                            Ok(roots) => roots,
                            Err(resp) => return resp,
                        };
                        let Some(primary) = roots.first() else {
                            return PluginHttpResponse::error(400,"no workspace folder available to save skill");
                        };
                        if Some(primary) != available.first() {
                            return PluginHttpResponse::error(403, "secondary workspace is read-only");
                        }
                        let (before, _) = Self::materialize_for_principal(
                            &api, &s, &mounts, &hub, &req.principal, &roots, is_cloud,
                        ).await;
                        let version = match catalog.with_current_roots(&available, || {
                            if !api.is_current() {
                                return Err((409, "skill service changed".into()));
                            }
                            if let Some(token) = workspace_token.as_ref() {
                                if crate::skill_write::workspace_token(primary).as_ref() != Some(token) {
                                    return Err((409, "workspace changed".into()));
                                }
                            }
                            crate::skill_write::save(primary, &before, &name, &content, expected.as_deref())
                        }) {
                            Some(Ok(version)) => version,
                            Some(Err((status, msg))) => return PluginHttpResponse::error(status, msg),
                            None => return PluginHttpResponse::error(409, "workspace changed"),
                        };
                        watcher.bump_generation();
                        s.reload();
                        let _ = api
                            .events_publish(
                                &req.principal,
                                TOPIC_SKILLS_CHANGED,
                                json!({ "reason": "upserted", "name": name }),
                            )
                            .await;
                        let (view, rev) = Self::materialize_for_principal(
                            &api,
                            &s,
                            &mounts,
                            &hub,
                            &req.principal,
                            &roots,
                            is_cloud,
                        )
                        .await;
                        match view.load_detail(&name, rev) {
                            Some(detail) if detail.file_version.as_deref() == Some(version.as_str()) =>
                                PluginHttpResponse::ok_json(&detail),
                            _ => PluginHttpResponse::error(503, "saved skill could not be verified"),
                        }
                    }
                }),
            )?;
        }

        // GET /skills/{name}
        if !legacy {
            let skills = self.skills.clone();
            let access = self.access.clone();
            let catalog = self.rules.clone();
            let api = host.clone();
            let mounts = self.mounts.clone();
            let hub = self.hub.clone();
            host.routes_register(
                "GET",
                "/skills/{name}",
                route_handler(move |req| {
                    let s = skills.clone();
                    let access = access.clone();
                    let catalog = catalog.clone();
                    let api = api.clone();
                    let mounts = mounts.clone();
                    let hub = hub.clone();
                    async move {
                        let name = req.param("name").unwrap_or("").to_string();
                        let roots = match resolve_skill_roots(
                            &api,
                            &access,
                            catalog.workspace_roots(),
                            &req,
                            false,
                        )
                        .await
                        {
                            Ok(roots) => roots,
                            Err(resp) => return resp,
                        };
                        let (view, rev) = Self::materialize_for_principal(
                            &api,
                            &s,
                            &mounts,
                            &hub,
                            &req.principal,
                            &roots,
                            is_cloud,
                        )
                        .await;
                        let Some(rec) = view.get_record(&name) else {
                            return PluginHttpResponse::error(
                                404,
                                format!("unknown skill '{name}'"),
                            );
                        };
                        if let SkillOrigin::DynamicProvider { provider_key } = &rec.origin {
                            let content = hub
                                .load_from_provider(&api, &req.principal, provider_key, &name)
                                .await
                                .map(|d| d.content)
                                .unwrap_or_default();
                            return PluginHttpResponse::ok_json(&SkillDetailDto {
                                summary: rec.summary,
                                content,
                                revision: rev,
                                editable: false,
                                file_version: None,
                            });
                        }
                        match view.load_detail(&name, rev) {
                            Some(mut detail) => {
                                if (is_cloud && !req.principal.is_platform_superadmin())
                                    || roots.first() != catalog.workspace_roots().first()
                                {
                                    detail.editable = false;
                                    detail.file_version = None;
                                }
                                PluginHttpResponse::ok_json(&detail)
                            }
                            None => {
                                PluginHttpResponse::error(404, format!("unknown skill '{name}'"))
                            }
                        }
                    }
                }),
            )?;
        }

        // PUT /skills/{name} — persists per-tenant toggle & returns FULL SkillSummaryDto!
        {
            let skills = self.skills.clone();
            let api = host.clone();
            let mounts = self.mounts.clone();
            let catalog = self.rules.clone();
            let hub = self.hub.clone();
            host.routes_register(
                "PUT",
                "/skills/{name}",
                route_handler(move |req| {
                    let s = skills.clone();
                    let mounts = mounts.clone();
                    let hub = hub.clone();
                    let api = api.clone();
                    let catalog = catalog.clone();
                    async move {
                        if is_cloud && !req.principal.is_platform_superadmin() {
                            return PluginHttpResponse::error(
                                403,
                                "forbidden: toggling host workspace skills requires platform superadmin in cloud profile",
                            );
                        }
                        let name = req.param("name").unwrap_or("").to_string();
                        let body: ToggleSkillRequest = match req.json_body_or_default() {
                            Ok(v) => v,
                            Err(e) => return PluginHttpResponse::error(400, e),
                        };
                        let roots = catalog.workspace_roots();
                        let (before, _) = Self::materialize_for_principal(
                            &api,
                            &s,
                            &mounts,
                            &hub,
                            &req.principal,
                            &roots,
                            is_cloud,
                        )
                        .await;
                        if before.get_record(&name).is_none() {
                            return PluginHttpResponse::error(
                                404,
                                format!("unknown skill '{name}'"),
                            );
                        }
                        match s
                            .overrides
                            .set_override(
                                &api,
                                &req.principal.tenant_id,
                                &name,
                                body.enabled,
                                body.expected_revision,
                            )
                            .await
                        {
                            Ok(next_rev) => {
                                if !legacy {
                                    let _ = api
                                        .events_publish(
                                            &req.principal,
                                            TOPIC_SKILLS_CHANGED,
                                            json!({
                                                "reason": "toggle",
                                                "name": name,
                                                "enabled": body.enabled,
                                                "revision": next_rev,
                                            }),
                                        )
                                        .await;
                                }
                                let (after, _) = Self::materialize_for_principal(
                                    &api,
                                    &s,
                                    &mounts,
                                    &hub,
                                    &req.principal,
                                    &roots,
                                    is_cloud,
                                )
                                .await;
                                match after.get_record(&name) {
                                    Some(rec) => PluginHttpResponse::ok_json(&rec.summary),
                                    None => PluginHttpResponse::error(404, format!("unknown skill '{name}'")),
                                }
                            }
                            Err(OverrideError::StaleProvider) => {
                                PluginHttpResponse::error(409, "skill provider changed")
                            }
                            Err(OverrideError::RevisionConflict { current }) => {
                                PluginHttpResponse::error(
                                    409,
                                    format!("skill revision conflict: current revision is {current}"),
                                )
                            }
                            Err(OverrideError::Storage(msg)) => {
                                PluginHttpResponse::error(500, format!("failed to persist toggle: {msg}"))
                            }
                        }
                    }
                }),
            )?;
        }

        // GET /rules
        {
            let rules = self.rules.clone();
            let access = self.access.clone();
            let catalog = self.rules.clone();
            let api = host.clone();
            let version = revision.clone();
            let mounts = self.mounts.clone();
            host.routes_register(
                "GET",
                "/rules",
                route_handler(move |req| {
                    let r = rules.clone();
                    let mounts = mounts.clone();
                    let api = api.clone();
                    let catalog = catalog.clone();
                    let access = access.clone();
                    let revision = version.load(Ordering::Acquire);
                    async move {
                        if let Some(sid) = req.query_param("session_id") {
                            match access
                                .session_roots(
                                    &api,
                                    catalog.workspace_roots(),
                                    &req.principal,
                                    sid,
                                    false,
                                )
                                .await
                            {
                                Ok(roots) => mounts.rules(&api, &r, &roots).page(&req, revision),
                                Err(resp) => resp,
                            }
                        } else {
                            mounts
                                .rules(&api, &r, &catalog.workspace_roots())
                                .page(&req, revision)
                        }
                    }
                }),
            )?;
        }

        // POST /reload
        {
            let skills = self.skills.clone();
            let rules = self.rules.clone();
            let access = self.access.clone();
            let api = host.clone();
            let mounts = self.mounts.clone();
            let hub = self.hub.clone();
            let watcher = self.watcher.clone();
            host.routes_register(
                "POST",
                "/reload",
                route_handler(move |req| {
                    let s = skills.clone();
                    let r = rules.clone();
                    let access = access.clone();
                    let api = api.clone();
                    let mounts = mounts.clone();
                    let hub = hub.clone();
                    let watcher = watcher.clone();
                    async move {
                        if is_cloud && !req.principal.is_platform_superadmin() {
                            return PluginHttpResponse::error(
                                403,
                                "forbidden: host workspace skills/rules reload requires platform superadmin in cloud profile",
                            );
                        }
                        let body: ReloadWorkspaceRequest = match req.json_body_or_default() {
                            Ok(v) => v,
                            Err(e) => return PluginHttpResponse::error(400, e),
                        };
                        let raw_roots = if body.roots.is_empty() {
                            body.root
                                .into_iter()
                                .filter(|root| !root.trim().is_empty())
                                .collect()
                        } else {
                            body.roots
                        };
                        if !raw_roots.is_empty() {
                            let roots = match access.validated_folders(&raw_roots) {
                                Ok(roots) => roots,
                                Err((code, msg)) => return PluginHttpResponse::error(code, msg),
                            };
                            if r.workspace_roots() != roots {
                                return PluginHttpResponse::error(
                                    409,
                                    "workspace must be switched through dev-workspace",
                                );
                            }
                        }
                        let roots = r.workspace_roots();
                        watcher.bump_generation();
                        let (view, _) = Self::materialize_for_principal(
                            &api,
                            &s,
                            &mounts,
                            &hub,
                            &req.principal,
                            &roots,
                            is_cloud,
                        )
                        .await;
                        if !legacy {
                            let _ = api
                                .events_publish(
                                    &req.principal,
                                    TOPIC_SKILLS_CHANGED,
                                    json!({ "reason": "reload" }),
                                )
                                .await;
                        }
                        PluginHttpResponse::ok_json(&json!({
                            "skills_count": view.list().len(),
                            "rules_count": mounts.rules(&api, &r, &roots).list().len(),
                        }))
                    }
                }),
            )?;
        }
        Ok(())
    }
}

pub struct SkillsRulesFactory {
    overrides: SkillOverrides,
    mounts: Mounts,
    hub: DynamicSkillHub,
    access: Arc<dyn WorkspaceAccess>,
    workspace_root: PathBuf,
}

impl SkillsRulesFactory {
    pub fn new(workspace_root: PathBuf, access: Arc<dyn WorkspaceAccess>) -> Self {
        Self {
            mounts: Mounts::default(),
            overrides: SkillOverrides::default(),
            hub: DynamicSkillHub::default(),
            workspace_root,
            access,
        }
    }
}

pub fn legacy_service_manifest(_profile: &str, version: &str) -> Option<PluginManifestV2> {
    legacy::contract(version)
}

impl PluginFactory for SkillsRulesFactory {
    fn legacy_guest_contract(&self, profile: &str, version: &str) -> Option<PluginManifestV2> {
        legacy_service_manifest(profile, version)
    }

    fn guest_contract(&self) -> PluginManifestV2 {
        crate::manifest()
    }

    fn manifest(&self) -> PluginManifestV2 {
        SkillsRulesPlugin::build_manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        let mut plugin = SkillsRulesPlugin::new(self.workspace_root.clone(), self.access.clone());
        plugin.mounts = self.mounts.clone();
        plugin.skills.overrides = self.overrides.clone();
        plugin.hub = self.hub.clone();
        Arc::new(plugin)
    }
}
