//! `agistack-admin-api` binary entrypoint.
//!
//! Launches two isolated HTTP listeners:
//! - Main API & optional SPA port (`--bind`, default `0.0.0.0:8080`)
//! - Internal Prometheus metrics & probe port (`--metrics-bind`, default `127.0.0.1:9091`)

use std::sync::Arc;

use agistack_admin_api::cluster_telemetry::{
    ClusterObservabilityReader, HttpHostForwardClient, HttpHostMetricsScraper,
    InMemoryClusterObservabilityReader, PgClusterObservabilityReader,
};
use agistack_admin_api::config::{
    parse_cli_args_with_lookup, AdminApiConfig, CliParseOutcome, USAGE,
};
use agistack_admin_api::cubesandbox_client::{CubeSandboxAdminClient, HttpCubeSandboxClient};
use agistack_admin_api::kube_operator::KubeOperatorPort;
use agistack_admin_api::metrics::{build_metrics_router, AdminMetrics};
use agistack_admin_api::operator_port::{
    DisabledOperatorPort, FakeOperatorPort, OperatorControlPort,
};
use agistack_admin_api::rate_limit::LoginRateLimiter;
use agistack_admin_api::routes::build_api_router;
use agistack_admin_api::secret_vault::{
    InMemoryProviderSecretStore, PgProviderSecretStore, ProviderSecretStore,
};
use agistack_admin_api::seed::{bootstrap_admin_if_configured, seed_dual_tenant_fixture};
use agistack_admin_api::state::AppState;
use agistack_saas_governance::{
    ConfirmRedemptionStore, DoubleConfirmService, ExternalResourceStore,
    InMemoryConfirmRedemptionStore, InMemoryExternalResourceStore, InMemoryPlatformAuditStore,
    InMemoryPlatformAuthStore, InMemoryQuotaLedger, PgConfirmRedemptionStore,
    PgExternalResourceStore, PgPlatformAuditStore, PgPlatformAuthStore, PgQuotaLedger,
    PlatformAuditStore, PlatformAuthStore, QuotaLedger,
};
use agistack_storage_pg::PgStore;
use agistack_vault_auth::SecretCipher;
use tokio::net::TcpListener;
use tokio::signal;

struct RuntimeStores {
    pg_pool: Option<sqlx::PgPool>,
    auth_store: Arc<dyn PlatformAuthStore>,
    quota_ledger: Arc<dyn QuotaLedger>,
    audit_store: Arc<dyn PlatformAuditStore>,
    external_store: Arc<dyn ExternalResourceStore>,
    secret_store: Arc<dyn ProviderSecretStore>,
    confirm_store: Arc<dyn ConfirmRedemptionStore>,
    observability_reader: Arc<dyn ClusterObservabilityReader>,
}

