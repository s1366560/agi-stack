//! Cloud uninstall and data reclamation. A profile's desired-revision CAS
//! alone cannot serialize lifecycle changes to the tenant/plugin KV namespace.
//! The exclusive per-plugin lock also covers other projects, fresh seed claims,
//! replica writes, and the separate explicit deletion transaction.

use agistack_core::ports::{CoreError, CoreResult};
use serde_json::Value;
use sqlx::{Postgres, Transaction};

use super::{DesiredStateMutation, PgPluginRegistryStore, PluginDesiredPackageRecord};

pub struct RetainedPluginData {
    pub plugin_id: String,
    pub version: String,
    pub generation: String,
    /// Withheld while a live replica might still be running this generation.
    pub counts: Option<(u64, u64)>,
}

#[derive(sqlx::FromRow)]
struct Retirement {
    plugin_id: String,
    generation: String,
    project_id: String,
    profile_name: String,
    version: String,
    signer_key_id: Option<String>,
    data_write: i64,
    desired_revision: i64,
    purged: bool,
}

fn storage(error: sqlx::Error) -> CoreError {
    CoreError::Storage(format!("pg plugin retirement: {error}"))
}

fn conflict() -> CoreError {
    CoreError::Plan("plugin_manager/retirement_conflict".into())
}

pub(super) async fn lock_namespace(tx: &mut Transaction<'_, Postgres>, id: &str) -> CoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('plugin-retire:' || $1::text, 0))")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
    Ok(())
}

async fn retired(tx: &mut Transaction<'_, Postgres>, id: &str) -> CoreResult<Option<Retirement>> {
    sqlx::query_as("SELECT * FROM plugin_data_retirements WHERE plugin_id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(storage)
}

async fn drained(tx: &mut Transaction<'_, Postgres>, row: &Retirement) -> CoreResult<bool> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT 1 FROM plugin_replica_state
            WHERE lease_expires_at_ms > (EXTRACT(EPOCH FROM clock_timestamp())*1000)::BIGINT
            AND ((project_id=$2 AND profile_name=$3 AND applied_revision<$4)
                 OR plugins_json @> jsonb_build_array(jsonb_build_object('plugin_id',$1::text)))
         ) AND NOT EXISTS (SELECT 1 FROM plugin_seed_installations WHERE plugin_id=$1)
           AND NOT EXISTS (SELECT 1 FROM plugin_desired_packages WHERE plugin_id=$1)
           AND NOT EXISTS (SELECT 1 FROM plugin_desired_rows WHERE plugin_id=$1)",
    )
    .bind(&row.plugin_id)
    .bind(&row.project_id)
    .bind(&row.profile_name)
    .bind(row.desired_revision)
    .fetch_one(&mut **tx)
    .await
    .map_err(storage)
}

// Unresolved pins can outlive a pod lease. Operators may reinstall a
// compatible package to resolve them, but cannot purge the underlying KV.
async fn deletable(tx: &mut Transaction<'_, Postgres>, row: &Retirement) -> CoreResult<bool> {
    if !drained(tx, row).await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
             SELECT 1 FROM client_ui_leases
             WHERE expires_at_ms >= (EXTRACT(EPOCH FROM clock_timestamp())*1000)::BIGINT
               AND (plugin_id=$1 OR payload_json->'pins' ? $1)
         ) AND NOT EXISTS (
             SELECT 1 FROM session_document_bindings WHERE plugin_id=$1 AND artifact IS NOT NULL
         ) AND NOT EXISTS (
             SELECT 1 FROM plugin_tasks WHERE plugin_id=$1 AND status IN ('pending','running')
         ) AND NOT EXISTS (
             SELECT 1 FROM plugin_journal_state
             WHERE tenant='' AND owner='' AND body<>'retired'
               AND plugin_id LIKE ':policy:[%'
               AND starts_with(regexp_replace(plugin_id, '[[:space:]]', '', 'g'),
                               ':policy:[' || to_json($1::text)::text || ',')
         )",
    )
    .bind(&row.plugin_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(storage)
}

async fn counts(tx: &mut Transaction<'_, Postgres>, id: &str) -> CoreResult<(u64, u64)> {
    let (tenants, keys): (i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT tenant_id), count(*) FROM plugin_scoped_kv WHERE plugin_id=$1",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(storage)?;
    Ok((tenants as u64, keys as u64))
}

// Artifacts have already passed package validation. A pre-delivery manifest
// denotes generation 1. Invalid or incomplete delivery metadata fails closed.
fn data_version(manifest: &Value, field: &str) -> CoreResult<i64> {
    if manifest["delivery"].is_null() && manifest["schema_version"] != "3.0" {
        return Ok(1);
    }
    manifest["delivery"][field]
        .as_i64()
        .filter(|n| (1..=i64::from(u32::MAX)).contains(n))
        .ok_or_else(conflict)
}

fn ensure_readable(manifest: &Value, write_version: i64) -> CoreResult<()> {
    let reads = data_version(manifest, "data_read_min")?..=data_version(manifest, "data_read_max")?;
    if !reads.contains(&write_version) {
        return Err(CoreError::Plan(
            "plugin_manager/retained_data_incompatible".into(),
        ));
    }
    Ok(())
}

