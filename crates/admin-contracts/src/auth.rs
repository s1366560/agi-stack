//! Authentication, session, and platform role DTOs for the SaaS Admin Portal.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Platform-scoped governance role distinct from tenant membership roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub enum PlatformRoleDto {
    PlatformSuperadmin,
    PlatformOperator,
    PlatformAuditor,
}

impl PlatformRoleDto {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PlatformSuperadmin => "platform_superadmin",
            Self::PlatformOperator => "platform_operator",
            Self::PlatformAuditor => "platform_auditor",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "platform_superadmin" | "superadmin" => Some(Self::PlatformSuperadmin),
            "platform_operator" | "operator" => Some(Self::PlatformOperator),
            "platform_auditor" | "platform_viewer" | "auditor" => Some(Self::PlatformAuditor),
            _ => None,
        }
    }
}

/// Deserialize a JSON PATCH field that distinguishes omitted (`None`), explicit `null` (`Some(None)`),
/// and a string value (`Some(Some(val))`).
pub fn deserialize_patch_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

/// Authenticated principal snapshot returned by `/admin/api/v1/auth/me` and login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminPrincipalDto {
    pub user_id: String,
    pub email: String,
    pub display_name: String,
    pub tenant_id: String,
    pub tenant_role: String,
    pub platform_role: Option<PlatformRoleDto>,
    pub session_id: String,
    pub permissions: Vec<String>,
    pub is_platform_scope: bool,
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

/// Resolved locale & timezone preferences returned by `/admin/api/v1/auth/preferences`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminPreferencesDto {
    pub preferred_locale: Option<String>,
    pub preferred_timezone: Option<String>,
    pub tenant_default_locale: Option<String>,
    pub tenant_default_timezone: Option<String>,
    pub effective_locale: String,
    pub effective_timezone: String,
}

/// Self-service request for `PATCH /admin/api/v1/auth/preferences`.
/// Omitting a field leaves it unchanged; setting `null` clears it to inherit fallback defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct UpdateAdminPreferencesRequest {
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub preferred_locale: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch_string")]
    #[ts(optional, type = "string | null")]
    pub preferred_timezone: Option<Option<String>>,
}

/// Email + password login payload for the independent Admin Portal session.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminLoginRequest {
    pub email: String,
    pub password: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

/// Successful login response minting an admin-scoped HMAC session token backed by `user_sessions`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminLoginResponse {
    pub access_token: String,
    pub token_type: String,
    #[ts(type = "number")]
    pub expires_in_secs: u64,
    pub principal: AdminPrincipalDto,
}

/// Confirmation returned by `/admin/api/v1/auth/logout` after revoking the active session row.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminLogoutResponse {
    pub revoked: bool,
    pub session_id: String,
}

/// Server-tracked session record persisted in PostgreSQL `user_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct AdminSessionSummaryDto {
    pub session_id: String,
    pub user_id: String,
    pub tenant_id: String,
    #[ts(type = "number")]
    pub created_at_ms: i64,
    #[ts(type = "number")]
    pub expires_at_ms: i64,
    #[ts(type = "number | null")]
    pub revoked_at_ms: Option<i64>,
    pub active: bool,
}

/// Payload for assigning or updating a user's platform-scoped governance role.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/admin-contracts/src/generated/")]
pub struct UpdatePlatformRoleRequest {
    pub role: PlatformRoleDto,
    #[serde(default)]
    pub allowed_namespaces: Vec<String>,
}
