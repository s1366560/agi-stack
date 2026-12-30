import { draftEdit } from '../draftAccess';
import { useSyncExternalStore } from 'react';
import type { BotCapabilities } from '@agistack/bot-contracts/generated/BotCapabilities';
import type { LocalOperation, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { recoveryStore } from '../useRecoveryStore';

// Header and standalone view are separate documents. Only counters and a bounded availability flag cross
// between them, through the shared page SDK lifetime, never a task or message.
type Indicator = {unread:number; pending:number; state?:'offline'|'denied'} | null;
function counters() {
  let value:Indicator = null;
  const listeners = new Set<()=>void>();
  return {
    subscribe(listener:()=>void) { listeners.add(listener); return ()=>{ listeners.delete(listener); }; },
    read:()=>value,
    publish(unread:unknown,pending:unknown,availability?:unknown) {
      const state = availability === 'denied' || availability === 'offline' ? availability : undefined;
      if (state === 'denied' || (unread === null && pending === null)) {
        if (value?.state === state && (state || !value)) return;
        value = state ? {unread:0,pending:0,state} : null;
      }
      else if (typeof unread === 'number' && Number.isSafeInteger(unread) && unread >= 0 &&
          typeof pending === 'number' && Number.isSafeInteger(pending) && pending >= 0) {
        if (value?.pending === pending && value.unread === unread && value.state === state) return;
        value = state ? {unread,pending,state} : {unread,pending};
      } else return;
      listeners.forEach(listener=>listener());
    },
  };
}
const headers = new WeakMap<PluginUiSdk['routes'],ReturnType<typeof counters>>();
const empty = counters();
function channel(sdk:PluginUiSdk) {
  const current = headers.get(sdk.routes);
  if (current) return current;
  const created = counters();
  headers.set(sdk.routes,created);
  return created;
}
export function usePageIndicator(sdk:PluginUiSdk, enabled:boolean) {
  const status = enabled && sdk.execution ? channel(sdk) : empty;
  const indicator = useSyncExternalStore(status.subscribe,status.read);
  return enabled ? indicator : undefined;
}

function bounded(value:unknown, max:number):string {
  if (typeof value !== 'string' || value.length > max) throw Error();
  return value;
}

function operation(data:unknown, controls:boolean):LocalOperation {
  if (!data || typeof data !== 'object') throw Error();
  const entry = data as Record<string,unknown>;
  const id = bounded(entry.id,128);
  if (!id) throw Error();
  const kind = bounded(entry.kind,64);
  if (controls && kind === 'control') return {id,kind};
  if (controls || !['message','acp_message','workspace_message'].includes(kind)) throw Error();
  const value:LocalOperation = {id,kind,text:bounded(entry.text,262144)};
  if (entry.reply !== undefined) value.reply = bounded(entry.reply,256);
  if (entry.mentions !== undefined) {
    if (!Array.isArray(entry.mentions) || entry.mentions.length > 256) throw Error();
    value.mentions = entry.mentions.map(id=>bounded(id,256));
  }
  return value;
}

function owner(sdk:PluginUiSdk) {
  const principal = sdk.auth.getPrincipal();
  if (!principal?.tenant_id || !principal.user_id || !sdk.execution) return '';
  return JSON.stringify([principal.tenant_id,principal.user_id,principal.project_id ?? 'default']);
}

/** Publish only bounded unread/pending counters for an authorized leased view. */
export function pageIndicator(sdk:PluginUiSdk) {
  const principal = owner(sdk);
  return (unread:unknown,pending:unknown) => {
    if (!principal || principal !== owner(sdk)) throw Error();
    channel(sdk).publish(unread,pending);
  };
}

// Only injected by the shell for the retained page. No frame supplies its
// plugin, principal, IPC key or a desktop API name.
export function pageServices(sdk:PluginUiSdk, active:()=>boolean, modal:(open:boolean)=>void,
  changes?:(dirty:boolean)=>void) {
  let selection = false;
  const principal = owner(sdk);
  const current = () => !!principal && principal === owner(sdk);
  return async (method:string,[a,b,c,d,expected]:unknown[],gesture:boolean,lifetime?:AbortSignal) => {
    lifetime?.throwIfAborted();
    if (!current()) throw Error();
    switch (method) {
      case 'indicator': return channel(sdk).publish(a,b,c);
      case 'modal': if (typeof a === 'boolean') return modal(a); break;
      case 'changes': if (typeof a === 'boolean') return changes?.(a); break;
      case 'copyDiagnostic':
        if (active() && gesture && typeof a === 'string' && a.length <= 120 &&
            /^[A-Z0-9_]{1,80} (NET-[A-F0-9]{16}|[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12})$/.test(a)) {
          return navigator.clipboard.writeText(a);
        }
        break;
      case 'pickWorkspace': {
        if (!active() || !gesture || selection || !window.agistackDesktop?.pickWorkspace) break;
        selection = true;
        try {
          const permissions = await sdk.routes.fetch<BotCapabilities>('/capabilities',{cache:'no-store',signal:lifetime});
          if (!permissions.system_folders || !active() || !current() || lifetime?.aborted) return null;
          const result = await window.agistackDesktop.pickWorkspace();
          return !lifetime?.aborted && active() && current() ? result : null;
        } finally { selection = false; }
      }
      case 'recovery': {
        const scope = bounded(b,512);
        const controls = scope === 'controls';
        if (!controls && !/^(?:room|bot):[^\s\0]+$/.test(scope)) break;
        const store = recoveryStore(principal,sdk.pluginId,scope,false);
        if (a === 'load') {
          const result = await store.load();
          if (!current()) throw Error();
          return result;
        }
        if (a === 'draft' && !controls) {
          const text = bounded(c,262144);
          return expected === undefined ? store.saveDraft(text,draftEdit(d))
            : store.writeForm(text,draftEdit(d),bounded(expected,128));
        }
        if (a === 'clear' && !controls) return store.clearDraft(bounded(c,128));
        if (a === 'remember') return store.remember(operation(c,controls),typeof d === 'string' ? bounded(d,128) : d === true);
        if (a === 'forget' && c) return store.forget(bounded(c,128));
      }
    }
    throw Error('Unsupported page request');
  };
}
