import { registerRestartGuard,updateRecoveryRisk } from './desktopRestart';
import type { LocalRecovery, LocalOperation, DraftEdit } from '@agistack/plugin-ui-sdk';
import { storageReporter } from './notifications/storage';

const empty = (): LocalRecovery => ({ draft: '', operations: [] });
type Edit = {draft:string; edit?:DraftEdit};
type Update = (Edit | {clearDraft:string} | { put: LocalOperation; clearMatchingDraft: boolean | string } | { remove: string }) & {expectedRevision?: string};
const drafts = new Map<string, Edit>();
const observers = new Map<string, Set<(id: string) => void>>();
const pending = new Map<string, Promise<unknown>>();
let database: Promise<IDBDatabase> | undefined;

function openDb(): Promise<IDBDatabase> {
  return database ??= new Promise((resolve, reject) => {
    const req = indexedDB.open('agistack-user-recovery', 1);
    req.onupgradeneeded = () => req.result.createObjectStore('drafts');
    req.onsuccess = () => {
      const db = req.result;
      db.onversionchange = () => { db.close(); database = undefined; };
      resolve(db);
    };
    req.onerror = () => reject(req.error);
    req.onblocked = () => reject(new Error('storage busy'));
  });
}
function matches(current:Edit, change:Update) {
  if ('clearDraft' in change) return (current.edit?.revision ?? '') === change.clearDraft;
  if (!('put' in change)) return false;
  if (typeof change.clearMatchingDraft === 'string') return current.edit?.revision === change.clearMatchingDraft;
  // Older clients can only consume unversioned drafts.
  return !current.edit && change.clearMatchingDraft && change.put.text !== undefined &&
    current.draft.trim() === change.put.text.trim();
}
function update(current: LocalRecovery, change?: Update): LocalRecovery {
  if (!change) return current;
  if ('draft' in change) return {draft:change.draft, ...(change.edit && {edit:change.edit}),operations:current.operations};
  let operations = current.operations;
  if (!('clearDraft' in change)) {
    const id = 'put' in change ? change.put.id : change.remove;
    operations = operations.filter(op => op.id !== id);
    if ('put' in change) operations.push(change.put);
  }
  return matches(current,change) ? { draft:'', operations } : {...current, operations};
}
async function transact(key: string, change?: Update): Promise<LocalRecovery> {
  if (window.agistackDesktop?.recovery) {
    return window.agistackDesktop.recovery(key, change);
  }
  if (!globalThis.indexedDB) throw new Error('storage unavailable');
  const db = await openDb();
  return new Promise((resolve, reject) => {
    const tx = db.transaction('drafts', change ? 'readwrite' : 'readonly');
    const entries = tx.objectStore('drafts');
    const read = entries.get(key);
    let next: LocalRecovery;
    read.onsuccess = () => {
      const current:LocalRecovery = read.result ?? empty();
      if (change?.expectedRevision !== undefined && (current.edit?.revision ?? '') !== change.expectedRevision) {
        next = {...current,conflict:true} as LocalRecovery;
        return;
      }
      next = update(current, change);
      if (change) {
        if (next.operations.length || next.draft || next.edit?.attachmentIds?.length) entries.put(next, key);
        else entries.delete(key);
      }
    };
    tx.oncomplete = () => resolve(next);
    tx.onabort = tx.onerror = () => reject(tx.error);
  });
}

export function recoveryStore(owner: string, plugin: string, session: string, scoped = true) {
  const key = JSON.stringify([owner, plugin, session]);
  const report = storageReporter(owner, plugin, session, scoped);
  async function apply(change?: Update | { rejectedDraft: true }) {
    const receipt = !!change && 'put' in change;
    const failed = () => {
      if (owner && session && change && 'draft' in change && change.expectedRevision === undefined) drafts.set(key, change);
      if (receipt || (owner && session)) report(receipt, true);
      return {saved: false, data: {draft: '', ...drafts.get(key), operations: [] as LocalOperation[]}};
    };
    if (!owner || !session) return failed();
    const task = (pending.get(key) ?? Promise.resolve()).then(async () => {
      // Preserve write ordering without retaining an over-limit draft in
      // either the IPC queue or the volatile fallback.
      if (change && 'rejectedDraft' in change) return failed();
      try {
        // Never manufacture or queue a submission receipt in volatile storage.
        // Retry the real store on every interaction, including after an IPC failure.
        const data = await transact(key, change);
        if (window.agistackDesktop && plugin==='agistack.agent-runtime') updateRecoveryRisk(owner,session,data);
        if ('conflict' in data) {
          if (change && 'draft' in change && change.edit?.revision !== change.expectedRevision) report(false, true);
          return {saved:false,data};
        }
        if (change && 'put' in change && !data.operations.some(op => op.id === change.put.id)) return failed();
        const volatile = drafts.get(key);
        if (change && ('draft' in change || (volatile && matches(volatile,change)))) drafts.delete(key);
        if (receipt) report(true, false);
        if (!drafts.has(key)) report(false, false);
        return {saved:true, data: drafts.has(key) ? {...data, ...drafts.get(key)!} : data};
      } catch {
        database = undefined;
        return failed();
      }
    });
    const stop=change && window.agistackDesktop ? registerRestartGuard('saving',()=> 'busy') : undefined;
    pending.set(key, task);
    try { return await task; }
    finally { stop?.(); if (pending.get(key) === task) pending.delete(key); }
  }
  return {
    load: async () => (await apply()).data,
    saveDraft: async (draft: string, edit?: DraftEdit, expectedRevision?: string) => {
      const result = await apply({draft, ...(edit && {edit}), ...(expectedRevision !== undefined && {expectedRevision})});
      // Selection-only updates are best effort. A conditional body write
      // must tell its caller that the current revision was not persisted.
      if (!result.saved && expectedRevision !== undefined && edit?.revision !== expectedRevision) {
        throw Error('Draft write unconfirmed');
      }
    },
    clearDraft: async (revision: string) => { await apply({clearDraft:revision}); },
    writeForm: async (draft:string, edit?:DraftEdit, expectedRevision?:string) => {
      const change = {draft,edit,expectedRevision};
      if (!(await apply(change)).saved) throw Error('Draft write unconfirmed');
    },
    clearForm: async (revision:string) => {
      if (!(await apply({clearDraft:revision,expectedRevision:revision})).saved) throw Error('Draft changed');
    },
    rejectDraft: async () => { await apply({rejectedDraft:true}); },
    remember: async (put: LocalOperation, clearMatchingDraft: boolean | string = false) =>
      (await apply({put,clearMatchingDraft})).saved,
    onForget: (callback: (id: string) => void) => {
      const listeners = observers.get(key) ?? new Set();
      observers.set(key,listeners);
      listeners.add(callback);
      return () => {
        listeners.delete(callback);
        if (!listeners.size) observers.delete(key);
      };
    },
    forget: async (remove: string) => {
      observers.get(key)?.forEach(listener => listener(remove));
      return (await apply({remove})).saved;
    },
  };
}
