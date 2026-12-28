import { translateLocal } from './locale';
import { useEffect, useMemo, useRef, useState } from 'react';
import type { AttachmentMetaDto } from '@agistack/plugin-contracts/generated/AttachmentMetaDto';
import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { DraftPort, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AgentPorts } from './ports';
import type { ResolveApprovalOutcome } from './askUserFeedback';
import { getSessionStoreResetEpoch } from './sessionStore';
import { checkFollowUp, sendFollowUp, type Request, type Result } from './followUp';

type Draft = {text:string; staged:AttachmentMetaDto[]};
type Props = {
  sdk:PluginUiSdk; session:string|null; created?:number; turn:number; preset:string|null;
  connected:boolean; turnState:string; approvals:PendingApprovalDto[]; pending:string[]; resolving:boolean; plan?:AgentPorts['planGate'];
  checkModel?:()=>Promise<boolean>; modelReady?:boolean;
  draft:Draft; canQueue:boolean; ready?:boolean; take:(draft:Draft)=>Draft|null;
  restore:(draft:Draft & {missing?:string[]},onSaved:()=>void)=>boolean;
  attachments:AttachmentMetaDto[]; locale:string;
};
type Phase = 'saving'|'waiting'|'claiming'|'sent'|'returning'|'draft'|'unknown';
type Entry = {
  phase:Phase; request:Request; revision:string; port:DraftPort; epoch:number;
  calls:Map<string,string>; version?:number; disconnected?:boolean; checking?:boolean;
};
const identity = (a:PendingApprovalDto)=>JSON.stringify([a.call_id,a.created_at_ms]);
const available = (entry:Entry) => entry.epoch === getSessionStoreResetEpoch();
const scopeOf = (p:Props)=>JSON.stringify(['queue',p.session,p.created]);
const remaining = (entry:Entry)=>Array.from(entry.calls.values()).filter(id=>!id).length;

function fromDisk(draft:string):Request|undefined {
  try {
    const r = JSON.parse(draft);
    if (typeof r?.text==='string' && typeof r.id==='string' && r.intent==='queue' &&
        Array.isArray(r.attachments) && r.attachments.every((id:unknown)=>typeof id==='string')) return r;
  } catch { /* A corrupt draft never authorizes dispatch. */ }
}

