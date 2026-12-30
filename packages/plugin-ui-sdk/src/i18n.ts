export type PluginLocaleMessages<K extends string> = Readonly<Record<K, string>>;

export interface PluginI18nBundle<K extends string> {
  readonly en: PluginLocaleMessages<K>;
  readonly zhCN: PluginLocaleMessages<K>;
}

/** Normalizes any zh* locale tag (zh, zh-CN, zh-TW, zh-HK, zh-Hans, etc.) to zh-CN. */
export function isChineseLocale(locale: string | null | undefined): boolean {
  if (!locale) return false;
  const normalized = locale.trim().toLowerCase();
  return normalized === 'zh' || normalized.startsWith('zh-') || normalized.startsWith('zh_');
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
 * Ensures consistent zh* prefix fallback, host override support, and `{param}` interpolation.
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
    const dict = isChineseLocale(locale) ? bundle.zhCN : bundle.en;
    const raw = dict[key] ?? bundle.en[key] ?? key;
    return interpolateMessage(raw, params);
  };
}
