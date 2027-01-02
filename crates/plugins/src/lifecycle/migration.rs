//! Idempotent boot-time KV, Vault secret, and `profile.patch.yaml` migration
//! for consolidated/retired plugins.

use serde_json::{json, Value};

use crate::manager::PluginManager;

const MIGRATION_SENTINEL_PREFIX: &str = "__agistack_migrated_from::";

/// Declarative rule describing how persisted state from a retired/absorbed
/// plugin is non-destructively migrated into its successor plugin on boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMigrationRule {
    pub from_plugin_id: &'static str,
    pub to_plugin_id: &'static str,
    pub kv_prefix: Option<&'static str>,
    pub secret_keys: &'static [&'static str],
    pub migrate_patch_config: bool,
}

/// Summary of an idempotent migration pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginMigrationReport {
    pub kv_keys_copied: usize,
    pub secrets_copied: usize,
    pub patch_configs_merged: usize,
    pub rules_skipped_already_done: usize,
}

/// Built-in consolidation migrations prepared for Tier 2 plugin retirement.
/// Each rule only activates when the target plugin is installed/known and the
/// source plugin has persisted state not yet migrated.
pub fn default_retirement_migrations() -> Vec<PluginMigrationRule> {
    vec![
        PluginMigrationRule {
            from_plugin_id: "agistack.plan-todo",
            to_plugin_id: "agistack.agent-runtime",
            kv_prefix: Some("plan-todo/"),
            secret_keys: &[],
            migrate_patch_config: true,
        },
        PluginMigrationRule {
            from_plugin_id: "agistack.deliverables",
            to_plugin_id: "agistack.dev-workspace",
            kv_prefix: Some("deliverables/"),
            secret_keys: &[],
            migrate_patch_config: true,
        },
        PluginMigrationRule {
            from_plugin_id: "agistack.workflows",
            to_plugin_id: "agistack.orchestration",
            kv_prefix: Some("workflows/"),
            secret_keys: &[],
            migrate_patch_config: true,
        },
        PluginMigrationRule {
            from_plugin_id: "agistack.bot-agent-bridge",
            to_plugin_id: "agistack.bot",
            kv_prefix: Some("bot-agent-bridge/"),
            secret_keys: &[],
            migrate_patch_config: true,
        },
        PluginMigrationRule {
            from_plugin_id: "agistack.bot-acp",
            to_plugin_id: "agistack.bot",
            kv_prefix: Some("bot-acp/"),
            secret_keys: &["acp_token", "bearer_token"],
            migrate_patch_config: true,
        },
    ]
}

impl PluginManager {
    /// Retirement is distinct from installation grouping. A disabled, skipped
    /// or independently upgradeable child still owns its private rows. Limit
    /// this check to automatic migrations so explicit migrations remain usable.
    pub(super) fn retirement_migrations_for_boot(&self) -> Vec<PluginMigrationRule> {
        // A local cache cannot prove that a shared namespace is unclaimed.
        // Cluster retirement and ownership are fenced by the desired state.
        if self.is_cluster_mode()
            || self
                .kernel
                .storage_port()
                .is_ok_and(|port| port.requires_cluster_retirement())
            || self
                .kernel
                .secret_port()
                .is_some_and(|port| port.requires_cluster_retirement())
        {
            return Vec::new();
        }
        default_retirement_migrations()
            .into_iter()
            .filter(|rule| {
                let id = rule.from_plugin_id;
                !self.has_known_plugin(id)
                    && self.check_unclaimed_namespace(id).is_ok()
                    && self
                        .ledger
                        .read()
                        .is_ok_and(|ledger| !ledger.packages.contains_key(id))
                    && matches!(self.installed_dir.join(id).try_exists(), Ok(false))
            })
            .collect()
    }

