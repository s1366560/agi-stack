export const en = {
  'browser.live.title': 'Browser connection',
  'browser.live.checking': 'Checking…',
  'browser.live.unknown': 'Unknown',
  'browser.live.checkBridge': 'Check that your browser bridge is running and connected.',
  'browser.live.settings': 'Connection settings',
  'browser.live.tools': 'Available tools · {count}',
  'browser.live.previewAlt': 'Browser snapshot',
  'browser.live.refresh': 'Refresh',
  'browser.live.connected': 'Connected',
  'browser.live.disconnected': 'Disconnected',
  'browser.live.statusUnavailable': 'Could not read browser bridge status.',
} as const;

export type BrowserI18nKey = keyof typeof en;

export const zhCN: Record<BrowserI18nKey, string> = {
  'browser.live.title': '浏览器连接',
  'browser.live.checking': '核对中…',
  'browser.live.unknown': '未知',
  'browser.live.checkBridge': '请检查浏览器桥接服务是否已启动并连接。',
  'browser.live.settings': '连接设置',
  'browser.live.tools': '可用工具 · {count}',
  'browser.live.previewAlt': '浏览器画面',
  'browser.live.refresh': '刷新',
  'browser.live.connected': '已连接',
  'browser.live.disconnected': '未连接',
  'browser.live.statusUnavailable': '无法读取浏览器桥接状态。',
};

const DICTIONARIES: Readonly<Record<string, Readonly<Record<BrowserI18nKey, string>>>> = {
  en,
  'zh-CN': zhCN,
};

export function translateBrowser(
  key: BrowserI18nKey,
  locale: string,
  hostT?: (k: string, params?: Record<string, string | number>) => string,
  params?: Record<string, string | number>,
): string {
  const fromHost = hostT?.(key, params);
  if (fromHost && fromHost !== key) return fromHost;
  const normalized = locale.trim().toLowerCase();
  const dict =
    normalized === 'zh' || normalized.startsWith('zh-') || normalized.startsWith('zh_')
      ? zhCN
      : (DICTIONARIES[locale] ?? en);
  let value = dict[key] ?? en[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      value = value.replace(new RegExp(`\\{${k}\\}`, 'g'), String(v));
    }
  }
  return value;
}
