import i18next, { type BackendModule, type i18n as I18nInstance } from 'i18next';

import {
  formatBytes,
  formatCompactNumber,
  formatDuration,
  formatNumber,
  formatRelativeTime,
  formatTimestamp,
  type TimestampStyle,
} from './format';
import {
  BUILTIN_LOCALES,
  buildAcceptLanguageHeader,
  detectBrowserLocale,
  isValidIanaTimezone,
  matchSupportedLocale,
  resolveEffectiveTimezone,
} from './localeMatch';
import type {
  AgistackI18nOptions,
  LocaleDescriptor,
  LocaleResourceLoader,
  LocaleSnapshot,
  PreferenceHydrationInput,
  TimezonePreference,
  TranslationParams,
} from './types';

const DEFAULT_STORAGE_KEY = 'agistack.locale';
const DEFAULT_TIMEZONE_STORAGE_KEY = 'agistack.timezone';
const DEFAULT_FALLBACK_LOCALE = 'en';
const DEFAULT_NAMESPACE = 'translation';

function readStorage(key: string): string | null {
  try {
    return typeof localStorage !== 'undefined' ? localStorage.getItem(key) : null;
  } catch {
    return null;
  }
}

function writeStorage(key: string, value: string | null): void {
  try {
    if (typeof localStorage === 'undefined') return;
    if (value === null) {
      localStorage.removeItem(key);
    } else {
      localStorage.setItem(key, value);
    }
  } catch {
    // Ignore storage errors in restricted/private environments.
  }
}

/**
 * Default lazy static JSON loader fetching `/locales/{lng}/{ns}.json` from the same origin.
 * Compatible with strict `default-src 'self'` CSP and keeps future language packs at 0 JS bytes.
 */
export function createStaticJsonLoader(baseUrl = '/locales'): LocaleResourceLoader {
  const cleanBase = baseUrl.replace(/\/+$/, '');
  return async (localeId: string, namespace: string) => {
    if (typeof fetch !== 'function') return null;
    const url = `${cleanBase}/${encodeURIComponent(localeId)}/${encodeURIComponent(namespace)}.json`;
    try {
      const resp = await fetch(url, { headers: { Accept: 'application/json' } });
      if (!resp.ok) return null;
      const data = (await resp.json()) as unknown;
      if (!data || typeof data !== 'object' || Array.isArray(data)) return null;
      return data as Record<string, string>;
    } catch {
      return null;
    }
  };
}

/**
 * Shared i18next-backed localization runtime for AGI Stack web SPAs (`apps/web` & `apps/admin-web`).
 *
 * Key properties:
 * - Single-brace `{param}` interpolation & `keySeparator: false` for 100% compatibility with
 *   existing flat dot-keys and all 24 plugin bundles.
 * - Synchronous switching for preloaded locales (`en`, `zh-CN`), preventing FOUC and preserving
 *   synchronous React/Vitest assertions.
 * - Deduplicated lazy static JSON loading via `i18next` `BackendModule` for additional language
 *   packs (`ja`, `ko`, `zh-TW`, etc.) with 0 JS bundle growth.
 */
export class AgistackI18nRuntime {
  readonly i18n: I18nInstance;
  private readonly storageKey: string;
  private readonly timezoneStorageKey: string;
  private readonly defaultNamespace: string;
  private readonly namespaces: readonly string[];
  private readonly fallbackLocale: string;
  private readonly documentTitleKey?: string;
  private readonly onLocaleChange?: (localeId: string) => void;

  private readonly descriptors = new Map<string, LocaleDescriptor>();
  private readonly loaders = new Map<string, LocaleResourceLoader>();
  private readonly defaultLoader?: LocaleResourceLoader;
  private readonly inFlightLoads = new Map<string, Promise<void>>();
  private readonly listeners = new Set<() => void>();
  private userSelectedLocaleExplicitly = false;
  private userSelectedTimezoneExplicitly = false;
  private snapshot: LocaleSnapshot;

