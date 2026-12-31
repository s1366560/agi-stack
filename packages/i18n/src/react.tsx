import { createContext, useCallback, useContext, useSyncExternalStore, type ReactNode } from 'react';
import { I18nextProvider, Trans, useTranslation } from 'react-i18next';

import { localizeApiError } from './apiError';
import type { TimestampStyle } from './format';
import type { AgistackI18nRuntime } from './runtime';
import type { LocaleDescriptor, TimezonePreference, TranslationParams } from './types';

export { Trans, useTranslation };

const RuntimeContext = createContext<AgistackI18nRuntime | null>(null);

export function AgistackI18nProvider({
  runtime,
  children,
}: {
  runtime: AgistackI18nRuntime;
  children: ReactNode;
}) {
  return (
    <RuntimeContext.Provider value={runtime}>
      <I18nextProvider i18n={runtime.i18n}>{children}</I18nextProvider>
    </RuntimeContext.Provider>
  );
}

export interface UseAgistackI18nResult {
  locale: string;
  timezone: TimezonePreference;
  resolvedTimezone: string;
  locales: readonly LocaleDescriptor[];
  loadingLocale: string | null;
  setLocale: (localeId: string) => void;
  setTimezone: (timezone: TimezonePreference) => void;
  t: (key: string, params?: TranslationParams) => string;
  formatTimestamp: (ms: number | null | undefined, style?: TimestampStyle) => string;
  formatNumber: (
    value: number | bigint | null | undefined,
    options?: Intl.NumberFormatOptions,
  ) => string;
  formatCompactNumber: (value: number) => string;
  formatBytes: (bytes: number | null | undefined) => string;
  formatDuration: (ms: number) => string;
  formatRelativeTime: (timestampMs: number) => string;
  localizeError: (error: unknown, keyPrefix?: string) => string;
  runtime: AgistackI18nRuntime;
}

export function useAgistackI18n(explicitRuntime?: AgistackI18nRuntime): UseAgistackI18nResult {
  const ctxRuntime = useContext(RuntimeContext);
  const runtime = explicitRuntime ?? ctxRuntime;
  if (!runtime) {
    throw new Error('useAgistackI18n requires an AgistackI18nProvider or explicit runtime');
  }

  const snap = useSyncExternalStore(runtime.subscribe, runtime.getSnapshot, runtime.getSnapshot);

  const t = useCallback(
    (key: string, params?: TranslationParams) => {
      void snap.revision;
      return runtime.translate(key, params);
    },
    [runtime, snap.revision],
  );
  const setLocale = useCallback((id: string) => runtime.setLocale(id), [runtime]);
  const setTimezone = useCallback((tz: TimezonePreference) => runtime.setTimezone(tz), [runtime]);
  const formatTimestamp = useCallback(
    (ms: number | null | undefined, style?: TimestampStyle) => {
      void snap.revision;
      return runtime.formatTimestamp(ms, style);
    },
    [runtime, snap.revision],
  );
  const formatNumber = useCallback(
    (value: number | bigint | null | undefined, options?: Intl.NumberFormatOptions) => {
      void snap.revision;
      return runtime.formatNumber(value, options);
    },
    [runtime, snap.revision],
  );
  const formatCompactNumber = useCallback(
    (value: number) => {
      void snap.revision;
      return runtime.formatCompactNumber(value);
    },
    [runtime, snap.revision],
  );
  const formatBytes = useCallback(
    (bytes: number | null | undefined) => {
      void snap.revision;
      return runtime.formatBytes(bytes);
    },
    [runtime, snap.revision],
  );
  const formatDuration = useCallback(
    (ms: number) => {
      void snap.revision;
      return runtime.formatDuration(ms);
    },
    [runtime, snap.revision],
  );
  const formatRelativeTime = useCallback(
    (ts: number) => {
      void snap.revision;
      return runtime.formatRelativeTime(ts);
    },
    [runtime, snap.revision],
  );
  const localizeError = useCallback(
    (error: unknown, keyPrefix = 'errors.') => {
      void snap.revision;
      return localizeApiError(t, error, keyPrefix);
    },
    [snap.revision, t],
  );

  return {
    locale: snap.active,
    timezone: snap.timezone,
    resolvedTimezone: snap.resolvedTimezone,
    locales: snap.locales,
    loadingLocale: snap.loadingLocale,
    setLocale,
    setTimezone,
    t,
    formatTimestamp,
    formatNumber,
    formatCompactNumber,
    formatBytes,
    formatDuration,
    formatRelativeTime,
    localizeError,
    runtime,
  };
}
