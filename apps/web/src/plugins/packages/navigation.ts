import { useCallback, useEffect, useState } from 'react';
import type { activeSession } from '@agistack/agent-runtime-ui/scope';
import type { workspaceScope } from '@agistack/dev-workspace-ui/runtime';
import type { RightbarOpen } from '@agistack/plugin-ui-sdk';

export const changesView = 'agistack.deliverables:changes';

export function changesTab(path?: string, folderRoot?: string): RightbarOpen {
  return { entryId: changesView, params: path ? {path, ...(folderRoot ? {folderRoot} : {})} : undefined };
}

export function fileResource(source: typeof workspaceScope | undefined, path: string, line?: number, folderRoot?: string, session?: typeof activeSession) {
  const summary = session?.getWorkspaceSummary?.();
  const roots = summary?.workspace_binding?.folders.map(f=>f.path) ??
    (summary?.workspace_root ? [summary.workspace_root] : undefined);
  return source?.fileResource?.(path, line, folderRoot, roots);
}

interface ChangesNavigation {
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
export function useChangesNavigation({page,sidebar,active,session,grants,openTab,navigate,unavailable,workspace,sessions}:ChangesNavigation) {
  const [hint,setHint] = useState<{session:string|null;grants:string;params:RightbarOpen['params']}>();
  const valid = page && active === changesView && hint?.session === session && hint.grants === grants;
  useEffect(() => {
    setHint(previous => page && active === changesView && previous?.session === session &&
      previous.grants === grants ? previous : undefined);
  }, [active,session,grants,page]);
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
  return {handleOpenChanges:page || sidebar ? handleOpenChanges : undefined, params:valid ? hint.params : undefined};
}
