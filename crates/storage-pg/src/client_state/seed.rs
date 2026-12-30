//! Cloud-only bootstrap identities. Package trust and exact artifact selection
//! are still checked by the plugin manager on each replica.

use agistack_core::ports::{CoreError, CoreResult};
use sqlx::{Postgres, Transaction};

use super::PgUiLeaseStore;
use crate::sql_util::advisory_lock_key;

impl PgUiLeaseStore {
    // Every operation adding a pin and every retirement must use the same
    // lock and read AFTER acquiring it, even when updating just one lease.
    pub(super) async fn locked_lease_tx(&self) -> CoreResult<Transaction<'_, Postgres>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| CoreError::Storage(format!("pg ui lease transaction: {e}")))?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(advisory_lock_key("client_ui_leases", &self.project_id))
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg ui lease lock: {e}")))?;
        Ok(tx)
    }

    // Leases are per project, but plugin KV and vault records are shared by
    // all projects. Claims and retirements always take these locks in order.
    async fn locked_seed_tx(&self, plugin_id: &str) -> CoreResult<Transaction<'_, Postgres>> {
        let mut tx = self.locked_lease_tx().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(advisory_lock_key("plugin_seed_installations", plugin_id))
            .execute(&mut *tx)
            .await
            .map_err(|e| CoreError::Storage(format!("pg seed installation lock: {e}")))?;
        Ok(tx)
    }

    /// Claim the installation of a locally verified Cloud seed on a fresh replica.
    /// After retirement the same directory digest receives a new random identity.
    pub async fn claim_seed_installation(
        &self,
        plugin_id: &str,
        artifact: &str,
    ) -> CoreResult<String> {
        if !agistack_runtime::is_valid_plugin_id(plugin_id) {
            return Err(CoreError::Plan("invalid seed plugin id".into()));
        }
        crate::plugin_registry::validate_archive_sha256(artifact)
            .map_err(|_| CoreError::Plan("invalid seed directory sha256".into()))?;
        let mut tx = self.locked_seed_tx(plugin_id).await?;
        let id = sqlx::query_scalar(
            "WITH claimed AS (
                INSERT INTO plugin_seed_installations (project_id, plugin_id, dir_sha256)
                VALUES ($1, $2, $3)
                ON CONFLICT (project_id, plugin_id, dir_sha256) DO NOTHING
                RETURNING installation_id
             )
             SELECT installation_id FROM claimed
             UNION ALL
             SELECT installation_id FROM plugin_seed_installations
             WHERE project_id = $1 AND plugin_id = $2 AND dir_sha256 = $3",
        )
        .bind(&self.project_id)
        .bind(plugin_id)
        .bind(artifact)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg claim seed installation: {e}")))?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg commit seed claim: {e}")))?;
        Ok(id)
    }

    /// Retire just this installation and its dependent leases. An old caller
    /// retrying after a reinstall cannot retire the replacement.
    pub async fn retire_seed_installation(
        &self,
        plugin_id: &str,
        installation: &str,
    ) -> CoreResult<()> {
        self.retire_seed_installation_with(plugin_id, installation, || Ok(()))
            .await
    }

    /// Run the local publication after staging retirement, including on an
    /// idempotent retry. An error also rolls back the deletion of shared data.
    /// The callback must not re-enter the project's UI lease or plugin seed lock.
    pub async fn retire_seed_installation_with(
        &self,
        plugin_id: &str,
        installation: &str,
        publish: impl FnOnce() -> CoreResult<()> + Send,
    ) -> CoreResult<()> {
        let mut tx = self.locked_seed_tx(plugin_id).await?;
        let retired: bool = sqlx::query_scalar(
            "WITH retired AS (
                DELETE FROM plugin_seed_installations
                WHERE project_id = $1 AND plugin_id = $2 AND installation_id = $3
                RETURNING installation_id
             ), revoked AS (
                DELETE FROM client_ui_leases AS l USING retired AS r
                WHERE l.project_id = $1
                  AND l.payload_json -> 'pins' -> ($2::text) ->> 'installation' = r.installation_id
             )
             SELECT EXISTS (SELECT 1 FROM retired)",
        )
        .bind(&self.project_id)
        .bind(plugin_id)
        .bind(installation)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg retire seed installation: {e}")))?;
        if retired {
            purge_last_seed_data(&mut tx, plugin_id, self.uses_shared_vault()).await?;
        }
        publish()?;
        tx.commit()
            .await
            .map_err(|e| CoreError::Storage(format!("pg commit seed retirement: {e}")))
    }
}

async fn purge_last_seed_data(
    tx: &mut Transaction<'_, Postgres>,
    plugin_id: &str,
    shared_vault: bool,
) -> CoreResult<()> {
    // Use a fresh statement after DELETE so the check sees its result. The
    // plugin lock excludes a new claim in every project until commit.
    let still_installed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM plugin_seed_installations WHERE plugin_id = $1)",
    )
    .bind(plugin_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| CoreError::Storage(format!("pg check remaining seed installations: {e}")))?;
    if still_installed {
        return Ok(());
    }
    sqlx::query("DELETE FROM plugin_scoped_kv WHERE plugin_id = $1")
        .bind(plugin_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg purge retired seed KV: {e}")))?;
    if shared_vault {
        // Match the Host's scoped AAD format, comparing the plugin segment
        // literally. Plugin names may contain '.' and '_' pattern characters.
        sqlx::query(
            "DELETE FROM plugin_encrypted_secrets
             WHERE split_part(record_key, ':', 4) = $1
               AND record_key ~ '^tenant:[^:/[:cntrl:]]+:plugin:[^:/[:cntrl:]]+:[^:/[:cntrl:]]+$'
               AND strpos(record_key, '..') = 0
               AND octet_length(record_key) <= 512",
        )
        .bind(plugin_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| CoreError::Storage(format!("pg purge retired seed vault: {e}")))?;
    }
    Ok(())
}

/// Validate all seed pins in one round trip. The seed directory identifies
/// the original install. A signed hot update or rollback retains that ID.
pub(super) async fn admit_seed_pins(
    tx: &mut Transaction<'_, Postgres>,
    project_id: &str,
    pins: &[(&str, &str)],
) -> CoreResult<()> {
    if pins.is_empty() {
        return Ok(());
    }
    let (plugins, identities): (Vec<_>, Vec<_>) = pins.iter().copied().unzip();
    let invalid: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM UNNEST($2::text[], $3::text[]) AS p(plugin_id, installation_id)
            WHERE NOT EXISTS (
                SELECT 1 FROM plugin_seed_installations AS s
                WHERE s.project_id = $1 AND s.plugin_id = p.plugin_id
                AND s.installation_id = p.installation_id
            )
        )",
    )
    .bind(project_id)
    .bind(plugins)
    .bind(identities)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| CoreError::Storage(format!("pg check seed installation pins: {e}")))?;
    if invalid {
        return Err(CoreError::Plan(
            "inactive UI lease seed installation".into(),
        ));
    }
    Ok(())
}
