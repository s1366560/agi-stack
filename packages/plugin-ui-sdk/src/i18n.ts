export type PluginLocaleMessages<K extends string> = Readonly<Record<K, string>>;

export interface PluginI18nBundle<K extends string> {
  readonly en: PluginLocaleMessages<K>;
  readonly zhCN: PluginLocaleMessages<K>;
  /** Optional additional BCP-47 locale dictionaries (e.g. `ja`, `ko`, `zh-TW`, `de`). */
  readonly locales?: Readonly<Record<string, Partial<PluginLocaleMessages<K>>>>;
}

/** Normalizes any zh* locale tag (zh, zh-CN, zh-TW, zh-HK, zh-Hans, etc.) to zh-CN. */
export function isChineseLocale(locale: string | null | undefined): boolean {
  if (!locale) return false;
  const normalized = locale.trim().toLowerCase();
  return normalized === 'zh' || normalized.startsWith('zh-') || normalized.startsWith('zh_');
}

function normalizeTag(raw: string): string {
  return raw.trim().replace(/_/g, '-').toLowerCase();
}

function resolveBundleMessage<K extends string>(
  bundle: PluginI18nBundle<K>,
  locale: string | null | undefined,
  key: K,
): string | undefined {
  if (locale && locale.trim().length > 0) {
    const requested = normalizeTag(locale);
    const primary = requested.split('-')[0] ?? requested;
    if (bundle.locales) {
      // 1. Exact case-insensitive / normalized match in extra locales map.
      for (const [tag, table] of Object.entries(bundle.locales)) {
        if (normalizeTag(tag) === requested) {
          const hit = table[key];
          if (typeof hit === 'string' && hit.length > 0) return hit;
        }
      }
      // 2. Primary language subtag match in extra locales map.
      for (const [tag, table] of Object.entries(bundle.locales)) {
        if (normalizeTag(tag).split('-')[0] === primary) {
          const hit = table[key];
          if (typeof hit === 'string' && hit.length > 0) return hit;
        }
      }
    }
    if (primary === 'zh') {
      const zhHit = bundle.zhCN[key];
      if (typeof zhHit === 'string' && zhHit.length > 0) return zhHit;
    }
  }
  return bundle.en[key];
}

export function interpolateMessage(
  template: string,
  params?: Record<string, string | number>,
): string {
  if (!params) return template;
  return template.replace(/\{([A-Za-z0-9_]+)\}/g, (match, key: string) =>
    Object.prototype.hasOwnProperty.call(params, key) ? String(params[key]) : match,
  );
}

/**
 * Shared translator factory for first-party and third-party plugins.
 * Resolves via `hostTranslate -> exact BCP-47 -> primary subtag -> en -> key`
 * with `{param}` interpolation and full compatibility with existing `{ en, zhCN }` bundles.
 */
export function createPluginI18n<K extends string>(bundle: PluginI18nBundle<K>) {
  return function translate(
    locale: string | null | undefined,
    key: K,
    params?: Record<string, string | number>,
    hostTranslate?: (k: string, p?: Record<string, string | number>) => string,
  ): string {
    if (hostTranslate) {
      const hostValue = hostTranslate(key, params);
      if (hostValue && hostValue !== key) return hostValue;
    }
    const raw = resolveBundleMessage(bundle, locale, key) ?? key;
    return interpolateMessage(raw, params);
  };
}
