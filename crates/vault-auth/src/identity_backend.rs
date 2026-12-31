//! Pluggable storage backend trait for [`crate::TenantUserStore`].
//!
//! Allows the Host identity subsystem to run transparently against either
//! embedded SQLite (Desktop, Headless, ACP, tests) or a distributed backend
//! such as PostgreSQL (stateless multi-replica Cloud deployments).

use crate::auth::{MintedApiKey, TenantRole};
use crate::notification_preferences::NotificationPreference;
use crate::tenant_store::{
    ApiKeySummary, TenantMembershipRecord, TenantRecord, UserRecord, VerifiedApiKey,
};

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("invalid credentials")]
    Denied,
    #[error("identity service unavailable")]
    Unavailable,
    #[error("select an organization")]
    OrganizationRequired(Vec<(String, String)>),
}

/// Call only after checking the password. Both storage backends supply rows for
/// this active user, never the global tenant list. Unknown roles grant no access.
pub fn select_membership(
    user: UserRecord,
    preferred_tenant: Option<&str>,
    rows: Vec<(String, String, String)>,
) -> Result<(UserRecord, String, TenantRole), LoginError> {
    let requested = preferred_tenant.map(|id| id.trim().to_ascii_lowercase());
    let mut allowed: Vec<_> = rows
        .into_iter()
        .filter_map(|(id, name, role)| {
            if requested.as_ref().is_some_and(|target| target != &id) {
                return None;
            }
            Some((id, name, TenantRole::parse(&role)?))
        })
        .collect();
    match allowed.len() {
        0 => Err(LoginError::Denied),
        1 => {
            let (id, _, role) = allowed.remove(0);
            Ok((user, id, role))
        }
        _ if requested.is_some() => Err(LoginError::Denied),
        _ => Err(LoginError::OrganizationRequired(
            allowed
                .into_iter()
                .map(|(id, name, _)| (id, name))
                .collect(),
        )),
    }
}

/// Pluggable persistence backend for multi-tenant identity, memberships,
/// API keys (`as_sk_`), and revocable device tokens (`as_dev_`).
pub trait IdentityBackend: Send + Sync {
    fn ensure_tenant(&self, id: &str, name: &str) -> Result<TenantRecord, String>;

    fn list_tenants(&self) -> Result<Vec<TenantRecord>, String>;

    fn create_user(
        &self,
        email: &str,
        display_name: &str,
        password: &str,
        tenant_id: &str,
        role: TenantRole,
    ) -> Result<(UserRecord, TenantMembershipRecord), String>;

    fn bootstrap_admin_if_empty(
        &self,
        email: &str,
        display_name: &str,
        password: &str,
        tenant_id: &str,
        role: TenantRole,
    ) -> Result<bool, String>;

    fn authenticate_user(
        &self,
        email: &str,
        password: &str,
        preferred_tenant: Option<&str>,
    ) -> Result<(UserRecord, String, TenantRole), LoginError>;

    fn list_users(&self) -> Result<Vec<UserRecord>, String>;

    fn list_users_for_tenant(&self, tenant_id: &str) -> Result<Vec<UserRecord>, String>;

    fn assign_membership(
        &self,
        tenant_id: &str,
        user_id: &str,
        role: TenantRole,
    ) -> Result<TenantMembershipRecord, String>;

    fn get_membership_role(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<Option<TenantRole>, String>;

    fn user_has_superadmin_role(&self, user_id: &str) -> Result<bool, String>;

    fn list_memberships(&self, tenant_id: &str) -> Result<Vec<TenantMembershipRecord>, String>;

    fn mint_tenant_api_key(
        &self,
        tenant_id: &str,
        user_id: &str,
        label: &str,
        role: TenantRole,
    ) -> Result<(ApiKeySummary, MintedApiKey), String>;

    fn mint_device_token(
        &self,
        tenant_id: &str,
        user_id: &str,
        device_id: &str,
        label: &str,
        role: TenantRole,
    ) -> Result<(ApiKeySummary, MintedApiKey), String>;

    fn verify_api_key(&self, raw_key: &str) -> Option<VerifiedApiKey>;

    fn verify_device_token(&self, raw_token: &str) -> Option<VerifiedApiKey>;

    fn revoke_api_key(
        &self,
        tenant_id: &str,
        key_id: &str,
        caller_user_id: Option<&str>,
    ) -> Result<bool, String>;

    fn revoke_device_token(
        &self,
        tenant_id: &str,
        key_id: &str,
        caller_user_id: Option<&str>,
    ) -> Result<bool, String>;

    fn revoke_device_tokens(
        &self,
        tenant_id: &str,
        user_id: &str,
        device_id: &str,
    ) -> Result<usize, String>;

    fn list_api_keys(&self, tenant_id: &str) -> Result<Vec<ApiKeySummary>, String>;

    fn list_device_tokens_for_user(
        &self,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<Vec<ApiKeySummary>, String>;

    fn notification_preferences(
        &self,
        profile: &str,
        tenant_id: &str,
        user_id: &str,
    ) -> Result<Vec<NotificationPreference>, String>;

    fn set_notification_preference(
        &self,
        profile: &str,
        tenant_id: &str,
        user_id: &str,
        plugin_id: &str,
        enabled: bool,
        expected_revision: u32,
    ) -> Result<bool, String>;

    fn get_user_locale_preferences(
        &self,
        _user_id: &str,
    ) -> Result<crate::tenant_store::LocalePreferencesRecord, String> {
        Ok(Default::default())
    }

    fn set_user_locale_preferences(
        &self,
        _user_id: &str,
        _locale: Option<Option<&str>>,
        _timezone: Option<Option<&str>>,
    ) -> Result<crate::tenant_store::LocalePreferencesRecord, String> {
        Err("user locale preferences are not supported by this identity backend".into())
    }

    fn get_tenant_locale_preferences(
        &self,
        _tenant_id: &str,
    ) -> Result<crate::tenant_store::LocalePreferencesRecord, String> {
        Ok(Default::default())
    }

    fn set_tenant_locale_preferences(
        &self,
        _tenant_id: &str,
        _locale: Option<Option<&str>>,
        _timezone: Option<Option<&str>>,
    ) -> Result<crate::tenant_store::LocalePreferencesRecord, String> {
        Err("tenant locale preferences are not supported by this identity backend".into())
    }
}
