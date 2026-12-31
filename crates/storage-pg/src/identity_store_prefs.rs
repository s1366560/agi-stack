//! Locale and timezone preference persistence helpers for [`PgIdentityStore`].
//!
//! All written values are validated via `agistack_i18n` (BCP-47 locale tag and IANA
//! timezone identifier) before hitting PostgreSQL. Passing `Some(None)` explicitly clears
//! the column back to `NULL` so the caller inherits the next fallback level; passing `None`
//! leaves the existing value untouched.

use agistack_core::ports::{CoreError, CoreResult};
use agistack_i18n::{normalize_locale_tag, validate_iana_timezone};
use sqlx::Row;

use crate::identity_store::{
    map_tenant, map_user, validate_and_normalize_tenant_id, validate_non_empty, PgIdentityStore,
    PgTenantRow, PgUserRow,
};
use crate::sql_util::now_epoch_ms;

fn validate_optional_locale(raw: Option<Option<&str>>) -> CoreResult<(bool, Option<String>)> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let normalized = normalize_locale_tag(trimmed).ok_or_else(|| {
                CoreError::Plan(format!("invalid_locale: invalid BCP-47 locale '{trimmed}'"))
            })?;
            Ok((true, Some(normalized)))
        }
    }
}

fn validate_optional_timezone(raw: Option<Option<&str>>) -> CoreResult<(bool, Option<String>)> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let validated = validate_iana_timezone(trimmed)
                .map_err(|e| CoreError::Plan(format!("invalid_timezone: {e}")))?;
            Ok((true, Some(validated)))
        }
    }
}

impl PgIdentityStore {
    /// Load `(preferred_locale, preferred_timezone)` for a single user.
    pub async fn get_user_preferences(
        &self,
        user_id: &str,
    ) -> CoreResult<Option<(Option<String>, Option<String>)>> {
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Ok(None);
        }
        let row =
            sqlx::query("SELECT preferred_locale, preferred_timezone FROM users WHERE id = $1")
                .bind(clean_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoreError::Storage(format!("pg get user preferences: {e}")))?;
        Ok(row.map(|r| (r.get("preferred_locale"), r.get("preferred_timezone"))))
    }

    /// Update a user's `preferred_locale` and/or `preferred_timezone`.
    pub async fn update_user_preferences(
        &self,
        user_id: &str,
        preferred_locale: Option<Option<&str>>,
        preferred_timezone: Option<Option<&str>>,
    ) -> CoreResult<PgUserRow> {
        let clean_id = validate_non_empty(user_id, "user id")?;
        let (set_locale, next_locale) = validate_optional_locale(preferred_locale)?;
        let (set_timezone, next_timezone) = validate_optional_timezone(preferred_timezone)?;
        let now = now_epoch_ms();
        let row = sqlx::query(
            "UPDATE users
             SET preferred_locale = CASE WHEN $2 THEN $3 ELSE preferred_locale END,
                 preferred_timezone = CASE WHEN $4 THEN $5 ELSE preferred_timezone END,
                 updated_at_ms = CASE WHEN $2 OR $4 THEN $6 ELSE updated_at_ms END
             WHERE id = $1
             RETURNING id, email, password_hash, display_name, is_active,
                       preferred_locale, preferred_timezone, created_at_ms, updated_at_ms",
        )
        .bind(&clean_id)
        .bind(set_locale)
        .bind(next_locale)
        .bind(set_timezone)
        .bind(next_timezone)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg update user preferences: {e}")))?
        .ok_or(CoreError::NotFound)?;
        Ok(map_user(&row))
    }

    /// Load `(default_locale, default_timezone)` for a single tenant.
    pub async fn get_tenant_preferences(
        &self,
        tenant_id: &str,
    ) -> CoreResult<Option<(Option<String>, Option<String>)>> {
        let clean_id = tenant_id.trim().to_ascii_lowercase();
        if clean_id.is_empty() {
            return Ok(None);
        }
        let row = sqlx::query("SELECT default_locale, default_timezone FROM tenants WHERE id = $1")
            .bind(&clean_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| CoreError::Storage(format!("pg get tenant preferences: {e}")))?;
        Ok(row.map(|r| (r.get("default_locale"), r.get("default_timezone"))))
    }

    /// Update a tenant's `default_locale` and/or `default_timezone`.
    pub async fn update_tenant_preferences(
        &self,
        tenant_id: &str,
        default_locale: Option<Option<&str>>,
        default_timezone: Option<Option<&str>>,
    ) -> CoreResult<PgTenantRow> {
        let clean_id = validate_and_normalize_tenant_id(tenant_id)?;
        let (set_locale, next_locale) = validate_optional_locale(default_locale)?;
        let (set_timezone, next_timezone) = validate_optional_timezone(default_timezone)?;
        let now = now_epoch_ms();
        let row = sqlx::query(
            "UPDATE tenants
             SET default_locale = CASE WHEN $2 THEN $3 ELSE default_locale END,
                 default_timezone = CASE WHEN $4 THEN $5 ELSE default_timezone END,
                 updated_at_ms = CASE WHEN $2 OR $4 THEN $6 ELSE updated_at_ms END
             WHERE id = $1
             RETURNING id, name, slug, plan, settings_json,
                       default_locale, default_timezone, created_at_ms, updated_at_ms",
        )
        .bind(&clean_id)
        .bind(set_locale)
        .bind(next_locale)
        .bind(set_timezone)
        .bind(next_timezone)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg update tenant preferences: {e}")))?
        .ok_or(CoreError::NotFound)?;
        Ok(map_tenant(&row))
    }
}