    /// Run idempotent, non-destructive state migration from retired/absorbed
    /// plugin IDs into their absorbing target plugin IDs across the provided
    /// tenant namespaces. Never overwrites existing target keys or secrets.
    pub async fn migrate_retired_plugins(
        &self,
        rules: &[PluginMigrationRule],
        tenants: &[&str],
    ) -> PluginMigrationReport {
        let mut report = PluginMigrationReport::default();
        if self.external_plugins_disabled() {
            return report;
        }
        let storage = self.kernel.storage_port().ok();
        let secrets = self.kernel.secret_port();

        for rule in rules {
            if rule.from_plugin_id == rule.to_plugin_id {
                continue;
            }
            if !self.has_known_plugin(rule.to_plugin_id) {
                continue;
            }
            // Only migrate once the source package is no longer active/present
            // or explicitly invoked for consolidation.
            let sentinel_key = format!("{MIGRATION_SENTINEL_PREFIX}{}", rule.from_plugin_id);

            for tenant_id in tenants {
                if let Some(store) = &storage {
                    let already_done = store
                        .get_value(tenant_id, rule.to_plugin_id, &sentinel_key)
                        .await
                        .ok()
                        .flatten()
                        .is_some();
                    if already_done {
                        report.rules_skipped_already_done += 1;
                        continue;
                    }

                    let mut copied_any = false;
                    if let Ok(keys) = store.list_keys(tenant_id, rule.from_plugin_id, "").await {
                        for key in keys {
                            if key.starts_with(MIGRATION_SENTINEL_PREFIX) {
                                continue;
                            }
                            let target_key = match rule.kv_prefix {
                                Some(prefix) if !key.starts_with(prefix) => {
                                    format!("{prefix}{key}")
                                }
                                _ => key.clone(),
                            };
                            let exists = store
                                .get_value(tenant_id, rule.to_plugin_id, &target_key)
                                .await
                                .ok()
                                .flatten()
                                .is_some();
                            if exists {
                                continue;
                            }
                            if let Ok(Some(val)) =
                                store.get_value(tenant_id, rule.from_plugin_id, &key).await
                            {
                                if store
                                    .set_value(tenant_id, rule.to_plugin_id, &target_key, val)
                                    .await
                                    .is_ok()
                                {
                                    report.kv_keys_copied += 1;
                                    copied_any = true;
                                }
                            }
                        }
                    }

                    if let Some(vault) = &secrets {
                        for secret_key in rule.secret_keys {
                            let target_has = vault
                                .get_secret(tenant_id, rule.to_plugin_id, secret_key)
                                .await
                                .ok()
                                .flatten()
                                .is_some();
                            if target_has {
                                continue;
                            }
                            if let Ok(Some(secret_val)) = vault
                                .get_secret(tenant_id, rule.from_plugin_id, secret_key)
                                .await
                            {
                                if vault
                                    .set_secret(
                                        tenant_id,
                                        rule.to_plugin_id,
                                        secret_key,
                                        &secret_val,
                                    )
                                    .await
                                    .is_ok()
                                {
                                    report.secrets_copied += 1;
                                    copied_any = true;
                                }
                            }
                        }
                    }

                    if copied_any {
                        let _ = store
                            .set_value(
                                tenant_id,
                                rule.to_plugin_id,
                                &sentinel_key,
                                json!({
                                    "migrated_from": rule.from_plugin_id,
                                    "kv_keys": report.kv_keys_copied,
                                    "secrets": report.secrets_copied,
                                }),
                            )
                            .await;
                        self.logs.record(
                            "info",
                            "migration",
                            Some(rule.to_plugin_id),
                            None,
                            format!(
                                "Migrated state from '{}' into '{}'",
                                rule.from_plugin_id, rule.to_plugin_id
                            ),
                            json!({
                                "from": rule.from_plugin_id,
                                "to": rule.to_plugin_id,
                                "tenant_id": tenant_id,
                            }),
                        );
                    }
                }
            }

            if rule.migrate_patch_config && self.merge_retired_patch_config(rule) {
                report.patch_configs_merged += 1;
            }
        }

        report
    }

