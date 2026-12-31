//! Tokenless CubeAPI only allows reuse by the live creator under its original writer lease.
use crate::common::coord_stub::{InMemoryTokenVault, SharedCoordState, SharedInMemoryCoordinator};
use crate::common::reconcile_server::{spawn_reconcile_server, ReconcileWireState};
use crate::common::{fs_read_req, fs_write_req, make_cube_provider};
use agistack_sandbox_provider::{
    CloudSandboxProvider, CubeSandboxProvider, SandboxProviderRegistry, SessionSandboxConfig,
    SessionSandboxManager,
};
use std::sync::{Arc, Mutex};

struct Case {
    cube: Arc<CubeSandboxProvider>,
    manager: SessionSandboxManager,
    remote: Arc<tokio::sync::Mutex<ReconcileWireState>>,
    pg: Arc<Mutex<SharedCoordState>>,
    vault: Arc<InMemoryTokenVault>,
    id: String,
}
fn manager(
    cube: Arc<CubeSandboxProvider>,
    pg: &Arc<Mutex<SharedCoordState>>,
    vault: &Arc<InMemoryTokenVault>,
    pod: &str,
) -> SessionSandboxManager {
    let coord = SharedInMemoryCoordinator::new(pod, "default", pg.clone(), vault.clone());
    SessionSandboxManager::new_durable(
        SandboxProviderRegistry::new(),
        cube,
        SessionSandboxConfig {
            idle_timeout_secs: 0,
            ..SessionSandboxConfig::cloud_durable_cubesandbox()
        },
    )
    .unwrap()
    .with_workspace_coordinator(coord)
}
async fn ensure(
    m: &SessionSandboxManager,
) -> Result<String, agistack_sandbox_provider::SandboxProviderError> {
    m.ensure_session_sandbox("tenant", "session", None, None)
        .await
        .map(|(_, l)| l.sandbox_id)
}
async fn setup(tokenless: bool) -> Case {
    let (url, port, remote) = spawn_reconcile_server().await;
    remote.lock().await.tokenless = tokenless;
    let cube = Arc::new(make_cube_provider(url, port));
    let pg = Arc::new(Mutex::new(SharedCoordState::default()));
    let vault = Arc::new(InMemoryTokenVault::default());
    let manager = manager(cube.clone(), &pg, &vault, "pod-a");
    let id = ensure(&manager).await.unwrap();
    Case {
        cube,
        manager,
        remote,
        pg,
        vault,
        id,
    }
}

#[tokio::test]
async fn tokenless_lifecycle_rejected_resume_preserves_creator_only_on_renewal() {
    for reacquire in [false, true] {
        let c = setup(true).await;
        if reacquire {
            c.pg.lock().unwrap().leases.clear();
        }
        let err = c
            .manager
            .resume_sandbox_by_id("tenant", &c.id)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            agistack_sandbox_provider::SandboxProviderError::Conflict(_)
        ));
        let mut req = fs_write_req("/workspace/sample", "aGk=".into());
        req.no_auto_provision = true;
        let op = c
            .manager
            .fs_op_for_session("tenant", Some("session"), req)
            .await;
        assert_eq!(op.is_ok(), !reacquire);
        let next = ensure(&c.manager).await.unwrap();
        assert_eq!(next == c.id, !reacquire);
        if !reacquire {
            let state = c.remote.lock().await;
            assert_eq!((state.create_calls, state.delete_calls), (1, 0));
        }
    }
}

#[tokio::test]
async fn tokenless_lifecycle_failed_idle_pause_preserves_creator_until_actual_pause() {
    let c = setup(true).await;
    c.remote.lock().await.fail_pause_503 = true;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    assert_eq!(c.manager.reap_idle().await, 0);
    assert_eq!(c.remote.lock().await.pause_calls, 1);
    assert_eq!(ensure(&c.manager).await.unwrap(), c.id);
    c.remote.lock().await.fail_pause_503 = false;
    c.manager
        .pause_sandbox_by_id("tenant", &c.id)
        .await
        .unwrap();
    assert!(c.cube.local_tokenless_origin(&c.id).is_none());
    assert_ne!(ensure(&c.manager).await.unwrap(), c.id);
}

