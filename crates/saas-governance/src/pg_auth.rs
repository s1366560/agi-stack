//! PostgreSQL implementation of [`PlatformAuthStore`] reusing the existing identity tables
//! (`tenants`, `users`, `memberships`, `api_keys`, `user_sessions`) plus migration `0014` tables.

use agistack_admin_contracts::{
    AdminApiKeyDto, AdminMembershipDto, AdminSessionSummaryDto, AdminTenantDto, AdminTenantStatus,
    AdminUserDto, ClusterIsolationMode, PlatformRoleDto, TenantClusterBindingDto,
};
use agistack_vault_auth::verify_password;
use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::auth_store::{
    DataPlaneAccessVerdict, PlatformAuthStore, PlatformRoleBinding, VerifiedIdentity,
};
use crate::error::{map_pg_err, now_ms, GovernanceError, GovernanceResult};

pub(crate) fn pg_err(context: &str, err: sqlx::Error) -> GovernanceError {
    map_pg_err(context, err)
}

fn parse_tenant_status_strict(raw: &str) -> GovernanceResult<AdminTenantStatus> {
    AdminTenantStatus::parse(raw)
        .ok_or_else(|| GovernanceError::Storage(format!("unknown tenant status '{raw}'")))
}

/// PostgreSQL-backed [`PlatformAuthStore`] sharing the exact same tables as `agistack-host`.
#[derive(Clone)]
pub struct PgPlatformAuthStore {
    pub(crate) pool: PgPool,
}

