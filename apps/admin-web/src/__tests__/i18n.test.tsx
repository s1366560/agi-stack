import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { adminApi } from '@/api/adminApi';
import { AdminApiError, adminRequest } from '@/api/http';
import { App } from '@/App';
import { adminI18n } from '@/i18n';
import { useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp } from '@/utils/format';

const PRINCIPAL_EN: AdminPrincipalDto = {
  user_id: 'u-sa',
  email: 'superadmin@agistack.test',
  display_name: 'Superadmin',
  tenant_id: 'tenant-alpha',
  tenant_role: 'superadmin',
  platform_role: 'platform_superadmin',
  session_id: 'sess-sa',
  permissions: ['admin.tenants.write', 'admin.overview.read'],
  is_platform_scope: true,
  effective_locale: 'en',
  effective_timezone: 'UTC',
};

describe('Admin Portal i18n, preferences, and Accept-Language propagation', () => {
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

  it('switches LoginView between English and Simplified Chinese dynamically and updates document.lang', () => {
    render(<App />);
    expect(screen.getByRole('button', { name: 'Sign in to Admin Portal' })).toBeInTheDocument();
    expect(document.documentElement.lang).toBe('en');

    const select = screen.getByTestId('admin-login-locale-select') as HTMLSelectElement;
    fireEvent.change(select, { target: { value: 'zh-CN' } });

    expect(screen.getByRole('button', { name: '登录管理控制台' })).toBeInTheDocument();
    expect(screen.getByLabelText('管理员邮箱')).toBeInTheDocument();
    expect(document.documentElement.lang).toBe('zh-CN');
  });

  it('hydrates server preferences on login and persists language/timezone switches via PATCH /auth/preferences', async () => {
    vi.spyOn(adminApi, 'getOverview').mockResolvedValue({
      scope: 'platform',
      freshness: 'fresh',
      observed_at_ms: 1735540000000,
      total_tenants: 1,
      active_tenants: 1,
      suspended_tenants: 0,
      total_users: 2,
      active_reservations: 0,
      active_sandboxes: 0,
      operator_status: null,
      clusters: [],
      providers: [],
      recent_audit: [
        {
          event_id: 'aud_1',
          occurred_at_ms: 1735540000000,
          trace_id: 'tr_1',
          actor_user_id: 'u-sa',
          actor_role: 'platform_superadmin',
          actor_tenant_id: 'tenant-alpha',
          target_tenant_id: 'acme',
          action: 'tenant.suspend',
          resource_type: 'tenant',
          resource_id: 'acme',
          access_kind: 'write',
          outcome: 'allowed',
          reason: null,
          summary: {},
          localized_summary: '停用租户：tenant“acme”（允许）',
        },
      ],
    });
    const prefSpy = vi.spyOn(adminApi, 'updatePreferences').mockResolvedValue({
      preferred_locale: 'zh-CN',
      preferred_timezone: 'Asia/Shanghai',
      tenant_default_locale: null,
      tenant_default_timezone: null,
      effective_locale: 'zh-CN',
      effective_timezone: 'Asia/Shanghai',
    });

    useAdminStore.setState({
      token: 'tok-sa',
      principal: PRINCIPAL_EN,
      authChecked: true,
    });

    render(<App />);
    await waitFor(() => {
      expect(screen.getByText('Platform Overview')).toBeInTheDocument();
      expect(screen.getByText('tenant.suspend')).toBeInTheDocument();
      expect(screen.getByText('停用租户：tenant“acme”（允许）')).toBeInTheDocument();
    });

    fireEvent.change(screen.getByTestId('admin-locale-select'), { target: { value: 'zh-CN' } });
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: '平台总览' })).toBeInTheDocument();
      expect(prefSpy).toHaveBeenCalledWith({ preferred_locale: 'zh-CN' });
    });

    fireEvent.change(screen.getByTestId('admin-timezone-select'), {
      target: { value: 'Asia/Shanghai' },
    });
    await waitFor(() => {
      expect(prefSpy).toHaveBeenCalledWith({ preferred_timezone: 'Asia/Shanghai' });
    });
  });

  it('sends Accept-Language header on adminRequest and localizes structured AdminApiError codes & timestamps', async () => {
    adminI18n.setLocale('zh-CN', { persist: false });
    adminI18n.setTimezone('Asia/Shanghai', { persist: false });

    const fetchSpy = vi.spyOn(globalThis, 'fetch').mockResolvedValue(
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      }),
    );

    await adminRequest('/overview');
    const [, init] = fetchSpy.mock.calls[0];
    const headers = (init?.headers ?? {}) as Record<string, string>;
    expect(headers['Accept-Language']).toContain('zh-CN');

    const rateErr = new AdminApiError(429, 'rate_limited', 'Too many attempts', {
      retry_after_secs: 45,
    });
    expect(errorMessage(rateErr)).toContain('45');
    expect(errorMessage(rateErr)).toContain('重试');

    const shanghai = formatTimestamp(Date.UTC(2026, 0, 1, 0, 0, 0));
    expect(shanghai).toContain('08:00:00');
  });
});
