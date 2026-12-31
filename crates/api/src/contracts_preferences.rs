//! Host locale & timezone preference wire DTOs exported strictly via `ts-rs`.

use agistack_runtime::PrincipalContext;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Deserialize a JSON PATCH field distinguishing omitted (`None`), explicit `null` (`Some(None)`),
/// and a string value (`Some(Some(val))`).
pub fn deserialize_patch_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PrincipalDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub project_id: Option<String>,
    pub tenant_id: String,
    pub user_id: String,
    pub email: String,
    pub role: String,
    pub permissions: Vec<String>,
    pub auth_method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub preferred_locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub preferred_timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tenant_default_locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tenant_default_timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub effective_locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub effective_timezone: Option<String>,
}

impl From<PrincipalContext> for PrincipalDto {
    fn from(p: PrincipalContext) -> Self {
        Self {
            project_id: None,
            tenant_id: p.tenant_id,
            user_id: p.user_id,
            email: p.email,
            role: p.role,
            permissions: p.permissions.into_iter().collect(),
            auth_method: p.auth_method,
            preferred_locale: None,
            preferred_timezone: None,
            tenant_default_locale: None,
            tenant_default_timezone: None,
            effective_locale: None,
            effective_timezone: None,
        }
    }
}

/// Resolved locale & timezone preferences for the authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct LocalePreferencesDto {
    pub preferred_locale: Option<String>,
    pub preferred_timezone: Option<String>,
    pub tenant_default_locale: Option<String>,
    pub tenant_default_timezone: Option<String>,
    pub effective_locale: String,
    pub effective_timezone: String,
}

/// Request body for `PATCH /api/v1/auth/preferences`.
/// Omitted fields are preserved; `null` clears the preference to inherit fallback defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct UpdateLocalePreferencesRequest {
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub preferred_locale: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub preferred_timezone: Option<Option<String>>,
}

/// Request body for `PATCH /api/v1/tenants/{id}/preferences`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct UpdateTenantLocalePreferencesRequest {
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub default_locale: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub default_timezone: Option<Option<String>>,
}
