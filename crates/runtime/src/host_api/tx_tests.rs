use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;

use super::{ActiveManifestEntry, HostKernel, ScopedHostApi, ZeroPrivilegePlugin};
use crate::context::RuntimeResult;
use crate::effect::EffectStack;
use crate::manifest::PluginManifestV2;

struct DummyPlugin {
    manifest: PluginManifestV2,
}

#[async_trait]
impl ZeroPrivilegePlugin for DummyPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
        Ok(())
    }
}

fn manifest_v(id: &str, version: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(
        id,
        id,
        version,
        crate::manifest::PluginRuntimeKind::Declarative,
    );
    m.schema_version = "2.1".into();
    m.runtime.parallel = true;
    m
}

#[test]
fn active_manifests_survive_concurrent_batch_and_guard_removal_by_registration_id() {
    futures::executor::block_on(async {
        let kernel = HostKernel::new("tx-active-manifests");

        // Mount plugin.a v1.0.0.
        let a_v1 = Arc::new(DummyPlugin {
            manifest: manifest_v("plugin.a", "1.0.0"),
        });
        kernel.mount_plugin(a_v1, None, None).await.unwrap();
        assert_eq!(
            kernel.active_manifest("plugin.a").map(|m| m.version),
            Some("1.0.0".to_string())
        );

        // Open a lifecycle batch for plugin.a and replace it with v2.0.0 in draft.
        let batch = kernel.defer_lifecycle(["plugin.a"].into_iter()).unwrap();
        batch.preserve_executions("plugin.a").unwrap();
        let a_v2 = Arc::new(DummyPlugin {
            manifest: manifest_v("plugin.a", "2.0.0"),
        });
        batch
            .view()
            .run(async {
                batch.retire_provider(&a_v2.manifest).unwrap();
                kernel.mount_plugin(a_v2, None, None).await.unwrap();
            })
            .await;

        // Simulate a concurrent non-transactional active_manifests edit outside the draft.
        let b_reg_id = kernel.next_manifest_id.fetch_add(1, Ordering::Relaxed) + 1;
        let b_entry = ActiveManifestEntry {
            registration_id: b_reg_id,
            manifest: manifest_v("plugin.b", "1.0.0"),
        };
        kernel.active_manifests.edit(|guard| {
            guard.insert("plugin.b".into(), b_entry.clone());
        });

        // Commit batch: BOTH plugin.a v2.0.0 AND plugin.b v1.0.0 must be active.
        batch.commit().await;
        assert_eq!(
            kernel.active_manifest("plugin.a").map(|m| m.version),
            Some("2.0.0".to_string())
        );
        assert_eq!(
            kernel.active_manifest("plugin.b").map(|m| m.version),
            Some("1.0.0".to_string())
        );

        // Verify a stale disposer for an older registration_id cannot remove a newer entry.
        let fx_old = EffectStack::new();
        let old_id = kernel.next_manifest_id.fetch_add(1, Ordering::Relaxed) + 1;
        let old_entry = ActiveManifestEntry {
            registration_id: old_id,
            manifest: manifest_v("plugin.c", "1.0.0"),
        };
        kernel.active_manifests.edit(|guard| {
            guard.insert("plugin.c".into(), old_entry.clone());
        });
        let manifests_old = Arc::clone(&kernel.active_manifests);
        fx_old.push_registration(move || {
            manifests_old.edit(|guard| {
                if guard
                    .get("plugin.c")
                    .is_some_and(|cur| cur.registration_id == old_id)
                {
                    guard.remove("plugin.c");
                }
            });
        });

        let new_id = kernel.next_manifest_id.fetch_add(1, Ordering::Relaxed) + 1;
        let new_entry = ActiveManifestEntry {
            registration_id: new_id,
            manifest: manifest_v("plugin.c", "2.0.0"),
        };
        kernel.active_manifests.edit(|guard| {
            guard.insert("plugin.c".into(), new_entry.clone());
        });

        // Disposing the older registration_id leaves v2.0.0 intact.
        fx_old.dispose().await;
        assert_eq!(
            kernel.active_manifest("plugin.c").map(|m| m.version),
            Some("2.0.0".to_string())
        );

        // Also verify non-transactional edit survives LifecycleBatch::rollback.
        let batch2 = kernel.defer_lifecycle(["plugin.a"].into_iter()).unwrap();
        let d_id = kernel.next_manifest_id.fetch_add(1, Ordering::Relaxed) + 1;
        let d_entry = ActiveManifestEntry {
            registration_id: d_id,
            manifest: manifest_v("plugin.d", "1.0.0"),
        };
        kernel.active_manifests.edit(|guard| {
            guard.insert("plugin.d".into(), d_entry.clone());
        });
        batch2.rollback().await;
        assert_eq!(
            kernel.active_manifest("plugin.d").map(|m| m.version),
            Some("1.0.0".to_string())
        );
    });
}

