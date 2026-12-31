//! English (`en`) server-side message table.

use crate::catalog::ServerMessageKey;

pub(crate) const fn lookup_en(key: ServerMessageKey) -> &'static str {
    match key {
        ServerMessageKey::AuthInvalidCredentials => "Invalid email or password.",
        ServerMessageKey::AuthSessionRevoked => "Your session has been revoked or expired. Please sign in again.",
        ServerMessageKey::AuthUnauthorized => "Authentication is required to access this resource.",
        ServerMessageKey::AuthForbidden => "You do not have permission to perform this action.",
        ServerMessageKey::AuthOrganizationRequired => "Multiple organizations match this account. Please select a tenant to continue.",
        ServerMessageKey::AuthUserInactive => "This user account is inactive or no longer belongs to the selected tenant.",
        ServerMessageKey::AuthRateLimited => "Too many attempts. Please retry after {retry_after_secs}s.",

        ServerMessageKey::GovernanceTenantSuspended => "This tenant is currently suspended or deprovisioning.",
        ServerMessageKey::GovernanceQuotaExceeded => "Tenant quota exceeded. Please try again later or request a limit increase.",
        ServerMessageKey::GovernanceQuotaDimensionExceeded => "Tenant quota exceeded for {dimension} (limit: {limit}).",
        ServerMessageKey::GovernanceUnavailable => "Platform governance service is temporarily unavailable.",
        ServerMessageKey::GovernanceConfirmReplay => "This confirmation challenge has already been redeemed. Request a new challenge.",
        ServerMessageKey::GovernanceConfirmInvalid => "The confirmation challenge is invalid or expired.",
        ServerMessageKey::GovernanceValidationFailed => "Invalid request parameters.",
        ServerMessageKey::GovernanceConflict => "The operation conflicted with the current resource state. Refresh and retry.",
        ServerMessageKey::GovernanceNotFound => "The requested resource was not found.",
        ServerMessageKey::GovernanceServiceUnavailable => "The service is temporarily unavailable. Please retry shortly.",
        ServerMessageKey::GovernanceBadGateway => "Upstream cluster or provider request failed.",
        ServerMessageKey::GovernanceInternalError => "An internal platform error occurred.",
        ServerMessageKey::GovernanceUnknownEndpoint => "Unknown API endpoint.",

        ServerMessageKey::PreferenceInvalidLocale => "Invalid BCP-47 locale tag '{value}'.",
        ServerMessageKey::PreferenceInvalidTimezone => "Invalid IANA timezone identifier '{value}'.",

        ServerMessageKey::BotMissingApproval => "The delegated task ended without a valid approval request.",
        ServerMessageKey::BotMissingApprovalId => "Missing approval ID.",
        ServerMessageKey::BotMissingApprovalDecision => "Missing approval decision.",
        ServerMessageKey::BotApprovalConflict => "An approval decision was already recorded with a conflicting outcome.",
        ServerMessageKey::BotStaleApprovalId => "This approval request is no longer active.",
        ServerMessageKey::BotApprovalMismatch => "The submitted response does not match the requested approval type.",
        ServerMessageKey::BotApprovalUnavailable => "Approval handling is temporarily unavailable.",
        ServerMessageKey::BotApprovalNoLongerPending => "This approval is no longer pending.",
        ServerMessageKey::BotStaleAcpApproval => "This ACP approval request is stale or conflicted.",
        ServerMessageKey::BotRestrictedSettingsNotice => "Models cannot modify workspace, approval_mode, autonomous, preapproved, allow_network, acp_grants, tools, is_main, or private settings. Ask the user to configure these in Bot or Group settings.",

        ServerMessageKey::AuditActionTenantCreate => "Create tenant",
        ServerMessageKey::AuditActionTenantUpdate => "Update tenant",
        ServerMessageKey::AuditActionTenantSuspend => "Suspend tenant",
        ServerMessageKey::AuditActionTenantResume => "Resume tenant",
        ServerMessageKey::AuditActionTenantBindCluster => "Bind tenant cluster",
        ServerMessageKey::AuditActionUserCreate => "Create user",
        ServerMessageKey::AuditActionUserUpdate => "Update user",
        ServerMessageKey::AuditActionRoleUpdate => "Update platform role",
        ServerMessageKey::AuditActionSessionRevoke => "Revoke session",
        ServerMessageKey::AuditActionApiKeyRevoke => "Revoke API key",
        ServerMessageKey::AuditActionQuotaUpdate => "Update quota policy",
        ServerMessageKey::AuditActionClusterBackup => "Trigger cluster backup",
        ServerMessageKey::AuditActionClusterRestore => "Trigger cluster restore",
        ServerMessageKey::AuditActionClusterScale => "Scale cluster",
        ServerMessageKey::AuditActionSandboxDestroy => "Destroy sandbox",
        ServerMessageKey::AuditActionWorkspaceRecover => "Recover reconciling workspace",
        ServerMessageKey::AuditActionPreferencesUpdate => "Update locale/timezone preferences",
        ServerMessageKey::AuditSummaryGeneric => "{action} on {resource_type} '{resource_id}' ({outcome})",
    }
}
