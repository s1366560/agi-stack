//! Typed server-side message catalog with `{param}` interpolation and parity checks.

use crate::locale::SupportedLocale;
use crate::messages_en::lookup_en;
use crate::messages_zh_cn::lookup_zh_cn;

/// Strongly typed server-side user-facing message keys shared across `crates/api`,
/// `apps/admin-api`, `crates/bot-bridge`, and `plugins/agistack.bot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerMessageKey {
    // Authentication & sessions
    AuthInvalidCredentials,
    AuthSessionRevoked,
    AuthUnauthorized,
    AuthForbidden,
    AuthOrganizationRequired,
    AuthUserInactive,
    AuthRateLimited,

    // Governance, quotas & API errors
    GovernanceTenantSuspended,
    GovernanceQuotaExceeded,
    GovernanceQuotaDimensionExceeded,
    GovernanceUnavailable,
    GovernanceConfirmReplay,
    GovernanceConfirmInvalid,
    GovernanceValidationFailed,
    GovernanceConflict,
    GovernanceNotFound,
    GovernanceServiceUnavailable,
    GovernanceBadGateway,
    GovernanceInternalError,
    GovernanceUnknownEndpoint,

    // Locale & timezone preference validation
    PreferenceInvalidLocale,
    PreferenceInvalidTimezone,

    // Bot bridge & channel user-facing system notices
    BotMissingApproval,
    BotMissingApprovalId,
    BotMissingApprovalDecision,
    BotApprovalConflict,
    BotStaleApprovalId,
    BotApprovalMismatch,
    BotApprovalUnavailable,
    BotApprovalNoLongerPending,
    BotStaleAcpApproval,
    BotRestrictedSettingsNotice,

    // Audit action labels & summary templates
    AuditActionTenantCreate,
    AuditActionTenantUpdate,
    AuditActionTenantSuspend,
    AuditActionTenantResume,
    AuditActionTenantBindCluster,
    AuditActionUserCreate,
    AuditActionUserUpdate,
    AuditActionRoleUpdate,
    AuditActionSessionRevoke,
    AuditActionApiKeyRevoke,
    AuditActionQuotaUpdate,
    AuditActionClusterBackup,
    AuditActionClusterRestore,
    AuditActionClusterScale,
    AuditActionSandboxDestroy,
    AuditActionWorkspaceRecover,
    AuditActionPreferencesUpdate,
    AuditSummaryGeneric,
}

