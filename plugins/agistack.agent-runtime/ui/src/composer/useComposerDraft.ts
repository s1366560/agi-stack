import { useEffect, useRef, useState } from 'react';
import type { DraftEdit, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AttachmentMetaDto } from '@agistack/plugin-contracts/generated/AttachmentMetaDto';
import type { UploadAttachmentRequest } from '@agistack/plugin-contracts/generated/UploadAttachmentRequest';
import { useRecoveryStore } from '../recovery';
import { translateLocal } from '../locale';
import { getSessionStoreResetEpoch, useSessionStore } from '../sessionStore';

interface Draft {
  text: string;
  revision: number;
  textRevision: number;
  edit?: DraftEdit;
  failed: string[];
  missing: string[];
  pending: string[];
  original?: Draft;
  staged: AttachmentMetaDto[];
  uploading: boolean;
  sending: boolean;
  error: string | null;
}
const empty: Draft = {
  text: '', revision: 0, textRevision:0, failed: [], missing: [], pending: [], staged: [], uploading: false, sending: false, error: null,
};

interface StagedFile {
  key: string;
  file: File;
  url: string;
}

class UploadError extends Error {}

function release(files: Map<string, StagedFile>, id: string) {
  const entry = files.get(id);
  if (entry?.url) URL.revokeObjectURL(entry.url);
  files.delete(id);
}

function readFile(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = typeof reader.result === 'string' ? reader.result : '';
      resolve(result.slice(result.indexOf(',') + 1));
    };
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

