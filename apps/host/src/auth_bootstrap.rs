//! Host authentication bootstrap, IPC secret enforcement, CORS origin resolution,
//! and encrypted credential vault initialization helpers.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use agistack_vault_auth::{ApplicationCredentialVault, TenantRole};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BootstrapAdminConfig {
    pub email: String,
    pub password: String,
    pub tenant_id: String,
    pub role: TenantRole,
}

pub(crate) fn resolve_bootstrap_admin_config(
    email_env: Option<&str>,
    password_env: Option<&str>,
    role_env: Option<&str>,
    tenant_env: Option<&str>,
) -> Result<Option<BootstrapAdminConfig>, String> {
    let role = match role_env.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => TenantRole::parse(raw)
            .ok_or_else(|| format!("invalid AGISTACK_BOOTSTRAP_ADMIN_ROLE '{raw}'"))?,
        None => TenantRole::Superadmin,
    };

    let Some(email) = email_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let password = password_env.unwrap_or_default();
    if password.trim().len() < 8 {
        return Err(
            "AGISTACK_BOOTSTRAP_ADMIN_PASSWORD must be set and contain at least 8 non-whitespace characters when AGISTACK_BOOTSTRAP_ADMIN_EMAIL is set"
                .into(),
        );
    }
    let tenant_id = tenant_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    Ok(Some(BootstrapAdminConfig {
        email: email.to_string(),
        password: password.to_string(),
        tenant_id,
        role,
    }))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CloudAuthPolicy {
    pub require_auth: bool,
    pub jwt_secret: Option<Vec<u8>>,
}

pub(crate) fn is_strong_jwt_secret(secret: &str) -> bool {
    secret.chars().filter(|c| !c.is_whitespace()).count() >= 32
        && secret != "agistack-dev-signing-secret-change-me"
}

pub(crate) fn resolve_cloud_auth_policy(
    allow_insecure_env: Option<&str>,
    secret_key_env: Option<&str>,
) -> Result<CloudAuthPolicy, String> {
    let allow_insecure = allow_insecure_env
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let require_auth = !allow_insecure;
    let secret = secret_key_env.map(str::trim).unwrap_or_default();
    if require_auth {
        if !is_strong_jwt_secret(secret) {
            return Err(
                "SECRET_KEY must be set to a strong secret (>= 32 non-whitespace characters) in cloud mode (or set AGISTACK_ALLOW_INSECURE_NO_AUTH=1 for local dev)"
                    .into(),
            );
        }
        Ok(CloudAuthPolicy {
            require_auth: true,
            jwt_secret: Some(secret.as_bytes().to_vec()),
        })
    } else {
        let jwt_secret = is_strong_jwt_secret(secret).then(|| secret.as_bytes().to_vec());
        Ok(CloudAuthPolicy {
            require_auth: false,
            jwt_secret,
        })
    }
}

/// Fail-closed enforcement for `host.require_ipc_secret` (Desktop profile).
pub(crate) fn resolve_desktop_ipc_secret(
    require_ipc_secret: bool,
    ipc_secret_env: Option<&str>,
) -> Result<Option<String>, String> {
    let trimmed = ipc_secret_env.map(str::trim).filter(|s| !s.is_empty());
    if let Some(secret) = trimmed {
        return Ok(Some(secret.to_string()));
    }
    if require_ipc_secret {
        return Err(
            "AGISTACK_IPC_SECRET must be set and non-empty when host.require_ipc_secret is enabled (desktop profile)"
                .into(),
        );
    }
    Ok(None)
}

