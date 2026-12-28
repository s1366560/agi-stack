export const en = {
  'browser.live.title': 'Browser control',
  'browser.live.refresh': 'Refresh',
  'browser.live.connected': 'Connected',
  'browser.live.disconnected': 'Disconnected',
  'browser.live.bridgeUrl': 'Bridge URL',
  'browser.live.sidecarStatus': 'MCP Sidecar',
  'browser.live.sessionLabel': 'Session',
  'browser.live.noSession': 'No active session',
  'browser.live.previewAlt': 'Live browser viewport preview',
  'browser.live.statusUnavailable': 'Could not read browser bridge status.',
} as const;

export type BrowserI18nKey = keyof typeof en;

export const zhCN: Record<BrowserI18nKey, string> = {
  'browser.live.title': '浏览器控制',
  'browser.live.refresh': '刷新',
  'browser.live.connected': '已连接',
  'browser.live.disconnected': '未连接',
  'browser.live.bridgeUrl': '桥接地址',
  'browser.live.sidecarStatus': 'MCP 侧车',
  'browser.live.sessionLabel': '当前会话',
  'browser.live.noSession': '无活跃会话',
  'browser.live.previewAlt': '浏览器实时画面预览',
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
  const dict = DICTIONARIES[locale] ?? en;
  let value = dict[key] ?? en[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      value = value.replace(new RegExp(`\\{${k}\\}`, 'g'), String(v));
    }
  }
  return value;
}
