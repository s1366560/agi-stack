import { describe, expect, it, vi } from 'vitest';

import {
  buildAcceptLanguageHeader,
  createAgistackI18n,
  formatBytes,
  formatDuration,
  formatNumber,
  formatTimestamp,
  localizeApiError,
  matchSupportedLocale,
  normalizeLocaleTag,
} from './index';

describe('@agistack/i18n locale matching and formatters', () => {
  it('normalizes BCP-47 tags and resolves fallback aliases consistently with crates/i18n', () => {
    expect(normalizeLocaleTag('zh_cn')).toBe('zh-CN');
    expect(normalizeLocaleTag('zh-hans-sg')).toBe('zh-Hans-SG');
    expect(normalizeLocaleTag('EN_us')).toBe('en-US');
    expect(normalizeLocaleTag('invalid;tag')).toBeNull();

    expect(matchSupportedLocale('zh-TW', ['en', 'zh-CN'])).toBe('zh-CN');
    expect(matchSupportedLocale('zh-TW', ['en', 'zh-CN', 'zh-TW'])).toBe('zh-TW');
    expect(matchSupportedLocale('en-GB', ['en', 'zh-CN'])).toBe('en');
    expect(matchSupportedLocale('fr-FR', ['en', 'zh-CN'])).toBeNull();

    expect(buildAcceptLanguageHeader('zh-CN')).toBe('zh-CN,zh;q=0.9,en;q=0.5');
    expect(buildAcceptLanguageHeader('en')).toBe('en');
  });

  it('formats timestamps, numbers, bytes, and durations using Intl APIs', () => {
    const utcTs = formatTimestamp(1_700_000_000_000, 'en', 'UTC');
    const shanghaiTs = formatTimestamp(1_700_000_000_000, 'zh-CN', 'Asia/Shanghai');
    expect(utcTs).not.toBe('-');
    expect(shanghaiTs).not.toBe('-');
    expect(utcTs).not.toBe(shanghaiTs);

    expect(formatNumber(1234567, 'en')).toBe('1,234,567');
    expect(formatBytes(1536, 'en')).toBe('1.5 KB');
    expect(formatDuration('en', 45_000)).toContain('45');
    expect(formatDuration('zh-CN', 125_000)).toContain('2');
  });
});

