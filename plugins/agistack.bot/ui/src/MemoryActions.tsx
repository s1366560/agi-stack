import { useState } from 'react';
import { Trash2 } from 'lucide-react';
import type { BotMemory } from '@agistack/bot-contracts/generated/BotMemory';
import type { BotMemoryScope } from '@agistack/bot-contracts/generated/BotMemoryScope';
import { useBotI18n } from './i18n';

type Draft = { text: string; topic: string };
type Edit = Draft & { id: string; version: number };
type State = {
  add?: Draft;
  edit?: Edit;
  busy?: boolean;
  error?: string;
  revision?: number;
};
const empty: Draft = { text: '', topic: '' };

// This state belongs to the authenticated workspace. Nothing is persisted.
// Callbacks close over the original scope and clear only the exact draft sent.
export function useMemoryDrafts(scope: BotMemoryScope, scopeId: string) {
  const [states, setStates] = useState<Record<string, State>>({});
  const key = JSON.stringify([scope, scopeId]);
  const state = states[key] ?? {};
  const add = state.add ?? empty;
  const patch = (change: (old: State) => Partial<State>) => setStates(all => {
    const old = all[key] ?? {};
    return { ...all, [key]: { ...old, ...change(old) } };
  });
  return {
    add,
    edit: state.edit,
    busy: !!state.busy,
    error: state.error ?? '',
    revision: state.revision ?? 0,
    reset: () => setStates({}),
    setBusy: (busy: boolean) => patch(() => ({ busy })),
    setError: (error: string) => patch(() => ({ error })),
    refresh: () => patch(old => ({ revision: (old.revision ?? 0) + 1 })),
    changeAdd: (fields: Partial<Draft>) => patch(old => ({ add: { ...(old.add ?? empty), ...fields } })),
    clearAdd: () => patch(old => old.add === add ? { add: undefined } : {}),
    beginEdit: (row: BotMemory) => patch(() => ({
      edit: { id: row.id, version: row.version, text: row.text, topic: row.topic ?? '' },
    })),
    changeEdit: (fields: Partial<Draft>) => patch(old => old.edit ? { edit: { ...old.edit, ...fields } } : {}),
    clearEdit: () => patch(old => old.edit === state.edit ? { edit: undefined } : {}),
  };
}

type RemovalProps = {
  scope: BotMemoryScope;
  pending: boolean;
  disabled: boolean;
  onConfirm: () => void;
  label?: string;
};

export function MemoryRemoval({ scope, pending, disabled, onConfirm, label }: RemovalProps) {
  const { bt } = useBotI18n();
  const [armed, setArmed] = useState(false);
  if (!armed) return (
    <button type="button" className="btn ghost sm" disabled={disabled} onClick={() => setArmed(true)}>
      {!pending && <Trash2 size={12} aria-hidden="true" />}
      {label ?? bt(pending ? 'bot.common.dismiss' : 'bot.memoryModal.delete')}
    </button>
  );
  const impact = pending ? bt('bot.memoryModal.removePending')
    : scope === 'bot' ? bt('bot.memoryModal.removeBot') : bt('bot.memoryModal.removeShared');
  return (
    <div className="bt-mem-actions" role="group" aria-label={bt('bot.common.confirmRemoval')}>
      <small role="status">{impact}</small>
      <button type="button" className="btn ghost sm" disabled={disabled} onClick={() => setArmed(false)}>
        {bt('bot.common.cancel')}
      </button>
      <button type="button" className="btn danger sm" disabled={disabled} onClick={() => {
        setArmed(false);
        onConfirm();
      }}>
        {bt('bot.common.confirmRemoval')}
      </button>
    </div>
  );
}
