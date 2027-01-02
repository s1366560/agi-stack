use super::*;
use agistack_runtime::{PluginHttpRequest, PluginManifestV2, ResourceOrigin, ZeroPrivilegePlugin};
use std::sync::OnceLock;

struct Package(&'static str, OnceLock<ScopedHostApi>);

#[async_trait::async_trait]
impl ZeroPrivilegePlugin for Package {
    fn manifest(&self) -> PluginManifestV2 {
        serde_json::from_value(json!({
            "schema_version":"3.0", "id":self.0, "name":"sandbox", "version":"1.0.0",
            "runtime":{"kind":"wasm_module","entry":"backend/plugin.wasm","parallel":true},
            "delivery":{"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1},
            "permissions":{"required":["event:request:host.sandbox","sandbox:provider:bind","storage:kv:self","secret:self"],
                "declares":[
                    {"id":format!("{}:read",self.0),"description":"read","default_roles":["owner","admin","member"]},
                    {"id":format!("{}:configure",self.0),"description":"configure","default_roles":["owner","admin"]}
                ]}
        })).unwrap()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        assert!(self.1.set(host.clone()).is_ok());
        Ok(())
    }
}

fn kernel() -> HostKernel {
    let kernel = HostKernel::new("test");
    register(
        &kernel,
        "agistack/execd:latest".into(),
        DockerHardeningPolicy::default(),
        None,
        None,
    )
    .unwrap();
    kernel
}

fn package() -> Arc<Package> {
    Arc::new(Package(PLUGIN, OnceLock::new()))
}

fn request(caller: &PrincipalContext, method: &str, path: &str) -> ResourceOrigin {
    ResourceOrigin::Route(Arc::new(PluginHttpRequest {
        principal: caller.clone(),
        method: method.into(),
        plugin_id: PLUGIN.into(),
        relative_path: path.into(),
        full_path: path.into(),
        path_params: [
            ("workspace_id".into(), "w".into()),
            ("sandbox_id".into(), "s".into()),
        ]
        .into(),
        query: Default::default(),
        headers: Default::default(),
        body: if path == "/configure" {
            br#"{"active_provider":"docker","fallback_enabled":false}"#.to_vec()
        } else {
            Vec::new()
        },
        trace_id: "test".into(),
    }))
}

async fn invoke(
    api: &ScopedHostApi,
    caller: &PrincipalContext,
    method: &str,
    path: &str,
    op: Operation,
) -> Reply {
    let reply = api
        .events_request_with_origin(caller, TOPIC, json!(op), request(caller, method, path))
        .await
        .unwrap();
    serde_json::from_value(reply).unwrap()
}

#[tokio::test]
async fn only_the_authorized_instance_can_use_the_driver() {
    let host = kernel();
    assert!(host
        .mount_plugin(
            Arc::new(Package("other.package", OnceLock::new())),
            None,
            None
        )
        .await
        .is_err());
    assert!(host
        .mount_plugin(package(), None, Some(vec!["*".into()]))
        .await
        .is_err());
    assert!(host.active_sandbox_provider_metadata().is_none());
    let live = package();
    host.mount_plugin(live.clone(), None, None).await.unwrap();
    let api = live.1.get().unwrap();
    let local = PrincipalContext::local_desktop();
    assert!(api
        .storage_set("default", STORAGE_KEY, json!({}))
        .await
        .is_err());
    assert!(api.secret_get("default", SECRET_KEY).await.is_err());
    assert!(api
        .sandbox_provider_bind("fake", "fake", true, Arc::new(()))
        .is_err());
    let missing_origin = api
        .events_request(&local, TOPIC, json!(Operation::Inspect))
        .await
        .unwrap();
    assert!(matches!(
        serde_json::from_value::<Reply>(missing_origin).unwrap(),
        Err((Failure::Forbidden, _))
    ));
    let mut tenant_admin = local.clone();
    tenant_admin.auth_method = "jwt".into();
    tenant_admin.tenant_id = "tenant".into();
    tenant_admin.permissions.clear();
    let status = invoke(api, &tenant_admin, "GET", "/status", Operation::Inspect)
        .await
        .unwrap();
    assert_eq!(status["config"]["cubesandbox_api_url"], "");
    assert!(matches!(
        invoke(
            api,
            &tenant_admin,
            "POST",
            "/configure",
            Operation::ReadConfiguration
        )
        .await,
        Err((Failure::Forbidden, _))
    ));
    assert!(matches!(
        invoke(
            api,
            &local,
            "POST",
            "/sandboxes/s/pause",
            Operation::Pause { id: "not-s".into() }
        )
        .await,
        Err((Failure::Forbidden, _))
    ));
    assert!(matches!(
        invoke(
            api,
            &local,
            "GET",
            "/status",
            Operation::Destroy { id: "s".into() }
        )
        .await,
        Err((Failure::Forbidden, _))
    ));
    host.permissions().revoke_plugin_grants(PLUGIN);
    assert!(api
        .events_request_with_origin(
            &local,
            TOPIC,
            json!(Operation::Inspect),
            request(&local, "GET", "/status")
        )
        .await
        .is_err());
    host.unload_plugin(PLUGIN, false).await.unwrap();
    assert!(host.active_sandbox_provider_metadata().is_none());
}

#[tokio::test]
async fn configuration_cas_and_live_handle_survive_upgrade_and_rollback() {
    let host = kernel();
    let live = package();
    host.mount_plugin(live.clone(), None, None).await.unwrap();
    let api = live.1.get().unwrap();
    let local = PrincipalContext::local_desktop();
    let config = Configuration {
        active_provider: "docker".into(),
        fallback_enabled: false,
        ..Default::default()
    };
    let change = || Operation::Transition {
        revision: 0,
        config: config.clone(),
    };
    invoke(api, &local, "POST", "/configure", change())
        .await
        .unwrap();
    assert!(matches!(
        invoke(api, &local, "POST", "/configure", change()).await,
        Err((Failure::Conflict, _))
    ));
    let manager = || {
        host.active_sandbox_provider_handle::<BoundCloudSandboxHandle>()
            .unwrap()
            .1
             .0
            .clone()
    };
    let initial = manager();
    let admission = api.bind_execution(&local).unwrap();
    for success in [false, true] {
        let draft = host.defer_lifecycle([PLUGIN].into_iter()).unwrap();
        draft.preserve_executions(PLUGIN).unwrap();
        let next = package();
        draft
            .view()
            .run(async {
                draft.retire_provider(&next.manifest()).unwrap();
                host.mount_plugin(next.clone(), None, None).await.unwrap();
            })
            .await;
        if success {
            draft.commit().await;
            assert!(!api.resource_execution_active());
            admission
                .run(async {
                    assert!(api.resource_execution_active());
                    assert!(!next.1.get().unwrap().resource_execution_active());
                    assert!(invoke(api, &local, "GET", "/status", Operation::Inspect)
                        .await
                        .is_ok());
                    assert!(matches!(
                        invoke(api, &local, "POST", "/configure", change()).await,
                        Err((Failure::Forbidden, _))
                    ));
                })
                .await;
        } else {
            draft.rollback().await;
        }
        assert!(Arc::ptr_eq(&initial, &manager()));
        assert_eq!(
            host.active_sandbox_provider_metadata().unwrap().provider_id,
            "docker"
        );
    }
    drop(admission);
    host.unload_plugin(PLUGIN, false).await.unwrap();
    assert!(host.active_sandbox_provider_metadata().is_none());
    host.mount_plugin(package(), None, None).await.unwrap();
    assert!(!Arc::ptr_eq(&initial, &manager()));
    assert_eq!(
        host.active_sandbox_provider_metadata().unwrap().provider_id,
        "docker"
    );
    host.unload_plugin(PLUGIN, false).await.unwrap();
}

#[test]
fn driver_cannot_redirect_new_credentials_or_replace_recovery_confirmation() {
    let caller = PrincipalContext::local_desktop();
    let mut origin = request(&caller, "POST", "/configure");
    let ResourceOrigin::Route(req) = &mut origin else {
        unreachable!()
    };
    Arc::make_mut(req).body = br#"{"cubesandbox_api_key":"new"}"#.to_vec();
    let live = Configuration::default();
    let mut draft = live.clone();
    assert_eq!(
        authorization::authorized_key(&origin, &live, Some(&draft))
            .unwrap()
            .as_deref(),
        Some("new")
    );
    draft.cubesandbox_api_url = "https://other.invalid".into();
    assert!(authorization::authorized_key(&origin, &live, Some(&draft)).is_err());

    let mut recovery = request(&caller, "POST", "/workspaces/w/recover");
    let ResourceOrigin::Route(req) = &mut recovery else {
        unreachable!()
    };
    Arc::make_mut(req).body = br#"{"reason":"check","confirm_cube_master_checked":false}"#.to_vec();
    let restore = |confirmed| Operation::Recover {
        scope: Default::default(),
        id: "w".into(),
        reason: "check".into(),
        confirmed,
    };
    assert!(authorized(&recovery, &caller, &restore(false)));
    assert!(!authorized(&recovery, &caller, &restore(true)));
    assert!(!authorized(
        &request(&caller, "DELETE", "/workspaces/w"),
        &caller,
        &Operation::ReleaseWorkspace {
            scope: Scope {
                tenant_id: Some("other".into()),
                project_id: None
            },
            id: "w".into()
        }
    ));
}

#[tokio::test]
async fn one_configuration_change_per_authenticated_invocation() {
    let host = kernel();
    let plugin = package();
    host.mount_plugin(plugin.clone(), None, None).await.unwrap();
    let caller = PrincipalContext::local_desktop();
    let origin = request(&caller, "POST", "/configure");
    let api = plugin.1.get().unwrap();
    let apply = |revision| {
        api.events_request_with_origin(
            &caller,
            TOPIC,
            json!(Operation::Transition {
                revision,
                config: Configuration {
                    active_provider: "docker".into(),
                    fallback_enabled: false,
                    ..Default::default()
                }
            }),
            origin.clone(),
        )
    };
    assert!(serde_json::from_value::<Reply>(apply(0).await.unwrap())
        .unwrap()
        .is_ok());
    assert!(matches!(
        serde_json::from_value::<Reply>(apply(1).await.unwrap()).unwrap(),
        Err((Failure::Forbidden, _))
    ));
    host.unload_plugin(PLUGIN, false).await.unwrap();
}
