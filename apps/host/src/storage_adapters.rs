//! Storage adapters and trait bridges for `agistack-host`:
//! dynamic per-tenant memory/vector resolution (`TenantMemoryResolver`),
//! PG `spill_reservations` <-> `S3SpillStore` ledger adapter, and `StorageBundle`.

use std::sync::Arc;

use agistack_admin_contracts::{AdminTenantStatus, QuotaDimension};
use agistack_api::ws_ticket::WsTicketBackend;
use agistack_core::agent::session::SessionPersistencePort;
use agistack_core::agent::session_lease::SessionLeasePort;
use agistack_core::agent::spill::SpillStorePort;
use agistack_core::ports::{
    CoreError, CoreResult, GraphStore, MemoryRepository, ProjectionCheckpointPort, VectorIndexPort,
};
pub use agistack_guest_adapters::SessionDocuments;
use agistack_harness::{
    AttachmentMeta, AttachmentStorePort, AuditEntry, AuditPersistencePort, DurableInboxEntry,
    DurableInboxPort,
};
use agistack_llm::ImageBlobResolver;
use agistack_runtime::{PrincipalContext, ScopedStoragePort};
use agistack_saas_governance::{
    GovernanceError, PgPlatformAuthStore, PgQuotaLedger, PlatformAuthStore, QuotaLedger,
    ReserveOutcome, ReserveQuotaInput, DEFAULT_SHORT_RESERVATION_TTL_MS,
};
use agistack_storage_pg::{
    PgAttachmentMetadataStore, PgAuditStore, PgDurableInboxStore, PgStore, PgWsTicketStore,
    StoredPgAttachment, StoredPgAuditRow,
};
use agistack_storage_s3::S3AttachmentBlobStore;
use async_trait::async_trait;
use base64::Engine;

#[path = "storage_adapters_spill.rs"]
mod spill;
pub use spill::{PgSpillQuotaAdapter, PgSpillReservationAdapter};

pub use agistack_memory_graph_contracts::storage::{
    StaticTenantGraphResolver, StaticTenantMemoryResolver, TenantGraphResolver,
    TenantMemoryResolver,
};

/// Execute an async PostgreSQL/S3 future from synchronous port traits cleanly without
/// stalling Tokio multi-thread workers or panicking on current-thread test runtimes.
pub(crate) fn block_on_cloud_io<F, T>(fut: F) -> T
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(fut))
        }
        Ok(handle) => std::thread::scope(|scope| {
            scope
                .spawn(move || handle.block_on(fut))
                .join()
                .expect("cloud io bridge thread panicked")
        }),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build ephemeral cloud io runtime");
            rt.block_on(fut)
        }
    }
}

/// Bridges PostgreSQL [`PgWsTicketStore`] into [`WsTicketBackend`] for cross-replica WS/SSE tickets.
#[derive(Clone)]
pub struct PgWsTicketBackend {
    store: PgWsTicketStore,
}

impl PgWsTicketBackend {
    pub fn new(store: PgWsTicketStore) -> Self {
        Self { store }
    }
}