fn owner_mismatch() -> CoreError {
    CoreError::Plan("plugin_manager/retained_data_owner_mismatch".into())
}

impl PgPluginRegistryStore {
    /// Called with all touched plugin namespace locks acquired in ID order.
    pub(super) async fn prepare_retirement(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        mutation: &DesiredStateMutation,
    ) -> CoreResult<()> {
        for pkg in &mutation.upsert_packages {
            self.reclaim_namespace(tx, pkg, mutation.prevent_retained_reclaim)
                .await?;
        }
        let Some(keys) = &mutation.retire_scoped_keys else {
            return Ok(());
        };
        let [id] = mutation.delete_packages.as_slice() else {
            return Err(conflict());
        };
        if !agistack_runtime::is_valid_plugin_id(id)
            || !mutation.upsert_rows.is_empty()
            || mutation.delete_rows != mutation.delete_packages
        {
            return Err(conflict());
        }
        // Detaching a distribution envelope may return its members to
        // standalone management. Only the ownership label and revision may
        // change, never a release, installation identity or row authority.
        for next in &mutation.upsert_packages {
            let row = sqlx::query(
                "SELECT * FROM plugin_desired_packages
                WHERE project_id=$1 AND profile_name=$2 AND plugin_id=$3 FOR UPDATE",
            )
            .bind(&self.project_id)
            .bind(&self.profile_name)
            .bind(&next.plugin_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(storage)?
            .ok_or_else(conflict)?;
            let mut current = super::desired_types::map_package_row(&row);
            if next.plugin_id == *id
                || current.source != format!("component:{id}")
                || next.source != "local"
            {
                return Err(conflict());
            }
            current.source.clone_from(&next.source);
            current.parallel_revision = current
                .parallel_revision
                .checked_add(1)
                .ok_or_else(conflict)?;
            current.updated_at_ms = next.updated_at_ms;
            if current != *next {
                return Err(conflict());
            }
        }
        let (version, signer, manifest): (String, Option<String>, Value) = sqlx::query_as(
            "SELECT p.current_version, a.signer_key_id, a.manifest_json
             FROM plugin_desired_packages p JOIN plugin_artifacts a
             ON a.project_id=p.project_id AND a.plugin_id=p.plugin_id
                AND a.archive_sha256=p.current_archive_sha256
             WHERE p.project_id=$1 AND p.profile_name=$2 AND p.plugin_id=$3
               AND NOT EXISTS (
                 SELECT 1 FROM plugin_desired_rows
                 WHERE project_id=$1 AND profile_name=$2
                   AND ((plugin_id=$3 AND row_id<>$3) OR (row_id=$3 AND plugin_id<>$3))
               )",
        )
        .bind(&self.project_id)
        .bind(&self.profile_name)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(storage)?
        .ok_or_else(conflict)?;
        let shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM plugin_desired_packages
                  WHERE plugin_id=$3 AND (project_id,profile_name)<>($1,$2))
              OR EXISTS (SELECT 1 FROM plugin_desired_rows
                  WHERE plugin_id=$3 AND (project_id,profile_name,row_id)<>($1,$2,$3))
              OR EXISTS (SELECT 1 FROM plugin_seed_installations WHERE plugin_id=$3)",
        )
        .bind(&self.project_id)
        .bind(&self.profile_name)
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(storage)?;
        if shared {
            for key in keys {
                let hash = key.strip_prefix("__host_cfg_scope_").ok_or_else(conflict)?;
                super::validate_archive_sha256(hash)?;
                let record_key = format!("tenant:default:plugin:{id}:{key}");
                sqlx::query(
                    "INSERT INTO plugin_retired_secret_slots (record_key, project_id, profile_name, plugin_id)
                     VALUES ($1,$2,$3,$4)",
                ).bind(&record_key).bind(&self.project_id).bind(&self.profile_name).bind(id)
                    .execute(&mut **tx).await.map_err(storage)?;
                sqlx::query("DELETE FROM plugin_encrypted_secrets WHERE record_key=$1")
                    .bind(record_key)
                    .execute(&mut **tx)
                    .await
                    .map_err(storage)?;
            }
            return Ok(());
        }

