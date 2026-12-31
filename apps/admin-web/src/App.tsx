import { useEffect } from 'react';
import { AgistackI18nProvider } from '@agistack/i18n';
import { StatusBanner, ToastProvider } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { configureAdminHttp } from '@/api/http';
import { AdminShell } from '@/components/AdminShell';
import { LoginView } from '@/components/LoginView';
import { adminI18n, useAdminI18n } from '@/i18n';
import { useAdminStore } from '@/store/adminStore';
import { AuditView } from '@/views/AuditView';
import { ClusterPostureView } from '@/views/ClusterPostureView';
import { ClustersView } from '@/views/ClustersView';
import { IdentityView } from '@/views/IdentityView';
import { OverviewView } from '@/views/OverviewView';
import { QuotasView } from '@/views/QuotasView';
import { SandboxesView } from '@/views/SandboxesView';
import { TenantsView } from '@/views/TenantsView';

function AdminPortalContent() {
  const { t } = useAdminI18n();
  const { token, principal, authChecked, activeNav, theme, setPrincipal, setAuthChecked, clearSession } =
    useAdminStore(
      useShallow((s) => ({
        token: s.token,
        principal: s.principal,
        authChecked: s.authChecked,
        activeNav: s.activeNav,
        theme: s.theme,
        setPrincipal: s.setPrincipal,
        setAuthChecked: s.setAuthChecked,
        clearSession: s.clearSession,
      })),
    );

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
  }, [theme]);

  useEffect(() => {
    configureAdminHttp(
      () => useAdminStore.getState().token,
      () => useAdminStore.getState().clearSession(),
    );
  }, []);

  useEffect(() => {
    if (!principal) return;
    adminI18n.hydrateFromServerPreferences({
      preferredLocale: principal.preferred_locale ?? null,
      preferredTimezone: principal.preferred_timezone ?? null,
      tenantDefaultLocale: principal.tenant_default_locale ?? null,
      tenantDefaultTimezone: principal.tenant_default_timezone ?? null,
      effectiveLocale: principal.effective_locale ?? null,
      effectiveTimezone: principal.effective_timezone ?? null,
    });
  }, [principal]);

  useEffect(() => {
    if (!token) {
      setAuthChecked(true);
      return;
    }
    if (principal) {
      setAuthChecked(true);
      return;
    }
    let cancelled = false;
    adminApi
      .me()
      .then((me) => {
        if (!cancelled) setPrincipal(me);
      })
      .catch(() => {
        if (!cancelled) clearSession();
      });
    return () => {
      cancelled = true;
    };
  }, [token, principal, setPrincipal, setAuthChecked, clearSession]);

  if (!authChecked) {
    return (
      <main className="admin-login-page">
        <StatusBanner tone="info" title={t('auth:verifyingTitle')}>
          {t('auth:verifyingBody')}
        </StatusBanner>
      </main>
    );
  }

  if (!token || !principal) {
    return <LoginView />;
  }

  const renderView = () => {
    switch (activeNav) {
      case 'overview':
        return <OverviewView />;
      case 'tenants':
        return <TenantsView />;
      case 'identity':
        return <IdentityView />;
      case 'quotas':
        return <QuotasView />;
      case 'clusters':
        return <ClustersView />;
      case 'sandboxes':
        return <SandboxesView />;
      case 'posture':
        return <ClusterPostureView />;
      case 'audit':
        return <AuditView />;
    }
  };

  return <AdminShell>{renderView()}</AdminShell>;
}

export function App() {
  return (
    <AgistackI18nProvider runtime={adminI18n}>
      <ToastProvider>
        <AdminPortalContent />
      </ToastProvider>
    </AgistackI18nProvider>
  );
}
