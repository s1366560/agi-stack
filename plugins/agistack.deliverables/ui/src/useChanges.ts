import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { feedbackCopy, reviewScope, useReviewNotice, type Failure } from './feedback';
import { usePluginScope, type PluginUiSdk, type RightbarTabProps } from '@agistack/plugin-ui-sdk';
import type { WorkspaceChangeDto } from '@agistack/dev-workspace-contracts/generated/WorkspaceChangeDto';
import type { RevertFileRequest } from '@agistack/dev-workspace-contracts/generated/RevertFileRequest';
import { copyPath } from './copyPath';
import { useDeliverables } from './provider';

export const changeKey = (file: WorkspaceChangeDto) => JSON.stringify([file.folder_root, file.path]);
export function diffLineClass(line: string): string {
  if (line.startsWith('+++') || line.startsWith('---')) return 'diff-line meta';
  if (line.startsWith('+')) return 'diff-line add';
  if (line.startsWith('-')) return 'diff-line del';
  if (line.startsWith('@@')) return 'diff-line hunk';
  return 'diff-line ctx';
}

const sessionScope = (id: string | null) => id ? '?session_id=' + encodeURIComponent(id) : '';

async function inspectChanges(sdk: PluginUiSdk, signal: AbortSignal, sessionId: string | null) {
  const read = () => sdk.routes.fetch<WorkspaceChangeDto[]>('/changes' + sessionScope(sessionId), { signal });
  try {
    return await read();
  } catch (error) {
    // Activation and folder switches temporarily lock the review snapshot.
    // Only retry this read. Reverts must keep their original reviewed identity.
    if (!error || typeof error !== 'object' || !('status' in error) || error.status !== 409) throw error;
    await new Promise(resolve => setTimeout(resolve, 100));
    if (signal.aborted) throw error;
    return read();
  }
}

