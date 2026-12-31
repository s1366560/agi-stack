import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import { ToastProvider } from '@agistack/ui-primitives';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { adminApi } from '@/api/adminApi';
import { useAdminStore } from '@/store/adminStore';
import { IdentityView } from '@/views/IdentityView';
import { OverviewView } from '@/views/OverviewView';
import { QuotasView } from '@/views/QuotasView';

const SUPERADMIN: AdminPrincipalDto = {
  user_id: 'u-sa',
  email: 'superadmin@agistack.test',
  display_name: 'Superadmin',
  tenant_id: 'tenant-alpha',
  tenant_role: 'superadmin',
  platform_role: 'platform_superadmin',
  session_id: 'sess-sa',
  permissions: ['admin.tenants.write', 'admin.users.write', 'admin.quotas.write'],
  is_platform_scope: true,
};

describe('Core views: Overview freshness, Quotas metering truthfulness, and API key status badges', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    useAdminStore.setState({
      token: 'tok-sa',
      principal: SUPERADMIN,
      authChecked: true,
      selectedTenantId: 'tenant-alpha',
    });
  });

  afterEach(() => {
    cleanup();
  });

  it('renders explicit fresh, stale, and unknown FreshnessState badges on OverviewView', async () => {
    vi.spyOn(adminApi, 'getOverview').mockResolvedValue({
      scope: 'platform',
      freshness: 'stale',
      observed_at_ms: 1735540000000,
      total_tenants: 2,
      active_tenants: 1,
      suspended_tenants: 1,
      total_users: 6,
      active_reservations: 2,
      active_sandboxes: 4,
      operator_status: {
        freshness: 'fresh',
        reachable: true,
        ready: true,
        is_leader: true,
        watch_namespace: 'agistack-alpha',
        version: '0.2.0',
        reconciles_total: 100,
        reconcile_errors_total: 0,
        uptime_seconds: 1200,
        observed_at_ms: 1735540000000,
        error_detail: null,
      },
      clusters: [],
      providers: [
        {
          provider_id: 'prov-1',
          kind: 'cube_sandbox',
          display_name: 'CubeSandbox',
          endpoint_url: 'https://cube.internal',
          domain: 'cube.internal',
          enabled: true,
          has_credentials: true,
          operator_cr_ref: null,
          health_status: 'unknown',
          freshness: 'unknown',
          last_health_check_ms: null,
          capabilities: {
            hardware_isolated: true,
            list_templates: true,
            list_instances: true,
            pause_resume: true,
            snapshots: true,
            volumes: true,
            timeout_extend: true,
            egress_rules: true,
            lifecycle_webhooks: true,
            native_multi_tenancy: false,
          },
          limitations_note: 'No native multi-tenancy',
        },
      ],
      recent_audit: [],
    });

    render(<OverviewView />);

    await waitFor(() => {
      expect(screen.getByText('Control Plane: stale')).toBeInTheDocument();
      expect(screen.getByText('Operator: fresh')).toBeInTheDocument();
      expect(screen.getByText('unknown', { selector: 'span.pill.neutral.caps' })).toBeInTheDocument();
    });
  });

  it('renders authoritative, estimated, and unsupported QuotaMeteringSupport and updates policy with expected_revision', async () => {
    vi.spyOn(adminApi, 'listTenants').mockResolvedValue([
      {
        id: 'tenant-alpha',
        name: 'Alpha Corp',
        status: 'active',
        tier: 'enterprise',
        created_at_ms: 1735500000000,
        updated_at_ms: 1735500000000,
        suspended_at_ms: null,
        member_count: 2,
        active_api_key_count: 1,
        session_count: 1,
        cluster_binding: null,
      },
    ]);
    vi.spyOn(adminApi, 'getQuota').mockResolvedValue({
      tenant_id: 'tenant-alpha',
      revision: 3,
      enforcement_mode: 'enforce',
      limits: {
        max_members: 25,
        max_api_keys: 10,
        max_sessions: 100,
        max_ui_leases: 64,
        max_concurrent_turns: 10,
        max_concurrent_sandboxes: 5,
        max_storage_bytes: 1073741824,
        max_monthly_model_tokens: 1000000,
        max_sandbox_vcpu_millis: 8000,
        max_sandbox_memory_mb: 16384,
      },
      updated_by: 'u-sa',
      updated_at_ms: 1735540000000,
    });
    vi.spyOn(adminApi, 'getUsage').mockResolvedValue({
      tenant_id: 'tenant-alpha',
      observed_at_ms: 1735540000000,
      policy_revision: 3n,
      items: [
        {
          dimension: 'api_keys',
          unit: 'count',
          support: 'authoritative',
          used: 2,
          reserved: 0,
          limit: 10,
          note: 'Backed by PG tenant_api_keys',
        },
        {
          dimension: 'storage_bytes',
          unit: 'bytes',
          support: 'estimated',
          used: 4096,
          reserved: 0,
          limit: 1073741824,
          note: 'Estimated from PG metadata',
        },
        {
          dimension: 'model_cost_usd',
          unit: 'usd',
          support: 'unsupported',
          used: null,
          reserved: 0,
          limit: null,
          note: 'Billing pricebook not integrated',
        },
      ],
    });
    vi.spyOn(adminApi, 'listReservations').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listLedger').mockResolvedValue([]);
    const updateSpy = vi.spyOn(adminApi, 'updateQuota').mockResolvedValue({
      tenant_id: 'tenant-alpha',
      revision: 4,
      enforcement_mode: 'enforce',
      limits: {
        max_members: 25,
        max_api_keys: 5,
        max_sessions: 100,
        max_ui_leases: 64,
        max_concurrent_turns: 10,
        max_concurrent_sandboxes: 5,
        max_storage_bytes: 1073741824,
        max_monthly_model_tokens: 1000000,
        max_sandbox_vcpu_millis: 8000,
        max_sandbox_memory_mb: 16384,
      },
      updated_by: 'u-sa',
      updated_at_ms: 1735540005000,
    });

    render(
      <ToastProvider>
        <QuotasView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('authoritative')).toBeInTheDocument();
      expect(screen.getByText('estimated')).toBeInTheDocument();
      expect(screen.getByText('unsupported')).toBeInTheDocument();
    });

    fireEvent.change(screen.getByLabelText('Enforcement Mode'), { target: { value: 'audit_only' } });
    fireEvent.change(screen.getByLabelText('Max API Keys'), { target: { value: '5' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save Policy (expected_revision=3)' }));

    await waitFor(() => {
      expect(updateSpy).toHaveBeenCalledTimes(1);
    });
    expect(updateSpy.mock.calls[0][1].expected_revision).toBe(3);
    expect(updateSpy.mock.calls[0][1].enforcement_mode).toBe('audit_only');
    expect(updateSpy.mock.calls[0][1].limits.max_api_keys).toBe(5);
  });

  it('displays explicit active, expired, and revoked badges for API keys in IdentityView', async () => {
    vi.spyOn(adminApi, 'listTenants').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listUsers').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listSessions').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listApiKeys').mockResolvedValue([
      {
        id: 'k-active',
        tenant_id: 'tenant-alpha',
        user_id: 'u-1',
        name: 'Active Key',
        key_prefix: 'as_sk_act',
        role: 'member',
        token_kind: 'api_key',
        device_id: null,
        created_at_ms: 1735500000000,
        last_used_at_ms: null,
        expires_at_ms: null,
        revoked_at_ms: null,
        active: true,
        status: 'active',
      },
      {
        id: 'k-expired',
        tenant_id: 'tenant-alpha',
        user_id: 'u-1',
        name: 'Expired Key',
        key_prefix: 'as_sk_exp',
        role: 'member',
        token_kind: 'api_key',
        device_id: null,
        created_at_ms: 1735400000000,
        last_used_at_ms: null,
        expires_at_ms: 1735450000000,
        revoked_at_ms: null,
        active: false,
        status: 'expired',
      },
      {
        id: 'k-revoked',
        tenant_id: 'tenant-alpha',
        user_id: 'u-1',
        name: 'Revoked Device Token',
        key_prefix: 'as_dev_rev',
        role: 'member',
        token_kind: 'device_token',
        device_id: 'dev-1',
        created_at_ms: 1735400000000,
        last_used_at_ms: null,
        expires_at_ms: null,
        revoked_at_ms: 1735460000000,
        active: false,
        status: 'revoked',
      },
    ]);

    render(
      <ToastProvider>
        <IdentityView />
      </ToastProvider>,
    );

    fireEvent.click(screen.getByRole('tab', { name: /API Keys & Device Tokens/ }));

    await waitFor(() => {
      expect(screen.getByText('active')).toBeInTheDocument();
      expect(screen.getByText('expired')).toBeInTheDocument();
      expect(screen.getByText('revoked')).toBeInTheDocument();
    });

    const revokeButtons = screen.getAllByRole('button', { name: 'Revoke Key' });
    expect(revokeButtons[0]).toBeEnabled();
    expect(revokeButtons[1]).toBeDisabled();
    expect(revokeButtons[2]).toBeDisabled();
  });
});