impl WsTicketBackend for PgWsTicketBackend {
    fn store_ticket(
        &self,
        ticket_hash: &str,
        principal: &PrincipalContext,
        expires_at_ms: i64,
    ) -> Result<(), String> {
        let store = self.store.clone();
        let hash = ticket_hash.to_string();
        let principal_json = serde_json::to_value(principal)
            .map_err(|e| format!("serialize ws ticket principal: {e}"))?;
        block_on_cloud_io(async move {
            store
                .insert(&hash, &principal_json, expires_at_ms)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn consume_ticket(&self, ticket_hash: &str, now_ms: i64) -> Option<PrincipalContext> {
        let store = self.store.clone();
        let hash = ticket_hash.to_string();
        let val =
            block_on_cloud_io(async move { store.consume(&hash, now_ms).await.ok().flatten() })?;
        serde_json::from_value(val).ok()
    }

    fn store_ticket_with_session(
        &self,
        ticket_hash: &str,
        resolved: &agistack_api::state::ResolvedPrincipal,
        expires_at_ms: i64,
    ) -> Result<(), String> {
        let store = self.store.clone();
        let hash = ticket_hash.to_string();
        let payload = serde_json::to_value(resolved)
            .map_err(|e| format!("serialize ws ticket principal: {e}"))?;
        block_on_cloud_io(async move {
            store
                .insert(&hash, &payload, expires_at_ms)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn consume_ticket_with_session(
        &self,
        ticket_hash: &str,
        now_ms: i64,
    ) -> Option<agistack_api::state::ResolvedPrincipal> {
        let store = self.store.clone();
        let hash = ticket_hash.to_string();
        let val =
            block_on_cloud_io(async move { store.consume(&hash, now_ms).await.ok().flatten() })?;
        serde_json::from_value(val).ok()
    }
}

/// Bridges S3 content-addressed blobs + PostgreSQL metadata into both
/// [`AttachmentStorePort`] and [`ImageBlobResolver`] for Cloud PG+S3 mode.
#[derive(Clone)]
pub struct PgS3AttachmentAdapter {
    meta: PgAttachmentMetadataStore,
    blobs: S3AttachmentBlobStore,
    quota: Option<(PgPlatformAuthStore, PgQuotaLedger)>,
}

impl PgS3AttachmentAdapter {
    pub fn new(meta: PgAttachmentMetadataStore, blobs: S3AttachmentBlobStore) -> Self {
        Self {
            meta,
            blobs,
            quota: None,
        }
    }

    pub fn with_quota(mut self, pg: &PgStore) -> Self {
        let pool = pg.pool().clone();
        self.quota = Some((
            PgPlatformAuthStore::new(pool.clone()),
            PgQuotaLedger::new(pool),
        ));
        self
    }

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

    fn save_bytes_inner(
        &self,
        explicit_tenant: Option<&str>,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        let meta_store = self.meta.clone();
        let blob_store = self.blobs.clone();
        let quota = self.quota.clone();
        let explicit_tenant = explicit_tenant
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let session_id = session_id.to_string();
        let safe_name = sanitize_cloud_filename(filename);
        let mime = if mime_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            mime_type.trim().to_string()
        };
        let owned = bytes.to_vec();
        let byte_size = owned.len() as u64;
        let created_at_ms = chrono::Utc::now().timestamp_millis();
        block_on_cloud_io(async move {
            let tenant_id = match explicit_tenant {
                Some(t) => t,
                None => meta_store
                    .resolve_session_tenant(&session_id)
                    .await?
                    .unwrap_or_else(|| "default".to_string()),
            };
            let quota_res = if byte_size > 0 {
                if let Some((ref auth, ref ledger)) = quota {
                    ensure_storage_tenant_active(auth, &tenant_id).await?;
                    let idem = format!(
                        "att:{tenant_id}:{session_id}:{}",
                        uuid::Uuid::new_v4().simple()
                    );
                    let res = reserve_storage_bytes_pg(
                        ledger,
                        &tenant_id,
                        byte_size,
                        &format!("attachment:{session_id}:{safe_name}"),
                        &idem,
                    )
                    .await?;
                    Some(res)
                } else {
                    None
                }
            } else {
                None
            };

            let persist_res: CoreResult<AttachmentMeta> = async {
                let (sha256, object_key) = blob_store.put_blob(&owned, &mime).await?;
                let record = StoredPgAttachment {
                    id: format!("att-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]),
                    session_id,
                    filename: safe_name,
                    mime_type: mime,
                    byte_size,
                    sha256,
                    object_key,
                    created_at_ms,
                    tenant_id: Some(tenant_id.clone()),
                };
                meta_store
                    .insert_for_tenant(Some(tenant_id.as_str()), &record)
                    .await?;
                Ok(Self::to_meta(record))
            }
            .await;

            match persist_res {
                Ok(meta) => {
                    if let (Some((_, ref ledger)), Some(ref res_id)) = (&quota, &quota_res) {
                        let _ = ledger.commit_reservation(res_id).await;
                    }
                    Ok(meta)
                }
                Err(err) => {
                    if let (Some((_, ref ledger)), Some(ref res_id)) = (&quota, &quota_res) {
                        let _ = ledger.release_reservation(res_id).await;
                    }
                    Err(err)
                }
            }
        })
    }
}

async fn ensure_storage_tenant_active(
    auth: &PgPlatformAuthStore,
    tenant_id: &str,
) -> CoreResult<()> {
    match auth.get_tenant(tenant_id).await {
        Ok(Some(t)) if t.status == AdminTenantStatus::Active => Ok(()),
        Ok(Some(t)) => Err(CoreError::Harness(format!(
            "TENANT_SUSPENDED: tenant '{tenant_id}' is {}",
            t.status.as_str()
        ))),
        Ok(None) => Err(CoreError::Harness(format!(
            "TENANT_SUSPENDED: tenant '{tenant_id}' is unavailable"
        ))),
        Err(err) => Err(CoreError::Storage(format!(
            "tenant status check failed: {err}"
        ))),
    }
}

async fn reserve_storage_bytes_pg(
    ledger: &PgQuotaLedger,
    tenant_id: &str,
    byte_len: u64,
    resource_ref: &str,
    idempotency_key: &str,
) -> CoreResult<String> {
    match ledger
        .reserve(ReserveQuotaInput {
            tenant_id: tenant_id.to_string(),
            dimension: QuotaDimension::StorageBytes,
            amount: byte_len,
            resource_ref: resource_ref.to_string(),
            idempotency_key: idempotency_key.to_string(),
            ttl_ms: DEFAULT_SHORT_RESERVATION_TTL_MS,
        })
        .await
    {
        Ok(ReserveOutcome::Reserved(r) | ReserveOutcome::IdempotentReplay(r)) => {
            Ok(r.reservation_id)
        }
        Err(GovernanceError::QuotaExceeded {
            tenant_id,
            dimension,
            current,
            requested,
            limit,
        }) => Err(CoreError::TurnQuotaExceeded(format!(
            "tenant '{tenant_id}' exceeded '{}' quota (current={current}, requested={requested}, limit={limit})",
            dimension.as_str()
        ))),
        Err(GovernanceError::NotFound(_)) => Err(CoreError::Harness(format!(
            "TENANT_SUSPENDED: tenant '{tenant_id}' is unavailable"
        ))),
        Err(err) => Err(CoreError::Storage(format!(
            "storage quota reservation failed: {err}"
        ))),
    }
}

fn sanitize_cloud_filename(name: &str) -> String {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment.bin")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .take(160)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "attachment.bin".to_string()
    } else {
        cleaned
    }
}

impl AttachmentStorePort for PgS3AttachmentAdapter {
    fn save_bytes(
        &self,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        self.save_bytes_inner(None, session_id, filename, mime_type, bytes)
    }

    fn save_bytes_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CoreResult<AttachmentMeta> {
        self.save_bytes_inner(Some(tenant_id), session_id, filename, mime_type, bytes)
    }

    fn get_meta(&self, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        let meta_store = self.meta.clone();
        let id = id.to_string();
        block_on_cloud_io(async move { Ok(meta_store.get_meta(&id).await?.map(Self::to_meta)) })
    }

    fn get_meta_for_tenant(&self, tenant_id: &str, id: &str) -> CoreResult<Option<AttachmentMeta>> {
        let (meta_store, tid, id) = (self.meta.clone(), tenant_id.to_string(), id.to_string());
        block_on_cloud_io(async move {
            Ok(meta_store
                .get_meta_for_tenant(&tid, &id)
                .await?
                .map(Self::to_meta))
        })
    }

    fn read_bytes(&self, id: &str) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        let (meta_store, blob_store, id) = (self.meta.clone(), self.blobs.clone(), id.to_string());
        block_on_cloud_io(async move {
            let Some(meta) = meta_store.get_meta(&id).await? else {
                return Ok(None);
            };
            let Some(bytes) = blob_store.get_blob(&meta.object_key).await? else {
                return Err(CoreError::Storage(format!(
                    "S3 attachment blob missing for key '{}'",
                    meta.object_key
                )));
            };
            Ok(Some((Self::to_meta(meta), bytes)))
        })
    }

    fn read_bytes_for_tenant(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> CoreResult<Option<(AttachmentMeta, Vec<u8>)>> {
        let (meta_store, blob_store) = (self.meta.clone(), self.blobs.clone());
        let (tid, id) = (tenant_id.to_string(), id.to_string());
        block_on_cloud_io(async move {
            let Some(meta) = meta_store.get_meta_for_tenant(&tid, &id).await? else {
                return Ok(None);
            };
            let Some(bytes) = blob_store.get_blob(&meta.object_key).await? else {
                return Err(CoreError::Storage(format!(
                    "S3 attachment blob missing for key '{}'",
                    meta.object_key
                )));
            };
            Ok(Some((Self::to_meta(meta), bytes)))
        })
    }

    fn list_for_session(&self, session_id: &str) -> CoreResult<Vec<AttachmentMeta>> {
        let (meta_store, sid) = (self.meta.clone(), session_id.to_string());
        block_on_cloud_io(async move {
            Ok(meta_store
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
        let (meta_store, tid, sid) = (
            self.meta.clone(),
            tenant_id.to_string(),
            session_id.to_string(),
        );
        block_on_cloud_io(async move {
            Ok(meta_store
                .list_for_session_for_tenant(&tid, &sid)
                .await?
                .into_iter()
                .map(Self::to_meta)
                .collect())
        })
    }

    fn exists_for_session(&self, session_id: &str, media_id: &str) -> CoreResult<bool> {
        let (meta_store, sid, mid) = (
            self.meta.clone(),
            session_id.to_string(),
            media_id.to_string(),
        );
        block_on_cloud_io(async move { meta_store.exists_for_session(&sid, &mid).await })
    }

    fn exists_for_session_for_tenant(
        &self,
        tenant_id: &str,
        session_id: &str,
        media_id: &str,
    ) -> CoreResult<bool> {
        let (meta_store, tid, sid, mid) = (
            self.meta.clone(),
            tenant_id.to_string(),
            session_id.to_string(),
            media_id.to_string(),
        );
        block_on_cloud_io(async move {
            meta_store
                .exists_for_session_for_tenant(&tid, &sid, &mid)
                .await
        })
    }
}

impl ImageBlobResolver for PgS3AttachmentAdapter {
    fn resolve_image_base64(&self, media_id: &str) -> CoreResult<Option<(String, String)>> {
        let Some((meta, bytes)) = self.read_bytes(media_id)? else {
            return Ok(None);
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(Some((meta.mime_type, encoded)))
    }
}

/// Bridges PostgreSQL [`PgAuditStore`] into [`AuditPersistencePort`] for multi-replica Cloud mode.
#[derive(Clone)]
pub struct PgAuditAdapter {
    store: PgAuditStore,
}

impl PgAuditAdapter {
    pub fn new(store: PgAuditStore) -> Self {
        Self { store }
    }
}

impl AuditPersistencePort for PgAuditAdapter {
    fn save_audit_entry(&self, entry: &AuditEntry) -> CoreResult<()> {
        let store = self.store.clone();
        let tenant_id = entry
            .payload
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let row = StoredPgAuditRow {
            id: entry.id.clone(),
            kind: entry.kind.clone(),
            session_id: entry.session_id.clone(),
            agent_id: (!entry.agent_id.is_empty()).then(|| entry.agent_id.clone()),
            tool_name: (!entry.tool_name.is_empty()).then(|| entry.tool_name.clone()),
            verdict: entry.verdict.clone(),
            rationale: entry.rationale.clone(),
            latency_ms: entry.latency_ms,
            payload_json: entry.payload.clone(),
            created_at_ms: entry.created_at_ms,
            tenant_id,
        };
        block_on_cloud_io(async move { store.insert(&row).await })
    }

    fn load_audit_entries(&self, limit: usize) -> CoreResult<Vec<AuditEntry>> {
        let store = self.store.clone();
        block_on_cloud_io(async move {
            Ok(store
                .list_recent(limit)
                .await?
                .into_iter()
                .map(|r| AuditEntry {
                    id: r.id,
                    kind: r.kind,
                    session_id: r.session_id,
                    agent_id: r.agent_id.unwrap_or_default(),
                    tool_name: r.tool_name.unwrap_or_default(),
                    verdict: r.verdict,
                    rationale: r.rationale,
                    latency_ms: r.latency_ms,
                    payload: r.payload_json,
                    created_at_ms: r.created_at_ms,
                })
                .collect())
        })
    }
}

/// Bridges PostgreSQL [`PgDurableInboxStore`] into [`DurableInboxPort`] for Cloud PG+S3 mode.
#[derive(Clone)]
pub struct PgDurableInboxAdapter {
    inner: PgDurableInboxStore,
}

impl PgDurableInboxAdapter {
    pub fn new(inner: PgDurableInboxStore) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl DurableInboxPort for PgDurableInboxAdapter {
    async fn put(&self, entry: &DurableInboxEntry) -> CoreResult<()> {
        let payload = serde_json::to_value(entry).map_err(|e| {
            agistack_core::ports::CoreError::Storage(format!(
                "serialize pg durable inbox entry: {e}"
            ))
        })?;
        self.inner
            .put(
                &entry.key,
                &entry.session_id,
                &entry.tenant_id,
                &payload,
                entry.created_at_ms as i64,
            )
            .await
    }

    async fn delete(&self, key: &str) -> CoreResult<bool> {
        self.inner.delete(key).await
    }

    async fn delete_session(&self, session_id: &str) -> CoreResult<()> {
        self.inner.delete_session(session_id).await
    }

    async fn list_all(&self) -> CoreResult<Vec<DurableInboxEntry>> {
        let rows = self.inner.list_all().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            match serde_json::from_value::<DurableInboxEntry>(row.payload_json) {
                Ok(entry) => out.push(entry),
                Err(err) => {
                    tracing::warn!(
                        key = %row.entry_key,
                        error = %err,
                        "skipping corrupt pg durable inbox WAL row during recovery"
                    );
                }
            }
        }
        Ok(out)
    }
}

/// Dynamic multi-tenant PostgreSQL resolver wiring each tenant to its own isolated
/// `PgMemoryStore` (`MemoryRepository` + `VectorIndexPort`).
pub struct PgTenantMemoryResolver {
    pg: PgStore,
}

impl PgTenantMemoryResolver {
    pub fn new(pg: PgStore) -> Self {
        Self { pg }
    }
}

impl TenantMemoryResolver for PgTenantMemoryResolver {
    fn memories_for_tenant(&self, tenant_id: &str) -> Arc<dyn MemoryRepository> {
        Arc::new(self.pg.memories(tenant_id))
    }

    fn vectors_for_tenant(&self, tenant_id: &str) -> Option<Arc<dyn VectorIndexPort>> {
        Some(Arc::new(self.pg.memories(tenant_id)))
    }

    fn superadmin_memories(&self) -> Arc<dyn MemoryRepository> {
        Arc::new(self.pg.multi_tenant_memories())
    }
}

/// Dynamic multi-tenant PostgreSQL resolver wiring each tenant to its own isolated `PgGraphStore`.
pub struct PgTenantGraphResolver {
    pg: PgStore,
}

impl PgTenantGraphResolver {
    pub fn new(pg: PgStore) -> Self {
        Self { pg }
    }
}

impl TenantGraphResolver for PgTenantGraphResolver {
    fn graph_for_tenant(&self, tenant_id: &str) -> Arc<dyn GraphStore> {
        Arc::new(self.pg.graph_store(tenant_id))
    }
}

pub struct StorageBundle {
    pub plugin_documents: Arc<dyn agistack_core::ports::session_document::SessionDocumentStore>,
    pub session_documents: Option<SessionDocuments>,
    pub sessions: Arc<dyn SessionPersistencePort>,
    pub session_leases: Option<Arc<dyn SessionLeasePort>>,
    pub memories: Arc<dyn MemoryRepository>,
    pub memory_resolver: Arc<dyn TenantMemoryResolver>,
    pub graph: Arc<dyn GraphStore>,
    pub graph_resolver: Arc<dyn TenantGraphResolver>,
    pub vectors: Option<Arc<dyn VectorIndexPort>>,
    pub spills: Arc<dyn SpillStorePort>,
    pub projection_checkpoints: Option<Arc<dyn ProjectionCheckpointPort>>,
    pub durable_inbox: Option<Arc<dyn DurableInboxPort>>,
    pub scoped_storage: Option<Arc<dyn ScopedStoragePort>>,
    pub attachments: Option<Arc<dyn AttachmentStorePort>>,
    pub image_resolver: Option<Arc<dyn ImageBlobResolver>>,
    pub audit_persistence: Option<Arc<dyn AuditPersistencePort>>,
    pub ws_ticket_backend: Option<Arc<dyn WsTicketBackend>>,
    pub asset_ticket_backend: Option<Arc<dyn agistack_api::client_tickets::AssetTicketBackend>>,
    pub ui_lease_backend: Option<Arc<dyn agistack_plugins::UiLeaseBackend>>,
    pub tunnel_relay: Option<Arc<dyn agistack_guest_adapters::DeviceTunnelRelayPort>>,
    pub sandbox_quota: Option<Arc<dyn agistack_sandbox_provider::SandboxQuotaPort>>,
    pub workspace_coordinator:
        Option<Arc<dyn agistack_sandbox_provider::WorkspaceCoordinationPort>>,
    pub readiness_check: Option<Arc<dyn agistack_api::state::ReadinessCheck>>,
    pub plugin_artifact_store: Option<agistack_storage_s3::S3PluginArtifactStore>,
    pub s3_key_prefix: Option<String>,
}