export function useApprovalQueue(props:Props) {
  const {session,created,sdk,locale,plan,approvals,pending,turn} = props;
  const latest = useRef(props);
  latest.current = props;
  const scope = scopeOf(props);
  const epoch=getSessionStoreResetEpoch();
  const entries = useMemo(()=>new Map<string,Entry>(),[epoch]);
  const [,rerender] = useState(0);
  const update = ()=>rerender(n=>n+1);
  const [failure,setFailure] = useState('');
  const [loaded,setLoaded] = useState('');
  const storage = useMemo(()=>{
    if (!session || !created) return;
    try { return sdk.drafts?.open(scope); } catch { return; }
  },[sdk.drafts,scope,session,created]);
  const entry = entries.get(scope);
  const mounted = useRef(true);
  useEffect(()=>{mounted.current=true; return ()=>{mounted.current=false;};},[]);
  const current = (item:Entry) => mounted.current && available(item) && scopeOf(latest.current)===scope;
  const failed = () => {
    setFailure(scope);
    update();
  };
  function retire(item:Entry) {
    if (entries.get(scope)===item) entries.delete(scope);
    void item.port.clearDraft?.(item.revision).catch(failed);
    update();
  }
  function restore(item:Entry) {
    const p = latest.current;
    if (!current(item) || item.phase!=='draft' || p.ready===false) return;
    const missing:string[]=[];
    const staged:AttachmentMetaDto[]=[];
    for (const id of item.request.attachments) {
      const meta=p.attachments.find(a=>a.id===id && a.session_id===p.session);
      if (meta) staged.push(meta);
      else missing.push(id);
    }
    p.restore({text:item.request.text, staged, ...(missing.length ? {missing} : {})},()=>retire(item));
  }
  async function change(item:Entry, next:'draft'|'sent') {
    const revision = next+'-'+crypto.randomUUID();
    try {
      await item.port.saveDraft(JSON.stringify(item.request),{revision},item.revision);
      item.revision = revision;
      item.phase = next;
      update();
      return true;
    } catch {
      // Another document may have withdrawn or claimed this exact request.
      entries.delete(scope);
      setLoaded('');
      failed();
      return false;
    }
  }
  async function withdraw(item:Entry) {
    if (!available(item) || !['waiting','unknown'].includes(item.phase)) return;
    item.phase = 'returning';
    update();
    await change(item,'draft');
  }
  function settle(item:Entry, result:Result) {
    if (entries.get(scope)!==item || !available(item)) return;
    if (result==='accepted') return retire(item);
    item.phase='unknown';
    if (result==='rejected') void withdraw(item);
    update();
  }
  async function release(item:Entry, parent?:string) {
    if (item.phase!=='waiting' || item.checking || !available(item) || remaining(item) || (item.version && !parent)) return;
    if (!current(item) || Date.now()>=item.request.expires) return withdraw(item);
    // A metadata check has not submitted any input. Keep the withdrawal
    // action and the on-disk waiting state until we can actually dispatch.
    const check = latest.current.checkModel;
    if (check) {
      item.checking = true;
      const ready = await check().catch(()=>false);
      item.checking = false;
      if (!current(item) || item.phase!=='waiting' || entries.get(scope)!==item) return;
      if (!ready || item.disconnected || !latest.current.connected || latest.current.modelReady===false ||
          Date.now()>=item.request.expires) return withdraw(item);
    }
    item.phase='claiming';
    update();
    if (!await change(item,'sent') || !available(item)) return;
    if (!current(item) || !latest.current.connected || latest.current.modelReady===false) {
      await change(item,'draft');
      return;
    }
    const request = parent ? {...item.request,turn:item.request.turn+1} : item.request;
    settle(item, await sendFollowUp(sdk,request,[...item.calls.values()],parent));
  }

  useEffect(()=>{
    let alive = true;
    setFailure('');
    if (!storage || entry) return;
    void storage.load().then(saved=>{
      if (!alive || entries.has(scope)) return;
      const request = fromDisk(saved.draft);
      const revision = saved.edit?.revision;
      if (request && revision && request.session===session && request.created===created) {
        // Persisted input is for recovery only. A restarted client never submits it.
        const item:Entry = {phase:revision.startsWith('sent-')?'unknown':'waiting',request,revision,
          port:storage,epoch:getSessionStoreResetEpoch(),calls:new Map()};
        entries.set(scope,item);
        if (item.phase==='unknown') void checkFollowUp(sdk,request).then(result=>settle(item,result));
        else void withdraw(item);
      }
      setLoaded(scope);
    }).catch(()=>{ if (alive) failed(); });
    return ()=>{alive=false;};
  },[storage,scope,entry,entries,loaded===scope]);

  const awaitingProofs = entry && remaining(entry);
  const expected = entry && entry.request.turn+(entry.version ? 1:0);
  const invalid = !!entry && (props.modelReady===false || entry.disconnected || !props.connected || turn>(expected ?? 0) ||
    (turn===expected && ['stopped','failed'].includes(props.turnState)) ||
    (entry.version===undefined && plan?.state==='pending_approval') ||
    approvals.some(a=>!entry.calls.has(identity(a))) ||
    pending.some(id=>![...entry.calls.keys()].some(key=>JSON.parse(key)[0]===id)) ||
    (entry.version!==undefined && !!plan && (plan.session!==session || plan.version!==entry.version ||
      plan.state==='rejected' || plan.dispatch==='failed' || plan.approved===false)));
  useEffect(()=>{
    if (!entry || entry.phase!=='waiting') return;
    if (invalid || Date.now()>=entry.request.expires || (entry.version && plan?.state==='approved' && !plan.dispatch)) {
      void withdraw(entry);
      return;
    }
    // A grant only releases its tool, not the next user turn. Keep the
    // queue retractable until the original turn actually finishes.
    if (expected===turn && props.turnState==='completed' && !awaitingProofs) {
      if (!entry.version) void release(entry);
      else if (plan?.approved && plan.operation && plan.dispatch==='dispatched') void release(entry,plan.operation);
    }
    const timer = window.setTimeout(()=>void withdraw(entry), Math.max(0,entry.request.expires-Date.now()));
    return ()=>window.clearTimeout(timer);
  },[entry,entry?.phase,invalid,plan?.state,plan?.approved,plan?.operation,plan?.dispatch,
      scope,expected,turn,props.turnState,awaitingProofs]);
  useEffect(()=>{
    if (entry?.phase==='draft') restore(entry);
  },[scope,entry,entry?.phase,props.attachments,props.ready]);
  useEffect(()=>{
    // A suspended queue stays bound to its original session in this window.
    // Disconnection invalidates the grant even if another session is open.
    if (!props.connected) {
      for (const item of entries.values()) if (item.phase==='waiting') item.disconnected=true;
    }
  },[entries,props.connected]);

  const tools = approvals.filter(a=>a.kind==='tool_approval' && a.session_id===session);
  const planOnly = !approvals.length && plan?.state==='pending_approval' && plan.session===session;
  const queueable = props.connected && !!session && !!created && !!turn && !props.resolving &&
    (planOnly || (!!tools.length && approvals.length===tools.length && plan?.state!=='pending_approval')) &&
    pending.every(id=>tools.some(a=>a.call_id===id));
  async function queue() {
    if (!queueable || !session || !created || !storage || entries.has(scope) || !props.canQueue) return;
    const draft=props.draft;
    const id=crypto.randomUUID();
    const request:Request={session,created,turn,preset:props.preset,intent:'queue',id,text:draft.text,
      attachments:draft.staged.map(a=>a.id),expires:Date.now()+15*60_000};
    const item:Entry={request,revision:'wait-'+id,phase:'saving',epoch:getSessionStoreResetEpoch(),port:storage,
      calls:new Map(tools.map(a=>[identity(a),''])),version:planOnly ? plan?.version : undefined};
    entries.set(scope,item);
    update();
    try {
      await storage.saveDraft(JSON.stringify(request),{revision:item.revision},'');
      if (!current(item) || !latest.current.connected || latest.current.resolving ||
          (item.version ? latest.current.plan?.version!==item.version :
            latest.current.approvals.length!==item.calls.size || latest.current.approvals.some(a=>!item.calls.has(identity(a)))) ||
          !props.take(draft)) return retire(item);
      item.phase='waiting';
      update();
    } catch {
      entries.delete(scope);
      failed();
    }
  }
  function decided(ap:PendingApprovalDto,decision:string,outcome:ResolveApprovalOutcome|void) {
    if (entry?.phase!=='waiting' || ap.session_id!==entry.request.session || !entry.calls.has(identity(ap))) return;
    if (!mounted.current || !available(entry) || !latest.current.connected ||
        (decision!=='approve_once' && decision!=='approve_session') ||
        outcome?.status!=='submitted' || !outcome.operationId) {
      void withdraw(entry);
      return;
    }
    entry.calls.set(identity(ap),outcome.operationId);
    update();
  }
  const unavailable = !storage || failure===scope;
  const notice = entry ? <div className="hitl-actions" role="status">
    <span>{entry.phase==='waiting' ? translateLocal('queue.waiting', locale)
      : entry.phase==='draft' ? translateLocal('queue.retained', locale)
      : entry.phase==='unknown' ? translateLocal('queue.unknown', locale)
      : translateLocal('queue.working', locale)}</span>
    {entry.request.text.length>100 ? <details>
      <summary>{entry.request.text.slice(0,100)}…</summary>
      <p style={{whiteSpace:'pre-wrap'}}>{entry.request.text}</p>
    </details> : <span className="delivery-preview">{entry.request.text}</span>}
    {!!entry.request.attachments.length && <span>{translateLocal('queue.attachments', locale)} · {entry.request.attachments.length}</span>}
    {entry.phase==='waiting' && <button type="button" className="btn sm" onClick={()=>void withdraw(entry)}>
      {translateLocal('queue.withdraw', locale)}</button>}
    {entry.phase==='draft' && <button type="button" className="btn sm"
      disabled={!!props.draft.text || !!props.draft.staged.length} onClick={()=>restore(entry)}>{translateLocal('queue.restore', locale)}</button>}
    {entry.phase==='unknown' && <button type="button" className="btn sm"
      onClick={()=>void checkFollowUp(sdk,entry.request).then(result=>settle(entry,result))}>{translateLocal('delivery.checkReceipt', locale)}</button>}
  </div> : queueable ? <div className="hitl-actions">
    <span>{unavailable ? translateLocal('queue.unavailable', locale)
      : translateLocal('queue.keepWriting', locale)}</span>
    {!unavailable && <button className="btn sm" type="button" disabled={!props.canQueue || loaded!==scope}
      onClick={()=>void queue()}>{translateLocal('queue.submit', locale)}</button>}
  </div> : null;
  return {notice,decided};
}