    fn has_known_plugin(&self, plugin_id: &str) -> bool {
        let in_native = self
            .native_factories
            .read()
            .map(|f| f.contains_key(plugin_id))
            .unwrap_or(false);
        if in_native {
            return true;
        }
        self.packages
            .read()
            .map(|p| p.contains_key(plugin_id))
            .unwrap_or(false)
    }

    fn merge_retired_patch_config(&self, rule: &PluginMigrationRule) -> bool {
        let (source_cfg, target_missing_keys) = {
            let Ok(patch) = self.patch.read() else {
                return false;
            };
            let Some(src_row) = patch.plugins.get(rule.from_plugin_id) else {
                return false;
            };
            let Some(Value::Object(src_obj)) = &src_row.config else {
                return false;
            };
            if src_obj.is_empty() {
                return false;
            }
            let target_obj = patch
                .plugins
                .get(rule.to_plugin_id)
                .and_then(|r| r.config.as_ref())
                .and_then(Value::as_object);
            let missing: Vec<(String, Value)> = src_obj
                .iter()
                .filter(|(k, _)| target_obj.is_none_or(|t| !t.contains_key(k.as_str())))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (src_obj.len(), missing)
        };

        if source_cfg == 0 || target_missing_keys.is_empty() {
            return false;
        }

        let Ok(mut tx) = self.begin_patch(None) else {
            return false;
        };
        let target_row = tx
            .next
            .plugins
            .entry(rule.to_plugin_id.to_owned())
            .or_default();
        let config_obj = match target_row.config.get_or_insert_with(|| json!({})) {
            Value::Object(map) => map,
            _ => return false,
        };
        let mut changed = false;
        for (k, v) in target_missing_keys {
            if !config_obj.contains_key(&k) {
                config_obj.insert(k, v);
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        self.publish_patch(tx).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    use agistack_runtime::{
        HostKernel, JsExecOutcome, JsExecRequest, JsToolInvoker, PluginFactory, PluginManifestV2,
        PluginRuntimeKind, RuntimeError, RuntimeResult, ScopedHostApi, ScopedSecretPort,
        ScopedStoragePort, WasmJsExecutorPort, ZeroPrivilegePlugin,
    };
    use async_trait::async_trait;
    use serde_json::{json, Value};

    use super::{PluginMigrationRule, MIGRATION_SENTINEL_PREFIX};
    use crate::manager::PluginManager;

    struct DummyPtc;
    #[async_trait]
    impl WasmJsExecutorPort for DummyPtc {
        async fn execute(
            &self,
            _request: &JsExecRequest,
            _invoker: &dyn JsToolInvoker,
        ) -> RuntimeResult<JsExecOutcome> {
            Err(RuntimeError::Other("unused in migration test".into()))
        }
        fn validate_js_syntax(&self, _source: &str) -> RuntimeResult<()> {
            Ok(())
        }
    }

    struct DummyPlugin(PluginManifestV2);
    #[async_trait]
    impl ZeroPrivilegePlugin for DummyPlugin {
        fn manifest(&self) -> PluginManifestV2 {
            self.0.clone()
        }
        async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
            Ok(())
        }
    }

    struct DummyFactory(PluginManifestV2);
    impl PluginFactory for DummyFactory {
        fn manifest(&self) -> PluginManifestV2 {
            self.0.clone()
        }
        fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
            Arc::new(DummyPlugin(self.0.clone()))
        }
    }

    #[derive(Default)]
    struct MemStorage(RwLock<BTreeMap<(String, String, String), Value>>);

    #[async_trait]
    impl ScopedStoragePort for MemStorage {
        async fn get_value(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
        ) -> RuntimeResult<Option<Value>> {
            Ok(self
                .0
                .read()
                .unwrap()
                .get(&(tenant_id.into(), plugin_id.into(), key.into()))
                .cloned())
        }
        async fn set_value(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
            value: Value,
        ) -> RuntimeResult<()> {
            self.0
                .write()
                .unwrap()
                .insert((tenant_id.into(), plugin_id.into(), key.into()), value);
            Ok(())
        }
        async fn delete_value(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
        ) -> RuntimeResult<bool> {
            Ok(self
                .0
                .write()
                .unwrap()
                .remove(&(tenant_id.into(), plugin_id.into(), key.into()))
                .is_some())
        }
        async fn list_keys(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            prefix: &str,
        ) -> RuntimeResult<Vec<String>> {
            Ok(self
                .0
                .read()
                .unwrap()
                .keys()
                .filter(|(t, p, k)| t == tenant_id && p == plugin_id && k.starts_with(prefix))
                .map(|(_, _, k)| k.clone())
                .collect())
        }
    }

    #[derive(Default)]
    struct MemSecrets(RwLock<BTreeMap<(String, String, String), String>>);

    #[async_trait]
    impl ScopedSecretPort for MemSecrets {
        async fn get_secret(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
        ) -> RuntimeResult<Option<String>> {
            Ok(self
                .0
                .read()
                .unwrap()
                .get(&(tenant_id.into(), plugin_id.into(), key.into()))
                .cloned())
        }
        async fn set_secret(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
            value: &str,
        ) -> RuntimeResult<()> {
            self.0.write().unwrap().insert(
                (tenant_id.into(), plugin_id.into(), key.into()),
                value.into(),
            );
            Ok(())
        }
        async fn delete_secret(
            &self,
            tenant_id: &str,
            plugin_id: &str,
            key: &str,
        ) -> RuntimeResult<bool> {
            Ok(self
                .0
                .write()
                .unwrap()
                .remove(&(tenant_id.into(), plugin_id.into(), key.into()))
                .is_some())
        }
    }

    #[tokio::test]
    async fn boot_migrates_only_retired_sources_and_preserves_disabled_sibling_data() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new("desktop");
        let storage = Arc::new(MemStorage::default());
        kernel.attach_storage_port(storage.clone());
        let manager = PluginManager::new("desktop", dir.path(), kernel, Arc::new(DummyPtc));
        let source = "agistack.workflows";
        let target = "agistack.orchestration";
        for id in [source, target] {
            manager.register_native_plugin(Arc::new(DummyFactory(PluginManifestV2::new(
                id,
                id,
                "1.0.0",
                PluginRuntimeKind::NativeModule,
            ))));
        }
        storage
            .set_value("default", source, "private", json!(42))
            .await
            .unwrap();
        let mut tx = manager.begin_patch(None).unwrap();
        tx.next.set_enabled(source, false, true);
        tx.next.plugins.get_mut(source).unwrap().config = Some(json!({"private": 42}));
        manager.publish_patch(tx).unwrap();

        manager.bootstrap_all(&[]).await;
        assert_eq!(
            storage
                .get_value("default", target, "workflows/private")
                .await
                .unwrap(),
            None
        );
        assert!(manager
            .patch
            .read()
            .unwrap()
            .plugins
            .get(target)
            .and_then(|r| r.config.as_ref())
            .is_none());
        assert!(!manager.runtime().plugin_registry().is_active(source));
        manager.native_factories.write().unwrap().remove(source);
        // The source is no longer installed, but its data is still owned by
        // the retired installation. A sibling must not adopt it on restart.
        let retirement = serde_json::from_value(json!({
            "generation": "previous", "version": "1.0.0", "signer_key_id": "owner",
            "dir_sha256": "ab".repeat(32), "requires_vault": false,
            "phase": "retained", "artifacts": []
        }))
        .unwrap();
        manager
            .ledger
            .write()
            .unwrap()
            .retired
            .insert(source.into(), retirement);
        let retained = manager.retirement_migrations_for_boot();
        assert!(!retained.iter().any(|r| r.from_plugin_id == source));
        manager
            .migrate_retired_plugins(&retained, &["default"])
            .await;
        assert_eq!(
            storage
                .get_value("default", target, "workflows/private")
                .await
                .unwrap(),
            None
        );
        manager.ledger.write().unwrap().retired.remove(source);
        let rules = manager.retirement_migrations_for_boot();
        assert!(rules.iter().any(|r| r.from_plugin_id == source));
        manager.migrate_retired_plugins(&rules, &["default"]).await;
        assert_eq!(
            storage
                .get_value("default", target, "workflows/private")
                .await
                .unwrap(),
            Some(json!(42))
        );
    }

