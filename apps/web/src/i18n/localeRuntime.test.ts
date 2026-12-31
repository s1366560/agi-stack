import { afterEach, describe, expect, it } from 'vitest';

import { createPluginI18n } from '@agistack/plugin-ui-sdk';
import { EN_DICTIONARY } from '@/i18n/dictionaries/en';
import { ZH_CN_DICTIONARY } from '@/i18n/dictionaries/zh-CN';
import { agistackUi } from '@agistack/agent-runtime-ui';
import { localeRuntime } from '@/i18n/localeRuntime';
import { lookupMessage } from '@/plugins/packages/translations';

describe('LocaleRuntime & i18n Dictionary Parity', () => {
  afterEach(() => {
    localeRuntime.resetExplicitSelection();
    localeRuntime.setLocale('en', { persist: false, explicit: false });
    localeRuntime.setTimezone('local', { persist: false, explicit: false });
    localStorage.clear();
  });

  it('maintains 100% key parity between en and zh-CN dictionaries with no empty translations', () => {
    const enKeys = Object.keys(EN_DICTIONARY).sort();
    const zhKeys = Object.keys(ZH_CN_DICTIONARY).sort();
    expect(zhKeys).toEqual(enKeys);

    for (const key of enKeys) {
      expect(EN_DICTIONARY[key as keyof typeof EN_DICTIONARY].trim().length).toBeGreaterThan(0);
      expect(ZH_CN_DICTIONARY[key as keyof typeof ZH_CN_DICTIONARY].trim().length).toBeGreaterThan(
        0,
      );
    }
  });

  it('switches locales live, updates documentElement.lang, interpolates params, and formats durations', () => {
    localeRuntime.setLocale('en');
    expect(document.documentElement.lang).toBe('en');
    expect(document.title).toBe('AGI Stack — Unified Agent Runtime');
    const release = localeRuntime.registerMessages('en', agistackUi.translations.en);
    expect(localeRuntime.translate('timeline.turnCompleted', { duration: '4s' })).toBe(
      'Completed in 4s',
    );
    release();
    expect(localeRuntime.translate('timeline.turnCompleted')).toBe('timeline.turnCompleted');
    expect(localeRuntime.formatDuration(75_000)).toBe('1m 15s');

    localeRuntime.setLocale('zh-CN');
    expect(document.documentElement.lang).toBe('zh-CN');
    expect(document.title).toBe('AGI Stack — 统一智能体运行时');
    expect(localeRuntime.translate('settings.title')).toBe('设置');
    expect(localeRuntime.formatDuration(75_000)).toBe('1分钟 15秒');
    expect(localeRuntime.getAcceptLanguageHeader()).toContain('zh-CN');
  });

  it('supports dynamically registering additional language packs with deterministic fallback', () => {
    const removeLang = localeRuntime.addLanguage({
      id: 'ja-JP',
      label: '日本語',
      fallback: 'en',
    });
    const removeMsgs = localeRuntime.registerMessages('ja-JP', {
      'settings.title': '設定',
    });

    localeRuntime.setLocale('ja-JP');
    expect(localeRuntime.translate('settings.title')).toBe('設定');
    // Unregistered keys deterministically fall back to English
    expect(localeRuntime.translate('shell.brand')).toBe('AGI Stack');

    removeMsgs();
    removeLang();
    expect(localeRuntime.getSnapshot().active).toBe('en');
  });

  it('hydrates server locale/timezone preferences and formats timestamps in the active timezone', () => {
    localeRuntime.resetExplicitSelection();
    localeRuntime.hydrateServerPreferences({
      preferred_locale: 'zh-CN',
      preferred_timezone: 'Asia/Tokyo',
      tenant_default_locale: 'en',
      tenant_default_timezone: 'UTC',
      effective_locale: 'zh-CN',
      effective_timezone: 'Asia/Tokyo',
    });
    expect(localeRuntime.getSnapshot().active).toBe('zh-CN');
    expect(localeRuntime.getSnapshot().timezone).toBe('Asia/Tokyo');
    expect(localeRuntime.getSnapshot().resolvedTimezone).toBe('Asia/Tokyo');
    const utcMidnight = Date.UTC(2026, 0, 1, 0, 0, 0);
    expect(localeRuntime.formatTimestamp(utcMidnight, 'time')).toContain('09:00');
  });

  it('supports BCP-47 fallback in translateForLocale, lookupMessage, and createPluginI18n', () => {
    expect(localeRuntime.translateForLocale('zh', 'restart.settings')).toBe('设置');
    expect(localeRuntime.translateForLocale('zh-Hans-CN', 'restart.settings')).toBe('设置');
    expect(localeRuntime.translateForLocale('en-GB', 'restart.settings')).toBe('Settings');

    const bundle = {
      en: { hello: 'Hello' },
      'zh-CN': { hello: '你好' },
      ja: { hello: 'こんにちは' },
    };
    expect(lookupMessage(bundle, 'ja-JP', 'hello')).toBe('こんにちは');
    expect(lookupMessage(bundle, 'zh-Hans-CN', 'hello')).toBe('你好');
    expect(lookupMessage(bundle, 'fr-FR', 'hello')).toBe('Hello');

    const pluginT = createPluginI18n({
      en: { greet: 'Hi {name}' },
      zhCN: { greet: '你好 {name}' },
      locales: { ja: { greet: 'こんにちは {name}' } },
    });
    expect(pluginT('ja-JP', 'greet', { name: 'AGI' })).toBe('こんにちは AGI');
    expect(pluginT('zh_cn', 'greet', { name: 'AGI' })).toBe('你好 AGI');
    expect(pluginT('de-DE', 'greet', { name: 'AGI' })).toBe('Hi AGI');
  });
});
