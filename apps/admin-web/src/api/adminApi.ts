import type { AdminApiKeyDto } from '@agistack/admin-contracts/generated/AdminApiKeyDto';
import type { AdminLoginRequest } from '@agistack/admin-contracts/generated/AdminLoginRequest';
import type { AdminLoginResponse } from '@agistack/admin-contracts/generated/AdminLoginResponse';
import type { AdminLogoutResponse } from '@agistack/admin-contracts/generated/AdminLogoutResponse';
import type { AdminMembershipDto } from '@agistack/admin-contracts/generated/AdminMembershipDto';
import type { AdminOverviewDto } from '@agistack/admin-contracts/generated/AdminOverviewDto';
import type { AdminPreferencesDto } from '@agistack/admin-contracts/generated/AdminPreferencesDto';
import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import type { AdminSessionSummaryDto } from '@agistack/admin-contracts/generated/AdminSessionSummaryDto';
import type { AdminTenantDto } from '@agistack/admin-contracts/generated/AdminTenantDto';
import type { AdminUserDto } from '@agistack/admin-contracts/generated/AdminUserDto';
import type { AssignAdminMembershipRequest } from '@agistack/admin-contracts/generated/AssignAdminMembershipRequest';
import type { ClusterDetailDto } from '@agistack/admin-contracts/generated/ClusterDetailDto';
import type { ClusterMaintenanceRequest } from '@agistack/admin-contracts/generated/ClusterMaintenanceRequest';
import type { ClusterOverviewDto } from '@agistack/admin-contracts/generated/ClusterOverviewDto';
import type { ClusterPluginSyncOverviewDto } from '@agistack/admin-contracts/generated/ClusterPluginSyncOverviewDto';
import type { ClusterWorkspacesOverviewDto } from '@agistack/admin-contracts/generated/ClusterWorkspacesOverviewDto';
import type { ConfirmChallengeDto } from '@agistack/admin-contracts/generated/ConfirmChallengeDto';
import type { ConfirmChallengeRequest } from '@agistack/admin-contracts/generated/ConfirmChallengeRequest';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import type { CreateAdminTenantRequest } from '@agistack/admin-contracts/generated/CreateAdminTenantRequest';
import type { CreateAdminUserRequest } from '@agistack/admin-contracts/generated/CreateAdminUserRequest';
import type { CreateCubeSandboxDeploymentRequest } from '@agistack/admin-contracts/generated/CreateCubeSandboxDeploymentRequest';
import type { CubeSandboxDeploymentDto } from '@agistack/admin-contracts/generated/CubeSandboxDeploymentDto';
import type { DeclarativeActionReceiptDto } from '@agistack/admin-contracts/generated/DeclarativeActionReceiptDto';
import type { ExternalProviderDto } from '@agistack/admin-contracts/generated/ExternalProviderDto';
import type { ExternalSandboxInstanceDto } from '@agistack/admin-contracts/generated/ExternalSandboxInstanceDto';
import type { ExternalTemplateDto } from '@agistack/admin-contracts/generated/ExternalTemplateDto';
import type { ForwardHostPluginWriteRequest } from '@agistack/admin-contracts/generated/ForwardHostPluginWriteRequest';
import type { ForwardHostWorkspaceRecoverRequest } from '@agistack/admin-contracts/generated/ForwardHostWorkspaceRecoverRequest';
import type { HostForwardResponseDto } from '@agistack/admin-contracts/generated/HostForwardResponseDto';
import type { OperatorStatusDto } from '@agistack/admin-contracts/generated/OperatorStatusDto';
import type { PatchClusterSpecRequest } from '@agistack/admin-contracts/generated/PatchClusterSpecRequest';
import type { PlatformAuditAccessKind } from '@agistack/admin-contracts/generated/PlatformAuditAccessKind';
import type { PlatformAuditOutcome } from '@agistack/admin-contracts/generated/PlatformAuditOutcome';
import type { PlatformAuditQueryResponse } from '@agistack/admin-contracts/generated/PlatformAuditQueryResponse';
import type { QuotaReservationDto } from '@agistack/admin-contracts/generated/QuotaReservationDto';
import type { ReconcileInstancesResponseDto } from '@agistack/admin-contracts/generated/ReconcileInstancesResponseDto';
import type { RegisterExternalProviderRequest } from '@agistack/admin-contracts/generated/RegisterExternalProviderRequest';
import type { TenantClusterBindingDto } from '@agistack/admin-contracts/generated/TenantClusterBindingDto';
import type { TenantQuotaPolicyDto } from '@agistack/admin-contracts/generated/TenantQuotaPolicyDto';
import type { TenantUsageSummaryDto } from '@agistack/admin-contracts/generated/TenantUsageSummaryDto';
import type { TriggerBackupRequest } from '@agistack/admin-contracts/generated/TriggerBackupRequest';
import type { TriggerRestoreRequest } from '@agistack/admin-contracts/generated/TriggerRestoreRequest';
import type { UpdateAdminPreferencesRequest } from '@agistack/admin-contracts/generated/UpdateAdminPreferencesRequest';
import type { UpdateAdminTenantRequest } from '@agistack/admin-contracts/generated/UpdateAdminTenantRequest';
import type { UpdateAdminUserRequest } from '@agistack/admin-contracts/generated/UpdateAdminUserRequest';
import type { UpdateCubeSandboxDeploymentRequest } from '@agistack/admin-contracts/generated/UpdateCubeSandboxDeploymentRequest';
import type { UpdatePlatformRoleRequest } from '@agistack/admin-contracts/generated/UpdatePlatformRoleRequest';
import type { UpdateTenantQuotaRequest } from '@agistack/admin-contracts/generated/UpdateTenantQuotaRequest';
import type { UpsertTenantClusterBindingRequest } from '@agistack/admin-contracts/generated/UpsertTenantClusterBindingRequest';
import type { UsageLedgerEventDto } from '@agistack/admin-contracts/generated/UsageLedgerEventDto';

