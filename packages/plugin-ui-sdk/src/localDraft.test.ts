import { act, renderHook, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { useDraftPort, type DraftPort } from './localDraft';
import type { LocalRecovery } from './recovery';

it('keeps typing through a late read and settles only the current save, even for identical edits', async () => {
  let read!: (row: LocalRecovery) => void;
  const writes: Array<() => void> = [];
  const port: DraftPort = {
    load: () => new Promise(resolve => { read = resolve; }),
    saveDraft: () => new Promise(resolve => { writes.push(resolve); }),
    clearDraft: vi.fn(async () => {}),
  };
  const { result } = renderHook(() => useDraftPort(port, 'target'));
  act(() => result.current.setValue('changed'));
  const first = result.current;
  act(() => result.current.setValue('changed'));
  await act(async () => {
    read({draft: 'old', operations: []});
    writes[0]();
    first.clear(first.revision);
  });
  expect(result.current.value).toBe('changed');
  expect(result.current.revision).not.toBe(first.revision);
  expect(result.current.saved).toBe(false);
  expect(port.clearDraft).not.toHaveBeenCalled();
  await act(async () => writes[1]());
  expect(result.current.saved).toBe(true);
});

it('does not claim a failed local save or transplant an edit to another object', async () => {
  const port: DraftPort = {
    load: async () => ({draft:'', operations: []}),
    saveDraft: async () => { throw Error('quota'); },
  };
  const { result, rerender } = renderHook(scope => useDraftPort(port, scope), {initialProps: 'a'});
  await act(async () => result.current.setValue('keep this draft'));
  expect(result.current.value).toBe('keep this draft');
  expect(result.current.saved).toBe(false);
  rerender('b');
  await waitFor(() => expect(result.current.ready).toBe(true));
  expect(result.current.value).toBe('');
});

it('chains rapid edits, retries from the last saved revision and never adopts a competing draft', async () => {
  let stored = 'initial';
  const attempts: string[] = [];
  const port: DraftPort = {
    load: async () => ({draft: 'initial value', edit: {revision: stored}, operations: []}),
    saveDraft: async (value, edit, expected) => {
      attempts.push(expected ?? 'unconditional');
      if (value === 'storage failure' || expected !== stored) throw Error('unconfirmed');
      stored = edit?.revision ?? '';
    },
  };
  const {result} = renderHook(() => useDraftPort(port, 'project'));
  await waitFor(() => expect(result.current.ready).toBe(true));
  await act(async () => {
    result.current.setValue('second');
    result.current.setValue('third');
  });
  const third = result.current.revision;
  expect(stored).toBe(third);
  expect(result.current.saved).toBe(true);
  await act(async () => result.current.setValue('storage failure'));
  expect(result.current.saved).toBe(false);
  await act(async () => result.current.setValue('recovered'));
  expect(attempts.slice(-2)).toEqual([third, third]);
  expect(result.current.saved).toBe(true);
  const recovered = result.current.revision;
  stored = 'different window';
  await act(async () => result.current.setValue('local'));
  await act(async () => result.current.setValue('local again'));
  expect(attempts.slice(-2)).toEqual([recovered, recovered]);
  expect(result.current.saved).toBe(false);
  expect(result.current.value).toBe('local again');
  expect(stored).toBe('different window');
});
