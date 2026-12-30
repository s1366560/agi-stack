//! Cloud and local storage connection wiring (`prepare_cloud_storage` + `open_storage`),
//! re-exporting [`crate::storage_adapters`] and [`crate::storage_plan`].

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use agistack_core::agent::session::SessionPersistencePort;
use agistack_core::agent::session_lease::SessionLeasePort;
use agistack_core::ports::{
    GraphStore, MemoryRepository, ProjectionCheckpointPort, VectorIndexPort,
};
use agistack_harness::RuntimeProfileConfig;
use agistack_storage_graph::Neo4jGraphStore;
use agistack_storage_pg::{
    PgPoolConfig, PgStore, DEFAULT_PG_LEASE_POOL_CONNECTIONS, DEFAULT_PG_MAX_CONNECTIONS,
};
use agistack_storage_s3::{connect_with_config, S3ObjectStore, S3SpillStore};
use agistack_storage_sqlite::SqliteStore;

use crate::cli::{HostCli, HostProfile};
use crate::wiring::SqliteDurableInboxAdapter;

pub use crate::storage_adapters::{
    PgDurableInboxAdapter, PgSpillReservationAdapter, PgTenantGraphResolver,
    PgTenantMemoryResolver, StaticTenantGraphResolver, StaticTenantMemoryResolver, StorageBundle,
    TenantGraphResolver, TenantMemoryResolver,
};
pub use crate::storage_plan::{
    resolve_cloud_storage_plan, sanitize_uri_for_log, CloudStorageEnvSnapshot, CloudStoragePlan,
    GraphStoragePlan,
};

const PG_CONNECT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const PG_BOOT_HARD_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_AUTO_MIGRATE_TIMEOUT_SECS: u64 = 120;
const NEO4J_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn resolve_auto_migrate_timeout(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_AUTO_MIGRATE_TIMEOUT_SECS)
        .clamp(10, 1800);
    Duration::from_secs(secs)
}

pub(crate) fn build_auto_migrate_pg_pool_config() -> PgPoolConfig {
    PgPoolConfig {
        max_connections: 4,
        lease_max_connections: 2,
        acquire_timeout: Duration::from_secs(15),
        statement_timeout_ms: None,
        ..PgPoolConfig::default()
    }
}