export function useChanges(sdk: PluginUiSdk, revision?: number, tab?:RightbarTabProps) {
  const snapshot = usePluginScope(sdk);
  const { workspaceRevision, workspaceGeneration, sessionId, folderCount } = snapshot;
  const scope = reviewScope(snapshot);
  const copy = feedbackCopy(snapshot.locale);
  const shared = snapshot.fileReview;
  const commit = (action:string, version?:string) =>
    sdk.commands.execute<boolean>('file.review',{epoch:shared?.epoch, action, version}).catch(() => false);
  const autoInspect = workspaceRevision !== undefined || folderCount > 0;
  const { id, items, phase, report, refreshDeliverables, loadOlder, active: artifactsActive } = useDeliverables();
  const failed = phase === 'failed' || phase === 'historyFailed';
  const [changes, setChanges] = useState<WorkspaceChangeDto[]>([]);
  const reviewed = useRef<WorkspaceChangeDto[]>([]);
  const versioned = (file: WorkspaceChangeDto) =>
    Number.isSafeInteger(file.revision) && (workspaceRevision === undefined || file.revision === workspaceRevision) &&
    typeof file.file_version === 'string' && !!file.file_version.trim() && (folderCount <= 1 || !!file.folder_root);
  const canRevert = (file:WorkspaceChangeDto) => file.can_revert === true && versioned(file);
  const [localKey, setLocalKey] = useState<string | null>(null);
  const [clipboard, setClipboard] = useState<'copy'|'copied'>();
  const selected = shared?.version && changes.find(c => c.file_version === shared.version);
  const selectedKey = selected ? changeKey(selected) : localKey;
  const setSelectedKey = (key:string) => {
    const file = changes.find(c => changeKey(c) === key);
    if (!file) return;
    setLocalKey(key);
    if (shared && file.file_version) void commit('select',file.file_version);
  };
  const [inspection, setInspection] = useState<'loading' | 'ready' | 'unavailable' | 'failed'>('loading');
  const [localBusyKey, setBusyKey] = useState<string | null>(null);
  const busyKey = localBusyKey ?? (shared?.action === 'begin' ? shared.version ?? '' : null);
  const current = useRef<AbortController | null>(null);
  const [issue, setIssue] = useState<{owner:PluginUiSdk;scope:string;kind:Failure}>();
  const validIssue = issue?.owner === sdk && issue.scope === scope ? issue.kind : undefined;
  const received = shared?.action;
  const sharedIssue = received === 'uncertain' ? 'revert' : received === 'changed' ? 'changed' : undefined;
  const resultMsg = received === 'deleted' || received === 'reverted' || received === 'unchanged' ? copy[received] : undefined;
  const failure = validIssue ?? sharedIssue ?? (id === sessionId && failed ? 'artifacts' : undefined);
  const writing = useRef<symbol | undefined>(undefined);
  const mounted = useRef(false);
  const copyOwner = useRef<symbol|undefined>(undefined);
  useLayoutEffect(() => {
    copyOwner.current = undefined;
    setClipboard(undefined);
  }, [sdk,scope,selectedKey,shared?.epoch]);
  async function copyFile(file:WorkspaceChangeDto) {
    if (!reviewed.current.includes(file) || reviewScope(sdk.scope.getSnapshot()) !== scope) return;
    const token = Symbol();
    copyOwner.current = token;
    try {
      await copyPath(file.folder_root ? file.folder_root.replace(/\/$/,'')+'/'+file.path : file.path);
      if (copyOwner.current === token) setClipboard('copied');
    } catch {
      if (copyOwner.current === token) setClipboard('copy');
    }
  }
  useReviewNotice(sdk, tab && failure, tab);
  useLayoutEffect(() => {
    if (tab || inspection === 'loading') return;
    report(failure ? {owner:sdk, scope, failure} : undefined);
  }, [report, sdk, scope, !!tab, failure, inspection]);
  useLayoutEffect(() => {
    mounted.current = true;
    setIssue(undefined);
    setLocalKey(null);
    setChanges([]);
    reviewed.current = [];
    setBusyKey(null);
    writing.current = undefined;
    return () => { mounted.current = false; };
  },[sdk, scope]);
  const load = useCallback(async (conflicted = false) => {
    reviewed.current = [];
    current.current?.abort();
    const request = new AbortController();
    current.current = request;
    setInspection('loading');
    if (!autoInspect) {
      setInspection('unavailable');
      return;
    }
    try {
      const next = await inspectChanges(sdk, request.signal, sessionId);
      if (request.signal.aborted) return;
      if (!Array.isArray(next) || next.some(file => !file || typeof file.path !== 'string' || !file.path ||
        (file.revision !== undefined && workspaceRevision !== undefined && file.revision !== workspaceRevision)) ||
        new Set(next.map(changeKey)).size !== next.length) throw Error('Invalid workspace snapshot');
      reviewed.current = next;
      setIssue(conflicted ? {owner:sdk,scope,kind:'changed'} : undefined);
      setChanges(next);
      setInspection('ready');
      setLocalKey(prev => prev && next.some(c => changeKey(c) === prev) ? prev :
        next[0] ? changeKey(next[0]) : null);
      return true;
    } catch {
      if (request.signal.aborted) return;
      setChanges([]);
      setIssue(old => old?.scope === scope && old.kind === 'revert' ? old : {owner:sdk,scope,kind:'changes'});
      setInspection('failed');
    }
  }, [sessionId, sdk, scope, autoInspect, workspaceRevision]);

  useEffect(() => {
    if (sessionId) void refreshDeliverables(sessionId);
  }, [sessionId,refreshDeliverables]);

  useEffect(() => {
    setChanges([]);
    void load();
    return () => current.current?.abort();
  }, [load, shared?.epoch, workspaceGeneration, revision]);

  async function refresh() {
    if (await load() && sharedIssue) await commit('checked');
  }

  async function revert(file: WorkspaceChangeDto) {
    const { path, folder_root, revision, file_version } = file;
    const active = sdk.scope.getSnapshot();
    if (reviewScope(active) !== scope ||
        (revision !== undefined && workspaceRevision !== undefined && revision !== workspaceRevision)) {
      if (scope === reviewScope(active)) {
        setChanges([]);
        setInspection('failed');
        setIssue({ owner:sdk, scope, kind:'changes' });
      }
      throw new Error('Workspace changed, refresh the diff');
    }
    if (!canRevert(file) || !reviewed.current.includes(file)) throw new Error(copy.changed);
    if (writing.current || busyKey !== null || failure === 'revert' || shared?.writable === false) throw new Error(copy.revert);
    const operation = Symbol();
    writing.current = operation;
    current.current?.abort();
    setBusyKey(changeKey(file));
    setClipboard(undefined);
    let acquired = false;
    try {
      if (shared) {
        acquired = await commit('begin',file_version);
        if (!acquired || writing.current !== operation || !mounted.current ||
            !reviewed.current.includes(file) || reviewScope(sdk.scope.getSnapshot()) !== scope) {
          throw new Error(copy.changed);
        }
      }
      const result = await sdk.routes.fetch<{ path: string; reverted: boolean }>('/revert' + sessionScope(sessionId), {
        method: 'POST',
        body: JSON.stringify({ path, folder_root, revision, file_version } satisfies RevertFileRequest),
      });
      if (result?.path !== path || typeof result.reverted !== 'boolean') throw new Error(copy.revert);
      if (!mounted.current || writing.current !== operation || reviewScope(sdk.scope.getSnapshot()) !== scope) {
        throw new Error(copy.changed);
      }
      if (acquired) {
        reviewed.current = [];
        const resultKind = !result.reverted ? 'unchanged' : file.status === 'untracked' ? 'deleted' : 'reverted';
        if (!await commit(resultKind,file_version)) throw new Error(copy.revert);
      } else await load();
      if (writing.current !== operation || reviewScope(sdk.scope.getSnapshot()) !== scope) throw new Error(copy.changed);
      return result;
    } catch (error) {
      const stale = (error as {status?: number})?.status === 409;
      if (acquired) {
        if (writing.current === operation) reviewed.current = [];
        if (await commit(stale ? 'changed' : 'uncertain',file_version)) throw error;
      }
      if (shared && !acquired) {
        const active = sdk.scope.getSnapshot();
        if (writing.current === operation && active.fileReview?.epoch === shared.epoch &&
            active.fileReview.action !== 'begin' && active.fileReview.action !== 'uncertain') {
          setIssue({owner:sdk,scope,kind:'changed'});
        }
        throw error;
      }
      if (mounted.current && writing.current === operation && reviewScope(sdk.scope.getSnapshot()) === scope) {
        reviewed.current = [];
        if (stale) {
          // A stale version was rejected. Only read the replacement, never replay the write.
          await load(true);
          throw error;
        }
        setIssue({owner:sdk,scope,kind:'revert'});
        if (!tab) report({owner:sdk,scope,failure:'revert'});
      }
      throw error;
    } finally {
      if (writing.current === operation && reviewScope(sdk.scope.getSnapshot()) === scope) {
        writing.current = undefined;
        setBusyKey(null);
      }
    }
  }

  return {
    versioned, canRevert, failure, copy, changes, scope, sessionId, refreshDeliverables,
    writable: shared?.writable !== false, copyFile, clipboard, resultMsg,
    deliveryPhase: id === sessionId ? phase : artifactsActive && sessionId ? 'loading' : 'idle',
    selectedKey, setSelectedKey, sharedVersion: shared?.version, busyKey, load:refresh, inspection, revert,
    loadOlder: id === sessionId ? loadOlder : undefined, loadingOlder: id === sessionId && phase === 'history',
    deliverables: id === sessionId ? items : [], isMultiFolder: folderCount > 1,
  };
}
