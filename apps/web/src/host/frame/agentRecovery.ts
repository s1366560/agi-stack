import { draftEdit } from '../draftAccess';
import type { LocalOperation,PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { recoveryStore } from '../useRecoveryStore';

const maxTextLength=262144;

function bounded(value:unknown,limit:number):string {
  if (typeof value!=='string' || value.length>limit) throw Error('Invalid recovery field');
  return value;
}

function operation(input:unknown):LocalOperation {
  const data=input as LocalOperation;
  if (!data?.id || !['approval','send','steer','cancel','remote'].includes(data.kind)) throw Error();
  const out:LocalOperation={id:bounded(data.id,128),kind:data.kind};
  if (data.turn!==undefined) {
    if (!Number.isSafeInteger(data.turn) || data.turn<0) throw Error();
    out.turn=data.turn;
  }
  if (data.kind==='approval') return out;
  if (data.text!==undefined) out.text=bounded(data.text,maxTextLength);
  if (data.attachmentIds!==undefined) {
    if (!Array.isArray(data.attachmentIds) || data.attachmentIds.length>256) throw Error();
    out.attachmentIds=data.attachmentIds.map(id=>bounded(id,256));
  }
  if (data.preset!==undefined) out.preset=data.preset===null?null:bounded(data.preset,256);
  return out;
}

// A sandboxed editor sees its own body as active even when focus is in
// another frame or the host shell. Never persist a transient focus decision.
async function loadDraft(store: ReturnType<typeof recoveryStore>, visible: boolean) {
  const mayFocus = visible && document.activeElement === document.body;
  const saved = await store.load();
  if (!saved.edit?.focused || (mayFocus && document.activeElement === document.body)) return saved;
  return {...saved,edit:{...saved.edit,focused:false}};
}

export function agentRecovery(sdk:PluginUiSdk,[method,session,data,clear,expected]:unknown[],visible = true) {
  const p=sdk.auth.getPrincipal();
  if (!p?.tenant_id || !p.user_id || sdk.pluginId!=='agistack.agent-runtime') throw Error();
  const owner=JSON.stringify([p.tenant_id,p.user_id,p.project_id??'default']);
  const key=bounded(session,512);
  const store=recoveryStore(owner,sdk.pluginId,key,true);
  switch (method) {
    case 'load':return loadDraft(store, visible);
    case 'draft':
      if (typeof data!=='string') throw Error('Invalid draft');
      if (data.length>maxTextLength) return store.rejectDraft();
      return store.saveDraft(data,draftEdit(clear),expected === undefined ? undefined : bounded(expected,128));
    case 'clear':return store.clearDraft(bounded(data,128));
    case 'remember': {
      const op=operation(data);
      return store.remember(op,op.kind==='approval'?false:typeof clear === 'string' ? bounded(clear,128) : clear===true);
    }
    case 'forget':return store.forget(bounded(data,128));
    default:throw Error('Unknown recovery method');
  }
}
