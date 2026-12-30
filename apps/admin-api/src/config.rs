//! CLI argument and environment variable configuration for `agistack-admin-api`.
//!
//! Aligns 1:1 with the environment variables injected by `AgiStackAdminPortal` in
//! `apps/operator/src/builders/admin_portal.rs`.

use std::net::SocketAddr;
use std::path::PathBuf;

/// Minimum required length (bytes) for `SECRET_KEY` (fail-closed on startup).
pub const MIN_SECRET_KEY_BYTES: usize = 32;

pub const DEFAULT_ADMIN_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_METRICS_BIND: &str = "127.0.0.1:9091";
pub const DEFAULT_PG_PROJECT_ID: &str = "default";
pub const DEFAULT_PG_MAX_CONNECTIONS: u32 = 16;
pub const DEFAULT_SESSION_TTL_SECS: u64 = 8 * 3600;

pub const USAGE: &str = "\
Usage: agistack-admin-api [options]

Options:
  --bind <addr>                       Main API bind address (env: AGISTACK_ADMIN_BIND, default: 0.0.0.0:8080)
  --metrics-bind <addr>               Internal metrics/probes bind address (env: AGISTACK_ADMIN_METRICS_BIND, default: 127.0.0.1:9091)
  --web-dist <dir>                    Optional static SPA dist directory (env: AGISTACK_ADMIN_WEB_DIST)
  --database-url <url>                PostgreSQL connection URL (env: DATABASE_URL)
  --in-memory                         Run with ephemeral in-memory stores (dev/test only)
  --secret-key <key>                  HMAC signing secret >= 32 bytes (env: SECRET_KEY)
  --vault-master-key <key>            Optional 32-byte hex/base64 vault key (env: AGISTACK_VAULT_MASTER_KEY)
  --pg-project-id <id>                Control-plane PG project scope (env: AGISTACK_PG_PROJECT_ID, default: default)
  --pg-max-connections <n>            PG connection pool max size (env: AGISTACK_PG_MAX_CONNECTIONS, default: 16)
  --operator-control[=bool]           Enable Kubernetes Operator CR control (env: AGISTACK_OPERATOR_CONTROL_ENABLED)
  --watch-namespace <ns>              Optional namespace scope (env: AGISTACK_OPERATOR_WATCH_NAMESPACE)
  --operator-metrics-url <url>        Optional Operator metrics URL (env: AGISTACK_OPERATOR_METRICS_URL)
  --cors-origins <csv>                Explicit CORS origin allowlist (env: AGISTACK_ADMIN_CORS_ORIGINS)
  --allowed-internal-hosts <csv>      Explicit internal host allowlist for outbound provider HTTP (env: AGISTACK_ADMIN_ALLOWED_INTERNAL_HOSTS)
  --trust-proxy-headers[=bool]        Trust X-Forwarded-For for login rate-limiting (env: AGISTACK_ADMIN_TRUST_PROXY_HEADERS, default: false)
  --bootstrap-admin-email <email>     Optional bootstrap superadmin email (env: AGISTACK_BOOTSTRAP_ADMIN_EMAIL)
  --bootstrap-admin-password <pw>     Optional bootstrap superadmin password (env: AGISTACK_BOOTSTRAP_ADMIN_PASSWORD)
  --webhook-secret <secret>           Optional CubeSandbox webhook HMAC secret (env: AGISTACK_CUBESANDBOX_WEBHOOK_SECRET)
  --host-url-override <url>           Optional Host base URL override for local/E2E tests (env: AGISTACK_ADMIN_HOST_URL_OVERRIDE)
  --auto-migrate[=bool]               Run PG migrations on startup (env: AGISTACK_ADMIN_AUTO_MIGRATE)
  --seed-dual-tenant-fixture          Opt-in idempotent seed for dual-tenant E2E fixture
  -h, --help                          Show this help text
";