  constructor(options: AgistackI18nOptions = {}) {
    this.storageKey = options.storageKey ?? DEFAULT_STORAGE_KEY;
    this.timezoneStorageKey = options.timezoneStorageKey ?? DEFAULT_TIMEZONE_STORAGE_KEY;
    this.defaultNamespace = options.defaultNamespace ?? DEFAULT_NAMESPACE;
    this.namespaces = options.namespaces?.length ? options.namespaces : [this.defaultNamespace];
    this.fallbackLocale = options.fallbackLocale ?? DEFAULT_FALLBACK_LOCALE;
    this.documentTitleKey = options.documentTitleKey;
    this.onLocaleChange = options.onLocaleChange;
    this.defaultLoader = options.loader;

    const locales = options.initialLocales?.length ? options.initialLocales : BUILTIN_LOCALES;
    for (const desc of locales) {
      this.descriptors.set(desc.id, { ...desc });
    }

    const storedLocale = readStorage(this.storageKey);
    const initialLocale =
      (storedLocale && matchSupportedLocale(storedLocale, this.descriptors.keys())) ||
      detectBrowserLocale(this.descriptors.keys(), this.fallbackLocale);

    const storedTz = readStorage(this.timezoneStorageKey);
    const initialTimezone: TimezonePreference =
      storedTz && isValidIanaTimezone(storedTz) ? storedTz : 'local';

    this.i18n = i18next.createInstance();

    const backendModule: BackendModule = {
      type: 'backend',
      init: () => {},
      read: (language, namespace, callback) => {
        const loader = this.loaders.get(language) ?? this.defaultLoader;
        if (!loader) {
          callback(null, {});
          return;
        }
        loader(language, namespace)
          .then((data) => callback(null, data ?? {}))
          .catch((err: unknown) => callback(err instanceof Error ? err : new Error(String(err)), null));
      },
    };

    this.i18n.use(backendModule);
    void this.i18n.init({
      lng: initialLocale,
      // Locale descriptors define fallbacks. Don't infer extra packs such as zh for zh-CN.
      load: 'currentOnly',
      fallbackLng: (code) => this.buildFallbackChain(code),
      ns: [...this.namespaces],
      defaultNS: this.defaultNamespace,
      resources: options.initialResources,
      partialBundledLanguages: true,
      initAsync: false,
      keySeparator: false,
      nsSeparator: options.nsSeparator ?? (this.namespaces.length > 1 ? ':' : false),
      returnNull: false,
      returnEmptyString: false,
      interpolation: {
        prefix: '{',
        suffix: '}',
        escapeValue: false,
      },
    });

    this.snapshot = {
      active: initialLocale,
      timezone: initialTimezone,
      resolvedTimezone: resolveEffectiveTimezone(initialTimezone),
      locales: Array.from(this.descriptors.values()),
      loadingLocale: null,
      revision: 0,
    };
    this.syncDocumentMetadata();
  }

  private buildFallbackChain(code: string): string[] {
    const chain: string[] = [];
    const visited = new Set<string>();
    let cursor: string | undefined = code;
    while (cursor && !visited.has(cursor)) {
      visited.add(cursor);
      const next: string | undefined = this.descriptors.get(cursor)?.fallback;
      if (next && next !== cursor && !visited.has(next)) {
        chain.push(next);
        cursor = next;
      } else {
        break;
      }
    }
    if (!chain.includes(this.fallbackLocale)) {
      chain.push(this.fallbackLocale);
    }
    return chain;
  }

  getSnapshot = (): LocaleSnapshot => this.snapshot;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getAcceptLanguageHeader(): string {
    return buildAcceptLanguageHeader(this.snapshot.active);
  }

  private hasLoadedNamespaces(localeId: string): boolean {
    return this.namespaces.every((ns) => this.i18n.hasResourceBundle(localeId, ns));
  }

  /**
   * Switch active locale. Performs a synchronous switch when resources are already present
   * (e.g. built-in `en` / `zh-CN`), or lazily loads static JSON resources when needed.
   */
  setLocale(localeId: string, options?: { persist?: boolean; explicit?: boolean }): void {
    const matched = this.descriptors.has(localeId)
      ? localeId
      : matchSupportedLocale(localeId, this.descriptors.keys());
    if (!matched) return;

    const persist = options?.persist ?? true;
    const explicit = options?.explicit ?? true;
    if (explicit) {
      this.userSelectedLocaleExplicitly = true;
    }
    if (persist) {
      writeStorage(this.storageKey, matched);
    }

    if (this.hasLoadedNamespaces(matched) || (!this.loaders.has(matched) && !this.defaultLoader)) {
      void this.i18n.changeLanguage(matched);
      this.commit(matched, this.snapshot.timezone, null);
      return;
    }

    void this.loadAndActivateLocale(matched);
  }

