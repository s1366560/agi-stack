//! Regression tests for C1: tenant-scoped attachment listing, downloading,
//! turn content block injection, and image offload authority across session-ID reuse
//! (both in-memory tenant-scoped store and real PostgreSQL 16 `PgAttachmentMetadataStore`).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use agistack_core::agent::loop_driver::{ModelStepOutput, SurfaceModelPort};
use agistack_core::agent::session::{
    ContentBlock, DerivedModelMessage, EpochHeader, SessionPersistencePort,
};
use agistack_core::ports::CoreResult;
use agistack_harness::{
    AttachmentMeta, AttachmentStorePort, HarnessConfig, HarnessRuntime, PermissionPreset,
};
use agistack_plugins::PluginManager;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::HostKernel;
use agistack_storage_pg::{PgAttachmentMetadataStore, PgStore, StoredPgAttachment};
use agistack_storage_sqlite::SqliteStore;
use base64::Engine;
use serde_json::json;

use super::{call_route, make_principal};
use crate::plugins::agent_runtime::{AgentRuntimeFactory, AGENT_RUNTIME_PLUGIN_ID};
use crate::plugins::test_support::TestLlmCapabilityFactory;
use agistack_llm_router::LLM_PLUGIN_ID;

/// Capturing model recording every derived message sent to the model so tests
/// can prove cross-tenant attachment bytes are NEVER injected into prompt blocks.
#[derive(Default)]
struct CapturingModel {
    seen_texts: RwLock<Vec<String>>,
}

impl CapturingModel {
    fn captured(&self) -> String {
        self.seen_texts.read().unwrap().join("\n")
    }
}

#[async_trait::async_trait]
impl SurfaceModelPort for CapturingModel {
    async fn generate_step(
        &self,
        _header: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let mut guard = self.seen_texts.write().unwrap();
        for m in messages {
            for b in &m.content {
                match b {
                    ContentBlock::Text { text } => guard.push(text.clone()),
                    ContentBlock::ImageRef { media_id, .. } => {
                        guard.push(format!("image:{media_id}"));
                    }
                    _ => {}
                }
            }
        }
        Ok(ModelStepOutput {
            content: vec![ContentBlock::Text { text: "ack".into() }],
            tool_calls: vec![],
            stream: vec![],
            usage: None,
            stop_reason: None,
            resolved_route: None,
        })
    }
}

/// Tenant-aware in-memory `AttachmentStorePort` mirroring `PgS3AttachmentAdapter`
/// semantics: unscoped methods ignore `tenant_id`, while `*_for_tenant` methods
/// strictly filter by `tenant_id`.
type StoredAttachmentRow = (String, AttachmentMeta, Vec<u8>);

#[derive(Default)]
struct TenantScopedMemAttachments {
    rows: RwLock<BTreeMap<String, StoredAttachmentRow>>,
}

impl TenantScopedMemAttachments {
    fn next_id() -> String {
        format!("att-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
    }
}

impl AttachmentStorePort for TenantScopedMemAttachments {
    fn save_bytes(
        &self,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        self.save_bytes_for_tenant("default", session_id, filename, mime_type, bytes)
    }

    fn save_bytes_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        let id = Self::next_id();
        let meta = AttachmentMeta {
            id: id.clone(),
            session_id: session_id.to_string(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            byte_size: bytes.len() as u64,
            sha256: "deadbeef".into(),
            created_at_ms: chrono::Utc::now().timestamp_millis(),
        };
        self.rows.write().unwrap().insert(
            id,
            (tenant_id.trim().to_string(), meta.clone(), bytes.to_vec()),
        );
        Ok(meta)
    }

    fn get_meta(&self, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        Ok(self.rows.read().unwrap().get(id).map(|(_, m, _)| m.clone()))
    }

    fn get_meta_for_tenant(&self, tenant_id: &str, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .get(id)
            .filter(|(t, _, _)| t == tenant_id.trim())
            .map(|(_, m, _)| m.clone()))
    }

