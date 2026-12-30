import type { ReactNode } from 'react';
import {
  Activity,
  Box,
  Building2,
  FileSearch,
  Gauge,
  Layers,
  LogOut,
  Moon,
  Server,
  ShieldCheck,
  Sun,
  Users,
} from 'lucide-react';
import { Button } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { PlatformRoleBadge } from '@/components/StatusIndicators';
import { useAdminStore, type AdminNavSection } from '@/store/adminStore';

interface NavItem {
  id: AdminNavSection;
  label: string;
  icon: ReactNode;
}

const NAV_ITEMS: readonly NavItem[] = [
  { id: 'overview', label: 'Overview', icon: <Activity size={16} aria-hidden="true" /> },
  { id: 'tenants', label: 'Tenants', icon: <Building2 size={16} aria-hidden="true" /> },
  { id: 'identity', label: 'Users & Access', icon: <Users size={16} aria-hidden="true" /> },
  { id: 'quotas', label: 'Quotas & Usage', icon: <Gauge size={16} aria-hidden="true" /> },
  { id: 'clusters', label: 'Clusters & DR', icon: <Server size={16} aria-hidden="true" /> },
  { id: 'sandboxes', label: 'Sandboxes', icon: <Box size={16} aria-hidden="true" /> },
  { id: 'posture', label: 'Plugins & Workspaces', icon: <Layers size={16} aria-hidden="true" /> },
  { id: 'audit', label: 'Audit Trail', icon: <FileSearch size={16} aria-hidden="true" /> },
];

export function AdminShell({ children }: { children: ReactNode }) {
  const { principal, activeNav, theme, setActiveNav, toggleTheme, clearSession } = useAdminStore(
    useShallow((s) => ({
      principal: s.principal,
      activeNav: s.activeNav,
      theme: s.theme,
      setActiveNav: s.setActiveNav,
      toggleTheme: s.toggleTheme,
      clearSession: s.clearSession,
    })),
  );

  const handleLogout = async () => {
    try {
      await adminApi.logout();
    } catch {
      // Clear local session regardless of server revocation errors.
    }
    clearSession();
  };

  return (
    <div className="admin-shell">
      <aside className="admin-sidebar" aria-label="Platform administration navigation">
        <div>
          <div className="admin-brand">
            <div className="admin-brand-title">
              <ShieldCheck size={18} aria-hidden="true" />
              <span>AGI Stack Admin</span>
            </div>
            <span className="admin-brand-sub">Isolated Control Plane</span>
          </div>

          <nav className="admin-nav" aria-label="Admin views">
            {NAV_ITEMS.map((item) => {
              const active = item.id === activeNav;
              return (
                <button
                  key={item.id}
                  type="button"
                  className={['admin-nav-btn', active ? 'active' : ''].filter(Boolean).join(' ')}
                  aria-current={active ? 'page' : undefined}
                  onClick={() => setActiveNav(item.id)}
                >
                  {item.icon}
                  <span>{item.label}</span>
                </button>
              );
            })}
          </nav>
        </div>

        <div className="admin-sidebar-footer">
          {principal ? (
            <div className="admin-principal-box">
              <span className="admin-principal-email">{principal.email}</span>
              <span className="admin-muted">Tenant: {principal.tenant_id}</span>
              <div>
                <PlatformRoleBadge role={principal.platform_role} />
              </div>
            </div>
          ) : null}

          <div className="admin-sidebar-actions">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={toggleTheme}
              aria-label={theme === 'dark' ? 'Switch to light theme' : 'Switch to dark theme'}
            >
              {theme === 'dark' ? (
                <Sun size={15} aria-hidden="true" />
              ) : (
                <Moon size={15} aria-hidden="true" />
              )}
              <span>{theme === 'dark' ? 'Light' : 'Dark'}</span>
            </Button>
            <Button type="button" variant="default" size="sm" onClick={handleLogout}>
              <LogOut size={15} aria-hidden="true" />
              <span>Sign out</span>
            </Button>
          </div>
        </div>
      </aside>

      <main className="admin-main">{children}</main>
    </div>
  );
}
