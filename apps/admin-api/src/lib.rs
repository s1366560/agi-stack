//! Independent SaaS Admin Portal control-plane API service (`agistack-admin-api`).
//!
//! Exposes `/admin/api/v1/*` governance, quota, audit, Operator CR, external resource,
//! RFC 0001/0002 read-aggregation, and PlatformSuperadmin-only Host forwarding routes on
//! `--bind` (`:8080`) and isolated Prometheus metrics + probes on `--metrics-bind` (`:9091`).

pub mod auth;
pub mod cluster_observability;
pub mod cluster_telemetry;
pub mod config;
pub mod cubesandbox_client;
pub mod error;
pub mod fake_operator;
pub mod http_guard;
pub mod kube_mapping;
pub mod kube_operator;
pub mod metrics;
pub mod operator_port;
pub mod rate_limit;
pub mod routes;
pub mod secret_vault;
pub mod seed;
pub mod state;

pub use config::{parse_cli_args_with_lookup, AdminApiConfig, CliParseOutcome};
pub use metrics::build_metrics_router;
pub use routes::build_api_router;
pub use state::AppState;
