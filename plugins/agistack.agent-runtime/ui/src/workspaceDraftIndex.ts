import type { RecoveryStore } from '@agistack/plugin-ui-sdk';
import type { LocalSession } from './useWorkspaceDraft';

// Only the pointers live here. Composer bodies, copies and operations keep
// their own recovery records (including their independent edit revisions).
export interface DraftIndex {
  version: 2;
  active: string | null;
  drafts: LocalSession[];
}

function valid(d: LocalSession) {
  if (!d || !/^sess-[a-f0-9-]{36}$/.test(d.id) || !['plan','execute'].includes(d.mode) ||
      (d.preset !== null && typeof d.preset !== 'string')) return false;
  for (const env of [d.selection,d.prepared]) {
    if (!env) continue;
    if (typeof env.workspace_id !== 'string' || !env.workspace_id || !Number.isSafeInteger(env.revision) ||
        !Array.isArray(env.folders) || !env.folders.length ||
        !env.folders.every(f => typeof f.path === 'string' && typeof f.source_root === 'string')) return false;
  }
  return true;
}

function parse(value: string): DraftIndex {
  if (!value) return {version:2, active:null, drafts:[]};
  const parsed = JSON.parse(value);
  if (parsed?.version === undefined && valid(parsed)) return {version:2, active:parsed.id, drafts:[parsed]};
  if (parsed.version === 2 && Array.isArray(parsed.drafts) && parsed.drafts.every(valid)) {
    const ids = new Set(parsed.drafts.map((d:LocalSession)=>d.id));
    if (ids.size === parsed.drafts.length && (parsed.active === null || ids.has(parsed.active))) return parsed;
  }
  // Never replace an unreadable or newer index with an empty one.
  throw Error('Unsupported draft index');
}

export function replaceDraft(index: DraftIndex, before: LocalSession, next?: LocalSession): DraftIndex {
  const row = index.drafts.find(d => d.id === before.id);
  if (!row && !next) return index;
  if (JSON.stringify(row) !== JSON.stringify(before)) throw Error('Draft changed in another window');
  return {
    ...index,
    active: !next && index.active === before.id ? null : index.active,
    drafts: next ? index.drafts.map(d => d === row ? next : d) : index.drafts.filter(d => d !== row),
  };
}

type Change = (index: DraftIndex) => DraftIndex | Promise<DraftIndex>;

export function createDraftIndex(store: RecoveryStore) {
  let pending: Promise<unknown> = Promise.resolve();
  let cached: {index:DraftIndex; revision:string} | undefined;

  async function read() {
    const saved = await store.load();
    return {index:parse(saved.draft), revision:saved.edit?.revision ?? ''};
  }
  async function apply(live:()=>boolean, change?: Change) {
    const check = () => { if (!live()) throw Error('Draft owner changed'); };
    check();
    cached ??= await read();
    check();
    if (!change) return cached.index;
    for (let i=0; i<4; i++) {
      const before = cached;
      const index = await change(before.index);
      check();
      const data = JSON.stringify(index);
      if (data.length > 262144) throw Error('Draft index too large');
      const revision = crypto.randomUUID();
      try {
        await store.saveDraft(data, {revision}, before.revision);
        cached = {index,revision};
        return index;
      } catch (error) {
        check();
        const latest = await read();
        check();
        if (latest.revision === before.revision) throw error;
        cached = latest;
        // A lost acknowledgement may follow a successful write.
        if (latest.revision === revision) return latest.index;
      }
    }
    throw Error('Draft index busy');
  }

  return (change:Change | undefined, live:()=>boolean) => {
    const work = pending.then(() => apply(live, change));
    pending = work.catch(() => {});
    return work;
  };
}
