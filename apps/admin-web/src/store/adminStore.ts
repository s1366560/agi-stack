import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import { create } from 'zustand';

import { adminI18n } from '@/i18n';

export type AdminNavSection =
  | 'overview'
  | 'tenants'
  | 'identity'
  | 'quotas'
  | 'clusters'
  | 'sandboxes'
  | 'posture'
  | 'audit';

export type AdminTheme = 'dark' | 'light';

const TOKEN_STORAGE_KEY = 'agistack_admin_token';
const THEME_STORAGE_KEY = 'agistack_admin_theme';

function readStorage(storage: Storage | undefined, key: string): string | null {
  try {
    return storage?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

function writeStorage(storage: Storage | undefined, key: string, value: string | null): void {
  try {
    if (value === null) {
      storage?.removeItem(key);
    } else {
      storage?.setItem(key, value);
    }
  } catch {
    // Ignore restricted storage environments.
  }
}

function initialTheme(): AdminTheme {
  const saved = readStorage(typeof localStorage !== 'undefined' ? localStorage : undefined, THEME_STORAGE_KEY);
  return saved === 'light' ? 'light' : 'dark';
}

export interface AdminStoreState {
  token: string | null;
  principal: AdminPrincipalDto | null;
  authChecked: boolean;
  activeNav: AdminNavSection;
  theme: AdminTheme;
  selectedTenantId: string | null;
  selectedClusterKey: string | null;
  setSession: (token: string, principal: AdminPrincipalDto) => void;
  setPrincipal: (principal: AdminPrincipalDto | null) => void;
  setAuthChecked: (checked: boolean) => void;
  clearSession: () => void;
  setActiveNav: (nav: AdminNavSection) => void;
  toggleTheme: () => void;
  setSelectedTenantId: (tenantId: string | null) => void;
  setSelectedClusterKey: (clusterKey: string | null) => void;
}

export const useAdminStore = create<AdminStoreState>((set) => ({
  token: readStorage(typeof sessionStorage !== 'undefined' ? sessionStorage : undefined, TOKEN_STORAGE_KEY),
  principal: null,
  authChecked: false,
  activeNav: 'overview',
  theme: initialTheme(),
  selectedTenantId: null,
  selectedClusterKey: null,

  setSession: (token, principal) => {
    writeStorage(typeof sessionStorage !== 'undefined' ? sessionStorage : undefined, TOKEN_STORAGE_KEY, token);
    set({ token, principal, authChecked: true });
  },

  setPrincipal: (principal) => set({ principal, authChecked: true }),

  setAuthChecked: (authChecked) => set({ authChecked }),

  clearSession: () => {
    writeStorage(typeof sessionStorage !== 'undefined' ? sessionStorage : undefined, TOKEN_STORAGE_KEY, null);
    adminI18n.resetExplicitSelection();
    set({
      token: null,
      principal: null,
      authChecked: true,
      activeNav: 'overview',
      selectedTenantId: null,
      selectedClusterKey: null,
    });
  },

  setActiveNav: (activeNav) => set({ activeNav }),

  toggleTheme: () =>
    set((state) => {
      const next: AdminTheme = state.theme === 'dark' ? 'light' : 'dark';
      writeStorage(typeof localStorage !== 'undefined' ? localStorage : undefined, THEME_STORAGE_KEY, next);
      if (typeof document !== 'undefined') {
        document.documentElement.setAttribute('data-theme', next);
      }
      return { theme: next };
    }),

  setSelectedTenantId: (selectedTenantId) => set({ selectedTenantId }),
  setSelectedClusterKey: (selectedClusterKey) => set({ selectedClusterKey }),
}));

export function hasAdminPermission(
  principal: AdminPrincipalDto | null,
  permission: string,
): boolean {
  if (!principal) return false;
  return principal.permissions.includes(permission);
}

export function isPlatformSuperadmin(principal: AdminPrincipalDto | null): boolean {
  return principal?.platform_role === 'platform_superadmin';
}

export function canOperateInfra(principal: AdminPrincipalDto | null): boolean {
  return (
    principal?.platform_role === 'platform_superadmin' ||
    principal?.platform_role === 'platform_operator'
  );
}