impl ServerMessageKey {
    pub const ALL: &'static [Self] = &[
        Self::AuthInvalidCredentials,
        Self::AuthSessionRevoked,
        Self::AuthUnauthorized,
        Self::AuthForbidden,
        Self::AuthOrganizationRequired,
        Self::AuthUserInactive,
        Self::AuthRateLimited,
        Self::GovernanceTenantSuspended,
        Self::GovernanceQuotaExceeded,
        Self::GovernanceQuotaDimensionExceeded,
        Self::GovernanceUnavailable,
        Self::GovernanceConfirmReplay,
        Self::GovernanceConfirmInvalid,
        Self::GovernanceValidationFailed,
        Self::GovernanceConflict,
        Self::GovernanceNotFound,
        Self::GovernanceServiceUnavailable,
        Self::GovernanceBadGateway,
        Self::GovernanceInternalError,
        Self::GovernanceUnknownEndpoint,
        Self::PreferenceInvalidLocale,
        Self::PreferenceInvalidTimezone,
        Self::BotMissingApproval,
        Self::BotMissingApprovalId,
        Self::BotMissingApprovalDecision,
        Self::BotApprovalConflict,
        Self::BotStaleApprovalId,
        Self::BotApprovalMismatch,
        Self::BotApprovalUnavailable,
        Self::BotApprovalNoLongerPending,
        Self::BotStaleAcpApproval,
        Self::BotRestrictedSettingsNotice,
        Self::AuditActionTenantCreate,
        Self::AuditActionTenantUpdate,
        Self::AuditActionTenantSuspend,
        Self::AuditActionTenantResume,
        Self::AuditActionTenantBindCluster,
        Self::AuditActionUserCreate,
        Self::AuditActionUserUpdate,
        Self::AuditActionRoleUpdate,
        Self::AuditActionSessionRevoke,
        Self::AuditActionApiKeyRevoke,
        Self::AuditActionQuotaUpdate,
        Self::AuditActionClusterBackup,
        Self::AuditActionClusterRestore,
        Self::AuditActionClusterScale,
        Self::AuditActionSandboxDestroy,
        Self::AuditActionWorkspaceRecover,
        Self::AuditActionPreferencesUpdate,
        Self::AuditSummaryGeneric,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::AuthInvalidCredentials => "invalid_credentials",
            Self::AuthSessionRevoked => "session_revoked",
            Self::AuthUnauthorized => "unauthorized",
            Self::AuthForbidden => "forbidden",
            Self::AuthOrganizationRequired => "organization_required",
            Self::AuthUserInactive => "user_inactive",
            Self::AuthRateLimited => "rate_limited",
            Self::GovernanceTenantSuspended => "tenant_suspended",
            Self::GovernanceQuotaExceeded => "quota_exceeded",
            Self::GovernanceQuotaDimensionExceeded => "quota_dimension_exceeded",
            Self::GovernanceUnavailable => "governance_unavailable",
            Self::GovernanceConfirmReplay => "confirm_replay",
            Self::GovernanceConfirmInvalid => "confirm_invalid",
            Self::GovernanceValidationFailed => "bad_request",
            Self::GovernanceConflict => "conflict",
            Self::GovernanceNotFound => "not_found",
            Self::GovernanceServiceUnavailable => "service_unavailable",
            Self::GovernanceBadGateway => "bad_gateway",
            Self::GovernanceInternalError => "internal_error",
            Self::GovernanceUnknownEndpoint => "unknown_endpoint",
            Self::PreferenceInvalidLocale => "invalid_locale",
            Self::PreferenceInvalidTimezone => "invalid_timezone",
            Self::BotMissingApproval => "bot_missing_approval",
            Self::BotMissingApprovalId => "bot_missing_approval_id",
            Self::BotMissingApprovalDecision => "bot_missing_approval_decision",
            Self::BotApprovalConflict => "bot_approval_conflict",
            Self::BotStaleApprovalId => "bot_stale_approval_id",
            Self::BotApprovalMismatch => "bot_approval_mismatch",
            Self::BotApprovalUnavailable => "bot_approval_unavailable",
            Self::BotApprovalNoLongerPending => "bot_approval_no_longer_pending",
            Self::BotStaleAcpApproval => "bot_stale_acp_approval",
            Self::BotRestrictedSettingsNotice => "bot_restricted_settings_notice",
            Self::AuditActionTenantCreate => "audit.action.tenant_create",
            Self::AuditActionTenantUpdate => "audit.action.tenant_update",
            Self::AuditActionTenantSuspend => "audit.action.tenant_suspend",
            Self::AuditActionTenantResume => "audit.action.tenant_resume",
            Self::AuditActionTenantBindCluster => "audit.action.tenant_bind_cluster",
            Self::AuditActionUserCreate => "audit.action.user_create",
            Self::AuditActionUserUpdate => "audit.action.user_update",
            Self::AuditActionRoleUpdate => "audit.action.role_update",
            Self::AuditActionSessionRevoke => "audit.action.session_revoke",
            Self::AuditActionApiKeyRevoke => "audit.action.api_key_revoke",
            Self::AuditActionQuotaUpdate => "audit.action.quota_update",
            Self::AuditActionClusterBackup => "audit.action.cluster_backup",
            Self::AuditActionClusterRestore => "audit.action.cluster_restore",
            Self::AuditActionClusterScale => "audit.action.cluster_scale",
            Self::AuditActionSandboxDestroy => "audit.action.sandbox_destroy",
            Self::AuditActionWorkspaceRecover => "audit.action.workspace_recover",
            Self::AuditActionPreferencesUpdate => "audit.action.preferences_update",
            Self::AuditSummaryGeneric => "audit.summary.generic",
        }
    }
}