    fn read_bytes(&self, id: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .get(id)
            .map(|(_, m, b)| (m.clone(), b.clone())))
    }

    fn read_bytes_for_tenant(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .get(id)
            .filter(|(t, _, _)| t == tenant_id.trim())
            .map(|(_, m, b)| (m.clone(), b.clone())))
    }

    fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<AttachmentMeta>> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .values()
            .filter(|(_, m, _)| m.session_id == session_id)
            .map(|(_, m, _)| m.clone())
            .collect())
    }

    fn list_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<AttachmentMeta>> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .values()
            .filter(|(t, m, _)| t == tenant_id.trim() && m.session_id == session_id)
            .map(|(_, m, _)| m.clone())
            .collect())
    }

    fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .get(media_id)
            .is_some_and(|(_, m, _)| m.session_id == session_id))
    }

    fn exists_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        Ok(self
            .rows
            .read()
            .unwrap()
            .get(media_id)
            .is_some_and(|(t, m, _)| t == tenant_id.trim() && m.session_id == session_id))
    }
}

/// Real PostgreSQL 16 `PgAttachmentMetadataStore` + in-memory blob map adapter for end-to-end
/// `AttachmentStorePort` tests against real PostgreSQL without requiring S3/MinIO.
struct PgAttachmentTestAdapter {
    meta: PgAttachmentMetadataStore,
    blobs: RwLock<BTreeMap<String, Vec<u8>>>,
}

impl PgAttachmentTestAdapter {
    fn to_meta(a: StoredPgAttachment) -> AttachmentMeta {
        AttachmentMeta {
            id: a.id,
            session_id: a.session_id,
            filename: a.filename,
            mime_type: a.mime_type,
            byte_size: a.byte_size,
            sha256: a.sha256,
            created_at_ms: a.created_at_ms,
        }
    }

    fn run_async<F, T>(fut: F) -> T
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
    }
}

impl AttachmentStorePort for PgAttachmentTestAdapter {
    fn save_bytes(
        &self,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        self.save_bytes_for_tenant("default", session_id, filename, mime_type, bytes)
    }

    fn save_bytes_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        let id = format!("att-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let key = format!("mem-s3/{id}");
        self.blobs
            .write()
            .unwrap()
            .insert(key.clone(), bytes.to_vec());
        let record = StoredPgAttachment {
            id,
            session_id: session_id.to_string(),
            filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            byte_size: bytes.len() as u64,
            sha256: "deadbeef".into(),
            object_key: key,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            tenant_id: Some(tenant_id.to_string()),
        };
        let store = self.meta.clone();
        let tid = tenant_id.to_string();
        let rec_clone = record.clone();
        Self::run_async(async move { store.insert_for_tenant(Some(&tid), &rec_clone).await })?;
        Ok(Self::to_meta(record))
    }

    fn get_meta(&self, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        let (store, id) = (self.meta.clone(), id.to_string());
        Self::run_async(async move { Ok(store.get_meta(&id).await?.map(Self::to_meta)) })
    }

    fn get_meta_for_tenant(&self, tenant_id: &str, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        let (store, tid, id) = (self.meta.clone(), tenant_id.to_string(), id.to_string());
        Self::run_async(async move {
            Ok(store
                .get_meta_for_tenant(&tid, &id)
                .await?
                .map(Self::to_meta))
        })
    }

    fn read_bytes(&self, id: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        let (store, id) = (self.meta.clone(), id.to_string());
        let Some(meta) = Self::run_async(async move { store.get_meta(&id).await })? else {
            return Ok(None);
        };
        let bytes = self
            .blobs
            .read()
            .unwrap()
            .get(&meta.object_key)
            .cloned()
            .unwrap_or_default();
        Ok(Some((Self::to_meta(meta), bytes)))
    }

    fn read_bytes_for_tenant(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        let (store, tid, id) = (self.meta.clone(), tenant_id.to_string(), id.to_string());
        let Some(meta) =
            Self::run_async(async move { store.get_meta_for_tenant(&tid, &id).await })?
        else {
            return Ok(None);
        };
        let bytes = self
            .blobs
            .read()
            .unwrap()
            .get(&meta.object_key)
            .cloned()
            .unwrap_or_default();
        Ok(Some((Self::to_meta(meta), bytes)))
    }

    fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<AttachmentMeta>> {
        let (store, sid) = (self.meta.clone(), session_id.to_string());
        Self::run_async(async move {
            Ok(store
                .list_for_session(&sid)
                .await?
                .into_iter()
                .map(Self::to_meta)
                .collect())
        })
    }

    fn list_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<AttachmentMeta>> {
        let (store, tid, sid) = (
            self.meta.clone(),
            tenant_id.to_string(),
            session_id.to_string(),
        );
        Self::run_async(async move {
            Ok(store
                .list_for_session_for_tenant(&tid, &sid)
                .await?
                .into_iter()
                .map(Self::to_meta)
                .collect())
        })
    }

    fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool> {
        let (store, sid, mid) = (
            self.meta.clone(),
            session_id.to_string(),
            media_id.to_string(),
        );
        Self::run_async(async move { store.exists_for_session(&sid, &mid).await })
    }

    fn exists_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        let (store, tid, sid, mid) = (
            self.meta.clone(),
            tenant_id.to_string(),
            session_id.to_string(),
            media_id.to_string(),
        );
        Self::run_async(async move { store.exists_for_session_for_tenant(&tid, &sid, &mid).await })
    }
}

async fn run_session_reuse_attachment_isolation_scenario(
    persistence: Arc<dyn SessionPersistencePort>,
    attachments: Arc<dyn AttachmentStorePort>,
) {
    let dir = std::env::temp_dir().join(format!("agistack-att-c1-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let model = Arc::new(CapturingModel::default());
    let kernel = HostKernel::new("cloud");
    kernel.events().set_emit_spawner(|f| {
        tokio::spawn(f);
    });
    let harness = HarnessRuntime::new(
        HarnessConfig {
            default_permission_preset: PermissionPreset::FullAccess,
            default_tool_timeout_ms: 30_000,
            ..HarnessConfig::default()
        },
        persistence,
        Arc::clone(&model) as Arc<dyn SurfaceModelPort>,
    )
    .with_event_bus(kernel.events().clone())
    .with_attachments(Arc::clone(&attachments))
    .into_arc();

    let pm = PluginManager::new(
        "cloud",
        &dir,
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm.register_native_plugin(TestLlmCapabilityFactory::passthrough());
    pm.register_native_plugin(Arc::new(AgentRuntimeFactory::new(
        Arc::clone(&harness),
        "full_access".into(),
    )));
    pm.bootstrap_all(&[LLM_PLUGIN_ID.into(), AGENT_RUNTIME_PLUGIN_ID.into()])
        .await;

    let tenant_a = make_principal("tenant-a", "member");
    let tenant_b = make_principal("tenant-b", "member");
    let superadmin = make_principal("default", "superadmin");
    let sid = "s1-reuse-c1";

    // 1. Tenant A creates session `s1` and uploads a confidential text attachment `att-a`.
    assert!(harness
        .create_session_header_if_absent_for_tenant(sid, "tenant-a", None, None, None)
        .await
        .unwrap());
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"TOP_SECRET_TENANT_A_PAYLOAD");
    let (st_up, up_val) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/attachments"),
        BTreeMap::new(),
        tenant_a.clone(),
        Some(json!({
            "filename": "secret.txt",
            "mime_type": "text/plain",
            "data_base64": b64,
        })),
    )
    .await;
    assert_eq!(st_up, 200);
    let att_a = up_val["id"].as_str().unwrap().to_string();

    // 2. Tenant A deletes `s1`; Tenant B creates a brand-new session with the exact same ID `s1`.
    let (st_del, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "DELETE",
        &format!("/sessions/{sid}"),
        BTreeMap::new(),
        tenant_a.clone(),
        None,
    )
    .await;
    assert_eq!(st_del, 200);
    assert!(harness
        .create_session_header_if_absent_for_tenant(sid, "tenant-b", None, None, None)
        .await
        .unwrap());

    // 3. Tenant B listing `GET /sessions/s1/attachments` MUST NOT see `att-a`!
    let (st_list, list_val) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/sessions/{sid}/attachments"),
        BTreeMap::new(),
        tenant_b.clone(),
        None,
    )
    .await;
    assert_eq!(st_list, 200);
    assert!(
        list_val.as_array().unwrap().is_empty(),
        "Tenant B must NOT list Tenant A's orphaned attachment on reused session_id: {list_val}"
    );

    // 4. Tenant B calling `GET /attachments/{att_a}` MUST get 404 (not 200 and not 403 oracle!).
    let (st_dl_b, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/attachments/{att_a}"),
        BTreeMap::new(),
        tenant_b.clone(),
        None,
    )
    .await;
    let (st_dl_missing, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        "/attachments/att-does-not-exist",
        BTreeMap::new(),
        tenant_b.clone(),
        None,
    )
    .await;
    assert_eq!(
        st_dl_b, 404,
        "Tenant B must receive 404 (no exfiltration and no 403-vs-404 oracle)"
    );
    assert_eq!(st_dl_b, st_dl_missing);

    // 5. Platform superadmin can still retrieve `att-a` when authorized.
    let (st_dl_sa, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/attachments/{att_a}"),
        BTreeMap::new(),
        superadmin.clone(),
        None,
    )
    .await;
    assert_eq!(st_dl_sa, 200);

    // 6. Tenant B sending a turn referencing `att-a` MUST NOT inject Tenant A's attachment bytes!
    let (st_msg, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/messages"),
        BTreeMap::new(),
        tenant_b.clone(),
        Some(json!({
            "message": "summarize my file",
            "attachment_ids": [att_a],
        })),
    )
    .await;
    assert_eq!(st_msg, 200);
    // Allow background turn dispatch to execute and check captured prompt contents.
    for _ in 0..40 {
        if model.captured().contains("summarize my file") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let seen = model.captured();
    assert!(
        seen.contains("summarize my file"),
        "expected Tenant B turn prompt to execute; seen={seen}"
    );
    assert!(
        !seen.contains("TOP_SECRET_TENANT_A_PAYLOAD"),
        "Tenant B turn prompt MUST NOT inject Tenant A's attachment bytes! seen={seen}"
    );

    // 6b. LocalImageOffloadAuthority::for_tenant permits Tenant A and denies Tenant B on reused `s1`.
    use agistack_core::agent::image_offload::ImageOffloadAuthority;
    use agistack_harness::LocalImageOffloadAuthority;
    let auth_a = LocalImageOffloadAuthority::for_tenant(Arc::clone(&attachments), "tenant-a");
    let auth_b = LocalImageOffloadAuthority::for_tenant(Arc::clone(&attachments), "tenant-b");
    assert!(
        auth_a.permits(sid, "gen", &att_a).await.unwrap(),
        "Tenant A offload authority should still recognize its own attachment"
    );
    assert!(
        !auth_b.permits(sid, "gen", &att_a).await.unwrap(),
        "Tenant B offload authority MUST deny Tenant A's attachment on reused session_id"
    );

    // 7. Tenant B uploading its own attachment under `s1` can list and download it cleanly.
    let b64_b = base64::engine::general_purpose::STANDARD.encode(b"TENANT_B_OWN_DATA");
    let (st_up_b, up_b) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "POST",
        &format!("/sessions/{sid}/attachments"),
        BTreeMap::new(),
        tenant_b.clone(),
        Some(json!({
            "filename": "own.txt",
            "mime_type": "text/plain",
            "data_base64": b64_b,
        })),
    )
    .await;
    assert_eq!(st_up_b, 200);
    let att_b = up_b["id"].as_str().unwrap().to_string();
    let (st_list_b2, list_b2) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/sessions/{sid}/attachments"),
        BTreeMap::new(),
        tenant_b.clone(),
        None,
    )
    .await;
    assert_eq!(st_list_b2, 200);
    let ids: Vec<&str> = list_b2
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert_eq!(ids, vec![att_b.as_str()]);
    let (st_dl_own, _) = call_route(
        &kernel,
        AGENT_RUNTIME_PLUGIN_ID,
        "GET",
        &format!("/attachments/{att_b}"),
        BTreeMap::new(),
        tenant_b,
        None,
    )
    .await;
    assert_eq!(st_dl_own, 200);

    kernel.dispose().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn c1_attachment_session_reuse_cannot_exfiltrate_or_inject_in_memory() {
    let sqlite = SqliteStore::open_in_memory().unwrap();
    let persistence: Arc<dyn SessionPersistencePort> = Arc::new(sqlite.sessions());
    let attachments: Arc<dyn AttachmentStorePort> = Arc::new(TenantScopedMemAttachments::default());
    run_session_reuse_attachment_isolation_scenario(persistence, attachments).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires TEST_DATABASE_URL pointing to PostgreSQL"]
async fn c1_attachment_session_reuse_cannot_exfiltrate_or_inject_in_pg16() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL"))
    else {
        return;
    };
    let pg = PgStore::connect(&url, 6).await.expect("connect pg");
    pg.migrate().await.expect("migrate pg");
    let proj = format!(
        "c1-proj-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..10]
    );
    let persistence: Arc<dyn SessionPersistencePort> = Arc::new(pg.multi_tenant_sessions(&proj));
    let attachments: Arc<dyn AttachmentStorePort> = Arc::new(PgAttachmentTestAdapter {
        meta: pg.attachments(&proj),
        blobs: RwLock::new(BTreeMap::new()),
    });
    run_session_reuse_attachment_isolation_scenario(persistence, attachments).await;
}
