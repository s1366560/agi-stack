import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import { ToastProvider } from '@agistack/ui-primitives';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { adminApi } from '@/api/adminApi';
import { App } from '@/App';
import { useAdminStore } from '@/store/adminStore';
import { TenantsView } from '@/views/TenantsView';

function makePrincipal(role: AdminPrincipalDto['platform_role']): AdminPrincipalDto {
  return {
    user_id: 'u-1',
    email: `${role}@agistack.test`,
    display_name: 'Test Principal',
    tenant_id: 'tenant-alpha',
    tenant_role: 'admin',
    platform_role: role,
    session_id: 'sess-1',
    permissions: role === 'platform_superadmin' ? ['admin.tenants.write', 'admin.overview.read'] : ['admin.overview.read'],
    is_platform_scope: true,
  };
}

describe('Admin Portal auth and fail-closed RBAC gating', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    useAdminStore.setState({
      token: null,
      principal: null,
      authChecked: true,
      activeNav: 'overview',
      theme: 'dark',
      selectedTenantId: null,
      selectedClusterKey: null,
    });
  });

  afterEach(() => {
    cleanup();
  });

  it('signs in via /admin/api/v1/auth/login, supports password toggle, and renders role badge', async () => {
    const principal = makePrincipal('platform_superadmin');
    vi.spyOn(adminApi, 'login').mockResolvedValue({
      access_token: 'tok-superadmin',
      token_type: 'Bearer',
      expires_in_secs: 28800,
      principal,
    });
    vi.spyOn(adminApi, 'getOverview').mockResolvedValue({
      scope: 'platform',
      freshness: 'fresh',
      observed_at_ms: 1735540000000,
      total_tenants: 2,
      active_tenants: 2,
      suspended_tenants: 0,
      total_users: 6,
      active_reservations: 1,
      active_sandboxes: 3,
      operator_status: null,
      clusters: [],
      providers: [],
      recent_audit: [],
    });

    render(<App />);

    const emailInput = screen.getByLabelText('Admin Email');
    const passwordInput = screen.getByLabelText('Password') as HTMLInputElement;
    const toggleBtn = screen.getByRole('button', { name: 'Show password' });

    expect(passwordInput.type).toBe('password');
    fireEvent.click(toggleBtn);
    expect(passwordInput.type).toBe('text');
    expect(toggleBtn).toHaveAttribute('aria-pressed', 'true');

    fireEvent.change(emailInput, { target: { value: 'superadmin@agistack.test' } });
    fireEvent.change(passwordInput, { target: { value: 'SecretPass!123' } });
    fireEvent.click(screen.getByRole('button', { name: 'Sign in to Admin Portal' }));

    await waitFor(() => {
      expect(screen.getByText('PlatformSuperadmin')).toBeInTheDocument();
      expect(screen.getByText('Platform Overview')).toBeInTheDocument();
    });
  });

  it('enforces fail-closed read-only gating for PlatformAuditor on TenantsView', async () => {
    useAdminStore.setState({
      token: 'tok-auditor',
      principal: makePrincipal('platform_auditor'),
      authChecked: true,
    });
    vi.spyOn(adminApi, 'listTenants').mockResolvedValue([
      {
        id: 'tenant-alpha',
        name: 'Alpha Corp',
        status: 'active',
        tier: 'enterprise',
        created_at_ms: 1735500000000,
        updated_at_ms: 1735500000000,
        suspended_at_ms: null,
        member_count: 3,
        active_api_key_count: 2,
        session_count: 1,
        cluster_binding: null,
      },
    ]);

    render(
      <ToastProvider>
        <TenantsView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('Read-only tenant access')).toBeInTheDocument();
    });
    expect(screen.queryByRole('button', { name: 'Create Tenant' })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Suspend' })).toBeDisabled();
  });

  it('resets selectedTenantId, selectedClusterKey, and activeNav on clearSession (M-1)', () => {
    useAdminStore.setState({
      token: 'tok-sa',
      principal: makePrincipal('platform_superadmin'),
      authChecked: true,
      activeNav: 'clusters',
      selectedTenantId: 'tenant-beta',
      selectedClusterKey: 'agistack-beta/cluster-beta',
    });

    useAdminStore.getState().clearSession();

    const next = useAdminStore.getState();
    expect(next.token).toBeNull();
    expect(next.principal).toBeNull();
    expect(next.activeNav).toBe('overview');
    expect(next.selectedTenantId).toBeNull();
    expect(next.selectedClusterKey).toBeNull();
  });
});