describe('AgistackI18nRuntime (i18next)', () => {
  it('supports flat dot keys, single-brace interpolation, synchronous switching, and cleanup', () => {
    const rt = createAgistackI18n({
      storageKey: 'test.locale.sync',
      initialResources: {
        en: {
          translation: {
            'common.save': 'Save',
            'shell.activePlugins': '{count} plugins',
            'errors.rate_limited': 'Retry after {retry_after_secs}s.',
          },
        },
        'zh-CN': {
          translation: {
            'common.save': '保存',
            'shell.activePlugins': '{count} 个插件',
            'errors.rate_limited': '请在 {retry_after_secs} 秒后重试。',
          },
        },
      },
    });

    rt.setLocale('en');
    expect(rt.translate('common.save')).toBe('Save');
    expect(rt.translate('shell.activePlugins', { count: 4 })).toBe('4 plugins');

    rt.setLocale('zh-CN');
    expect(rt.translate('common.save')).toBe('保存');
    expect(rt.translate('shell.activePlugins', { count: 4 })).toBe('4 个插件');
    expect(
      localizeApiError((k, p) => rt.translate(k, p), {
        code: 'rate_limited',
        params: { retry_after_secs: 30 },
        message: 'raw english',
      }),
    ).toBe('请在 30 秒后重试。');

    const release = rt.registerMessages('zh-CN', { 'plugin.custom': '插件文案 {name}' });
    expect(rt.translate('plugin.custom', { name: 'MCP' })).toBe('插件文案 MCP');
    release();
    expect(rt.translate('plugin.custom')).toBe('plugin.custom');
  });

  it('uses bundled regional translations and only requests the declared lazy language pack', async () => {
    const loader = vi.fn(async () => ({ 'common.save': 'Enregistrer' }));
    const rt = createAgistackI18n({
      storageKey: 'test.locale.regional',
      initialResources: {
        en: { translation: { 'common.save': 'Save', 'common.onlyEn': 'Fallback' } },
        'zh-CN': { translation: { 'common.save': '保存' } },
      },
      loader,
    });

    rt.setLocale('zh-CN');
    expect(loader).not.toHaveBeenCalled();
    expect(rt.translate('common.save')).toBe('保存');
    expect(rt.translate('common.onlyEn')).toBe('Fallback');

    rt.addLanguage({ id: 'fr-CA', label: 'Français', fallback: 'en' });
    rt.setLocale('fr-CA');
    await vi.waitFor(() => expect(rt.getSnapshot().active).toBe('fr-CA'));
    expect(loader.mock.calls).toEqual([['fr-CA', 'translation']]);
    expect(rt.translate('common.save')).toBe('Enregistrer');
    expect(rt.translate('common.onlyEn')).toBe('Fallback');
  });

  it('lazily loads additional language packs without bloating built-in JS bundles', async () => {
    const loader = vi.fn(async (localeId: string) => {
      if (localeId === 'ja') {
        return { 'common.save': '保存する' };
      }
      return null;
    });

    const rt = createAgistackI18n({
      storageKey: 'test.locale.lazy',
      initialResources: {
        en: { translation: { 'common.save': 'Save', 'common.onlyEn': 'Fallback' } },
        'zh-CN': { translation: { 'common.save': '保存' } },
      },
      loader,
    });

    const removeJa = rt.addLanguage({ id: 'ja', label: '日本語', fallback: 'en' });
    rt.setLocale('ja');
    await rt.loadLocale('ja');
    await vi.waitFor(() => {
      expect(rt.getSnapshot().active).toBe('ja');
    });
    expect(loader).toHaveBeenCalledTimes(1);
    expect(rt.translate('common.save')).toBe('保存する');
    expect(rt.translate('common.onlyEn')).toBe('Fallback');

    removeJa();
    expect(rt.getSnapshot().active).toBe('en');
  });

  it('hydrates server user/tenant preferences while preserving explicit manual selection', () => {
    const rt = createAgistackI18n({
      storageKey: 'test.locale.hydrate',
      timezoneStorageKey: 'test.tz.hydrate',
      initialResources: {
        en: { translation: { 'common.save': 'Save' } },
        'zh-CN': { translation: { 'common.save': '保存' } },
      },
    });
    rt.setLocale('en', { persist: false, explicit: false });
    rt.hydrateFromServerPreferences({
      tenantDefaultLocale: 'zh-CN',
      tenantDefaultTimezone: 'Asia/Shanghai',
    });
    expect(rt.getSnapshot().active).toBe('zh-CN');
    expect(rt.getSnapshot().resolvedTimezone).toBe('Asia/Shanghai');

    // Explicit manual switch is preserved over subsequent passive hydration.
    rt.setLocale('en', { persist: false, explicit: true });
    rt.hydrateFromServerPreferences({
      tenantDefaultLocale: 'zh-CN',
    });
    expect(rt.getSnapshot().active).toBe('en');

    // Signing out clears explicit latches so switching to a tenant with a different default
    // timezone inherits the new tenant's timezone instead of staying stuck on the old one.
    rt.resetExplicitSelection();
    rt.hydrateFromServerPreferences({
      preferredLocale: null,
      preferredTimezone: null,
      tenantDefaultLocale: 'en',
      tenantDefaultTimezone: 'America/New_York',
    });
    expect(rt.getSnapshot().active).toBe('en');
    expect(rt.getSnapshot().timezone).toBe('America/New_York');
    expect(rt.getSnapshot().resolvedTimezone).toBe('America/New_York');

    // Clearing user & tenant timezone preferences resets back to browser local instead of
    // keeping a previously cached timezone.
    rt.hydrateFromServerPreferences({
      preferredTimezone: null,
      tenantDefaultTimezone: null,
    });
    expect(rt.getSnapshot().timezone).toBe('local');

    // Explicit timezone selection within the current session is not overwritten by passive hydration.
    rt.setTimezone('Asia/Tokyo');
    rt.hydrateFromServerPreferences({
      preferredTimezone: null,
      tenantDefaultTimezone: 'Europe/London',
    });
    expect(rt.getSnapshot().timezone).toBe('Asia/Tokyo');
  });
});
