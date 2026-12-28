import { useCallback, useEffect, useMemo, useSyncExternalStore } from 'react';
import type { SetStateAction } from 'react';
import type { PluginUiSdk } from './types';
import type { RecoveryStore } from './recovery';

export type DraftPort = Pick<RecoveryStore, 'load' | 'saveDraft' | 'clearDraft'>;
export interface DraftAccess {
  open(scope: string): DraftPort;
}

type Edit = { value: string; revision: string };
type Snapshot = { edit?: Edit; ready: boolean; saved: boolean };

/** Pass only selected non-sensitive fields. Never serialize a full configuration or tool request. */
export function useLocalDraft(
  sdk: Pick<PluginUiSdk, 'drafts'> | undefined, scope: string | null, initial = '',
) {
  const access = sdk?.drafts;
  const port = useMemo(() => {
    if (!scope || !access) return;
    try {
      return access.open(scope);
    } catch {
      // Without a verified principal edits stay in this component.
      return undefined;
    }
  }, [scope, access]);
  return useDraftPort(port, scope, initial);
}

// Each object gets its own revision stream. A response after navigation can
// settle its original write but cannot change the active editor's snapshot.
function draftStream(port: DraftPort | undefined) {
  let current: Snapshot = { ready: !port, saved: false };
  // The host orders writes per object. Chain rapid edits to the preceding
  // revision, but never adopt another window's revision after a conflict.
  let expected = '';
  let committed = '';
  const listeners = new Set<() => void>();
  const publish = (next: Snapshot) => {
    current = next;
    listeners.forEach(notify => notify());
  };
  const subscribe = (notify: () => void) => {
    listeners.add(notify);
    return () => { listeners.delete(notify); };
  };
  const restore = () => {
    if (!port || current.ready) return;
    let active = true;
    void port.load().then(result => {
      // Typing while storage was loading always takes precedence.
      if (!active || current.ready) return;
      const edit = result.draft
        ? { value: result.draft, revision: result.edit?.revision ?? '' }
        : undefined;
      committed = expected = edit?.revision ?? '';
      publish({ ready: true, saved: !!edit, edit });
    }).catch(() => {
      if (active && !current.ready) publish({ ready: true, saved: false });
    });
    return () => { active = false; };
  };
  const isCurrent = (revision: string) => (current.edit?.revision ?? '') === revision;
  const write = (value: string) => {
    const revision = crypto.randomUUID();
    const previous = expected;
    // Empty records with no pending operations are removed by both stores.
    expected = value ? revision : '';
    publish({ ready: true, saved: false, edit: { value, revision } });
    void port?.saveDraft(value, value ? {revision} : undefined, previous).then(() => {
      committed = value ? revision : '';
      if (isCurrent(revision)) publish({ ...current, saved: true });
    }).catch(() => {
      if (isCurrent(revision)) expected = committed;
    });
  };
  const clear = (revision: string) => {
    if (!current.edit || !isCurrent(revision)) return;
    expected = committed = '';
    publish({ ready: true, saved: false });
    if (port?.clearDraft) void port.clearDraft(revision).catch(() => {});
    else if (port) void port.saveDraft('').catch(() => {});
  };
  return { subscribe, snapshot: () => current, restore, write, clear, isCurrent };
}

export function useDraftPort(port: DraftPort | undefined, scope: string | null, initial = '') {
  const stream = useMemo(() => draftStream(port), [port, scope]);
  const { edit, ready, saved } = useSyncExternalStore(stream.subscribe, stream.snapshot);
  useEffect(stream.restore, [stream]);
  const setValue = useCallback((next: SetStateAction<string>) => {
    stream.write(typeof next === 'function' ? next(stream.snapshot().edit?.value ?? initial) : next);
  }, [stream, initial]);
  return {
    value: edit?.value ?? initial, revision: edit?.revision ?? '',
    ready, saved, edited: !!edit, setValue, clear: stream.clear, isCurrent: stream.isCurrent,
  };
}
