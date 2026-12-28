import type { DraftAccess, DraftEdit, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { recoveryStore } from './useRecoveryStore';

export function draftEdit(raw: unknown): DraftEdit | undefined {
  if (raw === undefined) return;
  const data = raw as DraftEdit;
  if (!data || typeof data.revision !== 'string' || !data.revision || data.revision.length > 128) throw Error();
  const out: DraftEdit = {revision:data.revision};
  if (data.selection) {
    if (!Array.isArray(data.selection) || data.selection.length !== 2 ||
      !data.selection.every(n => Number.isInteger(n) && n >= 0 && n <= 262144)) throw Error();
    out.selection = [data.selection[0], data.selection[1]];
  }
  if (typeof data.focused === 'boolean') out.focused = data.focused;
  if (data.attachmentIds) {
    if (!Array.isArray(data.attachmentIds) || data.attachmentIds.length > 256 ||
      !data.attachmentIds.every(id => typeof id === 'string' && id.length <= 256)) throw Error();
    out.attachmentIds = [...data.attachmentIds];
  }
  return out;
}

export function draftAccess(sdk: Pick<PluginUiSdk,'auth'|'pluginId'>): DraftAccess {
  const identity = () => {
    const p = sdk.auth.getPrincipal();
    return p?.tenant_id && p.user_id ? JSON.stringify([p.tenant_id,p.user_id,p.project_id ?? 'default']) : '';
  };
  const owner = identity();
  return { open(scope) {
    if (typeof scope !== 'string' || !scope || scope.length > 507 || !owner) throw Error('Invalid draft scope');
    const store = recoveryStore(owner,sdk.pluginId,'form:'+scope,false);
    function check() { if (identity() !== owner) throw Error('Account changed'); }
    return {
      async load() {
        check();
        const {draft,edit} = await store.load();
        check();
        return {draft,edit,operations:[]};
      },
      async saveDraft(text,edit,expected) {
        check();
        if (typeof text !== 'string') throw Error();
        if (text.length > 262144) {
          await store.rejectDraft();
          throw Error('Draft too long');
        }
        if (expected !== undefined && (typeof expected!=='string' || expected.length>128)) throw Error();
        await store.writeForm(text,draftEdit(edit),expected);
      },
      async clearDraft(revision) {
        check();
        if (typeof revision !== 'string' || revision.length > 128) throw Error();
        await store.clearForm(revision);
      },
    };
  }};
}
