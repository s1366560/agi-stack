//! PostgreSQL locale & timezone preference helpers for [`PgPlatformAuthStore`].

use agistack_admin_contracts::{AdminTenantDto, AdminTenantStatus};
use agistack_i18n::{normalize_locale_tag, validate_iana_timezone};
use sqlx::Row;

use crate::auth_store::PlatformAuthStore;
use crate::error::{now_ms, GovernanceError, GovernanceResult};
use crate::pg_auth::{pg_err, PgPlatformAuthStore};

pub(crate) fn validate_patch_locale(
    raw: Option<Option<&str>>,
) -> GovernanceResult<(bool, Option<String>)> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let normalized = normalize_locale_tag(trimmed).ok_or_else(|| {
                GovernanceError::Validation(format!(
                    "invalid_locale: invalid BCP-47 locale '{trimmed}'"
                ))
            })?;
            Ok((true, Some(normalized)))
        }
    }
}

pub(crate) fn validate_patch_timezone(
    raw: Option<Option<&str>>,
) -> GovernanceResult<(bool, Option<String>)> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let validated = validate_iana_timezone(trimmed)
                .map_err(|e| GovernanceError::Validation(format!("invalid_timezone: {e}")))?;
            Ok((true, Some(validated)))
        }
    }
}

impl PgPlatformAuthStore {
    pub(crate) async fn pg_create_tenant_with_preferences(
        &self,
        id: &str,
        name: &str,
        tier: &str,
        default_locale: Option<&str>,
        default_timezone: Option<&str>,
    ) -> GovernanceResult<AdminTenantDto> {
        let id = id.trim();
        let name = name.trim();
        if id.is_empty() || name.is_empty() {
            return Err(GovernanceError::Validation(
                "tenant id and name must be non-empty".into(),
            ));
        }
        let (_, validated_locale) = validate_patch_locale(default_locale.map(Some))?;
        let (_, validated_timezone) = validate_patch_timezone(default_timezone.map(Some))?;
        let tier = if tier.trim().is_empty() {
            "standard"
        } else {
            tier.trim()
        };
        let now = now_ms();
        sqlx::query(
            "INSERT INTO tenants (id, name, slug, plan, status, default_locale, default_timezone, created_at_ms, updated_at_ms) \
             VALUES ($1, $2, $1, $3, 'active', $4, $5, $6, $6)",
        )
        .bind(id)
        .bind(name)
        .bind(tier)
        .bind(validated_locale)
        .bind(validated_timezone)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("create tenant", e))?;
        self.get_tenant(id)
            .await?
            .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{id}'")))
    }

    pub(crate) async fn pg_update_tenant_with_preferences(
        &self,
        tenant_id: &str,
        name: Option<&str>,
        tier: Option<&str>,
        status: Option<AdminTenantStatus>,
        default_locale: Option<Option<&str>>,
        default_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<AdminTenantDto> {
        let (set_locale, next_locale) = validate_patch_locale(default_locale)?;
        let (set_timezone, next_timezone) = validate_patch_timezone(default_timezone)?;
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
            "UPDATE tenants \
             SET name = $2, \
                 plan = $3, \
                 status = $4, \
                 suspended_at_ms = $5, \
                 default_locale = CASE WHEN $6 THEN $7 ELSE default_locale END, \
                 default_timezone = CASE WHEN $8 THEN $9 ELSE default_timezone END, \
                 updated_at_ms = $10 \
             WHERE id = $1",
        )
        .bind(tenant_id)
        .bind(next_name)
        .bind(next_tier)
        .bind(next_status.as_str())
        .bind(next_suspended)
        .bind(set_locale)
        .bind(next_locale)
        .bind(set_timezone)
        .bind(next_timezone)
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

    pub(crate) async fn pg_update_user_preferences(
        &self,
        user_id: &str,
        preferred_locale: Option<Option<&str>>,
        preferred_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<(Option<String>, Option<String>)> {
        let (set_locale, next_locale) = validate_patch_locale(preferred_locale)?;
        let (set_timezone, next_timezone) = validate_patch_timezone(preferred_timezone)?;
        let now = now_ms();
        let row = sqlx::query(
            "UPDATE users \
             SET preferred_locale = CASE WHEN $2 THEN $3 ELSE preferred_locale END, \
                 preferred_timezone = CASE WHEN $4 THEN $5 ELSE preferred_timezone END, \
                 updated_at_ms = CASE WHEN $2 OR $4 THEN $6 ELSE updated_at_ms END \
             WHERE id = $1 \
             RETURNING preferred_locale, preferred_timezone",
        )
        .bind(user_id)
        .bind(set_locale)
        .bind(next_locale)
        .bind(set_timezone)
        .bind(next_timezone)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| pg_err("update user preferences", e))?
        .ok_or_else(|| GovernanceError::NotFound(format!("user '{user_id}'")))?;
        Ok((row.get("preferred_locale"), row.get("preferred_timezone")))
    }

    pub(crate) async fn pg_update_tenant_preferences(
        &self,
        tenant_id: &str,
        default_locale: Option<Option<&str>>,
        default_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<AdminTenantDto> {
        let (set_locale, next_locale) = validate_patch_locale(default_locale)?;
        let (set_timezone, next_timezone) = validate_patch_timezone(default_timezone)?;
        let now = now_ms();
        let res = sqlx::query(
            "UPDATE tenants \
             SET default_locale = CASE WHEN $2 THEN $3 ELSE default_locale END, \
                 default_timezone = CASE WHEN $4 THEN $5 ELSE default_timezone END, \
                 updated_at_ms = CASE WHEN $2 OR $4 THEN $6 ELSE updated_at_ms END \
             WHERE id = $1",
        )
        .bind(tenant_id)
        .bind(set_locale)
        .bind(next_locale)
        .bind(set_timezone)
        .bind(next_timezone)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| pg_err("update tenant preferences", e))?;
        if res.rows_affected() == 0 {
            return Err(GovernanceError::NotFound(format!("tenant '{tenant_id}'")));
        }
        self.get_tenant(tenant_id)
            .await?
            .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{tenant_id}'")))
    }
}
