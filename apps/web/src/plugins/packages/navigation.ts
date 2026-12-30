import { useCallback, useEffect, useState, useSyncExternalStore } from 'react';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import { isPlatformPrincipal } from '@/host/principalPermission';
import type { activeSession } from '@agistack/agent-runtime-ui/scope';
import type { workspaceScope } from '@agistack/dev-workspace-ui/runtime';
import type { RightbarOpen, RightbarTabProps } from '@agistack/plugin-ui-sdk';

export const changesView = 'agistack.deliverables:changes';

export function changesTab(path?: string, folderRoot?: string): RightbarOpen {
  return { entryId: changesView, params: path ? {path, ...(folderRoot ? {folderRoot} : {})} : undefined };
}

// A dock may persist its navigation parameters or reuse them on a generic
// reopen. Only give the layout a handle. Resolve that handle for the original
// review tab and revision, inside this session's host connection.
export function reviewRequests() {
  type Tab = Pick<RightbarTabProps,'id'|'revision'|'params'>;
  let current: {id:string;params:RightbarOpen['params'];tab?:string;revision?:number} | undefined;
  return {
    open(id:string, spec:RightbarOpen): RightbarOpen {
      if (spec.entryId !== changesView) return spec;
      current = spec.params?.path ? {id,params:spec.params} : undefined;
      return {...spec,params:current ? {reviewRequest:id} : {}};
    },
    resolve(entry:string, tab:Tab) {
      if (entry !== changesView) return tab.params;
      if (!current || tab.params?.reviewRequest !== current.id) return;
      current.tab ??= tab.id;
      current.revision ??= tab.revision;
      if (current.tab === tab.id && current.revision === tab.revision) return current.params;
    },
    close(entry:string, tab:string) {
      if (entry === changesView && current?.tab === tab) current = undefined;
    },
  };
}

export function fileResource(source: typeof workspaceScope | undefined, path: string, line?: number, folderRoot?: string, session?: typeof activeSession) {
  const summary = session?.getWorkspaceSummary?.();
  const roots = summary?.workspace_binding?.folders.map(f=>f.path) ??
    (summary?.workspace_root ? [summary.workspace_root] : undefined);
  return source?.fileResource?.(path, line, folderRoot, roots);
}

const noWorkspace = () => undefined;
const noSubscription = () => noWorkspace;

interface ChangesNavigation {
  profile:string;
  principal:PrincipalDto|null;
  page:boolean;
  sidebar:boolean;
  active:string;
  session:string|null;
  grants:string;
  openTab:(spec:RightbarOpen)=>boolean|undefined;
  navigate:(id:string)=>void;
  unavailable:()=>void;
  workspace?:typeof workspaceScope;
  sessions?:typeof activeSession;
}

// File hints belong only to the intended review. Never put a local path in the URL
// or expose it to another plugin, a later visit, or another user's session.
export function useChangesNavigation({page,sidebar,active,session,grants,openTab,navigate,unavailable,workspace,sessions,
  profile,principal}:ChangesNavigation) {
  const snapshot = useSyncExternalStore(workspace?.subscribe ?? noSubscription, workspace?.getSnapshot ?? noWorkspace);
  const local = profile === 'desktop' || profile === 'test';
  const readable = isPlatformPrincipal(principal) && (!local || principal?.tenant_id === 'default') &&
    !!snapshot && (snapshot.revision !== undefined || snapshot.folderCount > 0);
  const [hint,setHint] = useState<{session:string|null;grants:string;params:RightbarOpen['params']}>();
  const valid = readable && page && active === changesView && hint?.session === session && hint.grants === grants;
  useEffect(() => {
    setHint(previous => readable && page && active === changesView && previous?.session === session &&
      previous.grants === grants ? previous : undefined);
  }, [active,session,grants,page,readable]);
  const handleOpenChanges = useCallback((path?:string, folderRoot?:string) => {
    // The file browser defaults relative paths to the first folder. A review
    // must leave unqualified paths ambiguous until the current diff is known.
    const resolved = path && /^(?:[A-Za-z]:)?[\\/]/.test(path)
      ? fileResource(workspace,path,undefined,folderRoot,sessions)?.params : undefined;
    const spec = changesTab(typeof resolved?.path === 'string' ? resolved.path : path,
      typeof resolved?.folderRoot === 'string' ? resolved.folderRoot : folderRoot);
    if (sidebar && openTab(spec)) return;
    if (!page) return unavailable();
    setHint({session,grants,params:spec.params});
    navigate(changesView);
  }, [session,grants,page,sidebar,openTab,navigate,unavailable,workspace,sessions]);
  return {handleOpenChanges:readable && (page || sidebar) ? handleOpenChanges : undefined, params:valid ? hint.params : undefined};
}
