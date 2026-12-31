import { useEffect, useState } from 'react';
import type { PluginScope, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { MemoryGraphMessageKey } from './locale';

export type SelectedModel = {provider:string; model:string};
type Props = {
  sdk:PluginUiSdk; sessionId:string; project:string; busy:boolean; disabled:boolean;
  review:PluginScope['memoryReview'];
  tr:(key:MemoryGraphMessageKey, params?:Record<string,string|number>)=>string;
  submit:(model?:SelectedModel)=>void;
  check:()=>Promise<boolean>;
};

export function DistillationReview({sdk,sessionId,project,busy,disabled,review,tr,submit,check}:Props) {
  const [model,setModel]=useState<SelectedModel|null>();
  const [retry,setRetry]=useState(0);
  const [failed,setFailed]=useState(false);
  const [checked,setChecked]=useState(false);
  const [checking,setChecking]=useState(false);
  const shared=!!review;
  const pending=busy || review?.phase==='pending';
  const uncertain=review?.phase==='uncertain';
  useEffect(()=>{
    if (!shared || pending || uncertain) return;
    let active=true;
    setModel(undefined);
    void sdk.commands.execute<SelectedModel|null>('memory.model',{sessionId})
      .then(next=>{ if (active) setModel(next); },()=>{ if (active) setModel(null); });
    return ()=>{ active=false; };
  },[sdk,sessionId,shared,retry,pending,uncertain]);

  function command(name:string) {
    setFailed(false);
    void sdk.commands.execute(name,{sessionId}).catch(()=>setFailed(true));
  }

  return <section className="card" aria-label={tr('memory.review')}>
    <strong>{tr('memory.source',{session:sessionId})}</strong>
    <span>{tr('memory.destination',{project})}</span>
    {shared && !uncertain && !pending && (model
      ? <span>{tr('memory.model',{model:model.provider+' / '+model.model})}</span>
      : model===undefined ? <span role="status">{tr('memory.checkingModel')}</span>
      : <div className="memory-retry"><span role="status">{tr('memory.noModel')}</span>
        <button className="btn sm" onClick={()=>setRetry(x=>x+1)}>{tr('memory.refresh')}</button></div>)}
    {!shared && <span>{tr('memory.legacyModel')}</span>}
    {pending && <span role="status">{tr('memory.distilling')}</span>}
    {uncertain && <span role="alert">{tr('memory.distillUnconfirmed')}</span>}
    {failed && <span role="alert">{tr('memory.unavailable')}</span>}
    <div style={{display:'flex',gap:8,flexWrap:'wrap'}}>
      {uncertain ? checked
        ? <button className="btn" onClick={()=>command('memory.checked')}>{tr('memory.checked')}</button>
        : <button className="btn" disabled={checking} onClick={async()=>{
          setChecking(true);
          setChecked(await check());
          setChecking(false);
        }}>{tr('memory.refresh')}</button>
        : (!shared || model) && <button type="button" className="btn primary" disabled={disabled || pending}
          onClick={()=>{ setChecked(false); submit(model ?? undefined); }}>{tr('memory.distillActiveSession')}</button>}
      {review?.canReturn && <button type="button" className="btn" onClick={()=>command('memory.audit')}>
        {tr('memory.audit')}
      </button>}
    </div>
  </section>;
}
