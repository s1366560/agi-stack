import type { I18nKey } from '@/i18n/localeRuntime';

const GRANT_PREFIXES = [
  'event:request',
  'event:subscribe',
  'event:handle',
  'event:publish',
  'event:intercept',
  'route:register',
  'tool:register',
  'ui:view',
  'ui:slot',
  'ui:command',
  'ui:client_module',
  'storage:kv:self',
  'storage:journal:self',
  'secret:self',
  'llm:use',
  'llm:bind',
  'network:public_https',
  'sandbox:exec',
  'sandbox:provider:bind',
  'session:delegate:management',
  'process:acp',
  'sandbox:duplex',
] as const;

export function pluginGrantPurposeKey(grant: string): I18nKey | '' {
  if (grant === 'ui:notify') return 'notice.grant';
  for (const action of GRANT_PREFIXES) {
    if (grant === action || grant.startsWith(action + ':')) {
      return ('plugin.purpose.' + action) as I18nKey;
    }
  }
  return '';
}

/** Formats a capability grant with its human-readable purpose alongside the scope string. */
export function formatPluginGrant(grant: string, t: (key: I18nKey) => string): string {
  if (grant === 'ui:notify') return t('notice.grant');
  const key = pluginGrantPurposeKey(grant);
  if (!key) return grant;
  const purpose = t(key);
  return purpose && purpose !== key ? `${purpose} · ${grant}` : grant;
}
