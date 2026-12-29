import { useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { DraftMemory, hasDraftContent } from './composer/draftMemory';
import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';
import type { SessionWorkspaceBindingDto } from '@agistack/plugin-contracts/generated/SessionWorkspaceBindingDto';
import type { AgentRuntimeClient } from './agentRuntimeClient';
import type { AgentPorts, DraftMode, WorkspaceDraft } from './ports';
import { useRecovery, useRecoveryStore } from './recovery';
import { createDraftIndex, replaceDraft, type DraftIndex } from './workspaceDraftIndex';
import { getSessionStoreResetEpoch } from './sessionStore';

export interface LocalSession {
  id: string;
  selection: WorkspaceDraft | null;
  preset: string | null;
  mode: DraftMode;
  prepared?: SessionWorkspaceBindingDto;
  followDefault?: boolean;
}

type Edit = Partial<Pick<LocalSession,'selection'|'preset'|'mode'>>;
export type UploadStaged = (sessionId:string, ids:string[]) => Promise<string[]>;

function verifySession(row: SessionSummaryDto, expected: SessionWorkspaceBindingDto) {
  const actual = row.workspace_binding;
  if (actual?.workspace_id !== expected.workspace_id || actual.folders.length !== expected.folders.length ||
      actual.folders.some((f,i) => {
        const target = expected.folders[i];
        return f.path !== target.path || f.source_root !== target.source_root || f.branch !== target.branch ||
          (!f.branch && f.head !== target.head);
      })) throw new Error('Session workspace mismatch');
  return row;
}

export function useWorkspaceDraft(workspace: AgentPorts['workspace'], revision?: number) {
  // Reserved namespace outside the grammar for server session IDs.
  const store = useRecoveryStore('draft/workspace');
  const recovery = useRecovery();
  const memory = useContext(DraftMemory);
  const transact = useMemo(() => createDraftIndex(store), [store]);
  const current = useRef<LocalSession | null>(null);
  const [session, setSession] = useState<LocalSession | null>(null);
  const [drafts, setDrafts] = useState<LocalSession[]>([]);
  const [writeFailed, setWriteFailed] = useState(false);
  const sending = useRef(new Set<string>());
  const known = useRef(new Map<string, LocalSession>());
  const setCurrent = useCallback((next: LocalSession | null) => {
    current.current = next;
    setSession(next);
  }, []);

  const commit = useCallback(async (change?: Parameters<typeof transact>[0]) => {
    const epoch = getSessionStoreResetEpoch();
    try {
      const index = await transact(change, () => epoch === getSessionStoreResetEpoch());
      if (epoch !== getSessionStoreResetEpoch()) return;
      setDrafts(index.drafts);
      setWriteFailed(false);
      return index;
    } catch {
      if (epoch === getSessionStoreResetEpoch()) setWriteFailed(true);
    }
  },[transact]);

  // A missing workspace provider must not strand unsent text. Read the index
  // without making a saved environment active or preparing a replacement.
  useEffect(()=>{
    if (!workspace?.draft) void commit();
  },[commit,workspace?.draft]);

  const save = useCallback(async (before: LocalSession, next: LocalSession) => {
    const epoch = getSessionStoreResetEpoch();
    if (current.current === before) setCurrent(next);
    const saved = await commit(index=>replaceDraft(index,before,next));
    if (epoch !== getSessionStoreResetEpoch()) return;
    if (saved) known.current.set(next.id, next);
    else if (current.current === next) setCurrent(known.current.get(next.id) ?? before);
    return saved;
  },[commit,setCurrent]);

  const restoreSelection = useCallback((saved: LocalSession) => {
    const selection = saved.selection && workspace?.restoreDraft ? workspace.restoreDraft(saved.selection)
      : !saved.selection && saved.followDefault ? workspace?.draft?.() ?? null : saved.selection;
    return {...saved,selection};
  },[workspace]);

  const start = useCallback(async (root?: string, selection?: WorkspaceDraft, reopen?: string,
    cancelled:()=>boolean = () => false) => {
    const fresh:LocalSession = {id:'sess-' + crypto.randomUUID(), selection:selection ?? workspace?.draft?.(root) ?? null,
      preset:null, mode:'execute', followDefault:!root && !selection};
    const index = await commit(async (list: DraftIndex) => {
      let next = fresh;
      if (reopen) {
        const row = list.drafts.find(d=>d.id===reopen);
        if (!row || sending.current.has(row.id)) throw Error('Draft not available');
        next = restoreSelection(row);
      } else if (fresh.followDefault) {
        for (const row of list.drafts) {
          if (hasDraftContent(memory?.drafts.get(row.id)) || !row.followDefault ||
              row.prepared || row.preset || row.mode !== 'execute' || sending.current.has(row.id) ||
              JSON.stringify(row.selection) !== JSON.stringify(fresh.selection)) continue;
          const bodies = await Promise.all([recovery(row.id).load(), recovery('copy:' + row.id).load()]);
          if (!bodies.some(body=>body.draft || body.edit?.attachmentIds?.length || body.operations.length)) {
            next = row;
            break;
          }
        }
      }
      const drafts = next === fresh ? [...list.drafts, fresh] : list.drafts.map(row=>row.id===next.id ? next : row);
      return {...list,active:next.id,drafts};
    });
    if (!index || cancelled()) return false;
    const next = index.drafts.find(d=>d.id===index.active)!;
    known.current.set(next.id,next);
    setCurrent(next);
    return true;
  },[commit, workspace, recovery, memory, setCurrent, restoreSelection]);

  const edit = useCallback((patch:Edit) => {
    const d = current.current;
    if (!d || d !== session || sending.current.has(d.id)) return;
    void save(d,{...d, ...patch, ...(patch.selection && { followDefault:false, prepared:undefined })});
  },[save,session]);

  useEffect(() => {
    const d = current.current;
    if (!d || !workspace?.draft || !d.followDefault || d.prepared || sending.current.has(d.id)) return;
    const selection = workspace.draft();
    // Never move a non-empty draft to a different workspace implicitly.
    if (selection && (!d.selection || d.selection.workspace_id === selection.workspace_id) &&
        d.selection?.revision !== selection.revision) void save(d,{...d,selection});
  },[workspace,revision,save]);

  const restore = useCallback(async (cancelled:()=>boolean) => {
    const index = await commit();
    if (!index || cancelled()) return null;
    if (current.current) return current.current;
    const row = index.drafts.find(d=>d.id===index.active);
    if (!row) return null;
    const saved = restoreSelection(row);
    known.current.set(saved.id,row);
    setCurrent(saved);
    if (JSON.stringify(row)!==JSON.stringify(saved)) void save(row,saved);
    return saved;
  },[commit,restoreSelection,save,setCurrent]);

  const create = useCallback(async (draft:LocalSession, client:AgentRuntimeClient) => {
    const epoch = getSessionStoreResetEpoch();
    const live = () => epoch === getSessionStoreResetEpoch();
    if (!workspace?.prepare || !draft.selection) throw new Error('Select a workspace');
    const lookup = async () => (await client.listSessionSummaries()).find(r=>r.session_id === draft.id);
    if (draft.prepared) {
      const existing = await lookup();
      if (existing) return verifySession(existing,draft.prepared);
    }
    if (!live()) return;
    const binding = await workspace.prepare(draft.selection);
    if (!live()) return;
    if (!await save(draft,{...draft, prepared:binding})) throw Error('Draft write unconfirmed');
    if (!live()) return;
    try {
      const result = await client.createSession({session_id:draft.id, workspace_binding:binding, preset_id:draft.preset});
      if (result.session_id !== draft.id) throw new Error('Session ID mismatch');
    } catch (error) {
      if (!live()) return;
      const existing = await lookup().catch(()=>undefined);
      if (!existing) throw error;
      return verifySession(existing,binding);
    }
    const now = Date.now();
    return {
      session_id:draft.id, title:null, parent_session_id:null, agent_preset:draft.preset,
      workspace_root:binding.folders[0].path, workspace_binding:binding,
      pinned:false, archived:false, created_at_ms:now, updated_at_ms:now,
    } satisfies SessionSummaryDto;
  },[save,workspace]);

  const finish = useCallback(async (id:string) => {
    const row = known.current.get(id);
    if (!row) return;
    if (current.current?.id === id) setCurrent(null);
    if (await commit(index=>replaceDraft(index,row))) known.current.delete(id);
  },[commit,setCurrent]);
  return {session, drafts, writeFailed, start, edit, restore, create, finish, sending};
}
