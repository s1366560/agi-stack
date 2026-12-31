export type TextDirection = 'ltr' | 'rtl';

export interface LocaleDescriptor {
  id: string;
  label: string;
  nativeLabel?: string;
  fallback: string;
  dir?: TextDirection;
}

export type TimezonePreference = 'local' | 'UTC' | (string & {});

export interface LocaleSnapshot {
  active: string;
  timezone: TimezonePreference;
  resolvedTimezone: string;
  locales: readonly LocaleDescriptor[];
  loadingLocale: string | null;
  revision: number;
}

export type TranslationParams = Record<string, string | number>;

export type LocaleResourceLoader = (
  localeId: string,
  namespace: string,
) => Promise<Record<string, string> | null>;

export interface PreferenceHydrationInput {
  preferredLocale?: string | null;
  tenantDefaultLocale?: string | null;
  effectiveLocale?: string | null;
  preferredTimezone?: string | null;
  tenantDefaultTimezone?: string | null;
  effectiveTimezone?: string | null;
}

export interface StructuredApiError {
  code?: string;
  message?: string;
  status?: number;
  params?: TranslationParams;
}

export interface AgistackI18nOptions {
  storageKey?: string;
  timezoneStorageKey?: string;
  defaultNamespace?: string;
  namespaces?: readonly string[];
  nsSeparator?: string | false;
  fallbackLocale?: string;
  initialLocales?: readonly LocaleDescriptor[];
  initialResources?: Record<string, Record<string, Record<string, string>>>;
  loader?: LocaleResourceLoader;
  documentTitleKey?: string;
  onLocaleChange?: (localeId: string) => void;
}
