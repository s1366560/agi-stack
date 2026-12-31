import type { LocaleDescriptor, TimezonePreference } from './types';

export const BUILTIN_LOCALES: readonly LocaleDescriptor[] = [
  { id: 'en', label: 'English', nativeLabel: 'English', fallback: 'en', dir: 'ltr' },
  {
    id: 'zh-CN',
    label: 'Chinese (Simplified)',
    nativeLabel: '简体中文',
    fallback: 'en',
    dir: 'ltr',
  },
];

export const COMMON_TIMEZONES: readonly string[] = [
  'UTC',
  'Asia/Shanghai',
  'Asia/Singapore',
  'Asia/Tokyo',
  'Asia/Seoul',
  'America/Los_Angeles',
  'America/New_York',
  'Europe/London',
  'Europe/Berlin',
  'Australia/Sydney',
];

const MAX_LOCALE_TAG_LEN = 35;

/**
 * Canonicalize and validate a BCP-47 locale tag (matching `crates/i18n::normalize_locale_tag`).
 * Examples: `zh_cn` -> `zh-CN`, `en_us` -> `en-US`, `zh-hans-sg` -> `zh-Hans-SG`.
 */
export function normalizeLocaleTag(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_LOCALE_TAG_LEN) return null;
  const parts = trimmed.replace(/_/g, '-').split('-');
  if (parts.length === 0 || parts.length > 5) return null;

  const primary = parts[0];
  if (!/^[a-zA-Z]{2,3}$/.test(primary)) return null;

  const out: string[] = [primary.toLowerCase()];
  for (let i = 1; i < parts.length; i += 1) {
    const subtag = parts[i];
    if (!/^[a-zA-Z0-9]{1,8}$/.test(subtag)) return null;
    if (subtag.length === 4 && /^[a-zA-Z]{4}$/.test(subtag)) {
      out.push(subtag[0].toUpperCase() + subtag.slice(1).toLowerCase());
    } else if ((i === 1 || i === 2) && subtag.length === 2 && /^[a-zA-Z]{2}$/.test(subtag)) {
      out.push(subtag.toUpperCase());
    } else {
      out.push(subtag.toLowerCase());
    }
  }
  return out.join('-');
}

/**
 * Match a candidate locale tag against an ordered list of registered locale IDs:
 * 1. Exact case-insensitive match
 * 2. Normalized BCP-47 prefix match (`zh-Hans-CN` -> `zh-CN`)
 * 3. Primary language subtag match (`zh-TW` -> `zh-CN` if `zh-TW` not registered, `en-GB` -> `en`)
 */
export function matchSupportedLocale(
  candidate: string | null | undefined,
  availableIds: Iterable<string>,
): string | null {
  const normalized = normalizeLocaleTag(candidate);
  if (!normalized) return null;
  const ids = Array.from(availableIds);
  const lower = normalized.toLowerCase();

  for (const id of ids) {
    if (id.toLowerCase() === lower) return id;
  }

  const primary = lower.split('-')[0];
  if (primary === 'zh') {
    const zhCn = ids.find((id) => id.toLowerCase() === 'zh-cn');
    if (zhCn) return zhCn;
  }
  for (const id of ids) {
    if (id.toLowerCase().split('-')[0] === primary) return id;
  }
  return null;
}

export function detectBrowserLocale(
  availableIds: Iterable<string>,
  fallback = 'en',
): string {
  const ids = Array.from(availableIds);
  if (typeof navigator !== 'undefined') {
    const candidates = [
      ...(Array.isArray(navigator.languages) ? navigator.languages : []),
      navigator.language,
    ].filter((v): v is string => typeof v === 'string' && v.length > 0);
    for (const cand of candidates) {
      const matched = matchSupportedLocale(cand, ids);
      if (matched) return matched;
    }
  }
  return ids.includes(fallback) ? fallback : ids[0] ?? fallback;
}

export function buildAcceptLanguageHeader(locale: string): string {
  const normalized = normalizeLocaleTag(locale) ?? 'en';
  const primary = normalized.split('-')[0];
  if (primary === 'en') {
    return normalized === 'en' ? 'en' : `${normalized},en;q=0.9`;
  }
  if (normalized === primary) {
    return `${normalized},en;q=0.5`;
  }
  return `${normalized},${primary};q=0.9,en;q=0.5`;
}

export function isValidIanaTimezone(tz: string | null | undefined): boolean {
  if (!tz) return false;
  const trimmed = tz.trim();
  if (!trimmed || trimmed.length > 64) return false;
  if (trimmed === 'local' || trimmed === 'UTC') return true;
  try {
    new Intl.DateTimeFormat('en', { timeZone: trimmed });
    return true;
  } catch {
    return false;
  }
}

export function detectBrowserTimezone(): string {
  try {
    const resolved = Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (resolved && isValidIanaTimezone(resolved)) {
      return resolved;
    }
  } catch {
    // Fall back to UTC in restricted environments.
  }
  return 'UTC';
}

export function resolveEffectiveTimezone(preference: TimezonePreference | null | undefined): string {
  if (!preference || preference === 'local') {
    return detectBrowserTimezone();
  }
  const trimmed = preference.trim();
  if (trimmed.toUpperCase() === 'UTC' || trimmed === 'Etc/UTC') {
    return 'UTC';
  }
  return isValidIanaTimezone(trimmed) ? trimmed : 'UTC';
}