  async loadLocale(localeId: string): Promise<void> {
    if (this.hasLoadedNamespaces(localeId)) return;
    const existing = this.inFlightLoads.get(localeId);
    if (existing) {
      await existing;
      return;
    }
    const loader = this.loaders.get(localeId) ?? this.defaultLoader;
    if (!loader) return;

    const task = (async () => {
      await Promise.all(
        this.namespaces.map(async (ns) => {
          if (this.i18n.hasResourceBundle(localeId, ns)) return;
          const entries = await loader(localeId, ns);
          if (entries) {
            this.i18n.addResourceBundle(localeId, ns, entries, true, true);
          }
        }),
      );
    })().finally(() => {
      this.inFlightLoads.delete(localeId);
    });
    this.inFlightLoads.set(localeId, task);
    await task;
  }

  private async loadAndActivateLocale(localeId: string): Promise<void> {
    this.commit(this.snapshot.active, this.snapshot.timezone, localeId);
    try {
      await this.loadLocale(localeId);
    } finally {
      if (this.descriptors.has(localeId)) {
        await this.i18n.changeLanguage(localeId);
        this.commit(localeId, this.snapshot.timezone, null);
      } else {
        this.commit(this.snapshot.active, this.snapshot.timezone, null);
      }
    }
  }

  setTimezone(
    timezone: TimezonePreference,
    options?: { persist?: boolean; explicit?: boolean },
  ): void {
    const normalized: TimezonePreference = isValidIanaTimezone(timezone) ? timezone.trim() : 'local';
    const explicit = options?.explicit ?? true;
    if (explicit) {
      this.userSelectedTimezoneExplicitly = true;
    }
    if (options?.persist ?? explicit) {
      writeStorage(this.timezoneStorageKey, normalized);
    }
    this.commit(this.snapshot.active, normalized, this.snapshot.loadingLocale);
  }

  /**
   * Clear in-memory explicit-selection latches (for example on sign-out or between tests)
   * so subsequent server preference hydration applies for the next authenticated principal.
   */
  resetExplicitSelection(): void {
    this.userSelectedLocaleExplicitly = false;
    this.userSelectedTimezoneExplicitly = false;
    writeStorage(this.timezoneStorageKey, null);
  }

  /**
   * Hydrate effective locale and timezone from authenticated server principal data
   * (`user preference -> tenant default -> Accept-Language -> en`, and
   * `user timezone -> tenant default timezone -> browser local`).
   */
  hydrateFromServerPreferences(input: PreferenceHydrationInput): void {
    const serverLocaleCandidate =
      input.preferredLocale ?? input.tenantDefaultLocale ?? input.effectiveLocale ?? null;
    if (serverLocaleCandidate && !this.userSelectedLocaleExplicitly) {
      const matched = matchSupportedLocale(serverLocaleCandidate, this.descriptors.keys());
      if (matched && matched !== this.snapshot.active) {
        this.setLocale(matched, { persist: true, explicit: false });
      }
    }
    if (!this.userSelectedTimezoneExplicitly) {
      const serverTz = input.preferredTimezone ?? input.tenantDefaultTimezone ?? null;
      if (serverTz && isValidIanaTimezone(serverTz)) {
        if (this.snapshot.timezone !== serverTz) {
          this.setTimezone(serverTz, { persist: false, explicit: false });
        }
      } else {
        // Inherit browser local (or explicit non-stale default) when neither user nor tenant sets one.
        writeStorage(this.timezoneStorageKey, null);
        if (this.snapshot.timezone !== 'local') {
          this.setTimezone('local', { persist: false, explicit: false });
        }
      }
    }
  }

