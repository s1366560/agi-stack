use super::*;
use crate::{DeclaredPermission, PluginRuntimeKind, ZeroPrivilegePlugin};
use std::sync::OnceLock;

#[test]
fn retiring_user_permissions_require_original_and_live_authority() {
    const ROW: &str = "demo.actor";
    const PERMISSION: &str = "demo.actor:write";

    struct Actor {
        roles: Vec<String>,
        api: Arc<OnceLock<ScopedHostApi>>,
    }
    #[async_trait::async_trait]
    impl ZeroPrivilegePlugin for Actor {
        fn manifest(&self) -> PluginManifestV2 {
            let mut spec =
                PluginManifestV2::new(ROW, "actor", "1.0.0", PluginRuntimeKind::NativeModule);
            spec.permissions.declares.push(DeclaredPermission {
                id: PERMISSION.into(),
                description: "submit".into(),
                default_roles: self.roles.clone(),
            });
            spec
        }
        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            assert!(self.api.set(host.clone()).is_ok());
            Ok(())
        }
    }

    futures::executor::block_on(async {
        let host = HostKernel::new("test");
        let before = Arc::new(OnceLock::new());
        host.mount_plugin(
            Arc::new(Actor {
                roles: vec!["member".into(), "owner".into()],
                api: before.clone(),
            }),
            None,
            None,
        )
        .await
        .unwrap();
        let old = before.get().unwrap();
        let caller = |tenant: &str, role: &str| {
            let mut p = PrincipalContext::anonymous(tenant);
            p.role = role.into();
            p
        };
        let owner = caller("a", "owner");
        let admission = host.events().bind_execution(host.scope(), &owner).unwrap();
        let change = host.defer_lifecycle([ROW].into_iter()).unwrap();
        change.preserve_executions(ROW).unwrap();
        change
            .view()
            .run(async {
                host.unload_plugin(ROW, false).await.unwrap();
                host.mount_plugin(
                    Arc::new(Actor {
                        roles: vec!["viewer".into(), "owner".into()],
                        api: Default::default(),
                    }),
                    None,
                    None,
                )
                .await
                .unwrap();
            })
            .await;
        change.commit().await;
        let allowed = |p: &PrincipalContext| {
            admission.select(|| old.check_principal_permission(p, PERMISSION).is_ok())
        };
        assert!(allowed(&owner));
        assert!(!allowed(&caller("b", "owner")));
        assert!(!allowed(&caller("a", "member")));
        assert!(!allowed(&caller("a", "viewer")));
        assert!(!admission.select(|| old.require_capability("a", PERMISSION).is_ok()));
        host.unload_plugin(ROW, false).await.unwrap();
        assert!(!allowed(&owner));
    });
}
