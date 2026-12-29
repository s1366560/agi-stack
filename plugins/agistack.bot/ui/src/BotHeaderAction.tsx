import { useEffect, useState } from 'react';
import { Bot } from 'lucide-react';

import { useBotI18n } from './i18n';

import { botNotices } from './botNotices';
import { statusOf } from './client';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';
import type { BotStatus } from '@agistack/bot-contracts/generated/BotStatus';
import type { PluginSlotProps } from '@agistack/plugin-ui-sdk';

type Indicator = {unread:number; pending:number; state?:'offline'|'denied'};

// Match PrincipalContext::has_permission even on older hosts without an SDK permission helper.
function canUseBot(sdk:PluginSlotProps['sdk']) {
  const user = sdk.auth.getPrincipal();
  if (!user) return false;
  if (user.role === 'superadmin' || ['local_ipc','system'].includes(user.auth_method)) return true;
  const required = 'agistack.bot:use';
  return user.permissions.some(p => p === required || (p.endsWith('*') && required.startsWith(p.slice(0,-1))));
}

export function useStatus(sdk:PluginSlotProps['sdk'],enabled:boolean) {
  const notices = botNotices(sdk);
  const http = sdk.routes;
  const allowed = canUseBot(sdk);
  const [last, setLast] = useState<{ owner: typeof notices; indicator: Indicator }>();

  useEffect(() => {
    if (!allowed) {
      notices.sync(true,true);
      setLast(undefined);
      return;
    }
    if (!enabled) return;
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      const observing = notices.observer();
      const current = () => !controller.signal.aborted && observing() && !document.hidden;
      if (current() && !document.querySelector('dialog.standalone-view[open]')) {
        try {
          const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]);
          const next = await http.fetch<BotStatus>('/status', { signal, cache: 'no-store' });
          if (current()) {
            setLast({owner:notices,indicator:{unread:next.unread,pending:next.pending_approvals}});
            // No read receipts, writes or transcript caching in this observer.
            // Reconcile only changed revisions or an interrupted projection.
            if (notices.needsSnapshot(next.revision)) {
              const data = await http.fetch<BotSnapshot>('/snapshot', { signal, cache: 'no-store' });
              if (current()) notices.snapshot(data);
            }
            if (current()) notices.sync(false);
          }
        } catch (error) {
          if (current()) {
            const denied = [401, 403].includes(statusOf(error));
            setLast(prev => {
              const counts = !denied && prev?.owner === notices ? prev.indicator : {unread:0,pending:0};
              return {owner:notices,indicator:{...counts,state:denied ? 'denied' : 'offline'}};
            });
            notices.sync(true, denied);
            if (denied) return;
          }
        }
      }
      if (!controller.signal.aborted) timer = setTimeout(poll, 5000);
    }
    void poll();
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [http, notices, enabled, allowed]);
  if (!allowed) return {unread:0,pending:0,state:'denied'} as const;
  return last?.owner === notices ? last.indicator : null;
}

export function BotHeaderAction({ sdk, open, indicator }: Pick<PluginSlotProps, 'sdk' | 'open'> & {
  indicator?:Indicator|null;
}) {
  const { bt } = useBotI18n();
  const local = useStatus(sdk,indicator === undefined);
  const status = indicator === undefined ? local : indicator;
  if (local?.state === 'denied' || status?.state === 'denied') return null;
  const pending = status?.pending ?? 0;
  const unread = status?.unread ?? 0;
  const counts = bt('bot.header.label', { unread, pending });
  const label = status?.state === 'offline'
    ? [unread || pending ? counts : 'Bot', bt('bot.header.offline')].join(' · ')
    : status ? counts : bt('bot.header.pending');
  return (
    <button type="button" className="btn ghost sm" data-testid="open-bot-workspace"
      aria-label={label} title={label} onClick={open} disabled={!open}>
      <Bot size={16} />
      <span>Bot</span>
      {pending > 0 && <span className="pill warn">{pending}</span>}
      {unread > 0 && <span className="status-dot ok" />}
    </button>
  );
}
