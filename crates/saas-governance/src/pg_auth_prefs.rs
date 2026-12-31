//! PostgreSQL locale & timezone preference helpers for [`PgPlatformAuthStore`].

use agistack_admin_contracts::AdminTenantDto;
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
