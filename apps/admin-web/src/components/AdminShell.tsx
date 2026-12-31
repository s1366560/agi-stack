import type { ReactNode } from 'react';
import {
  Activity,
  Box,
  Building2,
  Clock,
  FileSearch,
  Gauge,
  Globe,
  Layers,
  LogOut,
  Moon,
  Server,
  ShieldCheck,
  Sun,
  Users,
} from 'lucide-react';
import { COMMON_TIMEZONES, detectBrowserTimezone, type TimezonePreference } from '@agistack/i18n';
import { Button, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { PlatformRoleBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { useAdminStore, type AdminNavSection } from '@/store/adminStore';
import { errorMessage } from '@/utils/format';

interface NavItem {
  id: AdminNavSection;
  labelKey: string;
  icon: ReactNode;
}

const NAV_ITEMS: readonly NavItem[] = [
  { id: 'overview', labelKey: 'common:nav.overview', icon: <Activity size={16} aria-hidden="true" /> },
  { id: 'tenants', labelKey: 'common:nav.tenants', icon: <Building2 size={16} aria-hidden="true" /> },
  { id: 'identity', labelKey: 'common:nav.identity', icon: <Users size={16} aria-hidden="true" /> },
  { id: 'quotas', labelKey: 'common:nav.quotas', icon: <Gauge size={16} aria-hidden="true" /> },
  { id: 'clusters', labelKey: 'common:nav.clusters', icon: <Server size={16} aria-hidden="true" /> },
  { id: 'sandboxes', labelKey: 'common:nav.sandboxes', icon: <Box size={16} aria-hidden="true" /> },
  { id: 'posture', labelKey: 'common:nav.posture', icon: <Layers size={16} aria-hidden="true" /> },
  { id: 'audit', labelKey: 'common:nav.audit', icon: <FileSearch size={16} aria-hidden="true" /> },
];

export function AdminShell({ children }: { children: ReactNode }) {
  const { locale, timezone, locales, setLocale, setTimezone, t } = useAdminI18n();
  const { pushToast } = useToast();
  const { principal, activeNav, theme, setActiveNav, toggleTheme, clearSession, setPrincipal } =
    useAdminStore(
      useShallow((s) => ({
        principal: s.principal,
        activeNav: s.activeNav,
        theme: s.theme,
        setActiveNav: s.setActiveNav,
        toggleTheme: s.toggleTheme,
        clearSession: s.clearSession,
        setPrincipal: s.setPrincipal,
      })),
    );

  const browserTz = detectBrowserTimezone();
  const timezoneOptions =
    timezone !== 'local' && !COMMON_TIMEZONES.includes(timezone as (typeof COMMON_TIMEZONES)[number])
      ? [timezone, ...COMMON_TIMEZONES]
      : COMMON_TIMEZONES;

  const handleLocaleChange = async (nextLocale: string) => {
    setLocale(nextLocale);
    if (!principal) return;
    try {
      const updated = await adminApi.updatePreferences({ preferred_locale: nextLocale });
      setPrincipal({
        ...principal,
        preferred_locale: updated.preferred_locale ?? undefined,
        effective_locale: updated.effective_locale,
      });
    } catch (err) {
      pushToast({
        tone: 'warning',
        title: t('common:shell.preferencesSaveFailed'),
        message: errorMessage(err),
      });
    }
  };

  const handleTimezoneChange = async (nextTz: TimezonePreference) => {
    setTimezone(nextTz);
    if (!principal) return;
    try {
      const updated = await adminApi.updatePreferences({
        preferred_timezone: nextTz === 'local' ? null : nextTz,
      });
      setPrincipal({
        ...principal,
        preferred_timezone: updated.preferred_timezone ?? undefined,
        effective_timezone: updated.effective_timezone,
      });
    } catch (err) {
      pushToast({
        tone: 'warning',
        title: t('common:shell.preferencesSaveFailed'),
        message: errorMessage(err),
      });
    }
  };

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
      <aside className="admin-sidebar" aria-label={t('common:sidebarAria')}>
        <div>
          <div className="admin-brand">
            <div className="admin-brand-title">
              <ShieldCheck size={18} aria-hidden="true" />
              <span>{t('common:brandTitle')}</span>
            </div>
            <span className="admin-brand-sub">{t('common:brandSubtitle')}</span>
          </div>

          <nav className="admin-nav" aria-label={t('common:navAria')}>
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
                  <span>{t(item.labelKey)}</span>
                </button>
              );
            })}
          </nav>
        </div>

        <div className="admin-sidebar-footer">
          {principal ? (
            <div className="admin-principal-box">
              <span className="admin-principal-email">{principal.email}</span>
              <span className="admin-muted">
                {t('common:shell.tenantPrefix', { tenantId: principal.tenant_id })}
              </span>
              <div>
                <PlatformRoleBadge role={principal.platform_role} />
              </div>
            </div>
          ) : null}

          <div className="admin-pref-controls">
            <div className="admin-pref-row">
              <Globe size={14} aria-hidden="true" />
              <select
                className="admin-pref-select"
                aria-label={t('common:shell.languageLabel')}
                data-testid="admin-locale-select"
                value={locale}
                onChange={(e) => void handleLocaleChange(e.target.value)}
              >
                {locales.map((item) => (
                  <option key={item.id} value={item.id}>
                    {item.label}
                  </option>
                ))}
              </select>
            </div>
            <div className="admin-pref-row">
              <Clock size={14} aria-hidden="true" />
              <select
                className="admin-pref-select"
                aria-label={t('common:shell.timezoneLabel')}
                data-testid="admin-timezone-select"
                value={timezone}
                onChange={(e) => void handleTimezoneChange(e.target.value)}
              >
                <option value="local">
                  {t('common:shell.timezoneLocal', { tz: browserTz })}
                </option>
                {timezoneOptions.map((tz) => (
                  <option key={tz} value={tz}>
                    {tz}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className="admin-sidebar-actions">
            <Button
              type="button"
              variant="ghost"
              size="sm"
              onClick={toggleTheme}
              aria-label={
                theme === 'dark' ? t('common:shell.switchToLight') : t('common:shell.switchToDark')
              }
            >
              {theme === 'dark' ? (
                <Sun size={15} aria-hidden="true" />
              ) : (
                <Moon size={15} aria-hidden="true" />
              )}
              <span>
                {theme === 'dark' ? t('common:shell.themeLight') : t('common:shell.themeDark')}
              </span>
            </Button>
            <Button type="button" variant="default" size="sm" onClick={handleLogout}>
              <LogOut size={15} aria-hidden="true" />
              <span>{t('common:shell.signOut')}</span>
            </Button>
          </div>
        </div>
      </aside>

      <main className="admin-main">{children}</main>
    </div>
  );
}