impl PgPlatformAuthStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Persist a login session with an explicit `session_id` (e.g. Host JWT `auth-*` ID).
    pub async fn create_session_with_id(
        &self,
        session_id: &str,
        user_id: &str,
        tenant_id: &str,
        token_hash: &str,
        expires_at_ms: i64,
    ) -> GovernanceResult<AdminSessionSummaryDto> {
        let now = now_ms();
        sqlx::query(
            "INSERT INTO user_sessions (id, user_id, tenant_id, refresh_token_hash, expires_at_ms, created_at_ms) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(tenant_id)
        .bind(token_hash)
        .bind(expires_at_ms)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("insert user_sessions", e))?;
        Ok(AdminSessionSummaryDto {
            session_id: session_id.to_string(),
            user_id: user_id.to_string(),
            tenant_id: tenant_id.to_string(),
            created_at_ms: now,
            expires_at_ms,
            revoked_at_ms: None,
            active: expires_at_ms > now,
        })
    }

    /// Single indexed query verifying `users.is_active`, `memberships`, `tenants.status`
    /// (fail-closed on unknown status), `platform_role_bindings` (D-3), and (for JWT)
    /// `user_sessions` non-revoked/unexpired state.
    pub async fn verify_data_plane_access(
        &self,
        user_id: &str,
        tenant_id: &str,
        session_id: Option<&str>,
        auth_method: &str,
        credential_role: Option<&str>,
    ) -> GovernanceResult<DataPlaneAccessVerdict> {
        let is_jwt = auth_method == "jwt";
        let now = now_ms();
        let row = if is_jwt {
            sqlx::query(
                "SELECT u.is_active, m.role AS membership_role, t.status AS tenant_status, \
                        p.user_id AS binding_user_id, p.role AS platform_role, p.revoked_at_ms AS platform_revoked_at_ms, \
                        s.id AS session_row_id, s.revoked_at_ms AS session_revoked_at_ms, s.expires_at_ms AS session_expires_at_ms \
                 FROM users u \
                 JOIN memberships m ON m.user_id = u.id AND m.tenant_id = $2 \
                 JOIN tenants t ON t.id = m.tenant_id \
                 LEFT JOIN platform_role_bindings p ON p.user_id = u.id \
                 LEFT JOIN user_sessions s ON s.id = $3 AND s.user_id = u.id AND s.tenant_id = m.tenant_id \
                 WHERE u.id = $1",
            )
            .bind(user_id)
            .bind(tenant_id)
            .bind(session_id.unwrap_or(""))
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| pg_err("verify data plane access", e))?
        } else {
            sqlx::query(
                "SELECT u.is_active, m.role AS membership_role, t.status AS tenant_status, \
                        p.user_id AS binding_user_id, p.role AS platform_role, p.revoked_at_ms AS platform_revoked_at_ms, \
                        NULL::text AS session_row_id, NULL::bigint AS session_revoked_at_ms, NULL::bigint AS session_expires_at_ms \
                 FROM users u \
                 JOIN memberships m ON m.user_id = u.id AND m.tenant_id = $2 \
                 JOIN tenants t ON t.id = m.tenant_id \
                 LEFT JOIN platform_role_bindings p ON p.user_id = u.id \
                 WHERE u.id = $1",
            )
            .bind(user_id)
            .bind(tenant_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| pg_err("verify data plane access", e))?
        };

        let Some(row) = row else {
            return Ok(DataPlaneAccessVerdict::UserInactive(format!(
                "user '{user_id}' has no active membership in tenant '{tenant_id}'"
            )));
        };
        let is_active: bool = row.get("is_active");
        if !is_active {
            return Ok(DataPlaneAccessVerdict::UserInactive(format!(
                "user '{user_id}' is inactive"
            )));
        }
        let status_raw: String = row.get("tenant_status");
        let tenant_status = parse_tenant_status_strict(&status_raw)?;

        if is_jwt {
            let sid_present = session_id.is_some_and(|s| !s.trim().is_empty());
            let session_row_id: Option<String> = row.get("session_row_id");
            let session_revoked_at_ms: Option<i64> = row.get("session_revoked_at_ms");
            let session_expires_at_ms: Option<i64> = row.get("session_expires_at_ms");
            let session_valid = sid_present
                && session_row_id.is_some()
                && session_revoked_at_ms.is_none()
                && session_expires_at_ms.is_some_and(|exp| exp > now);
            if !session_valid {
                return Ok(DataPlaneAccessVerdict::SessionRevoked(
                    "session has been revoked or expired".into(),
                ));
            }
        }

        let membership_role: String = row.get("membership_role");
        let binding_exists = row.get::<Option<String>, _>("binding_user_id").is_some();
        let platform_role: Option<String> = row.get("platform_role");
        let platform_revoked_at_ms: Option<i64> = row.get("platform_revoked_at_ms");
        let user_is_platform_superadmin = if binding_exists {
            platform_revoked_at_ms.is_none()
                && platform_role.as_deref() == Some(PlatformRoleDto::PlatformSuperadmin.as_str())
        } else {
            membership_role.eq_ignore_ascii_case("superadmin")
        };
        let is_platform_superadmin = crate::auth_store::effective_credential_superadmin(
            user_is_platform_superadmin,
            auth_method,
            credential_role,
        );

        if tenant_status != AdminTenantStatus::Active && !is_platform_superadmin {
            return Ok(DataPlaneAccessVerdict::TenantSuspended(format!(
                "tenant '{tenant_id}' is {}",
                tenant_status.as_str()
            )));
        }

        Ok(DataPlaneAccessVerdict::Allowed {
            is_platform_superadmin,
        })
    }

    async fn resolve_platform_role_for(
        &self,
        user_id: &str,
        tenant_role: &str,
    ) -> GovernanceResult<Option<PlatformRoleDto>> {
        let row = sqlx::query(
            "SELECT role, revoked_at_ms FROM platform_role_bindings WHERE user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("lookup platform role", e))?;
        if let Some(r) = row {
            // An explicit binding row (active or revoked) is authoritative and must
            // never fall back to legacy `memberships.role = 'superadmin'`.
            let revoked_at_ms: Option<i64> = r.get("revoked_at_ms");
            if revoked_at_ms.is_some() {
                return Ok(None);
            }
            let raw: String = r.get("role");
            return Ok(PlatformRoleDto::parse(&raw));
        }
        if tenant_role == "superadmin" {
            Ok(Some(PlatformRoleDto::PlatformSuperadmin))
        } else {
            Ok(None)
        }
    }
}