    #[tokio::test]
    async fn migrates_kv_secrets_and_patch_non_destructively_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = HostKernel::new("desktop");
        let storage = Arc::new(MemStorage::default());
        let secrets = Arc::new(MemSecrets::default());
        kernel.attach_storage_port(storage.clone());
        kernel.attach_secret_port(secrets.clone());

        let manager = PluginManager::new("desktop", dir.path(), kernel, Arc::new(DummyPtc));
        let target_manifest = PluginManifestV2::new(
            "agistack.bot",
            "Bot",
            "0.4.0",
            PluginRuntimeKind::NativeModule,
        );
        manager.register_native_plugin(Arc::new(DummyFactory(target_manifest)));

        storage
            .set_value(
                "default",
                "agistack.bot-acp",
                "endpoint",
                json!("https://acp.local"),
            )
            .await
            .unwrap();
        storage
            .set_value("default", "agistack.bot-acp", "existing", json!("old"))
            .await
            .unwrap();
        storage
            .set_value(
                "default",
                "agistack.bot",
                "bot-acp/existing",
                json!("keep-me"),
            )
            .await
            .unwrap();
        secrets
            .set_secret("default", "agistack.bot-acp", "acp_token", "tok-123")
            .await
            .unwrap();
        {
            let mut tx = manager.begin_patch(None).unwrap();
            tx.next.plugins.insert(
                "agistack.bot-acp".into(),
                crate::config::patch::PluginPatchOverride {
                    config: Some(json!({ "acp_timeout_ms": 5000, "shared": "from-old" })),
                    ..Default::default()
                },
            );
            tx.next.plugins.insert(
                "agistack.bot".into(),
                crate::config::patch::PluginPatchOverride {
                    config: Some(json!({ "shared": "keep-target" })),
                    ..Default::default()
                },
            );
            manager.publish_patch(tx).unwrap();
        }