/// Validated runtime configuration for `agistack-admin-api`.
#[derive(Clone)]
pub struct AdminApiConfig {
    pub bind: SocketAddr,
    pub metrics_bind: SocketAddr,
    pub web_dist: Option<PathBuf>,
    pub database_url: Option<String>,
    pub in_memory: bool,
    pub secret_key: Vec<u8>,
    pub vault_master_key: Option<String>,
    pub pg_project_id: String,
    pub pg_max_connections: u32,
    pub operator_control_enabled: bool,
    pub watch_namespace: Option<String>,
    pub operator_metrics_url: Option<String>,
    pub cors_origins: Vec<String>,
    pub allowed_internal_hosts: Vec<String>,
    pub trust_proxy_headers: bool,
    pub bootstrap_admin_email: Option<String>,
    pub bootstrap_admin_password: Option<String>,
    pub webhook_secret: Option<String>,
    pub host_url_override: Option<String>,
    pub auto_migrate: bool,
    pub seed_dual_tenant_fixture: bool,
    pub session_ttl_secs: u64,
}

impl std::fmt::Debug for AdminApiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminApiConfig")
            .field("bind", &self.bind)
            .field("metrics_bind", &self.metrics_bind)
            .field("web_dist", &self.web_dist)
            .field(
                "database_url",
                &self.database_url.as_ref().map(|_| "[REDACTED]"),
            )
            .field("in_memory", &self.in_memory)
            .field("secret_key_len", &self.secret_key.len())
            .field("has_vault_master_key", &self.vault_master_key.is_some())
            .field("pg_project_id", &self.pg_project_id)
            .field("pg_max_connections", &self.pg_max_connections)
            .field("operator_control_enabled", &self.operator_control_enabled)
            .field("watch_namespace", &self.watch_namespace)
            .field("operator_metrics_url", &self.operator_metrics_url)
            .field("cors_origins", &self.cors_origins)
            .field("allowed_internal_hosts", &self.allowed_internal_hosts)
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("bootstrap_admin_email", &self.bootstrap_admin_email)
            .field("has_webhook_secret", &self.webhook_secret.is_some())
            .field("host_url_override", &self.host_url_override)
            .field("auto_migrate", &self.auto_migrate)
            .field("seed_dual_tenant_fixture", &self.seed_dual_tenant_fixture)
            .finish()
    }
}

/// Outcome of CLI + environment parsing.
#[derive(Debug)]
pub enum CliParseOutcome {
    Run(Box<AdminApiConfig>),
    Help,
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn parse_bool_str(raw: &str, flag: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("invalid boolean '{other}' for {flag}")),
    }
}

fn parse_cors_origins(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_string)
        .collect()
}

fn take_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

