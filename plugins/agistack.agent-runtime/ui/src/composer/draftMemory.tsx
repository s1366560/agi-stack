import { createContext, useContext, useLayoutEffect, useState, type ReactNode } from 'react';
import type { Draft, StagedFile } from './useComposerDraft';
import { getSessionStoreResetEpoch, useSessionStore } from '../sessionStore';

export function release(files: Map<string, StagedFile>, id: string) {
  const entry = files.get(id);
  if (entry?.url) URL.revokeObjectURL(entry.url);
  files.delete(id);
}

function createMemory() {
  const drafts = new Map<string,Draft>();
  const files = new Map<string,StagedFile>();
  const jobs = new Map<string,Promise<void>>();
  const listeners = new Set<()=>void>();
  const notify = () => listeners.forEach(run=>run());
  function subscribe(run:()=>void) {
    listeners.add(run);
    return () => {listeners.delete(run);};
  }
  function clear(gone:(key:string)=>boolean) {
    for (const [id, item] of files) if (gone(item.key)) release(files,id);
    for (const id of drafts.keys()) if (gone(id)) {
      drafts.delete(id);
      jobs.delete(id);
    }
  }
  function track() {
    let generation = getSessionStoreResetEpoch();
    const dispose = useSessionStore.subscribe((next,prev) => {
      const reset = generation !== getSessionStoreResetEpoch();
      generation = getSessionStoreResetEpoch();
      if (!reset && next.sessions === prev.sessions) return;
      clear(id => reset || (prev.sessions.includes(id) && !next.sessions.includes(id)));
      notify();
    });
    return () => {
      dispose();
      clear(()=>true);
    };
  }
  return {drafts, files, jobs, notify, subscribe, track};
}

export const DraftMemory = createContext<ReturnType<typeof createMemory> | null>(null);

// The runtime outlives a page switch. A standalone editor owns its own memory.
export function useDraftMemory() {
  const shared = useContext(DraftMemory);
  const [memory] = useState(()=>shared ?? createMemory());
  useLayoutEffect(() => shared ? undefined : memory.track(), [memory, shared]);
  return memory;
}

export function DraftMemoryProvider({children}:{children:ReactNode}) {
  const memory = useDraftMemory();
  return <DraftMemory.Provider value={memory}>{children}</DraftMemory.Provider>;
}

export function hasDraftContent(d?: Draft) {
  return !!(d && (d.text || d.staged.length || d.missing.length || d.sending || d.uploading || d.original));
}