        sqlx::query(
            "INSERT INTO plugin_data_retirements
                (plugin_id,project_id,profile_name,version,signer_key_id,data_write,desired_revision)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        ).bind(id).bind(&self.project_id).bind(&self.profile_name).bind(version).bind(signer)
            .bind(data_version(&manifest, "data_write")?)
            .bind(mutation.expected_desired_revision.checked_add(1).ok_or_else(conflict)?)
            .execute(&mut **tx).await.map_err(storage)?;
        // Match complete AAD components. A prefix/LIKE match would revoke
        // unrelated plugins or non-plugin credentials in the same Vault.
        sqlx::query(
            "DELETE FROM plugin_encrypted_secrets
             WHERE split_part(record_key,':',1)='tenant' AND split_part(record_key,':',3)='plugin'
               AND split_part(record_key,':',4)=$1",
        )
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
        Ok(())
    }

    async fn reclaim_namespace(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        pkg: &PluginDesiredPackageRecord,
        prevent_retained_reclaim: bool,
    ) -> CoreResult<()> {
        let id = &pkg.plugin_id;
        let retirement = retired(tx, id).await?;
        if let Some(row) = &retirement {
            if prevent_retained_reclaim && !row.purged {
                return Err(CoreError::Plan(format!("{id} requires explicit reinstall")));
            }
            if !drained(tx, row).await? {
                return Err(conflict());
            }
        }
        // The final owner's departure is the only one that creates a
        // retirement. Until then, another project's live package still
        // owns the database-wide KV namespace. A first install (or a
        // reinstall) cannot silently replace its publisher or data format.
        let peers: Vec<(Option<String>, Value)> = sqlx::query_as(
            "SELECT CASE WHEN a.package_trust_json @> jsonb_build_object('trusted',true)
                          AND a.plugin_id = p.plugin_id THEN a.signer_key_id END, a.manifest_json
             FROM plugin_desired_packages p JOIN plugin_artifacts a
               ON a.project_id=p.project_id AND a.archive_sha256=p.current_archive_sha256
             WHERE p.plugin_id=$1 AND (p.project_id,p.profile_name)<>($2,$3)",
        )
        .bind(id)
        .bind(&self.project_id)
        .bind(&self.profile_name)
        .fetch_all(&mut **tx)
        .await
        .map_err(storage)?;
        let retained = retirement.as_ref().filter(|row| !row.purged);
        if retained.is_some() || !peers.is_empty() {
            let (signer, manifest): (String, Value) = sqlx::query_as(
                "SELECT signer_key_id, manifest_json FROM plugin_artifacts
                 WHERE project_id=$1 AND plugin_id=$2 AND archive_sha256=$3
                   AND signer_key_id IS NOT NULL AND package_trust_json @> jsonb_build_object('trusted',true)",
            )
            .bind(&self.project_id)
            .bind(id)
            .bind(&pkg.current_archive_sha256)
            .fetch_optional(&mut **tx)
            .await
            .map_err(storage)?
            .ok_or_else(owner_mismatch)?;
            if let Some(row) = retained {
                if row.project_id != self.project_id
                    || row.profile_name != self.profile_name
                    || row.signer_key_id.as_ref() != Some(&signer)
                {
                    return Err(owner_mismatch());
                }
                ensure_readable(&manifest, row.data_write)?;
            }
            for (key, other) in peers {
                if key.as_ref() != Some(&signer) {
                    return Err(owner_mismatch());
                }
                ensure_readable(&manifest, data_version(&other, "data_write")?)?;
                ensure_readable(&other, data_version(&manifest, "data_write")?)?;
            }
        }
        if retirement.is_some() {
            sqlx::query("DELETE FROM plugin_data_retirements WHERE plugin_id=$1")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(storage)?;
        }
        sqlx::query(
            "DELETE FROM plugin_retired_secret_slots
                     WHERE project_id=$1 AND profile_name=$2 AND plugin_id=$3",
        )
        .bind(&self.project_id)
        .bind(&self.profile_name)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
        Ok(())
    }

    pub async fn list_retired_data(&self) -> CoreResult<Vec<RetainedPluginData>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let rows: Vec<Retirement> = sqlx::query_as(
            "SELECT * FROM plugin_data_retirements WHERE project_id=$1 AND profile_name=$2
             AND NOT purged ORDER BY plugin_id",
        )
        .bind(&self.project_id)
        .bind(&self.profile_name)
        .fetch_all(&mut *tx)
        .await
        .map_err(storage)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let counts = if deletable(&mut tx, &row).await? {
                Some(counts(&mut tx, &row.plugin_id).await?)
            } else {
                None
            };
            result.push(RetainedPluginData {
                plugin_id: row.plugin_id,
                version: row.version,
                generation: row.generation,
                counts,
            });
        }
        tx.commit().await.map_err(storage)?;
        Ok(result)
    }

    /// Returns false for a stale confirmation or an unready replica. A fresh
    /// inventory and explicit administrator confirmation are then required.
    pub async fn delete_retired_data(
        &self,
        id: &str,
        generation: &str,
        tenants: u64,
        keys: u64,
    ) -> CoreResult<bool> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        lock_namespace(&mut tx, id).await?;
        let Some(row) = retired(&mut tx, id).await? else {
            return Ok(false);
        };
        if row.purged
            || row.generation != generation
            || row.project_id != self.project_id
            || row.profile_name != self.profile_name
            || !deletable(&mut tx, &row).await?
            || counts(&mut tx, id).await? != (tenants, keys)
        {
            return Ok(false);
        }
        sqlx::query("UPDATE plugin_data_retirements SET purged=TRUE WHERE plugin_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let removed = sqlx::query("DELETE FROM plugin_scoped_kv WHERE plugin_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if removed.rows_affected() != keys {
            return Err(conflict());
        }
        tx.commit().await.map_err(storage)?;
        Ok(true)
    }
}
