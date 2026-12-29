//! S3 spill reservation ledger and storage-bytes quota adapters backed by PostgreSQL.

use agistack_core::ports::CoreResult;
use agistack_saas_governance::{PgPlatformAuthStore, PgQuotaLedger, QuotaLedger};
use agistack_storage_pg::{
    PgSpillReservation, PgSpillReservationStore, PgSpillReserveOutcome, PgStore,
};
use agistack_storage_s3::{
    SpillQuotaPort, SpillReservation, SpillReservationLedger, SpillReservationOutcome,
};
use async_trait::async_trait;

use super::{ensure_storage_tenant_active, reserve_storage_bytes_pg};

/// Bridge adapting `agistack-storage-pg`'s [`PgSpillReservationStore`] into
/// `agistack-storage-s3`'s [`SpillReservationLedger`] without cross-crate coupling.
pub struct PgSpillReservationAdapter {
    inner: PgSpillReservationStore,
}

impl PgSpillReservationAdapter {
    pub fn new(inner: PgSpillReservationStore) -> Self {
        Self { inner }
    }
}

fn to_pg_reservation(r: &SpillReservation) -> PgSpillReservation {
    PgSpillReservation {
        tenant_id: r.tenant_id.clone(),
        project_id: r.project_id.clone(),
        session_id: r.session_id.clone(),
        spill_id: r.spill_id.clone(),
        object_key: r.object_key.clone(),
        byte_len: r.byte_len,
        sha256_hex: r.sha256_hex.clone(),
        created_at_ms: r.created_at_ms,
    }
}

fn from_pg_reservation(r: PgSpillReservation) -> SpillReservation {
    SpillReservation {
        tenant_id: r.tenant_id,
        project_id: r.project_id,
        session_id: r.session_id,
        spill_id: r.spill_id,
        object_key: r.object_key,
        byte_len: r.byte_len,
        sha256_hex: r.sha256_hex,
        created_at_ms: r.created_at_ms,
    }
}

#[async_trait]
impl SpillReservationLedger for PgSpillReservationAdapter {
    async fn reserve(&self, rec: &SpillReservation) -> CoreResult<SpillReservationOutcome> {
        let pg_rec = to_pg_reservation(rec);
        Ok(match self.inner.reserve(&pg_rec).await? {
            PgSpillReserveOutcome::Reserved => SpillReservationOutcome::Reserved,
            PgSpillReserveOutcome::AlreadyExists(existing) => {
                SpillReservationOutcome::AlreadyExists(from_pg_reservation(existing))
            }
            PgSpillReserveOutcome::Conflict => SpillReservationOutcome::Conflict,
        })
    }

    async fn lookup(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<Option<SpillReservation>> {
        Ok(self
            .inner
            .lookup(tenant_id, project_id, session_id, spill_id)
            .await?
            .map(from_pg_reservation))
    }

    async fn delete(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
        spill_id: &str,
    ) -> CoreResult<bool> {
        self.inner
            .delete(tenant_id, project_id, session_id, spill_id)
            .await
    }

    async fn delete_for_session(
        &self,
        tenant_id: &str,
        project_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<String>> {
        self.inner
            .delete_for_session(tenant_id, project_id, session_id)
            .await
    }
}

/// PostgreSQL-backed [`SpillQuotaPort`] enforcing `StorageBytes` quota on S3 spill uploads.
#[derive(Clone)]
pub struct PgSpillQuotaAdapter {
    auth: PgPlatformAuthStore,
    quota: PgQuotaLedger,
}

impl PgSpillQuotaAdapter {
    pub fn new(pg: &PgStore) -> Self {
        let pool = pg.pool().clone();
        Self {
            auth: PgPlatformAuthStore::new(pool.clone()),
            quota: PgQuotaLedger::new(pool),
        }
    }
}

#[async_trait]
impl SpillQuotaPort for PgSpillQuotaAdapter {
    async fn reserve_storage_bytes(
        &self,
        tenant_id: &str,
        byte_len: u64,
        resource_ref: &str,
        idempotency_key: &str,
    ) -> CoreResult<Option<String>> {
        ensure_storage_tenant_active(&self.auth, tenant_id).await?;
        let res_id = reserve_storage_bytes_pg(
            &self.quota,
            tenant_id,
            byte_len,
            resource_ref,
            idempotency_key,
        )
        .await?;
        Ok(Some(res_id))
    }

    async fn commit_storage_reservation(&self, reservation_id: &str) -> CoreResult<()> {
        self.quota
            .commit_reservation(reservation_id)
            .await
            .map(|_| ())
            .map_err(|e| {
                agistack_core::ports::CoreError::Storage(format!("spill quota commit failed: {e}"))
            })
    }

    async fn release_storage_reservation(&self, reservation_id: &str) {
        let _ = self.quota.release_reservation(reservation_id).await;
    }
}
