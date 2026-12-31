//! In-memory locale & timezone preference helpers for [`InMemoryPlatformAuthStore`].

use agistack_admin_contracts::AdminTenantDto;

use crate::error::{now_ms, GovernanceError, GovernanceResult};
use crate::mem_auth::InMemoryPlatformAuthStore;
use crate::pg_auth_prefs::{validate_patch_locale, validate_patch_timezone};

impl InMemoryPlatformAuthStore {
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
