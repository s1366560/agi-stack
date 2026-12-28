import { createContext, useContext, useMemo } from 'react';

// Local UI state only. No token, tool arguments or attachment bytes.
export interface LocalOperation {
  id: string;
  kind: string;
  text?: string;
  reply?: string;
  attachmentIds?: string[];
  mentions?: string[];
  preset?: string | null;
  turn?: number;
}
export interface DraftEdit {
  revision: string;
  selection?: [number, number];
  focused?: boolean;
  attachmentIds?: string[];
}
export interface LocalRecovery { draft: string; edit?: DraftEdit; operations: LocalOperation[] }

export interface RecoveryStore {
  load(): Promise<LocalRecovery>;
  saveDraft(draft: string, edit?: DraftEdit, expectedRevision?: string): Promise<void>;
  clearDraft?(revision: string): Promise<void>;
  remember(operation: LocalOperation, clearMatchingDraft?: boolean | string): Promise<boolean>;
  onForget(callback: (id: string) => void): () => void;
  forget(id: string): Promise<boolean>;
}

/** Separate contexts prevent a sibling from selecting another plugin's storage namespace. */
export function createRecoveryContext() {
  const context = createContext<(session: string) => RecoveryStore>(() => ({
    load: async () => ({ draft: '', operations: [] }),
    saveDraft: async () => {},
    remember: async () => false,
    onForget: () => () => {},
    forget: async () => false,
  }));
  function useRecoveryStore(session: string) {
    const resolve = useContext(context);
    return useMemo(() => resolve(session), [resolve, session]);
  }
  return { RecoveryProvider: context.Provider, useRecoveryStore, useRecovery: () => useContext(context) };
}