#[test]
fn plugin_families_share_a_single_scope_root_without_sharing_grants() {
    futures::executor::block_on(async {
        let host = HostKernel::new("product-registry");
        let context = host.context();
        let mut handles = Vec::new();
        for members in crate::PLUGIN_FAMILIES {
            for id in members.iter().rev().copied() {
                let plugin = Arc::new(DummyPlugin {
                    manifest: manifest_v(id, "1.0.0"),
                });
                let handle = host
                    .mount_plugin(plugin, None, Some(vec![format!("private:{id}")]))
                    .await
                    .unwrap();
                assert_eq!(handle.id(), id);
                assert_eq!(crate::plugin_owner(id), members[0]);
                handles.push(handle);
            }
        }
        assert_eq!(context.list_fibers().len(), 3);
        assert_eq!(context.effects().len(), 3);
        assert_eq!(host.active_manifests().len(), 8);
        assert_eq!(
            context.plugin_registry().active_component_ids(),
            handles.iter().map(|h| h.id()).collect::<Vec<_>>()
        );
        for handle in &handles {
            let id = handle.id();
            assert_eq!(
                host.permissions().plugin_grants(id),
                vec![format!("private:{id}")]
            );
            assert!(context.plugin_registry().is_active(id));
        }
        host.dispose().await;
        assert!(host.active_manifests().is_empty());
        assert!(handles.iter().all(|handle| handle.effects().is_disposed()));
    });
}

struct Member {
    id: &'static str,
    version: &'static str,
    fail: bool,
}

#[async_trait]
impl ZeroPrivilegePlugin for Member {
    fn manifest(&self) -> PluginManifestV2 {
        let mut m = manifest_v(self.id, self.version);
        m.permissions.required = vec!["route:register:/component".into()];
        m.provides = vec![format!("capability:{}", self.id)];
        m.routes.push(crate::PluginRouteSpec {
            method: "GET".into(),
            path: "/component".into(),
            auth: crate::RouteAuthMode::Required,
            response_mode: Default::default(),
            permission: None,
            description: self.id.into(),
            request_schema: None,
            response_schema: None,
        });
        m
    }

    async fn activate(&self, api: &ScopedHostApi) -> RuntimeResult<()> {
        api.routes_register(
            "GET",
            "/component",
            crate::route_handler(|_| async {
                crate::PluginHttpResponse::ok_json(&serde_json::json!({"ok": true}))
            }),
        )?;
        if self.fail {
            return Err(crate::RuntimeError::Other("component failed".into()));
        }
        Ok(())
    }
}

