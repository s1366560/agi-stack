import { useCallback, useSyncExternalStore } from 'react';
import {
  BUILTIN_LOCALES,
  createAgistackI18n,
  createStaticJsonLoader,
  matchSupportedLocale,
  type AgistackI18nRuntime,
  type LocaleDescriptor,
  type LocaleResourceLoader,
  type LocaleSnapshot,
  type PreferenceHydrationInput,
  type TimestampStyle,
  type TimezonePreference,
  type TranslationParams,
} from '@agistack/i18n';

import type { PrincipalDto } from '@/generated/PrincipalDto';
import { EN_DICTIONARY, type I18nKey } from '@/i18n/dictionaries/en';
import { ZH_CN_DICTIONARY } from '@/i18n/dictionaries/zh-CN';

export type {
  I18nKey,
  LocaleDescriptor,
  LocaleResourceLoader,
  LocaleSnapshot,
  TimestampStyle,
  TimezonePreference,
  TranslationParams,
};

const STORAGE_KEY = 'agistack.locale';
const TIMEZONE_STORAGE_KEY = 'agistack.timezone';

function syncDesktopLocale(localeId: string): void {
  if (typeof window !== 'undefined' && window.agistackDesktop?.setLocale) {
    void window.agistackDesktop.setLocale(localeId).catch(() => {});
  }
}

/**
 * Typed i18n runtime facade for `apps/web`, backed by the shared `@agistack/i18n`
 * (`i18next` + `react-i18next`) engine.
 *
 * Preserves synchronous built-in switching (`en`, `zh-CN`), lazy static JSON language packs,
 * timezone preferences, `Accept-Language` generation, and server preference hydration.
 */
export class LocaleRuntime {
  private readonly inner: AgistackI18nRuntime;

  constructor() {
    this.inner = createAgistackI18n({
      storageKey: STORAGE_KEY,
      timezoneStorageKey: TIMEZONE_STORAGE_KEY,
      defaultNamespace: 'translation',
      namespaces: ['translation'],
      nsSeparator: false,
      fallbackLocale: 'en',
      initialLocales: BUILTIN_LOCALES,
      initialResources: {
        en: { translation: EN_DICTIONARY as Record<string, string> },
        'zh-CN': { translation: ZH_CN_DICTIONARY as Record<string, string> },
      },
      loader: createStaticJsonLoader('/locales'),
      documentTitleKey: 'shell.windowTitle',
      onLocaleChange: syncDesktopLocale,
    });
    syncDesktopLocale(this.inner.getSnapshot().active);
  }

  get i18n() {
    return this.inner.i18n;
  }

  getSnapshot = (): LocaleSnapshot => this.inner.getSnapshot();

  subscribe = (listener: () => void): (() => void) => this.inner.subscribe(listener);

  getAcceptLanguageHeader(): string {
    return this.inner.getAcceptLanguageHeader();
  }

  setLocale(localeId: string, options?: { persist?: boolean; explicit?: boolean }): void {
    this.inner.setLocale(localeId, options);
  }

  setTimezone(
    timezone: TimezonePreference,
    options?: { persist?: boolean; explicit?: boolean },
  ): void {
    this.inner.setTimezone(timezone, options);
  }

  resetExplicitSelection(): void {
    this.inner.resetExplicitSelection();
  }

  hydrateServerPreferences(
    principal: Pick<
      PrincipalDto,
      | 'preferred_locale'
      | 'preferred_timezone'
      | 'tenant_default_locale'
      | 'tenant_default_timezone'
      | 'effective_locale'
      | 'effective_timezone'
    >,
  ): void {
    const input: PreferenceHydrationInput = {
      preferredLocale: principal.preferred_locale ?? null,
      preferredTimezone: principal.preferred_timezone ?? null,
      tenantDefaultLocale: principal.tenant_default_locale ?? null,
      tenantDefaultTimezone: principal.tenant_default_timezone ?? null,
      effectiveLocale: principal.effective_locale ?? null,
      effectiveTimezone: principal.effective_timezone ?? null,
    };
    this.inner.hydrateFromServerPreferences(input);
  }

