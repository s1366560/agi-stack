import { useEffect, useRef, useState } from 'react';
import { errorText, statusOf, type BotClient } from './client';
import { useBotI18n } from './i18n';
import type { BotRoutine } from '@agistack/bot-contracts/generated/BotRoutine';
import type { BotRoutineControl } from '@agistack/bot-contracts/generated/BotRoutineControl';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export function routineTargets(data: BotSnapshot) {
  return [
    ...data.bots.filter(b => !b.archived && !b.disabled).map(b => ({ key: 'bot:' + b.id, label: b.name })),
    ...data.rooms.filter(r => !r.archived).map(r => ({ key: 'room:' + r.id, label: r.name })),
  ];
}

interface Options {
  sdk: PluginUiSdk;
  data: BotSnapshot;
  client?: BotClient;
  refresh: () => void;
  open?: boolean;
  hideTrigger?: boolean;
  conversation?: string;
  initialDraft?: () => BotRoutine;
}

export function useRoutines({ sdk, data, client, refresh, open = true, hideTrigger, conversation, initialDraft }: Options) {
  const { locale } = useBotI18n();
  const [editing, setEditing] = useState<BotRoutine | null>(() => initialDraft?.() ?? null);
  const [conflicted, setConflicted] = useState(false);
  const [records, setRecords] = useState<BotRoutine[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [retry, setRetry] = useState(0);
  const transport = useRef({ routes: sdk.routes, client });
  transport.current = { routes: sdk.routes, client };
  const writing = useRef(false);
  const request = useRef<AbortController | null>(null);
  const targets = routineTargets(data);
  useEffect(() => {
    if (hideTrigger && !open) return;
    const controller = new AbortController();
    request.current = controller;
    const { routes, client } = transport.current;
    const list = client?.routines?.(controller.signal)
      ?? routes.fetch<BotRoutine[]>('/routines', { signal: controller.signal, cache: 'no-store' });
    void list.then(items => {
      if (!controller.signal.aborted) setRecords(items);
    }).catch(e => {
      if (!controller.signal.aborted) setError(errorText(e, locale));
    }).finally(() => {
      if (!controller.signal.aborted) setLoading(false);
    });
    return () => controller.abort();
  }, [open, hideTrigger, data.revision, locale, retry]);

  function edit(item: BotRoutine | null) {
    setError('');
    setConflicted(false);
    setEditing(item);
  }

  function reload() {
    setLoading(true);
    setError('');
    setRetry(n => n + 1);
  }

  async function post(payload: BotRoutine | BotRoutineControl) {
    if (writing.current) return;
    writing.current = true;
    setBusy(true);
    setError('');
    request.current?.abort();
    setLoading(false);
    try {
      const command = 'action' in payload;
      const response = command ? client?.controlRoutine?.(payload) : client?.saveRoutine?.(payload);
      const item = await (response ?? sdk.routes.fetch<BotRoutine>(command ? '/routines/control' : '/routines/save', {
        method: 'POST', body: JSON.stringify(payload),
      }));
      request.current?.abort();
      setRecords(raw => [...raw.filter(r => r.id !== item.id), ...(command && payload.action === 'remove' ? [] : [item])]);
      edit(null);
      refresh();
    } catch (e) {
      if (!('action' in payload) && payload.id && statusOf(e) === 409) {
        setConflicted(true);
        reload();
      } else {
        setError(errorText(e, locale));
      }
    } finally {
      writing.current = false;
      setBusy(false);
    }
  }

  const items = records.filter(r => conversation === undefined || r.conversation_id === conversation)
    .sort((a, b) => (a.next_run_at ?? Infinity) - (b.next_run_at ?? Infinity) || a.name.localeCompare(b.name));
  const conflict = conflicted && editing ? {
    loading, retry: reload, apply: edit,
    latest: error ? undefined : items.find(r => r.id === editing.id && r.version > editing.version
      && r.conversation_id === editing.conversation_id && r.report === editing.report),
  } : undefined;
  return { items, targets, editing, edit, conflict, post, loading, busy, error, setError, reload };
}
