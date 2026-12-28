import type { ReactNode } from 'react';
import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { LocalRecovery, RecoveryStore } from '@agistack/plugin-ui-sdk';
import type { BotClient } from './client';
import { RecoveryProvider } from './recovery';
import { useOutbox } from './useOutbox';

afterEach(cleanup);

function setup() {
  let saved: LocalRecovery = { draft: 'Original', edit: { revision: 'base' }, operations: [] };
  let forget!: () => void;
  const store: RecoveryStore = {
    load: async () => saved,
    async saveDraft(draft, edit, expected) {
      if (expected !== undefined && expected !== (saved.edit?.revision ?? '')) throw Error('stale');
      saved = { ...saved, draft, edit };
    },
    async clearDraft(revision) {
      if (saved.edit?.revision === revision) saved = { draft: '', operations: saved.operations };
    },
    async remember(op, clear) {
      if (clear === saved.edit?.revision) saved = { draft: '', operations: [op] };
      return true;
    },
    forget: () => new Promise(resolve => { forget = () => resolve(true); }),
    onForget: () => () => {},
  };
  const client = {
    operation: vi.fn(async () => ({ status: 'not_found' })),
    send: vi.fn(async () => { throw Error('offline'); }),
    refresh: vi.fn(), setError: vi.fn(), getLocale: () => 'en',
  } as unknown as BotClient;
  const open = () => renderHook(() => useOutbox(client, 'bot:team'), {
    wrapper: ({children}: {children: ReactNode}) =>
      <RecoveryProvider value={() => store}>{children}</RecoveryProvider>,
  }).result;
  return { store, client, open, finish: () => forget(), saved: () => saved };
}

it('keeps a newer Bot draft when a stale window types or clears', async () => {
  const state = setup();
  const first = state.open();
  const stale = state.open();
  await waitFor(() => expect(first.current.draft.text).toBe('Original'));
  await waitFor(() => expect(stale.current.draft.text).toBe('Original'));
  await act(async () => {
    first.current.setDraft({ text: 'Fast' });
    first.current.setDraft({ text: 'New version' });
  });
  expect(state.saved().draft).toBe('New version');
  await act(async () => stale.current.setDraft({ text: 'Second window' }));
  expect(state.saved().draft).toBe('New version');
  expect(stale.current.draft.text).toBe('Second window');
  expect(stale.current.draftSaveFailed).toBe(true);
  await act(async () => stale.current.setDraft({ text: '' }));
  expect(state.saved().draft).toBe('New version');
  expect(state.client.send).not.toHaveBeenCalled();
});

it('a late local discard does not erase the next draft or its saved version', async () => {
  const state = setup();
  const box = state.open();
  await waitFor(() => expect(box.current.draft.text).toBe('Original'));
  await act(async () => box.current.send([]));
  await waitFor(() => expect(box.current.items[0]?.status).toBe('absent'));
  const discard = box.current.discard(box.current.items[0].message.message_id);
  await act(async () => box.current.setDraft({ text: 'Another message' }));
  expect(state.saved().draft).toBe('Another message');
  await act(async () => { state.finish(); await discard; });
  expect(box.current.draft.text).toBe('Another message');
  expect(state.saved().draft).toBe('Another message');
});

it('passes the last saved revision for rapid edits, emptying the field and starting again', async () => {
  const state = setup();
  const save = vi.spyOn(state.store,'saveDraft');
  const box=state.open();
  await waitFor(() => expect(box.current.draft.text).toBe('Original'));
  await act(async () => {
    for (const text of ['a','ab','','c']) box.current.setDraft({text});
  });
  const calls=save.mock.calls;
  expect(calls.map(args => args[2])).toEqual(['base',calls[0][1]?.revision,calls[1][1]?.revision,'']);
  expect(calls[2][1]).toBeUndefined();
  expect(state.saved().draft).toBe('c');
});

it('discarding a failed local send clears only its own draft revision', async () => {
  const state = setup();
  vi.spyOn(state.store,'remember').mockResolvedValueOnce(false);
  const box = state.open();
  await waitFor(() => expect(box.current.draft.text).toBe('Original'));
  await act(async () => box.current.send([]));
  expect(box.current.items[0].status).toBe('unsaved');
  const discard = box.current.discard(box.current.items[0].message.message_id);
  await act(async () => { state.finish(); await discard; });
  expect(state.saved().draft).toBe('');
  expect(box.current.draft.text).toBe('');
  await act(async () => box.current.setDraft({ text:'Fresh' }));
  expect(state.saved().draft).toBe('Fresh');
  expect(state.client.send).not.toHaveBeenCalled();
});