  addLanguage(desc: LocaleDescriptor, loader?: LocaleResourceLoader): () => void {
    return this.inner.addLanguage(desc, loader);
  }

  registerMessages(localeId: string, entries: Record<string, string>): () => void {
    return this.inner.registerMessages(localeId, entries);
  }

  translate(key: I18nKey | (string & {}), params?: TranslationParams): string {
    return this.inner.translate(key, params);
  }

  translateForLocale(
    localeId: string,
    key: I18nKey | (string & {}),
    params?: TranslationParams,
  ): string {
    const resolved =
      matchSupportedLocale(
        localeId,
        this.inner.getSnapshot().locales.map((item) => item.id),
      ) ?? 'en';
    const value = this.inner.i18n.t(key, {
      lng: resolved,
      defaultValue: key,
      ...(params ?? {}),
    });
    return typeof value === 'string' ? value : key;
  }

  formatTimestamp(ms: number | null | undefined, style: TimestampStyle = 'datetime'): string {
    return this.inner.formatTimestamp(ms, style);
  }

  formatNumber(value: number | bigint | null | undefined): string {
    return this.inner.formatNumber(value);
  }

  formatBytes(bytes: number | null | undefined): string {
    return this.inner.formatBytes(bytes);
  }

  formatDuration(ms: number): string {
    return this.inner.formatDuration(ms);
  }

  formatRelativeTime(timestampMs: number): string {
    return this.inner.formatRelativeTime(timestampMs);
  }

  formatCompactNumber(value: number): string {
    return this.inner.formatCompactNumber(value);
  }
}

export const localeRuntime = new LocaleRuntime();

export function useI18n(): {
  locale: string;
  timezone: TimezonePreference;
  resolvedTimezone: string;
  locales: readonly LocaleDescriptor[];
  setLocale: (id: string) => void;
  setTimezone: (tz: TimezonePreference) => void;
  t: (key: I18nKey | (string & {}), params?: TranslationParams) => string;
  formatTimestamp: (ms: number | null | undefined, style?: TimestampStyle) => string;
  formatDuration: (ms: number) => string;
  formatRelativeTime: (timestampMs: number) => string;
  formatCompactNumber: (value: number) => string;
} {
  const snap = useSyncExternalStore(
    localeRuntime.subscribe,
    localeRuntime.getSnapshot,
    localeRuntime.getSnapshot,
  );
  // Depend on snap.revision so React.memo children consuming `t` always update on locale switches.
  const t = useCallback(
    (key: I18nKey | (string & {}), params?: TranslationParams) => {
      void snap.revision;
      return localeRuntime.translate(key, params);
    },
    [snap.revision],
  );
  const setLocale = useCallback((id: string) => localeRuntime.setLocale(id), []);
  const setTimezone = useCallback((tz: TimezonePreference) => localeRuntime.setTimezone(tz), []);
  const formatTimestamp = useCallback(
    (ms: number | null | undefined, style?: TimestampStyle) => {
      void snap.revision;
      return localeRuntime.formatTimestamp(ms, style);
    },
    [snap.revision],
  );
  const formatDuration = useCallback(
    (ms: number) => {
      void snap.revision;
      return localeRuntime.formatDuration(ms);
    },
    [snap.revision],
  );
  const formatRelativeTime = useCallback(
    (ts: number) => {
      void snap.revision;
      return localeRuntime.formatRelativeTime(ts);
    },
    [snap.revision],
  );
  const formatCompactNumber = useCallback(
    (v: number) => {
      void snap.revision;
      return localeRuntime.formatCompactNumber(v);
    },
    [snap.revision],
  );
  return {
    locale: snap.active,
    timezone: snap.timezone,
    resolvedTimezone: snap.resolvedTimezone,
    locales: snap.locales,
    setLocale,
    setTimezone,
    t,
    formatTimestamp,
    formatDuration,
    formatRelativeTime,
    formatCompactNumber,
  };
}
