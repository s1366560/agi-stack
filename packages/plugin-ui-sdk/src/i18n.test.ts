import { describe, expect, it } from 'vitest';
import { createPluginI18n, isChineseLocale } from './i18n';

describe('createPluginI18n', () => {
  const tr = createPluginI18n({
    en: { greeting: 'Hello {name}', fallbackOnly: 'English default' },
    zhCN: { greeting: '你好，{name}', fallbackOnly: '中文默认' },
  });

  it('normalizes zh, zh-CN, zh-TW, zh-HK, and zh-Hans locales to Chinese', () => {
    for (const tag of ['zh', 'zh-CN', 'zh-TW', 'zh-HK', 'zh-Hans', 'ZH_cn']) {
      expect(isChineseLocale(tag)).toBe(true);
      expect(tr(tag, 'greeting', { name: 'AGI' })).toBe('你好，AGI');
    }
    expect(isChineseLocale('en-US')).toBe(false);
    expect(tr('en-US', 'greeting', { name: 'AGI' })).toBe('Hello AGI');
  });

  it('honors host translator overrides when present and falls back to plugin dictionary', () => {
    const hostTranslate = (key: string) => (key === 'greeting' ? 'Host override' : key);
    expect(tr('en', 'greeting', { name: 'X' }, hostTranslate)).toBe('Host override');
    expect(tr('zh-TW', 'fallbackOnly', undefined, hostTranslate)).toBe('中文默认');
  });
});