#[test]
fn plugin_families_keep_individual_members_independent_and_scoped() {
    futures::executor::block_on(async {
        let host = HostKernel::new("primary");
        let other = HostKernel::new("other");
        let [owner, member] = *crate::PLUGIN_FAMILIES[1] else {
            panic!("unexpected membership")
        };
        let mount = |id| {
            Arc::new(Member {
                id,
                version: "1.0.0",
                fail: false,
            })
        };
        let alias = host.mount_plugin(mount(member), None, None).await.unwrap();
        let separate = other.mount_plugin(mount(member), None, None).await.unwrap();
        let context = host.context();
        let registry = context.plugin_registry();
        assert!(!alias.same_root(&separate));
        assert_eq!(host.active_plugin_owners(), [owner]);
        assert_eq!(alias.owner_id(), owner);
        assert!(context.fiber_info(owner).is_none());
        assert!(!registry.is_active(owner));
        assert!(host.active_manifest(owner).is_none());
        assert!(host
            .routes()
            .match_route(owner, "GET", "/component")
            .is_none());
        assert!(host
            .routes()
            .match_route(member, "GET", "/component")
            .is_some());
        let main = host.mount_plugin(mount(owner), None, None).await.unwrap();
        assert!(main.same_root(&alias));
        assert!(!main.effects().same_stack(alias.effects()));
        assert_eq!(context.effects().len(), 1);
        assert_eq!(context.fiber_root_info(member).unwrap().components.len(), 2);
        assert!(!registry.is_capability_provider(owner, &format!("capability:{member}")));
        assert_eq!(host.unload_plugin(owner, false).await.unwrap(), [owner]);
        assert!(!registry.is_active(owner));
        assert!(registry.is_active(member));
        assert_eq!(context.list_fibers()[0].state, crate::FiberState::Active);
        assert!(host
            .routes()
            .match_route(owner, "GET", "/component")
            .is_none());
        assert!(host
            .routes()
            .match_route(member, "GET", "/component")
            .is_some());
        assert_eq!(context.effects().len(), 1);
        alias.dispose().await;
        assert!(host.active_plugin_owners().is_empty());
        assert!(context.effects().is_empty());
        assert_eq!(
            context.fiber_root_info(owner).unwrap().state,
            crate::FiberState::Disposed
        );
        assert_eq!(separate.state(), crate::FiberState::Active);
        host.dispose().await;
        other.dispose().await;
    });
}

#[test]
fn plugin_families_rollback_partial_activation_and_retire_only_one_member() {
    futures::executor::block_on(async {
        let [owner, member, third] = *crate::PLUGIN_FAMILIES[0] else {
            panic!("unexpected membership")
        };
        let host = HostKernel::new("rollback");
        let mount = |id, version, fail| Arc::new(Member { id, version, fail });
        let main = host
            .mount_plugin(mount(owner, "1.0.0", false), None, None)
            .await
            .unwrap();
        let old = host
            .mount_plugin(mount(member, "1.0.0", false), None, None)
            .await
            .unwrap();
        let initial = host.context().list_fibers();
        let registry = host.context().plugin_registry();
        let initial_generation = registry.active_generation(member);
        let batch = host.defer_lifecycle([member, third].into_iter()).unwrap();
        batch.preserve_executions(member).unwrap();
        let candidate = batch
            .view()
            .run(async {
                let update = mount(member, "2.0.0", false);
                batch.retire_provider(&update.manifest()).unwrap();
                let next = host.mount_plugin(update, None, None).await.unwrap();
                assert!(next.same_root(&main));
                assert!(host
                    .mount_plugin(mount(third, "1.0.0", true), None, None)
                    .await
                    .is_err());
                assert!(host
                    .routes()
                    .match_route(third, "GET", "/component")
                    .is_none());
                assert!(host.permissions().plugin_grants(third).is_empty());
                assert_eq!(host.active_plugin_owners(), [owner]);
                next
            })
            .await;
        assert_eq!(host.context().list_fibers(), initial);
        assert_eq!(host.active_manifest(member).unwrap().version, "1.0.0");
        batch.rollback().await;
        assert!(candidate.effects().is_disposed());
        assert_eq!(host.context().list_fibers(), initial);
        assert_eq!(registry.active_generation(member), initial_generation);
        assert!(!old.effects().is_disposed());
        assert!(host
            .routes()
            .match_route(member, "GET", "/component")
            .is_some());
        let batch = host.defer_lifecycle([member].into_iter()).unwrap();
        batch.preserve_executions(member).unwrap();
        let new = batch
            .view()
            .run(async {
                let update = mount(member, "2.0.0", false);
                batch.retire_provider(&update.manifest()).unwrap();
                host.mount_plugin(update, None, None).await.unwrap()
            })
            .await;
        batch.commit().await;
        old.dispose().await;
        assert_ne!(registry.active_generation(member), initial_generation);
        assert!(main.same_root(&new));
        assert_eq!(host.context().effects().len(), 1);
        assert_eq!(host.active_manifest(member).unwrap().version, "2.0.0");
        assert!(host
            .routes()
            .match_route(member, "GET", "/component")
            .is_some());
        host.dispose().await;
    });
}