/// Resolve effective CORS origins.
///
/// In non-loopback Cloud mode (`is_cloud && !is_loopback`):
/// - Rejects wildcard `"*"` fail-closed.
/// - Returns an empty allowlist when `AGISTACK_CORS_ORIGINS` is unset or empty
///   (never falls back to profile localhost defaults).
///
/// In Desktop or loopback dev mode, lets a non-empty `AGISTACK_CORS_ORIGINS`
/// comma-separated value explicitly override `profile_origins`.
pub(crate) fn resolve_cors_origins(
    profile_origins: &[String],
    env_origins: Option<&str>,
    is_cloud: bool,
    is_loopback: bool,
) -> Result<Vec<String>, String> {
    let non_loopback_cloud = is_cloud && !is_loopback;
    let Some(raw) = env_origins else {
        return if non_loopback_cloud {
            Ok(Vec::new())
        } else {
            Ok(profile_origins.to_vec())
        };
    };
    let mut seen = HashSet::new();
    let mut resolved = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
            tracing::warn!("ignoring invalid AGISTACK_CORS_ORIGINS entry containing control bytes");
            continue;
        }
        let normalized = if trimmed == "*" {
            if non_loopback_cloud {
                return Err(
                    "AGISTACK_CORS_ORIGINS must not contain wildcard '*' in non-loopback cloud mode"
                        .into(),
                );
            }
            "*".to_string()
        } else {
            trimmed.trim_end_matches('/').to_string()
        };
        if normalized.is_empty() {
            continue;
        }
        if seen.insert(normalized.clone()) {
            resolved.push(normalized);
        }
    }
    if resolved.is_empty() {
        if non_loopback_cloud {
            Ok(Vec::new())
        } else {
            Ok(profile_origins.to_vec())
        }
    } else {
        Ok(resolved)
    }
}

/// Open the encrypted [`ApplicationCredentialVault`] with explicit error logging
/// so vault initialization failures are never silently swallowed.
pub(crate) fn open_credential_vault(data_dir: &Path) -> Option<Arc<ApplicationCredentialVault>> {
    match ApplicationCredentialVault::open(data_dir) {
        Ok(vault) => Some(Arc::new(vault)),
        Err(err) => {
            tracing::error!(
                data_dir = %data_dir.display(),
                error = %err,
                "failed to open ApplicationCredentialVault; scoped plugin secrets will be unavailable"
            );
            None
        }
    }
}

/// Bootstrap an initial platform administrator when `AGISTACK_BOOTSTRAP_ADMIN_*` env vars are set
/// and the identity store is currently empty.
pub(crate) fn maybe_bootstrap_initial_admin(
    identity: &agistack_vault_auth::TenantUserStore,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(cfg) = resolve_bootstrap_admin_config(
        std::env::var("AGISTACK_BOOTSTRAP_ADMIN_EMAIL")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_BOOTSTRAP_ADMIN_PASSWORD")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_BOOTSTRAP_ADMIN_ROLE")
            .ok()
            .as_deref(),
        std::env::var("AGISTACK_BOOTSTRAP_ADMIN_TENANT")
            .ok()
            .as_deref(),
    )? {
        let created = identity
            .bootstrap_admin_if_empty(
                &cfg.email,
                "Platform Administrator",
                &cfg.password,
                &cfg.tenant_id,
                cfg.role,
            )
            .map_err(|err| format!("failed to bootstrap initial admin account: {err}"))?;
        if created {
            tracing::info!(
                email = %cfg.email,
                tenant = %cfg.tenant_id,
                role = cfg.role.as_str(),
                "bootstrapped initial platform admin account"
            );
        }
    }
    Ok(())
}

pub(crate) fn apply_http_auth_policy(
    mut state: agistack_api::ApiState,
    desktop_ipc_secret: Option<String>,
    cloud_auth_policy: Option<CloudAuthPolicy>,
) -> agistack_api::ApiState {
    if let Some(secret) = desktop_ipc_secret {
        state = state.with_ipc_secret(secret);
    }
    if let Some(policy) = cloud_auth_policy {
        if !policy.require_auth {
            tracing::warn!(
                "AGISTACK_ALLOW_INSECURE_NO_AUTH is enabled in cloud profile; authentication is DISABLED (dev/test only)"
            );
        }
        state = state.with_require_auth(policy.require_auth);
        if let Some(secret) = policy.jwt_secret {
            state = state.with_jwt_secret(secret);
        }
    } else if let Ok(jwt_secret) = std::env::var("SECRET_KEY") {
        let secret = jwt_secret.trim();
        if is_strong_jwt_secret(secret) {
            state = state.with_jwt_secret(secret.as_bytes().to_vec());
        }
    }
    state
}