import { adminRequest } from './http';

const enc = (segment: string): string => encodeURIComponent(segment);

export const adminApi = {
  // Auth & Double Confirmation
  login(body: AdminLoginRequest): Promise<AdminLoginResponse> {
    return adminRequest<AdminLoginResponse>('/auth/login', {
      method: 'POST',
      body,
      skipAuth: true,
    });
  },
  logout(): Promise<AdminLogoutResponse> {
    return adminRequest<AdminLogoutResponse>('/auth/logout', { method: 'POST' });
  },
  me(): Promise<AdminPrincipalDto> {
    return adminRequest<AdminPrincipalDto>('/auth/me');
  },
  getPreferences(): Promise<AdminPreferencesDto> {
    return adminRequest<AdminPreferencesDto>('/auth/preferences');
  },
  updatePreferences(body: UpdateAdminPreferencesRequest): Promise<AdminPreferencesDto> {
    return adminRequest<AdminPreferencesDto>('/auth/preferences', {
      method: 'PATCH',
      body,
    });
  },
  issueConfirmChallenge(body: ConfirmChallengeRequest): Promise<ConfirmChallengeDto> {
    return adminRequest<ConfirmChallengeDto>('/confirm-challenges', {
      method: 'POST',
      body,
    });
  },

  // Overview & Tenants
  getOverview(): Promise<AdminOverviewDto> {
    return adminRequest<AdminOverviewDto>('/overview');
  },
  listTenants(): Promise<AdminTenantDto[]> {
    return adminRequest<AdminTenantDto[]>('/tenants');
  },
  createTenant(body: CreateAdminTenantRequest): Promise<AdminTenantDto> {
    return adminRequest<AdminTenantDto>('/tenants', { method: 'POST', body });
  },
  getTenant(tenantId: string): Promise<AdminTenantDto> {
    return adminRequest<AdminTenantDto>(`/tenants/${enc(tenantId)}`);
  },
  updateTenant(tenantId: string, body: UpdateAdminTenantRequest): Promise<AdminTenantDto> {
    return adminRequest<AdminTenantDto>(`/tenants/${enc(tenantId)}`, {
      method: 'PATCH',
      body,
    });
  },
  upsertClusterBinding(
    tenantId: string,
    body: UpsertTenantClusterBindingRequest,
  ): Promise<TenantClusterBindingDto> {
    return adminRequest<TenantClusterBindingDto>(`/tenants/${enc(tenantId)}/cluster-binding`, {
      method: 'PUT',
      body,
    });
  },

  // Users, Memberships, Sessions, API Keys & Platform Roles
  listUsers(tenantId?: string): Promise<AdminUserDto[]> {
    return adminRequest<AdminUserDto[]>('/users', { query: { tenant_id: tenantId } });
  },
  createUser(body: CreateAdminUserRequest): Promise<AdminUserDto> {
    return adminRequest<AdminUserDto>('/users', { method: 'POST', body });
  },
  updateUser(userId: string, body: UpdateAdminUserRequest): Promise<AdminUserDto> {
    return adminRequest<AdminUserDto>(`/users/${enc(userId)}`, { method: 'PATCH', body });
  },
  assignMembership(
    tenantId: string,
    userId: string,
    body: AssignAdminMembershipRequest,
  ): Promise<AdminMembershipDto> {
    return adminRequest<AdminMembershipDto>(
      `/tenants/${enc(tenantId)}/memberships/${enc(userId)}`,
      { method: 'PUT', body },
    );
  },
  removeMembership(tenantId: string, userId: string): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(
      `/tenants/${enc(tenantId)}/memberships/${enc(userId)}`,
      { method: 'DELETE' },
    );
  },
  listSessions(filters?: { userId?: string; tenantId?: string }): Promise<AdminSessionSummaryDto[]> {
    return adminRequest<AdminSessionSummaryDto[]>('/sessions', {
      query: { user_id: filters?.userId, tenant_id: filters?.tenantId },
    });
  },
  revokeSession(sessionId: string): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(`/sessions/${enc(sessionId)}/revoke`, {
      method: 'POST',
    });
  },
  listApiKeys(tenantId?: string): Promise<AdminApiKeyDto[]> {
    return adminRequest<AdminApiKeyDto[]>('/api-keys', { query: { tenant_id: tenantId } });
  },
  revokeApiKey(keyId: string, tenantId?: string): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(`/api-keys/${enc(keyId)}/revoke`, {
      method: 'POST',
      query: { tenant_id: tenantId },
    });
  },
  setPlatformRole(
    userId: string,
    body: UpdatePlatformRoleRequest,
  ): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(`/platform-roles/${enc(userId)}`, {
      method: 'PUT',
      body,
    });
  },
  revokePlatformRole(userId: string): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(`/platform-roles/${enc(userId)}`, {
      method: 'DELETE',
    });
  },

  // Quotas, Usage, Reservations & Ledger
  getQuota(tenantId: string): Promise<TenantQuotaPolicyDto> {
    return adminRequest<TenantQuotaPolicyDto>(`/tenants/${enc(tenantId)}/quota`);
  },
  updateQuota(
    tenantId: string,
    body: UpdateTenantQuotaRequest,
  ): Promise<TenantQuotaPolicyDto> {
    return adminRequest<TenantQuotaPolicyDto>(`/tenants/${enc(tenantId)}/quota`, {
      method: 'PUT',
      body,
    });
  },
  getUsage(tenantId: string): Promise<TenantUsageSummaryDto> {
    return adminRequest<TenantUsageSummaryDto>(`/tenants/${enc(tenantId)}/usage`);
  },
  listReservations(tenantId: string, activeOnly = false): Promise<QuotaReservationDto[]> {
    return adminRequest<QuotaReservationDto[]>(`/tenants/${enc(tenantId)}/reservations`, {
      query: { active_only: activeOnly ? 'true' : undefined },
    });
  },
  listLedger(tenantId: string, limit = 100): Promise<UsageLedgerEventDto[]> {
    return adminRequest<UsageLedgerEventDto[]>(`/tenants/${enc(tenantId)}/ledger`, {
      query: { limit },
    });
  },

  // Kubernetes Operator Clusters & Disaster Recovery
  getOperatorStatus(): Promise<OperatorStatusDto> {
    return adminRequest<OperatorStatusDto>('/operator/status');
  },
  listClusters(): Promise<ClusterOverviewDto[]> {
    return adminRequest<ClusterOverviewDto[]>('/clusters');
  },
  getCluster(namespace: string, name: string): Promise<ClusterDetailDto> {
    return adminRequest<ClusterDetailDto>(`/clusters/${enc(namespace)}/${enc(name)}`);
  },
  patchClusterSpec(
    namespace: string,
    name: string,
    body: PatchClusterSpecRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/spec`,
      { method: 'PATCH', body },
    );
  },
  clusterMaintenance(
    namespace: string,
    name: string,
    body: ClusterMaintenanceRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/maintenance`,
      { method: 'POST', body },
    );
  },
  triggerBackup(
    namespace: string,
    name: string,
    body: TriggerBackupRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/backups`,
      { method: 'POST', body },
    );
  },
  triggerRestore(
    namespace: string,
    name: string,
    body: TriggerRestoreRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/restores`,
      { method: 'POST', body },
    );
  },

  // Decision D-2 Cluster Plugins, Workspaces & PlatformSuperadmin Host Forwarding
  getClusterPlugins(
    namespace: string,
    name: string,
    query?: { project_id?: string; profile_name?: string },
  ): Promise<ClusterPluginSyncOverviewDto> {
    return adminRequest<ClusterPluginSyncOverviewDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/plugins`,
      { query },
    );
  },
  getClusterWorkspaces(
    namespace: string,
    name: string,
    query?: { project_id?: string; tenant_id?: string },
  ): Promise<ClusterWorkspacesOverviewDto> {
    return adminRequest<ClusterWorkspacesOverviewDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/workspaces`,
      { query },
    );
  },
  forwardPluginWrite(
    namespace: string,
    name: string,
    body: ForwardHostPluginWriteRequest,
  ): Promise<HostForwardResponseDto> {
    return adminRequest<HostForwardResponseDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/plugins/forward`,
      { method: 'POST', body },
    );
  },
  forwardWorkspaceRecover(
    namespace: string,
    name: string,
    workspaceId: string,
    body: ForwardHostWorkspaceRecoverRequest,
  ): Promise<HostForwardResponseDto> {
    return adminRequest<HostForwardResponseDto>(
      `/clusters/${enc(namespace)}/${enc(name)}/workspaces/${enc(workspaceId)}/recover`,
      { method: 'POST', body },
    );
  },

  // CubeSandbox Deployments (Decision D-1) & External Sandbox Providers
  listCubeSandboxes(): Promise<CubeSandboxDeploymentDto[]> {
    return adminRequest<CubeSandboxDeploymentDto[]>('/cubesandbox-deployments');
  },
  createCubeSandbox(
    body: CreateCubeSandboxDeploymentRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>('/cubesandbox-deployments', {
      method: 'POST',
      body,
    });
  },
  patchCubeSandbox(
    namespace: string,
    name: string,
    body: UpdateCubeSandboxDeploymentRequest,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/cubesandbox-deployments/${enc(namespace)}/${enc(name)}`,
      { method: 'PATCH', body },
    );
  },
  deleteCubeSandbox(
    namespace: string,
    name: string,
    confirm: ConfirmSubmissionDto,
  ): Promise<DeclarativeActionReceiptDto> {
    return adminRequest<DeclarativeActionReceiptDto>(
      `/cubesandbox-deployments/${enc(namespace)}/${enc(name)}`,
      { method: 'DELETE', body: { confirm } },
    );
  },
  listProviders(): Promise<ExternalProviderDto[]> {
    return adminRequest<ExternalProviderDto[]>('/providers');
  },
  registerProvider(body: RegisterExternalProviderRequest): Promise<ExternalProviderDto> {
    return adminRequest<ExternalProviderDto>('/providers', { method: 'POST', body });
  },
  listProviderTemplates(providerId: string): Promise<ExternalTemplateDto[]> {
    return adminRequest<ExternalTemplateDto[]>(`/providers/${enc(providerId)}/templates`);
  },
  syncProviderTemplates(providerId: string): Promise<ExternalTemplateDto[]> {
    return adminRequest<ExternalTemplateDto[]>(`/providers/${enc(providerId)}/sync-templates`, {
      method: 'POST',
    });
  },
  reconcileProvider(providerId: string): Promise<ReconcileInstancesResponseDto> {
    return adminRequest<ReconcileInstancesResponseDto>(
      `/providers/${enc(providerId)}/reconcile`,
      { method: 'POST' },
    );
  },
  listSandboxes(filters?: {
    providerId?: string;
    tenantId?: string;
  }): Promise<ExternalSandboxInstanceDto[]> {
    return adminRequest<ExternalSandboxInstanceDto[]>('/sandboxes', {
      query: { provider_id: filters?.providerId, tenant_id: filters?.tenantId },
    });
  },
  terminateSandbox(
    providerId: string,
    sandboxId: string,
    confirm: ConfirmSubmissionDto,
  ): Promise<Record<string, unknown>> {
    return adminRequest<Record<string, unknown>>(
      `/sandboxes/${enc(providerId)}/${enc(sandboxId)}/terminate`,
      { method: 'POST', body: { confirm } },
    );
  },

  // Immutable Audit Trail
  queryAudit(params?: {
    target_tenant_id?: string;
    actor_user_id?: string;
    action?: string;
    access_kind?: PlatformAuditAccessKind;
    outcome?: PlatformAuditOutcome;
    limit?: number;
    offset?: number;
  }): Promise<PlatformAuditQueryResponse> {
    return adminRequest<PlatformAuditQueryResponse>('/audit', { query: params });
  },
};
