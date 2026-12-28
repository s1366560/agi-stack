import { useEffect } from 'react';
import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { PlanDocumentDto } from '@agistack/plan-todo-contracts/generated/PlanDocumentDto';

type Version = [number, number];
const indexScope = (session:string) => JSON.stringify(['plan-index',session]);
const scope = (session:string,id:Version) => JSON.stringify(['plan',session,...id]);
const same = (a:Version,b:Version) => a[0]===b[0] && a[1]===b[1];
function versions(raw:string):Version[] {
  try {
    const list = JSON.parse(raw);
    if (Array.isArray(list)) return list.filter(id=>Array.isArray(id) && id.length===2 &&
      id.every(Number.isSafeInteger)).slice(0,2);
  } catch { /* No saved references. */ }
  return [];
}

// References contain no text or user-supplied scope. The SDK owns the account
// boundary, and the active session supplies every key, only after an authorized read.
export function usePlanDraft(sdk:PluginUiSdk,session:string|null,plan:PlanDocumentDto|null) {
  const active = session && plan?.status==='pending_approval' && plan.session_id===session ? session : null;
  const id:Version = [plan?.version ?? 0,plan?.updated_at_ms ?? 0];
  const draft = useLocalDraft(sdk,active ? scope(active,id) : null);
  const index = useLocalDraft(sdk,active ? indexScope(active) : null);
  const previous = versions(index.value).find(item=>!same(item,id));
  const old = useLocalDraft(sdk,active && previous ? scope(active,previous) : null);
  function remember(present:boolean) {
    const refs = previous ? [previous] : [];
    if (present) refs.unshift(id);
    const next = refs.length ? JSON.stringify(refs) : '';
    if (next!==index.value) index.setValue(next);
  }
  // Also index existing version-scoped drafts opened after an upgrade.
  useEffect(()=>{
    if (active && index.ready && draft.ready && draft.value && !index.value) remember(true);
  },[active,index.ready,draft.ready,draft.value,index.value]);
  return {
    ...draft, ready:draft.ready && index.ready,
    previous:active && previous && old.value ? {version:previous[0],text:old.value} : undefined,
    setValue(text:string) { draft.setValue(text); remember(!!text); },
    clear(revision:string) {
      if (!draft.isCurrent(revision)) return;
      draft.clear(revision);
      if (index.isCurrent(index.revision)) remember(false);
    },
  };
}