/** Text uses the recovery store. Staged files remain local to the session until sent. */
export function useComposerDraft(
  sid: string | null, routes: PluginUiSdk['routes'], locale: string, draftKey?: string,
) {
  const key = sid ?? draftKey ?? '';
  const local = useRecoveryStore(key);
  const copies = useRecoveryStore('copy:' + key);
  const drafts = useRef(new Map<string,Draft>());
  const read = () => drafts.current.get(key) ?? empty;
  const current = read();
  const [, refresh] = useState(0);
  const files = useRef(new Map<string, StagedFile>());
  const jobs = useRef(new Map<string,Promise<void>>());
  const epoch = getSessionStoreResetEpoch();
  const available = useSessionStore(s => s.attachmentsBySession[key]);
  const port = (d:Draft) => d.original ? copies : local;
  function warnIfCurrent(revision:string) {
    if (read().edit?.revision === revision) patch({error:locale.startsWith('zh')
      ? '此草稿未保存。请先复制内容，再核对其他窗口。'
      : 'Draft not saved. Copy your changes before checking other windows.'});
  }
  function patch(changes:Partial<Draft>, save = false) {
    if (epoch !== getSessionStoreResetEpoch()) return;
    const result = {...read(), ...changes};
    if (save) {
      result.revision++;
      const ids = [...result.staged.map(a => a.id), ...result.missing];
      if (!result.text && !ids.length) {
        // Removing an empty record leaves no revision, even if a delivery
        // receipt keeps the session's storage row alive.
        discardVersion(result);
        result.edit = undefined;
      } else {
        const previous = result.edit?.revision ?? '';
        const revision = crypto.randomUUID();
        result.edit = {...result.edit, revision, attachmentIds:ids};
        void port(result).saveDraft(result.text,result.edit,previous).catch(()=>warnIfCurrent(revision));
      }
    }
    drafts.current.set(key,result);
    refresh(n => n+1);
  }

  useEffect(() => {
    const staged = files.current;
    const pending = jobs.current;
    const entries = drafts.current;
    let generation = getSessionStoreResetEpoch();
    const dispose = useSessionStore.subscribe((next,prev) => {
      const reset = generation !== getSessionStoreResetEpoch();
      generation = getSessionStoreResetEpoch();
      if (!reset && next.sessions === prev.sessions) return;
      const gone = (id:string) => reset || (prev.sessions.includes(id) && !next.sessions.includes(id));
      for (const [id, item] of staged) if (gone(item.key)) release(staged,id);
      for (const id of entries.keys()) if (gone(id)) {
        entries.delete(id);
        pending.delete(id);
      }
      refresh(n => n+1);
    });
    return () => {
      dispose();
      pending.clear();
      for (const id of staged.keys()) release(staged,id);
    };
  }, []);

  const needsRecovery = !!key && !current.revision;
  useEffect(() => {
    if (!needsRecovery) return;
    let active = true;
    const atStart = document.activeElement;
    const recover = (saved:Awaited<ReturnType<typeof local.load>>):Draft => ({
      ...empty,text:saved.draft,revision:1,missing:saved.edit?.attachmentIds ?? [],
      edit:saved.edit && {...saved.edit,focused:saved.edit.focused && atStart === document.body &&
        document.activeElement === document.body},
    });
    void Promise.all([local.load(),copies.load()]).then(([saved,copy]) => {
      if (!active || epoch !== getSessionStoreResetEpoch() || read().revision) return;
      const original = recover(saved);
      patch(copy.draft || copy.edit?.attachmentIds?.length ? {...recover(copy),original} : original);
    }).catch(() => {});
    return () => { active=false; };
  }, [local,copies,key,needsRecovery,epoch]);

  useEffect(() => {
    if (!available?.length || !current.missing.length) return;
    const ids = new Set(current.missing);
    const restored = available.filter(a => a.session_id === key && ids.delete(a.id));
    if (read() === current && restored.length)
      patch({staged:[...current.staged,...restored],missing:[...ids]});
  }, [available,current,key]);

  function setDraft(text:string) { patch({text,textRevision:read().textRevision+1},true); }
  function saveSelection(start:number,end:number,focused:boolean) {
    const d = read();
    if (epoch!==getSessionStoreResetEpoch() || !d.text || !d.edit || d.edit.selection?.[0] === start &&
      d.edit.selection[1] === end && d.edit.focused === focused) return;
    const edit:DraftEdit = {...d.edit,selection:[start,end],focused};
    drafts.current.set(key,{...d,edit});
    // A blur from a stale window must never put its older text back.
    void port(d).saveDraft(d.text,edit,d.edit.revision).catch(()=>{});
  }
  function discardVersion(d:Draft) {
    if (port(d).clearDraft) void port(d).clearDraft?.(d.edit?.revision ?? '');
    else void port(d).saveDraft('');
  }
  function editCopy(text:string,ids:readonly string[]=[]) {
    const d=read();
    if (d.original || d.sending || d.uploading) return;
    const missing = new Set(ids);
    const staged = (available ?? []).filter(a=>a.session_id === key && missing.delete(a.id));
    patch({...empty,text,edit:undefined,staged,missing:[...missing],original:d},true);
  }
  function cancelCopy() {
    const d=read();
    if (!d.original || d.sending) return;
    for (const a of d.staged) release(files.current,a.id);
    discardVersion(d);
    patch({...d.original,original:undefined,edit:d.original.edit});
  }
  type Snapshot = {text:string;staged:AttachmentMetaDto[]};
  function takeDraft(expected?:Snapshot) {
    const d=read();
    if (d.original || d.uploading || d.sending || d.failed.length || d.missing.length ||
        d.staged.some(a=>a.id.startsWith('local-')) ||
        (expected && (d.revision!==current.revision || d.edit?.revision!==current.edit?.revision ||
          d.text !== expected.text || d.staged.length!==expected.staged.length ||
          d.staged.some((a,i)=>a.id!==expected.staged[i].id)))) return null;
    discardVersion(d);
    patch({...empty,revision:d.revision+1,edit:undefined});
    return {text:d.text,staged:d.staged};
  }
  function restoreDraft(snapshot:Snapshot & {missing?:string[]}, onSaved?:()=>void) {
    const d=read();
    if (!d.revision || d.text || d.original || d.staged.length || d.missing.length || d.sending || d.uploading || d.failed.length ||
        snapshot.staged.some(a=>a.session_id !== key)) return false;
    const restored = {...d,text:snapshot.text,staged:snapshot.staged,missing:snapshot.missing ?? [],
      revision:d.revision+1,textRevision:d.textRevision+1,
      edit:{revision:crypto.randomUUID(),attachmentIds:[...snapshot.staged.map(a=>a.id),...(snapshot.missing ?? [])]}};
    patch(restored);
    // Keep the independently saved queue until the composer write succeeds.
    void local.saveDraft(restored.text,restored.edit,d.edit?.revision ?? '').then(()=>local.load()).then(saved=>{
      if (saved.edit?.revision===restored.edit.revision) onSaved?.();
    }).catch(()=>warnIfCurrent(restored.edit.revision));
    return true;
  }
  function removeAttachment(id:string) {
    const d=read();
    if (d.sending) return;
    if (files.current.get(id)?.key === key) release(files.current,id);
    const pending=d.pending.filter(i=>i!==id);
    patch({pending,uploading:!!pending.length,failed:d.failed.filter(i=>i!==id),
      missing:d.missing.filter(i=>i!==id), staged:d.staged.filter(a=>a.id!==id)},true);
  }

  const upload = async (file: File, live: () => boolean) => {
    const body: UploadAttachmentRequest = {
      session_id: key, filename: file.name,
      mime_type: file.type || 'application/octet-stream', data_base64: await readFile(file),
    };
    if (!live()) throw new UploadError();
    const meta = await routes.fetch<AttachmentMetaDto>(
      '/sessions/' + encodeURIComponent(key) + '/attachments',
      { method: 'POST', body: JSON.stringify(body) },
    );
    if (!live() || meta.session_id !== key || !meta.id || meta.id.startsWith('local-')) throw new UploadError();
    const store = useSessionStore.getState();
    const attachments = store.attachmentsBySession[key] ?? [];
    if (!attachments.some(a => a.id === meta.id)) store.setSessionAttachments(key, [...attachments, meta]);
    return meta;
  };

  function enqueue(ids:string[]) {
    const d=read();
    patch({pending:[...d.pending,...ids],uploading:true,error:null,failed:d.failed.filter(i=>!ids.includes(i))});
    const job = (jobs.current.get(key) ?? Promise.resolve()).then(async () => {
      for (const id of ids) {
        const entry=files.current.get(id);
        if (!entry) continue;
        const live=()=>epoch === getSessionStoreResetEpoch() && files.current.get(id) === entry;
        try {
          const meta=await upload(entry.file,live);
          if (!live()) continue;
          patch({staged:read().staged.map(a=>a.id===id ? meta : a)},true);
          release(files.current,id);
        } catch {
          if (live()) patch({failed:[...read().failed,id]});
        } finally {
          if (read().pending.includes(id)) {
            const pending=read().pending.filter(i=>i!==id);
            patch({pending,uploading:!!pending.length});
          }
        }
      }
    });
    jobs.current.set(key,job);
    return job.finally(()=>{if (jobs.current.get(key)===job) jobs.current.delete(key);});
  }
  async function attachFiles(incoming:FileList|null) {
    if (!key || !incoming?.length || read().sending) return;
    const added = Array.from(incoming,file => {
      const id='local-'+crypto.randomUUID();
      const url=file.type.startsWith('image/') ? URL.createObjectURL?.(file) ?? '' : '';
      files.current.set(id,{key,file,url});
      return {id,session_id:key,filename:file.name,mime_type:file.type || 'application/octet-stream',
        byte_size:file.size,sha256:'',created_at_ms:Date.now(),url};
    });
    patch({staged:[...read().staged,...added]},true);
    if (sid) await enqueue(added.map(a=>a.id));
  }
  async function retryAttachment(id:string) {
    if (!read().sending && read().failed.includes(id)) await enqueue([id]);
  }
  async function uploadStaged(sessionId:string,ids:string[]) {
    if (!key || sessionId!==key) throw new UploadError();
    const result:string[]=[];
    for (const id of ids) {
      if (!id.startsWith('local-')) { result.push(id); continue; }
      const entry=files.current.get(id);
      if (!entry || entry.key!==key) throw new UploadError();
      const live=()=>epoch===getSessionStoreResetEpoch() && files.current.get(id)===entry;
      const meta=await upload(entry.file,live).catch(()=>{throw new UploadError();});
      if (!live()) throw new UploadError();
      patch({staged:read().staged.map(a=>a.id===id ? meta : a)},true);
      release(files.current,id);
      result.push(meta.id);
    }
    return result;
  }
  async function send(submit:()=>void|Promise<boolean|void>,onAccepted:()=>void) {
    const d=read();
    if (d.sending || d.uploading || d.failed.length || d.missing.length || d.revision!==current.revision) return;
    patch({sending:true,error:null});
    try {
      if (await submit()===false || epoch!==getSessionStoreResetEpoch() || !read().sending) return;
      const latest=read();
      for (const a of latest.staged) release(files.current,a.id);
      if (latest.textRevision===d.textRevision) {
        discardVersion(latest);
        const restored=d.original ?? {...empty,revision:latest.revision+1};
        patch({...restored,original:undefined,edit:restored.edit});
      } else patch({staged:[]},true);
      if (useSessionStore.getState().activeSessionId===key) onAccepted();
    } catch (error) {
      patch({error:translateLocal(error instanceof UploadError?'composer.uploadFailed':'composer.sendFailed',locale)});
    } finally {
      if (read().sending) patch({sending:false});
    }
  }
  return {...current,setDraft,saveSelection,editCopy,cancelCopy,takeDraft,restoreDraft,
    attachFiles,removeAttachment,retryAttachment,uploadStaged,send};
}
