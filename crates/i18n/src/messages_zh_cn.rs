//! Simplified Chinese (`zh-CN`) server-side message table.

use crate::catalog::ServerMessageKey;

pub(crate) const fn lookup_zh_cn(key: ServerMessageKey) -> &'static str {
    match key {
        ServerMessageKey::AuthInvalidCredentials => "邮箱或密码不正确。",
        ServerMessageKey::AuthSessionRevoked => "当前会话已失效或被吊销，请重新登录。",
        ServerMessageKey::AuthUnauthorized => "请先登录后再访问此资源。",
        ServerMessageKey::AuthForbidden => "您没有权限执行此操作。",
        ServerMessageKey::AuthOrganizationRequired => "该账号关联了多个组织，请选择一个租户继续登录。",
        ServerMessageKey::AuthUserInactive => "该用户账号已被停用，或不再属于所选租户。",
        ServerMessageKey::AuthRateLimited => "操作过于频繁，请在 {retry_after_secs} 秒后重试。",

        ServerMessageKey::GovernanceTenantSuspended => "当前租户已被停用或正在下线。",
        ServerMessageKey::GovernanceQuotaExceeded => "已超出租户配额上限，请稍后重试或联系管理员提升配额。",
        ServerMessageKey::GovernanceQuotaDimensionExceeded => "租户配额项 {dimension} 已达上限（限额：{limit}）。",
        ServerMessageKey::GovernanceUnavailable => "平台治理服务暂时不可用，请稍后重试。",
        ServerMessageKey::GovernanceConfirmReplay => "该二次确认挑战码已被使用，请重新发起确认。",
        ServerMessageKey::GovernanceConfirmInvalid => "二次确认挑战码无效或已过期。",
        ServerMessageKey::GovernanceValidationFailed => "请求参数无效。",
        ServerMessageKey::GovernanceConflict => "操作与当前资源状态冲突，请刷新后重试。",
        ServerMessageKey::GovernanceNotFound => "未找到请求的资源。",
        ServerMessageKey::GovernanceServiceUnavailable => "服务暂时不可用，请稍后重试。",
        ServerMessageKey::GovernanceBadGateway => "上游集群或服务商请求失败。",
        ServerMessageKey::GovernanceInternalError => "平台发生内部错误。",
        ServerMessageKey::GovernanceUnknownEndpoint => "未知的 API 接口路径。",

        ServerMessageKey::PreferenceInvalidLocale => "无效的 BCP-47 语言标签“{value}”。",
        ServerMessageKey::PreferenceInvalidTimezone => "无效的 IANA 时区标识“{value}”。",

        ServerMessageKey::BotMissingApproval => "委派任务结束时未提供有效的审批请求。",
        ServerMessageKey::BotMissingApprovalId => "缺少审批 ID。",
        ServerMessageKey::BotMissingApprovalDecision => "缺少审批决定。",
        ServerMessageKey::BotApprovalConflict => "该审批请求已记录过冲突的处理结果。",
        ServerMessageKey::BotStaleApprovalId => "该审批请求已过期或不再有效。",
        ServerMessageKey::BotApprovalMismatch => "提交的回复类型与当前审批请求不匹配。",
        ServerMessageKey::BotApprovalUnavailable => "审批处理暂时不可用。",
        ServerMessageKey::BotApprovalNoLongerPending => "该审批请求已不再处于待处理状态。",
        ServerMessageKey::BotStaleAcpApproval => "该 ACP 审批请求已过期或存在冲突。",
        ServerMessageKey::BotRestrictedSettingsNotice => "模型不可直接修改工作区、审批模式、自主执行、预批准、联网、ACP 授权、工具、主会话或私密设置，请引导用户在 Bot 或群组设置中配置。",

        ServerMessageKey::AuditActionTenantCreate => "创建租户",
        ServerMessageKey::AuditActionTenantUpdate => "更新租户",
        ServerMessageKey::AuditActionTenantSuspend => "停用租户",
        ServerMessageKey::AuditActionTenantResume => "恢复租户",
        ServerMessageKey::AuditActionTenantBindCluster => "绑定租户集群",
        ServerMessageKey::AuditActionUserCreate => "创建用户",
        ServerMessageKey::AuditActionUserUpdate => "更新用户",
        ServerMessageKey::AuditActionRoleUpdate => "更新平台角色",
        ServerMessageKey::AuditActionSessionRevoke => "吊销会话",
        ServerMessageKey::AuditActionApiKeyRevoke => "吊销 API 密钥",
        ServerMessageKey::AuditActionQuotaUpdate => "更新配额策略",
        ServerMessageKey::AuditActionClusterBackup => "触发集群备份",
        ServerMessageKey::AuditActionClusterRestore => "触发集群恢复",
        ServerMessageKey::AuditActionClusterScale => "扩缩容集群",
        ServerMessageKey::AuditActionSandboxDestroy => "销毁云沙箱",
        ServerMessageKey::AuditActionWorkspaceRecover => "恢复对账中工作区",
        ServerMessageKey::AuditActionPreferencesUpdate => "更新语言与时区偏好",
        ServerMessageKey::AuditSummaryGeneric => "{action}：{resource_type}“{resource_id}”（{outcome}）",
    }
}