  addLanguage(desc: LocaleDescriptor, loader?: LocaleResourceLoader): () => void {
    const safeFallback = this.descriptors.has(desc.fallback) ? desc.fallback : this.fallbackLocale;
    this.descriptors.set(desc.id, { ...desc, fallback: safeFallback });
    if (loader) {
      this.loaders.set(desc.id, loader);
    }
    this.commit(this.snapshot.active, this.snapshot.timezone, this.snapshot.loadingLocale);
    return () => {
      if (desc.id === 'en' || desc.id === 'zh-CN') return;
      this.descriptors.delete(desc.id);
      this.loaders.delete(desc.id);
      for (const ns of this.namespaces) {
        this.i18n.removeResourceBundle(desc.id, ns);
      }
      const nextActive =
        this.snapshot.active === desc.id ? this.fallbackLocale : this.snapshot.active;
      if (nextActive !== this.snapshot.active) {
        void this.i18n.changeLanguage(nextActive);
      }
      this.commit(nextActive, this.snapshot.timezone, null);
    };
  }

  registerMessages(
    localeId: string,
    entries: Record<string, string>,
    namespace = this.defaultNamespace,
  ): () => void {
    const previous = new Map<string, string | undefined>();
    const existingBundle =
      (this.i18n.getResourceBundle(localeId, namespace) as Record<string, string> | undefined) ?? {};
    for (const key of Object.keys(entries)) {
      previous.set(key, existingBundle[key]);
    }
    this.i18n.addResourceBundle(localeId, namespace, entries, true, true);
    this.commit(this.snapshot.active, this.snapshot.timezone, this.snapshot.loadingLocale);

    return () => {
      const current = this.i18n.getResourceBundle(localeId, namespace) as
        | Record<string, string>
        | undefined;
      if (!current) return;
      for (const [key, prevValue] of previous.entries()) {
        if (prevValue === undefined) {
          delete current[key];
        } else {
          current[key] = prevValue;
        }
      }
      this.commit(this.snapshot.active, this.snapshot.timezone, this.snapshot.loadingLocale);
    };
  }

  translate(key: string, params?: TranslationParams): string {
    const value = this.i18n.t(key, {
      lng: this.snapshot.active,
      defaultValue: key,
      ...(params ?? {}),
    });
    return typeof value === 'string' ? value : key;
  }

  formatTimestamp(ms: number | null | undefined, style: TimestampStyle = 'datetime'): string {
    return formatTimestamp(ms, this.snapshot.active, this.snapshot.timezone, style);
  }

  formatNumber(value: number | bigint | null | undefined, options?: Intl.NumberFormatOptions): string {
    return formatNumber(value, this.snapshot.active, options);
  }

  formatCompactNumber(value: number): string {
    return formatCompactNumber(value, this.snapshot.active);
  }

  formatBytes(bytes: number | null | undefined): string {
    return formatBytes(bytes, this.snapshot.active);
  }

  formatDuration(ms: number): string {
    return formatDuration(this.snapshot.active, ms);
  }

  formatRelativeTime(timestampMs: number): string {
    return formatRelativeTime(this.snapshot.active, timestampMs);
  }

  private commit(active: string, timezone: TimezonePreference, loadingLocale: string | null): void {
    const localeChanged = active !== this.snapshot.active;
    this.snapshot = {
      active,
      timezone,
      resolvedTimezone: resolveEffectiveTimezone(timezone),
      locales: Array.from(this.descriptors.values()),
      loadingLocale,
      revision: this.snapshot.revision + 1,
    };
    this.syncDocumentMetadata();
    if (localeChanged && this.onLocaleChange) {
      this.onLocaleChange(active);
    }
    for (const listener of this.listeners) {
      listener();
    }
  }

  private syncDocumentMetadata(): void {
    if (typeof document !== 'undefined') {
      const desc = this.descriptors.get(this.snapshot.active);
      document.documentElement.lang = this.snapshot.active;
      document.documentElement.dir = desc?.dir ?? 'ltr';
      if (this.documentTitleKey) {
        const title = this.translate(this.documentTitleKey);
        if (title && title !== this.documentTitleKey) {
          document.title = title;
        }
      }
    }
  }
}

export function createAgistackI18n(options: AgistackI18nOptions = {}): AgistackI18nRuntime {
  return new AgistackI18nRuntime(options);
}