#[tokio::test]
async fn tokenless_lifecycle_renewal_rejects_mismatched_workspace_identity() {
    let c = setup(true).await;
    c.pg.lock()
        .unwrap()
        .workspaces
        .values_mut()
        .next()
        .unwrap()
        .workspace_id = "other".into();
    assert!(c
        .manager
        .pause_sandbox_by_id("tenant", &c.id)
        .await
        .is_err());
    assert_eq!(c.remote.lock().await.pause_calls, 0);
}

#[tokio::test]
async fn tokenless_lifecycle_renewal_does_not_restore_detached_session() {
    let c = setup(true).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    c.pg.lock().unwrap().workspace_read_barrier = Some(barrier.clone());
    let pause = c.manager.pause_sandbox_by_id("tenant", &c.id);
    let detach = async {
        barrier.wait().await;
        c.manager.detach_local_leases_only().await;
        barrier.wait().await;
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(pause, detach)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(c.remote.lock().await.pause_calls, 0);
    assert!(c.pg.lock().unwrap().leases.is_empty());
}

#[tokio::test]
async fn tokenless_only_creator_reuses_running_mount_across_tool_calls() {
    let c = setup(true).await;
    c.manager
        .fs_op_for_session(
            "tenant",
            Some("session"),
            fs_write_req("/workspace/sample", "aGk=".into()),
        )
        .await
        .unwrap();
    for _ in 0..7 {
        let value = c
            .manager
            .fs_op_for_session("tenant", Some("session"), fs_read_req("/workspace/sample"))
            .await
            .unwrap();
        assert_eq!(value.content_base64.as_deref(), Some("aGk="));
    }
    assert_eq!(ensure(&c.manager).await.unwrap(), c.id);
    let state = c.remote.lock().await;
    assert_eq!((state.create_calls, state.delete_calls), (1, 0));
    assert!(c.vault.tokens.lock().unwrap().is_empty());
}

async fn setup_alias(
    get_alias: &str,
) -> (
    SessionSandboxManager,
    Arc<tokio::sync::Mutex<ReconcileWireState>>,
) {
    let (url, port, remote) = spawn_reconcile_server().await;
    {
        let mut state = remote.lock().await;
        state.tokenless = true;
        state.template_alias = Some(get_alias.into());
    }
    let cube = Arc::new(make_cube_provider(url, port));
    let pg = Arc::new(Mutex::new(SharedCoordState::default()));
    let vault = Arc::new(InMemoryTokenVault::default());
    (manager(cube, &pg, &vault, "pod-a"), remote)
}

#[tokio::test]
async fn tokenless_alias_mismatch_on_creation_cannot_authorize_reuse() {
    let (m, remote) = setup_alias("other").await;
    assert!(m
        .ensure_session_sandbox("tenant", "session", None, Some("base"))
        .await
        .is_err());
    let state = remote.lock().await;
    assert_eq!((state.create_calls, state.delete_calls), (1, 1));
    assert!(state.sandboxes.is_empty());
}

#[tokio::test]
async fn tokenless_alias_reuse_pins_the_id_confirmed_at_creation() {
    let (m, remote) = setup_alias("base").await;
    let ensure_alias = || m.ensure_session_sandbox("tenant", "session", None, Some("base"));
    let (_, first) = ensure_alias().await.unwrap();
    let (_, second) = ensure_alias().await.unwrap();
    assert_eq!(first.sandbox_id, second.sandbox_id);
    assert_eq!(second.template_id, "tpl-original");
    assert!(m
        .ensure_session_sandbox("tenant", "session", None, Some("different"))
        .await
        .is_err());
    remote
        .lock()
        .await
        .sandboxes
        .get_mut(&first.sandbox_id)
        .unwrap()
        .template_id = "tpl-replaced".into();
    assert!(ensure_alias().await.is_err());
    let state = remote.lock().await;
    assert_eq!((state.create_calls, state.delete_calls), (1, 0));
}

#[tokio::test]
async fn missing_vault_token_or_cold_pod_must_not_reuse() {
    let c = setup(false).await;
    assert!(!c.vault.tokens.lock().unwrap().is_empty());
    c.vault.tokens.lock().unwrap().clear();
    assert_ne!(ensure(&c.manager).await.unwrap(), c.id);
    let c = setup(true).await;
    let other = manager(c.cube.clone(), &c.pg, &c.vault, "pod-b");
    assert!(ensure(&other).await.is_err());
    c.manager.detach_local_leases_only().await;
    assert_ne!(ensure(&other).await.unwrap(), c.id);
}

#[tokio::test]
async fn changed_lease_or_reacquisition_never_authorizes_original_tokenless_instance() {
    let c = setup(true).await;
    c.pg.lock().unwrap().leases.clear();
    let mut req = fs_read_req("/workspace/sample");
    req.no_auto_provision = true;
    assert!(c
        .manager
        .fs_op_for_session("tenant", Some("session"), req)
        .await
        .is_err());
    assert_ne!(ensure(&c.manager).await.unwrap(), c.id);
}

#[tokio::test]
async fn tokenless_reuse_rejects_hydration_and_configuration_changes() {
    let c = setup(true).await;
    let cached = c.cube.get_sandbox(&c.id).await.unwrap().unwrap();
    c.cube.register_external_instance(cached).unwrap();
    assert!(ensure(&c.manager).await.is_err());
    let c = setup(true).await;
    let mut changed = c.cube.config();
    changed.process_user = "other".into();
    c.cube.reconfigure(changed).unwrap();
    assert!(ensure(&c.manager).await.is_err());
}

#[tokio::test]
async fn tokenless_remote_identity_and_mounts_are_mandatory() {
    for field in [
        "agistack_tenant",
        "agistack_session",
        "agistack_project",
        "agistack_workspace_id",
        "agistack_volume_id",
        "agistack_create_intent_id",
        "agistack_lease_epoch",
        "agistack_access_mode",
        "id",
        "template",
        "mount",
    ] {
        let c = setup(true).await;
        {
            let mut remote = c.remote.lock().await;
            let sbx = remote.sandboxes.get_mut(&c.id).unwrap();
            match field {
                "id" => sbx.sandbox_id = "other".into(),
                "template" => sbx.template_id.clear(),
                "mount" => sbx.mounts[0]["readOnly"] = serde_json::json!(true),
                _ => {
                    sbx.metadata.remove(field);
                }
            }
        }
        assert!(ensure(&c.manager).await.is_err(), "{field}");
        assert_eq!(c.remote.lock().await.delete_calls, 0);
    }
}

#[tokio::test]
async fn tokenless_reuse_requires_live_writer_binding_and_matching_workspace() {
    for field in ["reader", "provider", "state", "volume", "owner"] {
        let c = setup(true).await;
        {
            let mut pg = c.pg.lock().unwrap();
            let workspace = pg.workspaces.values_mut().next().unwrap();
            match field {
                "provider" => workspace.provider_id = "other".into(),
                "state" => workspace.active_sandbox_state = Some("paused".into()),
                "volume" => workspace.cube_volume_id = Some("other".into()),
                "reader" => {
                    pg.bindings.values_mut().next().unwrap().access_mode = "read_only".into()
                }
                "owner" => pg.leases.values_mut().next().unwrap().0 = "other".into(),
                _ => unreachable!(),
            }
        }
        assert!(ensure(&c.manager).await.is_err(), "{field}");
        let state = c.remote.lock().await;
        assert_eq!((state.create_calls, state.delete_calls), (1, 0));
    }
}

#[tokio::test]
async fn cold_manager_cannot_adopt_tokenless_sandbox_even_with_same_replica_id_and_provider_cache()
{
    let c = setup(true).await;
    let cold = manager(c.cube.clone(), &c.pg, &c.vault, "pod-a");
    assert_ne!(ensure(&cold).await.unwrap(), c.id);
}
