import { useEffect } from 'react';
import { StatusBanner, ToastProvider } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { configureAdminHttp } from '@/api/http';
import { AdminShell } from '@/components/AdminShell';
import { LoginView } from '@/components/LoginView';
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
        <StatusBanner tone="info" title="Verifying session">
          Validating active administrator session against control plane...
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
    <ToastProvider>
      <AdminPortalContent />
    </ToastProvider>
  );
}