fn resolve_pg_pool_config() -> PgPoolConfig {
    let max_connections = std::env::var("AGISTACK_PG_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_PG_MAX_CONNECTIONS)
        .clamp(4, 256);
    let lease_max_connections = std::env::var("AGISTACK_PG_LEASE_POOL_CONNECTIONS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_PG_LEASE_POOL_CONNECTIONS)
        .clamp(2, 32);
    let statement_timeout_ms = std::env::var("AGISTACK_PG_STATEMENT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or(Some(30_000));
    PgPoolConfig {
        max_connections,
        lease_max_connections,
        acquire_timeout: PG_CONNECT_ACQUIRE_TIMEOUT,
        statement_timeout_ms,
        ..PgPoolConfig::default()
    }
}

async fn connect_remote_graph(
    plan: &GraphStoragePlan,
) -> Result<Option<Arc<dyn GraphStore>>, Box<dyn std::error::Error>> {
    match plan {
        GraphStoragePlan::Sqlite => Ok(None),
        GraphStoragePlan::Neo4j {
            uri,
            user,
            password,
        } => {
            let safe_uri = sanitize_uri_for_log(uri);
            let graph = tokio::time::timeout(
                NEO4J_CONNECT_TIMEOUT,
                agistack_storage_graph::connect(uri, user, password),
            )
            .await
            .map_err(|_| format!("timed out connecting to configured Neo4j graph at '{safe_uri}'"))?
            .map_err(|err| {
                format!("failed to connect configured Neo4j graph at '{safe_uri}': {err}")
            })?;
            let store = Neo4jGraphStore::new(graph);
            // neo4rs::Graph::new builds a lazy pool; run a bounded read-only probe so
            // unreachable/misconfigured NEO4J_URI fails fast at boot.
            tokio::time::timeout(
                NEO4J_CONNECT_TIMEOUT,
                store.get_entity("__preflight__", "__preflight__"),
            )
            .await
            .map_err(|_| format!("Neo4j preflight connectivity check timed out for '{safe_uri}'"))?
            .map_err(|err| {
                format!("Neo4j preflight connectivity check failed for '{safe_uri}': {err}")
            })?;
            tracing::info!(uri = %safe_uri, "connected Neo4j knowledge graph seam");
            Ok(Some(Arc::new(store) as Arc<dyn GraphStore>))
        }
    }
}

/// Pre-validated and pre-connected remote Cloud storage handles constructed strictly BEFORE
/// creating `--data-dir` or opening local SQLite/vault files so every Cloud fail-fast check
/// exits cleanly with zero disk side effects.
pub enum PreconnectedCloudStorage {
    ExplicitLocalLoopbackSqlite {
        bind: SocketAddr,
        remote_graph: Option<Arc<dyn GraphStore>>,
    },
    PostgresAndS3 {
        pg: PgStore,
        pg_project_id: String,
        s3_obj: S3ObjectStore,
        s3_plugin_artifacts: Box<agistack_storage_s3::S3PluginArtifactStore>,
        s3_bucket: String,
        s3_key_prefix: Option<String>,
        remote_graph: Option<Arc<dyn GraphStore>>,
    },
}

/// Validate the pure Cloud storage plan and connect remote backends (PG / S3 / Neo4j)
/// strictly BEFORE touching disk (`create_dir_all(&cli.data_dir)` / SQLite / Vault).
pub async fn prepare_cloud_storage(
    cli: &HostCli,
    profile_cfg: &RuntimeProfileConfig,
    bind_addr: Option<SocketAddr>,
) -> Result<Option<PreconnectedCloudStorage>, Box<dyn std::error::Error>> {
    if cli.profile != HostProfile::Cloud {
        return Ok(None);
    }

    let resolved_bind = bind_addr.ok_or("cloud profile requires a valid bind address")?;
    let env = CloudStorageEnvSnapshot::from_process_env(profile_cfg);
    let plan = resolve_cloud_storage_plan(cli, profile_cfg, resolved_bind, &env)?;

    match plan {
        CloudStoragePlan::ExplicitLocalLoopbackSqlite { graph_plan } => {
            let remote_graph = connect_remote_graph(&graph_plan).await?;
            Ok(Some(
                PreconnectedCloudStorage::ExplicitLocalLoopbackSqlite {
                    bind: resolved_bind,
                    remote_graph,
                },
            ))
        }
        CloudStoragePlan::PostgresAndS3 {
            database_url,
            pg_project_id,
            s3_config,
            graph_plan,
        } => {
            let remote_graph = connect_remote_graph(&graph_plan).await?;
            let pool_cfg = resolve_pg_pool_config();
            let pg = tokio::time::timeout(
                PG_BOOT_HARD_TIMEOUT,
                PgStore::connect_with_pool_config(&database_url, &pool_cfg),
            )
            .await
            .map_err(|_| "cloud PostgreSQL connection timed out after 10s".to_string())?
            .map_err(|err| format!("cloud PostgreSQL connection failed: {err}"))?;

            let skip_auto_migrate = crate::cloud_bootstrap::should_skip_auto_migrate(
                std::env::var("AGISTACK_SKIP_AUTO_MIGRATE").ok().as_deref(),
            );
            if skip_auto_migrate {
                // Verify required governance and multi-replica schema migrations are present.
                tokio::time::timeout(
                    PG_BOOT_HARD_TIMEOUT,
                    pg.verify_min_migration_version(
                        agistack_storage_pg::MIN_REQUIRED_MIGRATION_VERSION,
                    ),
                )
                    .await
                    .map_err(|_| {
                        "cloud PostgreSQL schema verification timed out after 10s".to_string()
                    })?
                    .map_err(|err| {
                        format!(
                            "AGISTACK_SKIP_AUTO_MIGRATE=1 failed: schema migrations missing or outdated (run `agistack-host migrate` first): {err}"
                        )
                    })?;
                tracing::info!(
                    "AGISTACK_SKIP_AUTO_MIGRATE=1: verified PostgreSQL schema migrations present"
                );
            } else {
                let migrate_timeout = resolve_auto_migrate_timeout(
                    std::env::var("AGISTACK_AUTO_MIGRATE_TIMEOUT_SECS")
                        .ok()
                        .as_deref(),
                );
                let migrate_secs = migrate_timeout.as_secs();
                let migrate_pool_cfg = build_auto_migrate_pg_pool_config();
                let migrate_pg = tokio::time::timeout(
                    migrate_timeout,
                    PgStore::connect_with_pool_config(&database_url, &migrate_pool_cfg),
                )
                .await
                .map_err(|_| {
                    format!(
                        "cloud PostgreSQL auto-migrate connection timed out after {migrate_secs}s"
                    )
                })?
                .map_err(|err| format!("cloud PostgreSQL auto-migrate connection failed: {err}"))?;
                let migrate_res = tokio::time::timeout(migrate_timeout, migrate_pg.migrate()).await;
                migrate_pg.lease_pool().close().await;
                migrate_pg.pool().close().await;
                migrate_res
                    .map_err(|_| {
                        format!("cloud PostgreSQL migration timed out after {migrate_secs}s")
                    })?
                    .map_err(|err| format!("cloud PostgreSQL migration failed: {err}"))?;
            }

            let s3_obj = connect_with_config(&s3_config)
                .await
                .map_err(|err| format!("cloud S3 spill storage connection failed: {err}"))?;
            let s3_plugin_artifacts =
                agistack_storage_s3::S3PluginArtifactStore::connect_with_config(
                    &s3_config,
                    &pg_project_id,
                )
                .await
                .map_err(|err| {
                    format!("cloud S3 plugin artifact storage connection failed: {err}")
                })?;

            Ok(Some(PreconnectedCloudStorage::PostgresAndS3 {
                pg,
                pg_project_id,
                s3_obj,
                s3_plugin_artifacts: Box::new(s3_plugin_artifacts),
                s3_bucket: s3_config.bucket.clone(),
                s3_key_prefix: s3_config.key_prefix.clone(),
                remote_graph,
            }))
        }
    }
}

fn sqlite_storage_bundle(sqlite: &SqliteStore, graph: Arc<dyn GraphStore>) -> StorageBundle {
    let memories: Arc<dyn MemoryRepository> = Arc::new(sqlite.memories());
    let vectors: Option<Arc<dyn VectorIndexPort>> = Some(Arc::new(sqlite.vectors()));
    let memory_resolver: Arc<dyn TenantMemoryResolver> = Arc::new(StaticTenantMemoryResolver::new(
        Arc::clone(&memories),
        vectors.clone(),
    ));
    let graph_resolver: Arc<dyn TenantGraphResolver> =
        Arc::new(StaticTenantGraphResolver::new(Arc::clone(&graph)));
    StorageBundle {
        plugin_documents: Arc::new(sqlite.plugin_documents()),
        session_documents: None,
        sessions: Arc::new(sqlite.sessions()),
        session_leases: None,
        memories,
        memory_resolver,
        graph,
        graph_resolver,
        vectors,
        spills: Arc::new(sqlite.spills()),
        projection_checkpoints: Some(Arc::new(sqlite.projection_checkpoints())),
        durable_inbox: Some(Arc::new(SqliteDurableInboxAdapter(sqlite.state()))),
        scoped_storage: None,
        attachments: None,
        image_resolver: None,
        audit_persistence: None,
        ws_ticket_backend: None,
        asset_ticket_backend: None,
        ui_lease_backend: None,
        tunnel_relay: None,
        sandbox_quota: None,
        workspace_coordinator: None,
        readiness_check: None,
        plugin_artifact_store: None,
        s3_key_prefix: None,
    }
}

/// A local session ID is only a reason to restrict access. It cannot establish
/// ownership. Persist an empty hold across Cloud replicas without copying the
/// old proposal or overwriting an existing PG decision. Recovery requires
/// independently verified ownership before restoring a valid PG plan.
pub(crate) async fn protect_legacy_plans(
    pg: &PgStore,
    project: &str,
    sqlite: &SqliteStore,
) -> Result<(), Box<dyn std::error::Error>> {
    let restricted = sqlite.state().restricted_plan_sessions()?;
    let count = pg
        .session_documents(project, "plans")
        .protect_unresolved(&restricted)
        .await?;
    if count > 0 {
        tracing::warn!(
            count,
            "restricted Cloud plans with unresolved legacy ownership"
        );
    }
    Ok(())
}

/// Finalize the active [`StorageBundle`] from pre-validated/pre-connected Cloud handles
/// (or local SQLite for Desktop / Headless / ACP profiles).
#[cfg(test)]
pub fn open_storage(
    cli: &HostCli,
    preconnected: Option<PreconnectedCloudStorage>,
    sqlite: &SqliteStore,
    shared_vault: bool,
) -> Result<StorageBundle, Box<dyn std::error::Error>> {
    open_storage_with_cloud_ports(cli, preconnected, sqlite, shared_vault, None, None)
}

/// Finalize the active [`StorageBundle`] and optionally wire shared [`HostMetrics`]
/// into sandbox quota adapters and [`ScopedSecretPort`] into [`PgWorkspaceCoordinator`].
pub fn open_storage_with_cloud_ports(
    cli: &HostCli,
    preconnected: Option<PreconnectedCloudStorage>,
    sqlite: &SqliteStore,
    shared_vault: bool,
    metrics: Option<Arc<agistack_api::metrics::HostMetrics>>,
    secret_port: Option<Arc<dyn agistack_runtime::ScopedSecretPort>>,
) -> Result<StorageBundle, Box<dyn std::error::Error>> {
    let Some(cloud) = preconnected else {
        return Ok(sqlite_storage_bundle(sqlite, Arc::new(sqlite.graph())));
    };

    match cloud {
        PreconnectedCloudStorage::ExplicitLocalLoopbackSqlite { bind, remote_graph } => {
            tracing::warn!(
                bind = %bind,
                data_dir = %cli.data_dir.display(),
                "cloud profile booting in explicit local-loopback single-node SQLite mode (dev/test only; configure DATABASE_URL + AGISTACK_S3_BUCKET for production PostgreSQL + S3)"
            );
            let graph = remote_graph.unwrap_or_else(|| Arc::new(sqlite.graph()));
            Ok(sqlite_storage_bundle(sqlite, graph))
        }
        PreconnectedCloudStorage::PostgresAndS3 {
            pg,
            pg_project_id,
            s3_obj,
            s3_plugin_artifacts,
            s3_bucket,
            s3_key_prefix,
            remote_graph,
        } => {
            let (graph, graph_resolver): (Arc<dyn GraphStore>, Arc<dyn TenantGraphResolver>) =
                match remote_graph {
                    Some(remote) => (
                        Arc::clone(&remote),
                        Arc::new(StaticTenantGraphResolver::new(remote)),
                    ),
                    None => (
                        Arc::new(pg.graph_store("default")),
                        Arc::new(PgTenantGraphResolver::new(pg.clone())),
                    ),
                };
            let reservation_ledger =
                Arc::new(PgSpillReservationAdapter::new(pg.spill_reservations()));
            let spill_quota = Arc::new(crate::storage_adapters::PgSpillQuotaAdapter::new(&pg));
            let s3_for_readiness = s3_obj.clone();
            let s3_attachment_blobs = agistack_storage_s3::S3AttachmentBlobStore::new(
                Arc::new(s3_obj.clone()),
                s3_key_prefix.as_deref(),
            )?;
            let s3_spills = S3SpillStore::new(s3_obj, "default", &pg_project_id, "default")?
                .with_key_prefix(s3_key_prefix.as_deref())?
                .with_ledger(reservation_ledger)
                .with_quota(spill_quota);

            let session_documents = crate::storage_adapters::SessionDocuments {
                project: pg_project_id.clone(),
                workflows: Arc::new(pg.session_documents(&pg_project_id, "workflows")),
                goals: Arc::new(pg.session_documents(&pg_project_id, "goals")),
            };
            let plugin_documents = Arc::new(pg.plugin_documents(&pg_project_id));
            let pg_sessions = Arc::new(pg.multi_tenant_sessions(&pg_project_id));
            let pg_checkpoints = Arc::new(pg.multi_tenant_projection_checkpoints(&pg_project_id));
            let pg_durable_inbox =
                Arc::new(PgDurableInboxAdapter::new(pg.durable_inbox(&pg_project_id)));
            let pg_scoped_storage = Arc::new(pg.scoped_storage());
            let pg_s3_attachments = Arc::new(
                crate::storage_adapters::PgS3AttachmentAdapter::new(
                    pg.attachments(&pg_project_id),
                    s3_attachment_blobs,
                )
                .with_quota(&pg),
            );
            let pg_audit = Arc::new(crate::storage_adapters::PgAuditAdapter::new(
                pg.audit_store(&pg_project_id),
            ));
            let pg_ws_tickets = Arc::new(crate::storage_adapters::PgWsTicketBackend::new(
                pg.ws_tickets(),
            ));
            let pg_asset_tickets = Arc::new(crate::cloud_bootstrap::PgAssetTicketAdapter::new(
                pg.asset_tickets(),
            ));
            let pg_ui_leases = Arc::new(crate::cloud_bootstrap::PgUiLeaseAdapter::new(
                pg.ui_leases(&pg_project_id).with_shared_vault(shared_vault),
            ));
            let replica_id = crate::cloud_bootstrap::resolve_replica_id();
            let pg_tunnel_relay =
                Arc::new(crate::cloud_bootstrap::PgDeviceTunnelRelayAdapter::new(
                    pg.tunnel_broker(replica_id.clone()),
                ));
            let pg_sandbox_quota =
                crate::sandbox_quota_wiring::PgSandboxQuotaAdapter::from_pg_with_metrics(
                    &pg, metrics,
                );
            let workspace_coordinator = secret_port.map(|secrets| {
                Arc::new(crate::workspace_coordinator::PgWorkspaceCoordinator::new(
                    pg.workspace_store(),
                    secrets,
                    replica_id.clone(),
                    pg_project_id.clone(),
                )) as Arc<dyn agistack_sandbox_provider::WorkspaceCoordinationPort>
            });
            let s3_probe = crate::cloud_bootstrap::CachedS3ReadinessProbe::for_s3(
                s3_for_readiness,
                crate::cloud_bootstrap::resolve_s3_readiness_ttl(),
            );
            let cloud_readiness = Arc::new(crate::cloud_bootstrap::CloudReadinessCheck::new(
                pg.clone(),
                Some(s3_probe),
            ));
            let pg_multi_mem = Arc::new(pg.multi_tenant_memories());
            let memory_resolver: Arc<dyn TenantMemoryResolver> =
                Arc::new(PgTenantMemoryResolver::new(pg));

            tracing::info!(
                project_id = %pg_project_id,
                s3_bucket = %s3_bucket,
                replica_id = %replica_id,
                workspace_coordinator_enabled = workspace_coordinator.is_some(),
                "connected cloud PostgreSQL (multi-tenant + lease fencing + workspaces + checkpoints + graph + vectors + durable inbox + scoped kv + audit + ws/asset tickets + ui leases + tunnel relay) and S3 spill/attachment/plugin-artifact store"
            );

            Ok(StorageBundle {
                plugin_documents,
                session_documents: Some(session_documents),
                sessions: Arc::clone(&pg_sessions) as Arc<dyn SessionPersistencePort>,
                session_leases: Some(pg_sessions as Arc<dyn SessionLeasePort>),
                memories: Arc::clone(&pg_multi_mem) as Arc<dyn MemoryRepository>,
                memory_resolver,
                graph,
                graph_resolver,
                vectors: Some(pg_multi_mem as Arc<dyn VectorIndexPort>),
                spills: Arc::new(s3_spills),
                projection_checkpoints: Some(pg_checkpoints as Arc<dyn ProjectionCheckpointPort>),
                durable_inbox: Some(pg_durable_inbox),
                scoped_storage: Some(pg_scoped_storage),
                attachments: Some(Arc::clone(&pg_s3_attachments) as _),
                image_resolver: Some(pg_s3_attachments as _),
                audit_persistence: Some(pg_audit),
                ws_ticket_backend: Some(pg_ws_tickets),
                asset_ticket_backend: Some(pg_asset_tickets),
                ui_lease_backend: Some(pg_ui_leases),
                tunnel_relay: Some(pg_tunnel_relay),
                sandbox_quota: Some(pg_sandbox_quota),
                workspace_coordinator,
                readiness_check: Some(cloud_readiness),
                plugin_artifact_store: Some(*s3_plugin_artifacts),
                s3_key_prefix,
            })
        }
    }
}

#[cfg(test)]
#[path = "storage_wiring_tests.rs"]
mod tests;