        let rules = [PluginMigrationRule {
            from_plugin_id: "agistack.bot-acp",
            to_plugin_id: "agistack.bot",
            kv_prefix: Some("bot-acp/"),
            secret_keys: &["acp_token"],
            migrate_patch_config: true,
        }];

        let first = manager.migrate_retired_plugins(&rules, &["default"]).await;
        assert_eq!(first.kv_keys_copied, 1);
        assert_eq!(first.secrets_copied, 1);
        assert_eq!(first.patch_configs_merged, 1);

        assert_eq!(
            storage
                .get_value("default", "agistack.bot", "bot-acp/endpoint")
                .await
                .unwrap(),
            Some(json!("https://acp.local"))
        );
        assert_eq!(
            storage
                .get_value("default", "agistack.bot", "bot-acp/existing")
                .await
                .unwrap(),
            Some(json!("keep-me"))
        );
        assert_eq!(
            secrets
                .get_secret("default", "agistack.bot", "acp_token")
                .await
                .unwrap()
                .as_deref(),
            Some("tok-123")
        );
        let sentinel = format!("{MIGRATION_SENTINEL_PREFIX}agistack.bot-acp");
        assert!(storage
            .get_value("default", "agistack.bot", &sentinel)
            .await
            .unwrap()
            .is_some());
        {
            let patch = manager.patch.read().unwrap();
            let bot_cfg = patch.plugins["agistack.bot"].config.as_ref().unwrap();
            assert_eq!(bot_cfg["acp_timeout_ms"], json!(5000));
            assert_eq!(bot_cfg["shared"], json!("keep-target"));
        }

        let second = manager.migrate_retired_plugins(&rules, &["default"]).await;
        assert_eq!(second.kv_keys_copied, 0);
        assert_eq!(second.secrets_copied, 0);
        assert_eq!(second.patch_configs_merged, 0);
        assert_eq!(second.rules_skipped_already_done, 1);
    }
}
