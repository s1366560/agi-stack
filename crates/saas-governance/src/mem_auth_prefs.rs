//! In-memory locale & timezone preference helpers for [`InMemoryPlatformAuthStore`].

use agistack_admin_contracts::{AdminTenantDto, AdminTenantStatus};

use crate::error::{now_ms, GovernanceError, GovernanceResult};
use crate::mem_auth::{InMemoryPlatformAuthStore, MemTenant};
use crate::pg_auth_prefs::{validate_patch_locale, validate_patch_timezone};

impl InMemoryPlatformAuthStore {
    pub(crate) fn mem_create_tenant_with_preferences(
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
        let mut guard = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("auth store lock poisoned".into()))?;
        if guard.tenants.contains_key(id) {
            return Err(GovernanceError::Conflict(format!(
                "tenant '{id}' already exists"
            )));
        }
        let now = now_ms();
        let t = MemTenant {
            id: id.to_string(),
            name: name.to_string(),
            tier: if tier.trim().is_empty() {
                "standard".to_string()
            } else {
                tier.trim().to_string()
            },
            status: AdminTenantStatus::Active,
            default_locale: validated_locale,
            default_timezone: validated_timezone,
            created_at_ms: now,
            updated_at_ms: now,
            suspended_at_ms: None,
        };
        guard.tenants.insert(id.to_string(), t.clone());
        Ok(Self::build_tenant_dto(&guard, &t))
    }

    pub(crate) fn mem_update_tenant_with_preferences(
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
        let mut guard = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("auth store lock poisoned".into()))?;
        let now = now_ms();
        let updated = {
            let t = guard
                .tenants
                .get_mut(tenant_id)
                .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{tenant_id}'")))?;
            if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
                t.name = n.to_string();
            }
            if let Some(tr) = tier.map(str::trim).filter(|s| !s.is_empty()) {
                t.tier = tr.to_string();
            }
            if let Some(st) = status {
                t.status = st;
                t.suspended_at_ms = match st {
                    AdminTenantStatus::Active => None,
                    AdminTenantStatus::Suspended | AdminTenantStatus::Deprovisioning => {
                        Some(t.suspended_at_ms.unwrap_or(now))
                    }
                };
            }
            if set_locale {
                t.default_locale = next_locale;
            }
            if set_timezone {
                t.default_timezone = next_timezone;
            }
            t.updated_at_ms = now;
            t.clone()
        };
        if matches!(
            status,
            Some(AdminTenantStatus::Suspended | AdminTenantStatus::Deprovisioning)
        ) {
            for s in guard.sessions.values_mut() {
                if s.tenant_id == tenant_id && s.revoked_at_ms.is_none() {
                    s.revoked_at_ms = Some(now);
                    s.active = false;
                }
            }
        }
        Ok(Self::build_tenant_dto(&guard, &updated))
    }

    pub(crate) fn mem_update_user_preferences(
        &self,
        user_id: &str,
        preferred_locale: Option<Option<&str>>,
        preferred_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<(Option<String>, Option<String>)> {
        let (set_locale, next_locale) = validate_patch_locale(preferred_locale)?;
        let (set_timezone, next_timezone) = validate_patch_timezone(preferred_timezone)?;
        let mut guard = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("auth store lock poisoned".into()))?;
        let user = guard
            .users
            .get_mut(user_id)
            .ok_or_else(|| GovernanceError::NotFound(format!("user '{user_id}'")))?;
        if set_locale {
            user.preferred_locale = next_locale;
        }
        if set_timezone {
            user.preferred_timezone = next_timezone;
        }
        Ok((
            user.preferred_locale.clone(),
            user.preferred_timezone.clone(),
        ))
    }

    pub(crate) fn mem_update_tenant_preferences(
        &self,
        tenant_id: &str,
        default_locale: Option<Option<&str>>,
        default_timezone: Option<Option<&str>>,
    ) -> GovernanceResult<AdminTenantDto> {
        let (set_locale, next_locale) = validate_patch_locale(default_locale)?;
        let (set_timezone, next_timezone) = validate_patch_timezone(default_timezone)?;
        let mut guard = self
            .state
            .write()
            .map_err(|_| GovernanceError::Storage("auth store lock poisoned".into()))?;
        let now = now_ms();
        let updated = {
            let tenant = guard
                .tenants
                .get_mut(tenant_id)
                .ok_or_else(|| GovernanceError::NotFound(format!("tenant '{tenant_id}'")))?;
            if set_locale {
                tenant.default_locale = next_locale;
            }
            if set_timezone {
                tenant.default_timezone = next_timezone;
            }
            if set_locale || set_timezone {
                tenant.updated_at_ms = now;
            }
            tenant.clone()
        };
        Ok(Self::build_tenant_dto(&guard, &updated))
    }
}