/// Parse CLI arguments layered over environment lookup (pure and deterministic).
pub fn parse_cli_args_with_lookup<F>(args: &[String], lookup: &F) -> Result<CliParseOutcome, String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut bind_raw =
        non_empty(lookup("AGISTACK_ADMIN_BIND")).unwrap_or_else(|| DEFAULT_ADMIN_BIND.to_string());
    let mut metrics_bind_raw = non_empty(lookup("AGISTACK_ADMIN_METRICS_BIND"))
        .unwrap_or_else(|| DEFAULT_METRICS_BIND.to_string());
    let mut web_dist = non_empty(lookup("AGISTACK_ADMIN_WEB_DIST")).map(PathBuf::from);
    let mut database_url = non_empty(lookup("DATABASE_URL"));
    let mut in_memory = false;
    let mut secret_key_raw = lookup("SECRET_KEY");
    let mut vault_master_key = non_empty(lookup("AGISTACK_VAULT_MASTER_KEY"));
    let mut pg_project_id = non_empty(lookup("AGISTACK_PG_PROJECT_ID"))
        .unwrap_or_else(|| DEFAULT_PG_PROJECT_ID.to_string());
    let mut pg_max_connections = non_empty(lookup("AGISTACK_PG_MAX_CONNECTIONS"))
        .map(|v| {
            v.parse::<u32>()
                .map_err(|_| format!("invalid AGISTACK_PG_MAX_CONNECTIONS '{v}'"))
        })
        .transpose()?
        .unwrap_or(DEFAULT_PG_MAX_CONNECTIONS);
    let mut operator_control_enabled = non_empty(lookup("AGISTACK_OPERATOR_CONTROL_ENABLED"))
        .map(|v| parse_bool_str(&v, "AGISTACK_OPERATOR_CONTROL_ENABLED"))
        .transpose()?
        .unwrap_or(false);
    let mut watch_namespace = non_empty(lookup("AGISTACK_OPERATOR_WATCH_NAMESPACE"));
    let mut operator_metrics_url = non_empty(lookup("AGISTACK_OPERATOR_METRICS_URL"));
    let mut cors_origins = non_empty(lookup("AGISTACK_ADMIN_CORS_ORIGINS"))
        .map(|v| parse_cors_origins(&v))
        .unwrap_or_default();
    let mut allowed_internal_hosts = non_empty(lookup("AGISTACK_ADMIN_ALLOWED_INTERNAL_HOSTS"))
        .map(|v| parse_cors_origins(&v))
        .unwrap_or_default();
    let mut trust_proxy_headers = non_empty(lookup("AGISTACK_ADMIN_TRUST_PROXY_HEADERS"))
        .map(|v| parse_bool_str(&v, "AGISTACK_ADMIN_TRUST_PROXY_HEADERS"))
        .transpose()?
        .unwrap_or(false);
    let mut bootstrap_admin_email = non_empty(lookup("AGISTACK_BOOTSTRAP_ADMIN_EMAIL"));
    let mut bootstrap_admin_password = non_empty(lookup("AGISTACK_BOOTSTRAP_ADMIN_PASSWORD"));
    let mut webhook_secret = non_empty(lookup("AGISTACK_CUBESANDBOX_WEBHOOK_SECRET"));
    let mut host_url_override = non_empty(lookup("AGISTACK_ADMIN_HOST_URL_OVERRIDE"));
    let mut auto_migrate = non_empty(lookup("AGISTACK_ADMIN_AUTO_MIGRATE"))
        .map(|v| parse_bool_str(&v, "AGISTACK_ADMIN_AUTO_MIGRATE"))
        .transpose()?
        .unwrap_or(false);
    let mut seed_dual_tenant_fixture = false;

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if matches!(arg, "-h" | "--help" | "help") {
            return Ok(CliParseOutcome::Help);
        } else if arg == "--bind" {
            bind_raw = take_value(args, &mut idx, "--bind")?;
        } else if let Some(val) = arg.strip_prefix("--bind=") {
            bind_raw = val.to_string();
        } else if arg == "--metrics-bind" {
            metrics_bind_raw = take_value(args, &mut idx, "--metrics-bind")?;
        } else if let Some(val) = arg.strip_prefix("--metrics-bind=") {
            metrics_bind_raw = val.to_string();
        } else if arg == "--web-dist" {
            web_dist =
                non_empty(Some(take_value(args, &mut idx, "--web-dist")?)).map(PathBuf::from);
        } else if let Some(val) = arg.strip_prefix("--web-dist=") {
            web_dist = non_empty(Some(val.to_string())).map(PathBuf::from);
        } else if arg == "--database-url" {
            database_url = non_empty(Some(take_value(args, &mut idx, "--database-url")?));
        } else if let Some(val) = arg.strip_prefix("--database-url=") {
            database_url = non_empty(Some(val.to_string()));
        } else if arg == "--in-memory" {
            in_memory = true;
        } else if arg == "--secret-key" {
            secret_key_raw = Some(take_value(args, &mut idx, "--secret-key")?);
        } else if let Some(val) = arg.strip_prefix("--secret-key=") {
            secret_key_raw = Some(val.to_string());
        } else if arg == "--vault-master-key" {
            vault_master_key = non_empty(Some(take_value(args, &mut idx, "--vault-master-key")?));
        } else if let Some(val) = arg.strip_prefix("--vault-master-key=") {
            vault_master_key = non_empty(Some(val.to_string()));
        } else if arg == "--pg-project-id" {
            pg_project_id = take_value(args, &mut idx, "--pg-project-id")?;
        } else if let Some(val) = arg.strip_prefix("--pg-project-id=") {
            pg_project_id = val.to_string();
        } else if arg == "--pg-max-connections" {
            let v = take_value(args, &mut idx, "--pg-max-connections")?;
            pg_max_connections = v
                .parse::<u32>()
                .map_err(|_| format!("invalid --pg-max-connections '{v}'"))?;
        } else if let Some(val) = arg.strip_prefix("--pg-max-connections=") {
            pg_max_connections = val
                .parse::<u32>()
                .map_err(|_| format!("invalid --pg-max-connections '{val}'"))?;
        } else if arg == "--operator-control" {
            operator_control_enabled = true;
        } else if let Some(val) = arg.strip_prefix("--operator-control=") {
            operator_control_enabled = parse_bool_str(val, "--operator-control")?;
        } else if arg == "--watch-namespace" {
            watch_namespace = non_empty(Some(take_value(args, &mut idx, "--watch-namespace")?));
        } else if let Some(val) = arg.strip_prefix("--watch-namespace=") {
            watch_namespace = non_empty(Some(val.to_string()));
        } else if arg == "--operator-metrics-url" {
            operator_metrics_url =
                non_empty(Some(take_value(args, &mut idx, "--operator-metrics-url")?));
        } else if let Some(val) = arg.strip_prefix("--operator-metrics-url=") {
            operator_metrics_url = non_empty(Some(val.to_string()));
        } else if arg == "--cors-origins" {
            cors_origins = parse_cors_origins(&take_value(args, &mut idx, "--cors-origins")?);
        } else if let Some(val) = arg.strip_prefix("--cors-origins=") {
            cors_origins = parse_cors_origins(val);
        } else if arg == "--allowed-internal-hosts" {
            allowed_internal_hosts =
                parse_cors_origins(&take_value(args, &mut idx, "--allowed-internal-hosts")?);
        } else if let Some(val) = arg.strip_prefix("--allowed-internal-hosts=") {
            allowed_internal_hosts = parse_cors_origins(val);
        } else if arg == "--trust-proxy-headers" {
            trust_proxy_headers = true;
        } else if let Some(val) = arg.strip_prefix("--trust-proxy-headers=") {
            trust_proxy_headers = parse_bool_str(val, "--trust-proxy-headers")?;
        } else if arg == "--bootstrap-admin-email" {
            bootstrap_admin_email =
                non_empty(Some(take_value(args, &mut idx, "--bootstrap-admin-email")?));
        } else if let Some(val) = arg.strip_prefix("--bootstrap-admin-email=") {
            bootstrap_admin_email = non_empty(Some(val.to_string()));
        } else if arg == "--bootstrap-admin-password" {
            bootstrap_admin_password = non_empty(Some(take_value(
                args,
                &mut idx,
                "--bootstrap-admin-password",
            )?));
        } else if let Some(val) = arg.strip_prefix("--bootstrap-admin-password=") {
            bootstrap_admin_password = non_empty(Some(val.to_string()));
        } else if arg == "--webhook-secret" {
            webhook_secret = non_empty(Some(take_value(args, &mut idx, "--webhook-secret")?));
        } else if let Some(val) = arg.strip_prefix("--webhook-secret=") {
            webhook_secret = non_empty(Some(val.to_string()));
        } else if arg == "--host-url-override" {
            host_url_override = non_empty(Some(take_value(args, &mut idx, "--host-url-override")?));
        } else if let Some(val) = arg.strip_prefix("--host-url-override=") {
            host_url_override = non_empty(Some(val.to_string()));
        } else if arg == "--auto-migrate" {
            auto_migrate = true;
        } else if let Some(val) = arg.strip_prefix("--auto-migrate=") {
            auto_migrate = parse_bool_str(val, "--auto-migrate")?;
        } else if arg == "--seed-dual-tenant-fixture" {
            seed_dual_tenant_fixture = true;
        } else {
            return Err(format!("unknown flag '{arg}'\n\n{USAGE}"));
        }
        idx += 1;
    }

    let bind: SocketAddr = bind_raw
        .trim()
        .parse()
        .map_err(|e| format!("invalid --bind address '{bind_raw}': {e}"))?;
    let metrics_bind: SocketAddr = metrics_bind_raw
        .trim()
        .parse()
        .map_err(|e| format!("invalid --metrics-bind address '{metrics_bind_raw}': {e}"))?;
    if bind == metrics_bind && bind.port() != 0 {
        return Err(format!(
            "--metrics-bind ({metrics_bind}) must be isolated from --bind ({bind})"
        ));
    }

    let secret_str = secret_key_raw
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if secret_str.len() < MIN_SECRET_KEY_BYTES {
        return Err(format!(
            "SECRET_KEY must be at least {MIN_SECRET_KEY_BYTES} bytes (got {} bytes); refusing to start fail-closed",
            secret_str.len()
        ));
    }

    if !in_memory && database_url.is_none() {
        return Err(
            "DATABASE_URL (or --database-url) is required unless --in-memory is explicitly enabled"
                .into(),
        );
    }

    if pg_project_id.trim().is_empty() {
        return Err("AGISTACK_PG_PROJECT_ID must be non-empty".into());
    }

    Ok(CliParseOutcome::Run(Box::new(AdminApiConfig {
        bind,
        metrics_bind,
        web_dist,
        database_url,
        in_memory,
        secret_key: secret_str.into_bytes(),
        vault_master_key,
        pg_project_id: pg_project_id.trim().to_string(),
        pg_max_connections: pg_max_connections.max(2),
        operator_control_enabled,
        watch_namespace,
        operator_metrics_url,
        cors_origins,
        allowed_internal_hosts,
        trust_proxy_headers,
        bootstrap_admin_email,
        bootstrap_admin_password,
        webhook_secret,
        host_url_override,
        auto_migrate,
        seed_dual_tenant_fixture,
        session_ttl_secs: DEFAULT_SESSION_TTL_SECS,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn rejects_short_or_missing_secret_key_fail_closed() {
        let env = lookup_from(&[
            ("SECRET_KEY", "short-key"),
            ("DATABASE_URL", "postgres://u:p@127.0.0.1:5432/agistack"),
        ]);
        let err = parse_cli_args_with_lookup(&[], &env).unwrap_err();
        assert!(err.contains("at least 32 bytes"), "got {err}");
    }

    #[test]
    fn parses_operator_injected_env_vars_and_rejects_wildcard_cors() {
        let env = lookup_from(&[
            ("SECRET_KEY", "0123456789abcdef0123456789abcdef"),
            ("DATABASE_URL", "postgres://u:p@127.0.0.1:5432/agistack"),
            ("AGISTACK_ADMIN_BIND", "0.0.0.0:8080"),
            ("AGISTACK_ADMIN_METRICS_BIND", "0.0.0.0:9091"),
            ("AGISTACK_OPERATOR_CONTROL_ENABLED", "true"),
            ("AGISTACK_OPERATOR_WATCH_NAMESPACE", "agistack-prod"),
            (
                "AGISTACK_OPERATOR_METRICS_URL",
                "http://agistack-operator:8081/metrics",
            ),
            (
                "AGISTACK_ADMIN_CORS_ORIGINS",
                "*, https://admin.example.com, ",
            ),
            ("AGISTACK_PG_PROJECT_ID", "prod-cp"),
            ("AGISTACK_PG_MAX_CONNECTIONS", "24"),
            ("AGISTACK_ADMIN_WEB_DIST", "/srv/agistack/admin-web-dist"),
        ]);
        let CliParseOutcome::Run(cfg) = parse_cli_args_with_lookup(&[], &env).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(cfg.bind.port(), 8080);
        assert_eq!(cfg.metrics_bind.port(), 9091);
        assert!(cfg.operator_control_enabled);
        assert_eq!(cfg.watch_namespace.as_deref(), Some("agistack-prod"));
        assert_eq!(cfg.pg_project_id, "prod-cp");
        assert_eq!(cfg.pg_max_connections, 24);
        assert_eq!(cfg.cors_origins, vec!["https://admin.example.com"]);
        assert_eq!(
            cfg.web_dist.as_deref(),
            Some(std::path::Path::new("/srv/agistack/admin-web-dist"))
        );
    }

    #[test]
    fn rejects_colliding_bind_and_metrics_bind() {
        let env = lookup_from(&[
            ("SECRET_KEY", "0123456789abcdef0123456789abcdef"),
            ("AGISTACK_ADMIN_BIND", "127.0.0.1:8080"),
            ("AGISTACK_ADMIN_METRICS_BIND", "127.0.0.1:8080"),
        ]);
        let args = vec!["--in-memory".to_string()];
        let err = parse_cli_args_with_lookup(&args, &env).unwrap_err();
        assert!(err.contains("must be isolated"));
    }
}