#[async_trait]
impl PlatformAuthStore for PgPlatformAuthStore {
    async fn authenticate(
        &self,
        email: &str,
        password: &str,
        requested_tenant_id: Option<&str>,
    ) -> GovernanceResult<VerifiedIdentity> {
        let email_norm = email.trim().to_ascii_lowercase();
        let Some(user_row) = sqlx::query(
            "SELECT id, email, display_name, password_hash, is_active, preferred_locale, preferred_timezone \
             FROM users WHERE LOWER(email) = $1",
        )
        .bind(&email_norm)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("query user by email", e))?
        else {
            let _ = verify_password(password, crate::auth_store::dummy_bcrypt_hash());
            return Err(GovernanceError::Forbidden("invalid credentials".into()));
        };

        let is_active: bool = user_row.get("is_active");
        if !is_active {
            let _ = verify_password(password, crate::auth_store::dummy_bcrypt_hash());
            return Err(GovernanceError::Forbidden("invalid credentials".into()));
        }
        let pw_hash: String = user_row.get("password_hash");
        if !verify_password(password, &pw_hash) {
            return Err(GovernanceError::Forbidden("invalid credentials".into()));
        }
        let user_id: String = user_row.get("id");
        let membership_row = if let Some(tid) = requested_tenant_id {
            sqlx::query(
                "SELECT m.tenant_id, m.role, t.status, t.default_locale, t.default_timezone \
                 FROM memberships m JOIN tenants t ON t.id = m.tenant_id \
                 WHERE m.user_id = $1 AND m.tenant_id = $2",
            )
            .bind(&user_id)
            .bind(tid)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| pg_err("query requested membership", e))?
        } else {
            sqlx::query(
                "SELECT m.tenant_id, m.role, t.status, t.default_locale, t.default_timezone \
                 FROM memberships m JOIN tenants t ON t.id = m.tenant_id \
                 WHERE m.user_id = $1 ORDER BY m.created_at_ms ASC LIMIT 1",
            )
            .bind(&user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| pg_err("query default membership", e))?
        }
        .ok_or_else(|| {
            GovernanceError::Forbidden("user has no matching tenant membership".into())
        })?;

        let tenant_id: String = membership_row.get("tenant_id");
        let tenant_role: String = membership_row.get("role");
        let status_raw: String = membership_row.get("status");
        let tenant_status = parse_tenant_status_strict(&status_raw)?;
        let platform_role = self
            .resolve_platform_role_for(&user_id, &tenant_role)
            .await?;
        if tenant_status != AdminTenantStatus::Active && platform_role.is_none() {
            return Err(GovernanceError::Forbidden(format!(
                "tenant '{tenant_id}' is {}",
                tenant_status.as_str()
            )));
        }

        Ok(VerifiedIdentity {
            user_id,
            email: user_row.get("email"),
            display_name: user_row.get("display_name"),
            is_active,
            tenant_id,
            tenant_status,
            tenant_role,
            platform_role,
            preferred_locale: user_row.get("preferred_locale"),
            preferred_timezone: user_row.get("preferred_timezone"),
            tenant_default_locale: membership_row.get("default_locale"),
            tenant_default_timezone: membership_row.get("default_timezone"),
        })
    }

    async fn resolve_active_identity(
        &self,
        user_id: &str,
        tenant_id: &str,
        session_id: &str,
    ) -> GovernanceResult<Option<VerifiedIdentity>> {
        let now = now_ms();
        let row = sqlx::query(
            "SELECT u.email, u.display_name, u.is_active, u.preferred_locale, u.preferred_timezone, \
                    m.role, t.status, t.default_locale, t.default_timezone \
             FROM user_sessions s \
             JOIN users u ON u.id = s.user_id \
             JOIN memberships m ON m.user_id = s.user_id AND m.tenant_id = s.tenant_id \
             JOIN tenants t ON t.id = s.tenant_id \
             WHERE s.id = $1 AND s.user_id = $2 AND s.tenant_id = $3 \
               AND s.revoked_at_ms IS NULL AND s.expires_at_ms > $4",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(tenant_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("resolve active session identity", e))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let is_active: bool = row.get("is_active");
        if !is_active {
            return Ok(None);
        }
        let tenant_role: String = row.get("role");
        let status_raw: String = row.get("status");
        let tenant_status = parse_tenant_status_strict(&status_raw)?;
        let platform_role = self
            .resolve_platform_role_for(user_id, &tenant_role)
            .await?;
        if tenant_status != AdminTenantStatus::Active && platform_role.is_none() {
            return Ok(None);
        }
        Ok(Some(VerifiedIdentity {
            user_id: user_id.to_string(),
            email: row.get("email"),
            display_name: row.get("display_name"),
            is_active,
            tenant_id: tenant_id.to_string(),
            tenant_status,
            tenant_role,
            platform_role,
            preferred_locale: row.get("preferred_locale"),
            preferred_timezone: row.get("preferred_timezone"),
            tenant_default_locale: row.get("default_locale"),
            tenant_default_timezone: row.get("default_timezone"),
        }))
    }

    async fn create_session(
        &self,
        user_id: &str,
        tenant_id: &str,
        token_hash: &str,
        expires_at_ms: i64,
    ) -> GovernanceResult<AdminSessionSummaryDto> {
        let session_id = format!("asess_{}", Uuid::new_v4().simple());
        self.create_session_with_id(&session_id, user_id, tenant_id, token_hash, expires_at_ms)
            .await
    }

    async fn is_session_active(&self, session_id: &str) -> GovernanceResult<bool> {
        let now = now_ms();
        let active: Option<bool> = sqlx::query_scalar(
            "SELECT (revoked_at_ms IS NULL AND expires_at_ms > $2) FROM user_sessions WHERE id = $1",
        )
        .bind(session_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("check session active", e))?;
        Ok(active.unwrap_or(false))
    }

    async fn revoke_session(&self, session_id: &str) -> GovernanceResult<bool> {
        let res = sqlx::query(
            "UPDATE user_sessions SET revoked_at_ms = $2 WHERE id = $1 AND revoked_at_ms IS NULL",
        )
        .bind(session_id)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("revoke session", e))?;
        Ok(res.rows_affected() > 0)
    }

    async fn revoke_all_user_sessions(&self, user_id: &str) -> GovernanceResult<u64> {
        let res = sqlx::query(
            "UPDATE user_sessions SET revoked_at_ms = $2 WHERE user_id = $1 AND revoked_at_ms IS NULL",
        )
        .bind(user_id)
        .bind(now_ms())
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("revoke all user sessions", e))?;
        Ok(res.rows_affected())
    }

    async fn list_user_sessions(
        &self,
        user_id: &str,
    ) -> GovernanceResult<Vec<AdminSessionSummaryDto>> {
        let now = now_ms();
        let rows = sqlx::query(
            "SELECT id, user_id, tenant_id, created_at_ms, expires_at_ms, revoked_at_ms \
             FROM user_sessions WHERE user_id = $1 ORDER BY created_at_ms DESC LIMIT 100",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| pg_err("list user sessions", e))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let revoked_at_ms: Option<i64> = r.get("revoked_at_ms");
                let expires_at_ms: i64 = r.get("expires_at_ms");
                AdminSessionSummaryDto {
                    session_id: r.get("id"),
                    user_id: r.get("user_id"),
                    tenant_id: r.get("tenant_id"),
                    created_at_ms: r.get("created_at_ms"),
                    expires_at_ms,
                    revoked_at_ms,
                    active: revoked_at_ms.is_none() && expires_at_ms > now,
                }
            })
            .collect())
    }

    async fn list_tenants(&self) -> GovernanceResult<Vec<AdminTenantDto>> {
        let now = now_ms();
        let rows = sqlx::query(
            "SELECT t.id, t.name, t.plan, t.status, t.default_locale, t.default_timezone, \
                    t.created_at_ms, t.updated_at_ms, t.suspended_at_ms, \
                    (SELECT COUNT(*) FROM memberships m WHERE m.tenant_id = t.id) AS member_count, \
                    (SELECT COUNT(*) FROM api_keys k WHERE k.tenant_id = t.id AND k.revoked_at_ms IS NULL AND (k.expires_at_ms IS NULL OR k.expires_at_ms > $1)) AS active_api_key_count, \
                    (SELECT COUNT(*) FROM session_headers sh WHERE sh.tenant_id = t.id) AS session_count, \
                    b.cluster_namespace, b.cluster_name, b.isolation_mode, b.status AS binding_status, b.bound_at_ms \
             FROM tenants t LEFT JOIN tenant_cluster_bindings b ON b.tenant_id = t.id \
             ORDER BY t.created_at_ms ASC, t.id ASC",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| pg_err("list tenants", e))?;
        rows.into_iter().map(row_to_tenant_dto).collect()
    }

    async fn get_tenant(&self, tenant_id: &str) -> GovernanceResult<Option<AdminTenantDto>> {
        let now = now_ms();
        let row = sqlx::query(
            "SELECT t.id, t.name, t.plan, t.status, t.default_locale, t.default_timezone, \
                    t.created_at_ms, t.updated_at_ms, t.suspended_at_ms, \
                    (SELECT COUNT(*) FROM memberships m WHERE m.tenant_id = t.id) AS member_count, \
                    (SELECT COUNT(*) FROM api_keys k WHERE k.tenant_id = t.id AND k.revoked_at_ms IS NULL AND (k.expires_at_ms IS NULL OR k.expires_at_ms > $2)) AS active_api_key_count, \
                    (SELECT COUNT(*) FROM session_headers sh WHERE sh.tenant_id = t.id) AS session_count, \
                    b.cluster_namespace, b.cluster_name, b.isolation_mode, b.status AS binding_status, b.bound_at_ms \
             FROM tenants t LEFT JOIN tenant_cluster_bindings b ON b.tenant_id = t.id \
             WHERE t.id = $1",
        )
        .bind(tenant_id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("get tenant", e))?;
        row.map(row_to_tenant_dto).transpose()
    }

    async fn create_tenant(
        &self,
        id: &str,
        name: &str,
        tier: &str,
    ) -> GovernanceResult<AdminTenantDto> {
        let id = id.trim();
        let name = name.trim();
        if id.is_empty() || name.is_empty() {
            return Err(GovernanceError::Validation(
                "tenant id and name must be non-empty".into(),
            ));
        }
        let tier = if tier.trim().is_empty() {
            "standard"
        } else {
            tier.trim()
        };
        let now = now_ms();
        sqlx::query(
            "INSERT INTO tenants (id, name, slug, plan, status, created_at_ms, updated_at_ms) \
             VALUES ($1, $2, $1, $3, 'active', $4, $4)",
        )
        .bind(id)
        .bind(name)
        .bind(tier)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("create tenant", e))?;
        self.get_tenant(id)
            .await?
            .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{id}'")))
    }

    async fn update_tenant(
        &self,
        tenant_id: &str,
        name: Option<&str>,
        tier: Option<&str>,
        status: Option<AdminTenantStatus>,
    ) -> GovernanceResult<AdminTenantDto> {
        let now = now_ms();
        let existing = self
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{tenant_id}'")))?;
        let next_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.name);
        let next_tier = tier
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.tier);
        let next_status = status.unwrap_or(existing.status);
        let next_suspended = match next_status {
            AdminTenantStatus::Active => None,
            AdminTenantStatus::Suspended | AdminTenantStatus::Deprovisioning => {
                Some(existing.suspended_at_ms.unwrap_or(now))
            }
        };
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| pg_err("begin update tenant tx", e))?;
        sqlx::query(
            "UPDATE tenants SET name = $2, plan = $3, status = $4, suspended_at_ms = $5, updated_at_ms = $6 WHERE id = $1",
        )
        .bind(tenant_id)
        .bind(next_name)
        .bind(next_tier)
        .bind(next_status.as_str())
        .bind(next_suspended)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| pg_err("update tenant", e))?;
        if matches!(
            status,
            Some(AdminTenantStatus::Suspended | AdminTenantStatus::Deprovisioning)
        ) {
            sqlx::query(
                "UPDATE user_sessions SET revoked_at_ms = $2 \
                 WHERE tenant_id = $1 AND revoked_at_ms IS NULL",
            )
            .bind(tenant_id)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| pg_err("revoke tenant sessions on suspend", e))?;
        }
        tx.commit()
            .await
            .map_err(|e| pg_err("commit update tenant tx", e))?;
        self.get_tenant(tenant_id)
            .await?
            .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{tenant_id}'")))
    }

    async fn get_cluster_binding(
        &self,
        tenant_id: &str,
    ) -> GovernanceResult<Option<TenantClusterBindingDto>> {
        let row = sqlx::query(
            "SELECT tenant_id, cluster_namespace, cluster_name, isolation_mode, status, bound_at_ms \
             FROM tenant_cluster_bindings WHERE tenant_id = $1",
        )
        .bind(tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("get cluster binding", e))?;
        Ok(row.map(|r| TenantClusterBindingDto {
            tenant_id: r.get("tenant_id"),
            cluster_namespace: r.get("cluster_namespace"),
            cluster_name: r.get("cluster_name"),
            isolation_mode: ClusterIsolationMode::parse(&r.get::<String, _>("isolation_mode"))
                .unwrap_or(ClusterIsolationMode::Shared),
            status: r.get("status"),
            bound_at_ms: r.get("bound_at_ms"),
        }))
    }

    async fn list_cluster_bindings(&self) -> GovernanceResult<Vec<TenantClusterBindingDto>> {
        let rows = sqlx::query(
            "SELECT tenant_id, cluster_namespace, cluster_name, isolation_mode, status, bound_at_ms \
             FROM tenant_cluster_bindings ORDER BY tenant_id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| pg_err("list cluster bindings", e))?;
        Ok(rows
            .into_iter()
            .map(|r| TenantClusterBindingDto {
                tenant_id: r.get("tenant_id"),
                cluster_namespace: r.get("cluster_namespace"),
                cluster_name: r.get("cluster_name"),
                isolation_mode: ClusterIsolationMode::parse(&r.get::<String, _>("isolation_mode"))
                    .unwrap_or(ClusterIsolationMode::Shared),
                status: r.get("status"),
                bound_at_ms: r.get("bound_at_ms"),
            })
            .collect())
    }

    async fn upsert_cluster_binding(
        &self,
        tenant_id: &str,
        cluster_namespace: &str,
        cluster_name: &str,
        isolation_mode: ClusterIsolationMode,
    ) -> GovernanceResult<TenantClusterBindingDto> {
        if cluster_namespace.trim().is_empty() || cluster_name.trim().is_empty() {
            return Err(GovernanceError::Validation(
                "cluster_namespace and cluster_name must be non-empty".into(),
            ));
        }
        let now = now_ms();
        sqlx::query(
            "INSERT INTO tenant_cluster_bindings (tenant_id, cluster_namespace, cluster_name, isolation_mode, status, bound_at_ms) \
             VALUES ($1, $2, $3, $4, 'active', $5) \
             ON CONFLICT (tenant_id) DO UPDATE SET \
               cluster_namespace = EXCLUDED.cluster_namespace, \
               cluster_name = EXCLUDED.cluster_name, \
               isolation_mode = EXCLUDED.isolation_mode, \
               status = 'active', \
               bound_at_ms = EXCLUDED.bound_at_ms",
        )
        .bind(tenant_id)
        .bind(cluster_namespace.trim())
        .bind(cluster_name.trim())
        .bind(isolation_mode.as_str())
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("upsert cluster binding", e))?;
        Ok(TenantClusterBindingDto {
            tenant_id: tenant_id.to_string(),
            cluster_namespace: cluster_namespace.trim().to_string(),
            cluster_name: cluster_name.trim().to_string(),
            isolation_mode,
            status: "active".to_string(),
            bound_at_ms: now,
        })
    }

    async fn list_users(&self, tenant_filter: Option<&str>) -> GovernanceResult<Vec<AdminUserDto>> {
        self.pg_list_users(tenant_filter).await
    }

    async fn create_user(
        &self,
        email: &str,
        display_name: &str,
        password: &str,
        tenant_id: &str,
        role: &str,
    ) -> GovernanceResult<AdminUserDto> {
        self.pg_create_user(email, display_name, password, tenant_id, role)
            .await
    }

    async fn update_user(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        is_active: Option<bool>,
    ) -> GovernanceResult<AdminUserDto> {
        self.pg_update_user(user_id, display_name, is_active).await
    }

    async fn list_memberships(&self, tenant_id: &str) -> GovernanceResult<Vec<AdminMembershipDto>> {
        self.pg_list_memberships(tenant_id).await
    }

    async fn assign_membership(
        &self,
        tenant_id: &str,
        user_id: &str,
        role: &str,
    ) -> GovernanceResult<AdminMembershipDto> {
        self.pg_assign_membership(tenant_id, user_id, role).await
    }

    async fn remove_membership(&self, tenant_id: &str, user_id: &str) -> GovernanceResult<bool> {
        self.pg_remove_membership(tenant_id, user_id).await
    }

    async fn list_api_keys(&self, tenant_id: &str) -> GovernanceResult<Vec<AdminApiKeyDto>> {
        self.pg_list_api_keys(tenant_id).await
    }

    async fn revoke_api_key(&self, tenant_id: &str, key_id: &str) -> GovernanceResult<bool> {
        self.pg_revoke_api_key(tenant_id, key_id).await
    }

    async fn get_platform_role(
        &self,
        user_id: &str,
    ) -> GovernanceResult<Option<PlatformRoleBinding>> {
        self.pg_get_platform_role(user_id).await
    }

    async fn set_platform_role(
        &self,
        user_id: &str,
        role: PlatformRoleDto,
        allowed_namespaces: Vec<String>,
        granted_by: &str,
    ) -> GovernanceResult<PlatformRoleBinding> {
        self.pg_set_platform_role(user_id, role, allowed_namespaces, granted_by)
            .await
    }

    async fn revoke_platform_role(&self, user_id: &str) -> GovernanceResult<bool> {
        self.pg_revoke_platform_role(user_id).await
    }

    async fn update_user_preferences(
        &self,
        user_id: &str,
        preferred_locale: Option<Option<&str>>,
        preferred_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<(Option<String>, Option<String>)> {
        self.pg_update_user_preferences(user_id, preferred_locale, preferred_timezone)
            .await
    }

    async fn update_tenant_preferences(
        &self,
        tenant_id: &str,
        default_locale: Option<Option<&str>>,
        default_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<AdminTenantDto> {
        self.pg_update_tenant_preferences(tenant_id, default_locale, default_timezone)
            .await
    }
}

fn row_to_tenant_dto(r: sqlx::postgres::PgRow) -> GovernanceResult<AdminTenantDto> {
    let tid: String = r.get("id");
    let status_raw: String = r.get("status");
    let status = parse_tenant_status_strict(&status_raw)?;
    let ns: Option<String> = r.get("cluster_namespace");
    let cname: Option<String> = r.get("cluster_name");
    let cluster_binding = match (ns, cname) {
        (Some(cluster_namespace), Some(cluster_name)) => Some(TenantClusterBindingDto {
            tenant_id: tid.clone(),
            cluster_namespace,
            cluster_name,
            isolation_mode: r
                .get::<Option<String>, _>("isolation_mode")
                .as_deref()
                .and_then(ClusterIsolationMode::parse)
                .unwrap_or(ClusterIsolationMode::Shared),
            status: r
                .get::<Option<String>, _>("binding_status")
                .unwrap_or_else(|| "active".to_string()),
            bound_at_ms: r.get::<Option<i64>, _>("bound_at_ms").unwrap_or(0),
        }),
        _ => None,
    };
    Ok(AdminTenantDto {
        id: tid,
        name: r.get("name"),
        status,
        tier: r.get("plan"),
        default_locale: r.get("default_locale"),
        default_timezone: r.get("default_timezone"),
        created_at_ms: r.get("created_at_ms"),
        updated_at_ms: r.get("updated_at_ms"),
        suspended_at_ms: r.get("suspended_at_ms"),
        member_count: r.get::<i64, _>("member_count").max(0) as u64,
        active_api_key_count: r.get::<i64, _>("active_api_key_count").max(0) as u64,
        session_count: r.get::<i64, _>("session_count").max(0) as u64,
        cluster_binding,
    })
}
