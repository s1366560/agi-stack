//! Locale and timezone preference persistence for [`TenantUserStore`] (SQLite + External backend).

use agistack_i18n::{normalize_locale_tag, validate_iana_timezone};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::tenant_store::{IdentityBacking, TenantUserStore};

/// Stored locale and timezone preferences for either a user or a tenant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalePreferencesRecord {
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
}

fn validate_optional_locale(raw: Option<Option<&str>>) -> Result<(bool, Option<String>), String> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let normalized = normalize_locale_tag(trimmed)
                .ok_or_else(|| format!("invalid_locale: invalid BCP-47 locale '{trimmed}'"))?;
            Ok((true, Some(normalized)))
        }
    }
}

fn validate_optional_timezone(raw: Option<Option<&str>>) -> Result<(bool, Option<String>), String> {
    match raw {
        None => Ok((false, None)),
        Some(None) => Ok((true, None)),
        Some(Some(val)) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Ok((true, None));
            }
            let validated =
                validate_iana_timezone(trimmed).map_err(|e| format!("invalid_timezone: {e}"))?;
            Ok((true, Some(validated)))
        }
    }
}

impl TenantUserStore {
    pub fn get_user_locale_preferences(
        &self,
        user_id: &str,
    ) -> Result<LocalePreferencesRecord, String> {
        let conn = match &self.backing {
            IdentityBacking::External(backend) => {
                return backend.get_user_locale_preferences(user_id);
            }
            IdentityBacking::Sqlite(conn) => conn,
        };
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Ok(LocalePreferencesRecord::default());
        }
        let conn = conn.lock().map_err(|_| "identity db lock poisoned")?;
        let row = conn
            .query_row(
                "SELECT preferred_locale, preferred_timezone FROM host_users WHERE id = ?1",
                params![clean_id],
                |r| {
                    Ok(LocalePreferencesRecord {
                        locale: r.get(0)?,
                        timezone: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("load user preferences: {e}"))?;
        Ok(row.unwrap_or_default())
    }

    pub fn set_user_locale_preferences(
        &self,
        user_id: &str,
        locale: Option<Option<&str>>,
        timezone: Option<Option<&str>>,
    ) -> Result<LocalePreferencesRecord, String> {
        let conn = match &self.backing {
            IdentityBacking::External(backend) => {
                return backend.set_user_locale_preferences(user_id, locale, timezone);
            }
            IdentityBacking::Sqlite(conn) => conn,
        };
        let clean_id = user_id.trim();
        if clean_id.is_empty() {
            return Err("user id cannot be empty".into());
        }
        let (set_locale, next_locale) = validate_optional_locale(locale)?;
        let (set_timezone, next_timezone) = validate_optional_timezone(timezone)?;
        let conn = conn.lock().map_err(|_| "identity db lock poisoned")?;
        let updated = conn
            .execute(
                "UPDATE host_users
                 SET preferred_locale = CASE WHEN ?2 = 1 THEN ?3 ELSE preferred_locale END,
                     preferred_timezone = CASE WHEN ?4 = 1 THEN ?5 ELSE preferred_timezone END
                 WHERE id = ?1",
                params![
                    clean_id,
                    i64::from(set_locale),
                    next_locale,
                    i64::from(set_timezone),
                    next_timezone
                ],
            )
            .map_err(|e| format!("update user preferences: {e}"))?;
        if updated == 0 {
            return Err(format!("user '{clean_id}' not found"));
        }
        conn.query_row(
            "SELECT preferred_locale, preferred_timezone FROM host_users WHERE id = ?1",
            params![clean_id],
            |r| {
                Ok(LocalePreferencesRecord {
                    locale: r.get(0)?,
                    timezone: r.get(1)?,
                })
            },
        )
        .map_err(|e| format!("reload user preferences: {e}"))
    }

    pub fn get_tenant_locale_preferences(
        &self,
        tenant_id: &str,
    ) -> Result<LocalePreferencesRecord, String> {
        let conn = match &self.backing {
            IdentityBacking::External(backend) => {
                return backend.get_tenant_locale_preferences(tenant_id);
            }
            IdentityBacking::Sqlite(conn) => conn,
        };
        let clean_id = tenant_id.trim().to_ascii_lowercase();
        if clean_id.is_empty() {
            return Ok(LocalePreferencesRecord::default());
        }
        let conn = conn.lock().map_err(|_| "identity db lock poisoned")?;
        let row = conn
            .query_row(
                "SELECT default_locale, default_timezone FROM host_tenants WHERE id = ?1",
                params![clean_id],
                |r| {
                    Ok(LocalePreferencesRecord {
                        locale: r.get(0)?,
                        timezone: r.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("load tenant preferences: {e}"))?;
        Ok(row.unwrap_or_default())
    }

    pub fn set_tenant_locale_preferences(
        &self,
        tenant_id: &str,
        locale: Option<Option<&str>>,
        timezone: Option<Option<&str>>,
    ) -> Result<LocalePreferencesRecord, String> {
        let conn = match &self.backing {
            IdentityBacking::External(backend) => {
                return backend.set_tenant_locale_preferences(tenant_id, locale, timezone);
            }
            IdentityBacking::Sqlite(conn) => conn,
        };
        let clean_id = tenant_id.trim().to_ascii_lowercase();
        if clean_id.is_empty() {
            return Err("tenant id cannot be empty".into());
        }
        let (set_locale, next_locale) = validate_optional_locale(locale)?;
        let (set_timezone, next_timezone) = validate_optional_timezone(timezone)?;
        let conn = conn.lock().map_err(|_| "identity db lock poisoned")?;
        let updated = conn
            .execute(
                "UPDATE host_tenants
                 SET default_locale = CASE WHEN ?2 = 1 THEN ?3 ELSE default_locale END,
                     default_timezone = CASE WHEN ?4 = 1 THEN ?5 ELSE default_timezone END
                 WHERE id = ?1",
                params![
                    clean_id,
                    i64::from(set_locale),
                    next_locale,
                    i64::from(set_timezone),
                    next_timezone
                ],
            )
            .map_err(|e| format!("update tenant preferences: {e}"))?;
        if updated == 0 {
            return Err(format!("tenant '{clean_id}' not found"));
        }
        conn.query_row(
            "SELECT default_locale, default_timezone FROM host_tenants WHERE id = ?1",
            params![clean_id],
            |r| {
                Ok(LocalePreferencesRecord {
                    locale: r.get(0)?,
                    timezone: r.get(1)?,
                })
            },
        )
        .map_err(|e| format!("reload tenant preferences: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::TenantRole;

    #[test]
    fn sqlite_user_and_tenant_locale_preferences_roundtrip_and_validate() {
        let store = TenantUserStore::open_in_memory().unwrap();
        let tenant = store.ensure_tenant("acme", "Acme").unwrap();
        assert_eq!(tenant.default_locale, None);
        assert_eq!(tenant.default_timezone, None);

        let (user, _) = store
            .create_user(
                "alice@acme.io",
                "Alice",
                "Password123!",
                "acme",
                TenantRole::Owner,
            )
            .unwrap();
        assert_eq!(user.preferred_locale, None);

        let tp = store
            .set_tenant_locale_preferences("acme", Some(Some("zh_cn")), Some(Some("Asia/Shanghai")))
            .unwrap();
        assert_eq!(tp.locale.as_deref(), Some("zh-CN"));
        assert_eq!(tp.timezone.as_deref(), Some("Asia/Shanghai"));

        // Partial update keeps timezone and clears locale.
        let tp2 = store
            .set_tenant_locale_preferences("acme", Some(None), None)
            .unwrap();
        assert_eq!(tp2.locale, None);
        assert_eq!(tp2.timezone.as_deref(), Some("Asia/Shanghai"));

        let up = store
            .set_user_locale_preferences(&user.id, Some(Some("en_us")), Some(Some("UTC")))
            .unwrap();
        assert_eq!(up.locale.as_deref(), Some("en-US"));
        assert_eq!(up.timezone.as_deref(), Some("UTC"));
        assert_eq!(store.get_user_locale_preferences(&user.id).unwrap(), up);

        assert!(store
            .set_user_locale_preferences(&user.id, Some(Some("bad locale!!")), None)
            .is_err());
        assert!(store
            .set_user_locale_preferences(&user.id, None, Some(Some("Nowhere/Zone")))
            .is_err());
    }

    #[test]
    fn manages_tenants_users_memberships_and_api_keys() {
        let store = TenantUserStore::open_in_memory().unwrap();
        let tenants = store.list_tenants().unwrap();
        assert_eq!(tenants.len(), 1);
        assert_eq!(tenants[0].id, "default");

        let acme = store.ensure_tenant("acme", "Acme Corp").unwrap();
        assert_eq!(acme.id, "acme");

        let (alice, mem) = store
            .create_user(
                "alice@acme.io",
                "Alice",
                "s3cret123",
                "acme",
                TenantRole::Admin,
            )
            .unwrap();
        assert_eq!(mem.role, TenantRole::Admin);

        let (authed, tid, role) = store
            .authenticate_user("alice@acme.io", "s3cret123", Some("acme"))
            .unwrap();
        assert_eq!(authed.id, alice.id);
        assert_eq!(tid, "acme");
        assert_eq!(role, TenantRole::Admin);
        assert!(store
            .authenticate_user("alice@acme.io", "wrong", Some("acme"))
            .is_err());

        let (summary, minted) = store
            .mint_tenant_api_key("acme", &alice.id, "ci-bot", TenantRole::Member)
            .unwrap();
        let verified = store.verify_api_key(&minted.plaintext_once).unwrap();
        assert_eq!(verified.id, summary.id);
        assert_eq!(verified.tenant_id, "acme");
        assert_eq!(verified.role, TenantRole::Member);
        assert!(store.verify_device_token(&minted.plaintext_once).is_none());

        // Revoking API key immediately invalidates verification and hides from list.
        assert!(store.revoke_api_key("acme", &summary.id, None).unwrap());
        assert!(store.verify_api_key(&minted.plaintext_once).is_none());
        assert!(store.list_api_keys("acme").unwrap().is_empty());
    }
}