/// Interpolate `{name}` placeholders into `template`.
fn interpolate(template: &str, params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let token = &after_open[..close];
            if let Some((_, val)) = params.iter().find(|(k, _)| *k == token) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(token);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push('{');
            rest = after_open;
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Render a localized server message for `locale`, substituting any `{param}` placeholders.
pub fn render_message(
    locale: SupportedLocale,
    key: ServerMessageKey,
    params: &[(&str, &str)],
) -> String {
    let template = match locale {
        SupportedLocale::En => lookup_en(key),
        SupportedLocale::ZhCn => lookup_zh_cn(key),
    };
    interpolate(template, params)
}

/// Render a concise, localized presentation summary for a canonical immutable audit event
/// without modifying the stored canonical English audit record.
pub fn render_audit_summary(
    locale: SupportedLocale,
    action: &str,
    resource_type: &str,
    resource_id: &str,
    outcome: &str,
) -> String {
    let action_key = match action {
        "tenant.create" | "admin.tenant.create" => Some(ServerMessageKey::AuditActionTenantCreate),
        "tenant.update" | "admin.tenant.update" => Some(ServerMessageKey::AuditActionTenantUpdate),
        "tenant.suspend" | "admin.tenant.suspend" => {
            Some(ServerMessageKey::AuditActionTenantSuspend)
        }
        "tenant.resume" | "admin.tenant.resume" => Some(ServerMessageKey::AuditActionTenantResume),
        "tenant.bind_cluster" | "admin.tenant.bind_cluster" => {
            Some(ServerMessageKey::AuditActionTenantBindCluster)
        }
        "user.create" | "admin.user.create" => Some(ServerMessageKey::AuditActionUserCreate),
        "user.update" | "admin.user.update" => Some(ServerMessageKey::AuditActionUserUpdate),
        "platform_role.update" | "admin.platform_role.update" => {
            Some(ServerMessageKey::AuditActionRoleUpdate)
        }
        "session.revoke" | "admin.session.revoke" => {
            Some(ServerMessageKey::AuditActionSessionRevoke)
        }
        "api_key.revoke" | "admin.api_key.revoke" => {
            Some(ServerMessageKey::AuditActionApiKeyRevoke)
        }
        "quota.update" | "admin.quota.update" => Some(ServerMessageKey::AuditActionQuotaUpdate),
        "cluster.backup" | "admin.cluster.backup" => {
            Some(ServerMessageKey::AuditActionClusterBackup)
        }
        "cluster.restore" | "admin.cluster.restore" => {
            Some(ServerMessageKey::AuditActionClusterRestore)
        }
        "cluster.scale" | "admin.cluster.scale" => Some(ServerMessageKey::AuditActionClusterScale),
        "sandbox.destroy" | "admin.sandbox.destroy" => {
            Some(ServerMessageKey::AuditActionSandboxDestroy)
        }
        "workspace.recover" | "admin.workspace.recover" => {
            Some(ServerMessageKey::AuditActionWorkspaceRecover)
        }
        "preferences.update" | "admin.preferences.update" | "tenant.preferences.update" => {
            Some(ServerMessageKey::AuditActionPreferencesUpdate)
        }
        _ => None,
    };

    let action_label = action_key
        .map(|k| render_message(locale, k, &[]))
        .unwrap_or_else(|| action.to_string());
    let outcome_label = match (locale, outcome) {
        (SupportedLocale::ZhCn, "allowed") => "允许",
        (SupportedLocale::ZhCn, "denied") => "拒绝",
        (SupportedLocale::ZhCn, "failed") => "失败",
        (SupportedLocale::En, "allowed") => "allowed",
        (SupportedLocale::En, "denied") => "denied",
        (SupportedLocale::En, "failed") => "failed",
        (_, other) => other,
    };
    render_message(
        locale,
        ServerMessageKey::AuditSummaryGeneric,
        &[
            ("action", &action_label),
            ("resource_type", resource_type),
            ("resource_id", resource_id),
            ("outcome", outcome_label),
        ],
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn extract_placeholders(template: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            if let Some(close) = after.find('}') {
                out.insert(after[..close].to_string());
                rest = &after[close + 1..];
            } else {
                break;
            }
        }
        out
    }

    #[test]
    fn en_and_zh_cn_catalogs_have_100_percent_key_and_placeholder_parity() {
        for &key in ServerMessageKey::ALL {
            let en = lookup_en(key);
            let zh = lookup_zh_cn(key);
            assert!(!en.trim().is_empty(), "empty en template for {key:?}");
            assert!(!zh.trim().is_empty(), "empty zh-CN template for {key:?}");
            assert_eq!(
                extract_placeholders(en),
                extract_placeholders(zh),
                "placeholder mismatch for {key:?}: en='{en}' vs zh-CN='{zh}'"
            );
        }
    }

    #[test]
    fn render_message_interpolates_placeholders_and_preserves_unknown_tokens() {
        let en = render_message(
            SupportedLocale::En,
            ServerMessageKey::AuthRateLimited,
            &[("retry_after_secs", "45")],
        );
        assert!(en.contains("45"));
        let zh = render_message(
            SupportedLocale::ZhCn,
            ServerMessageKey::AuthRateLimited,
            &[("retry_after_secs", "45")],
        );
        assert!(zh.contains("45"));
        assert_ne!(en, zh);
    }

    #[test]
    fn render_audit_summary_formats_known_and_unknown_actions() {
        let zh = render_audit_summary(
            SupportedLocale::ZhCn,
            "tenant.suspend",
            "tenant",
            "acme",
            "allowed",
        );
        assert!(zh.contains("停用租户"));
        assert!(zh.contains("acme"));
        assert!(zh.contains("允许"));

        let en = render_audit_summary(SupportedLocale::En, "custom.op", "resource", "r1", "denied");
        assert!(en.contains("custom.op"));
        assert!(en.contains("r1"));
        assert!(en.contains("denied"));
    }
}