async fn build_runtime_state(cfg: &AdminApiConfig) -> Result<AppState, String> {
    let confirm_service = DoubleConfirmService::new(cfg.secret_key.clone())
        .map_err(|e| format!("init double-confirm service: {e}"))?;

    let cipher = match cfg.vault_master_key.as_deref() {
        Some(raw) => Some(
            SecretCipher::from_master_key_str(raw)
                .map_err(|_| "invalid AGISTACK_VAULT_MASTER_KEY format".to_string())?,
        ),
        None => None,
    };

    let stores = if cfg.in_memory {
        tracing::warn!(
            "running agistack-admin-api with ephemeral --in-memory stores (dev/test only)"
        );
        RuntimeStores {
            pg_pool: None,
            auth_store: Arc::new(InMemoryPlatformAuthStore::new()),
            quota_ledger: Arc::new(InMemoryQuotaLedger::new()),
            audit_store: Arc::new(InMemoryPlatformAuditStore::new()),
            external_store: Arc::new(InMemoryExternalResourceStore::new()),
            secret_store: Arc::new(InMemoryProviderSecretStore::new()),
            confirm_store: Arc::new(InMemoryConfirmRedemptionStore::new()),
            observability_reader: Arc::new(InMemoryClusterObservabilityReader::new()),
        }
    } else {
        let db_url = cfg
            .database_url
            .as_deref()
            .ok_or_else(|| "DATABASE_URL is required".to_string())?;
        let pg_store = PgStore::connect(db_url, cfg.pg_max_connections)
            .await
            .map_err(|e| format!("connect PostgreSQL: {e}"))?;
        if cfg.auto_migrate {
            pg_store
                .migrate()
                .await
                .map_err(|e| format!("run PostgreSQL migrations: {e}"))?;
        } else {
            pg_store
                .verify_migrations_present()
                .await
                .map_err(|e| format!("verify PostgreSQL schema version: {e}"))?;
        }
        let pool = pg_store.pool().clone();
        RuntimeStores {
            pg_pool: Some(pool.clone()),
            auth_store: Arc::new(PgPlatformAuthStore::new(pool.clone())),
            quota_ledger: Arc::new(PgQuotaLedger::new(pool.clone())),
            audit_store: Arc::new(PgPlatformAuditStore::new(pool.clone())),
            external_store: Arc::new(PgExternalResourceStore::new(pool.clone())),
            secret_store: Arc::new(PgProviderSecretStore::new(pg_store.secret_store(), cipher)),
            confirm_store: Arc::new(PgConfirmRedemptionStore::new(pool.clone())),
            observability_reader: Arc::new(PgClusterObservabilityReader::new(pool)),
        }
    };

    let operator_port: Arc<dyn OperatorControlPort> = if cfg.operator_control_enabled {
        let client = kube::Client::try_default()
            .await
            .map_err(|e| format!("init Kubernetes client for operator control: {e}"))?;
        Arc::new(KubeOperatorPort::new(
            client,
            cfg.watch_namespace.clone(),
            cfg.operator_metrics_url.clone(),
        ))
    } else if cfg.seed_dual_tenant_fixture {
        tracing::warn!(
            "using offline FakeOperatorPort for --seed-dual-tenant-fixture dev/E2E mode (--operator-control=false)"
        );
        Arc::new(FakeOperatorPort::with_sample_clusters())
    } else {
        Arc::new(DisabledOperatorPort {
            watch_namespace: cfg.watch_namespace.clone(),
        })
    };

    let cubesandbox_client: Arc<dyn CubeSandboxAdminClient> = Arc::new(HttpCubeSandboxClient::new(
        cfg.allowed_internal_hosts.clone(),
    ));
    let host_metrics_scraper = Arc::new(HttpHostMetricsScraper::new(cfg.host_url_override.clone()));
    let host_forward_client = Arc::new(HttpHostForwardClient::new(cfg.host_url_override.clone()));

    let state = AppState {
        secret_key: Arc::new(cfg.secret_key.clone()),
        pg_pool: stores.pg_pool,
        pg_project_id: cfg.pg_project_id.clone(),
        watch_namespace: cfg.watch_namespace.clone(),
        webhook_secret: cfg.webhook_secret.clone(),
        session_ttl_secs: cfg.session_ttl_secs,
        cors_origins: cfg.cors_origins.clone(),
        trust_proxy_headers: cfg.trust_proxy_headers,
        web_dist: cfg.web_dist.clone(),
        auth_store: stores.auth_store,
        quota_ledger: stores.quota_ledger,
        audit_store: stores.audit_store,
        external_store: stores.external_store,
        secret_store: stores.secret_store,
        confirm_service,
        confirm_store: stores.confirm_store,
        operator_port,
        cubesandbox_client,
        observability_reader: stores.observability_reader,
        host_metrics_scraper,
        host_forward_client,
        login_limiter: LoginRateLimiter::default(),
        metrics: Arc::new(AdminMetrics::new()),
    };

    if let (Some(email), Some(password)) = (
        cfg.bootstrap_admin_email.as_deref(),
        cfg.bootstrap_admin_password.as_deref(),
    ) {
        bootstrap_admin_if_configured(&state, email, password)
            .await
            .map_err(|e| format!("bootstrap admin user: {}", e.message()))?;
    }

    if cfg.seed_dual_tenant_fixture {
        tracing::info!("seeding idempotent dual-tenant E2E fixture (--seed-dual-tenant-fixture)");
        seed_dual_tenant_fixture(&state)
            .await
            .map_err(|e| format!("seed dual-tenant fixture: {}", e.message()))?;
    }

    Ok(state)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = signal::unix::signal(signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "agistack_admin_api=info,warn".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match parse_cli_args_with_lookup(&args, &|k| std::env::var(k).ok()) {
        Ok(CliParseOutcome::Help) => {
            println!("{USAGE}");
            return;
        }
        Ok(CliParseOutcome::Run(cfg)) => *cfg,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    let state = match build_runtime_state(&cfg).await {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize agistack-admin-api");
            eprintln!("startup error: {err}");
            std::process::exit(1);
        }
    };

    let api_router = build_api_router(state.clone());
    let metrics_router = build_metrics_router(state);

    let api_listener = match TcpListener::bind(cfg.bind).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("failed to bind API listener on {}: {err}", cfg.bind);
            std::process::exit(1);
        }
    };
    let metrics_listener = match TcpListener::bind(cfg.metrics_bind).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!(
                "failed to bind metrics listener on {}: {err}",
                cfg.metrics_bind
            );
            std::process::exit(1);
        }
    };

    tracing::info!(
        api_bind = %api_listener.local_addr().unwrap_or(cfg.bind),
        metrics_bind = %metrics_listener.local_addr().unwrap_or(cfg.metrics_bind),
        operator_control = cfg.operator_control_enabled,
        "agistack-admin-api listening"
    );

    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        tracing::info!("shutdown signal received; stopping agistack-admin-api");
        cancel_signal.cancel();
    });

    let api_cancel = cancel.clone();
    let metrics_cancel = cancel.clone();
    let api_fut = axum::serve(
        api_listener,
        api_router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move { api_cancel.cancelled().await });
    let metrics_fut = axum::serve(metrics_listener, metrics_router)
        .with_graceful_shutdown(async move { metrics_cancel.cancelled().await });

    let (api_res, metrics_res) = tokio::join!(api_fut, metrics_fut);
    if let Err(err) = api_res {
        tracing::error!(error = %err, "API server exited with error");
        std::process::exit(1);
    }
    if let Err(err) = metrics_res {
        tracing::error!(error = %err, "metrics server exited with error");
        std::process::exit(1);
    }
}
