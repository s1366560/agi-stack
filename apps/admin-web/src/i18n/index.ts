import {
  BUILTIN_LOCALES,
  createAgistackI18n,
  createStaticJsonLoader,
  localizeApiError,
  useAgistackI18n,
  type UseAgistackI18nResult,
} from '@agistack/i18n';

import enAudit from './locales/en/audit.json';
import enAuth from './locales/en/auth.json';
import enClusters from './locales/en/clusters.json';
import enCommon from './locales/en/common.json';
import enErrors from './locales/en/errors.json';
import enIdentity from './locales/en/identity.json';
import enOverview from './locales/en/overview.json';
import enPosture from './locales/en/posture.json';
import enQuotas from './locales/en/quotas.json';
import enSandboxes from './locales/en/sandboxes.json';
import enTenants from './locales/en/tenants.json';
import zhAudit from './locales/zh-CN/audit.json';
import zhAuth from './locales/zh-CN/auth.json';
import zhClusters from './locales/zh-CN/clusters.json';
import zhCommon from './locales/zh-CN/common.json';
import zhErrors from './locales/zh-CN/errors.json';
import zhIdentity from './locales/zh-CN/identity.json';
import zhOverview from './locales/zh-CN/overview.json';
import zhPosture from './locales/zh-CN/posture.json';
import zhQuotas from './locales/zh-CN/quotas.json';
import zhSandboxes from './locales/zh-CN/sandboxes.json';
import zhTenants from './locales/zh-CN/tenants.json';

export const ADMIN_NAMESPACES = [
  'common',
  'auth',
  'overview',
  'tenants',
  'identity',
  'quotas',
  'clusters',
  'sandboxes',
  'posture',
  'audit',
  'errors',
] as const;

export const adminI18n = createAgistackI18n({
  storageKey: 'agistack.admin.locale',
  timezoneStorageKey: 'agistack.admin.timezone',
  defaultNamespace: 'common',
  namespaces: ADMIN_NAMESPACES,
  fallbackLocale: 'en',
  initialLocales: BUILTIN_LOCALES,
  initialResources: {
    en: {
      common: enCommon,
      auth: enAuth,
      overview: enOverview,
      tenants: enTenants,
      identity: enIdentity,
      quotas: enQuotas,
      clusters: enClusters,
      sandboxes: enSandboxes,
      posture: enPosture,
      audit: enAudit,
      errors: enErrors,
    },
    'zh-CN': {
      common: zhCommon,
      auth: zhAuth,
      overview: zhOverview,
      tenants: zhTenants,
      identity: zhIdentity,
      quotas: zhQuotas,
      clusters: zhClusters,
      sandboxes: zhSandboxes,
      posture: zhPosture,
      audit: zhAudit,
      errors: zhErrors,
    },
  },
  loader: createStaticJsonLoader('/locales'),
  documentTitleKey: 'common:documentTitle',
});

export function useAdminI18n(): UseAgistackI18nResult {
  return useAgistackI18n(adminI18n);
}

export function localizeAdminError(error: unknown): string {
  return localizeApiError((k, p) => adminI18n.translate(k, p), error, 'errors:');
}
