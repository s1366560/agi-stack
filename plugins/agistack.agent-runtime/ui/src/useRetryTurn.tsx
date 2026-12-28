import { translateLocal } from './locale';
import { useMemo, useReducer } from 'react';
import { getSessionStoreResetEpoch } from './sessionStore';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { checkFollowUp, sendFollowUp, type Request, type Result } from './followUp';

export function useRetryTurn(sdk:PluginUiSdk,session:string|null,created:number|undefined,turn:number,
  preset:string|null,blocked:boolean,locale:string,checkModel?:()=>Promise<boolean>) {
  const epoch=getSessionStoreResetEpoch();
  const operations=useMemo(()=>new Map<string,{request:Request;state:Result|'pending'}>(),[epoch]);
  const [,update]=useReducer((n:number)=>n+1,0);
  const key=JSON.stringify([session,created]);
  const current=operations.get(key);
  const clear=()=>{operations.delete(key);update();};
  async function run(request:Request,check=false) {
    const active=operations.get(key);
    if (active?.state==='pending' || (active?.state==='unknown' && !check) ||
        (check && active?.request.id!==request.id) || epoch!==getSessionStoreResetEpoch()) return;
    operations.set(key,{request,state:'pending'});
    update();
    if (!check && checkModel && !await checkModel()) return clear();
    const state=check ? await checkFollowUp(sdk,request) : await sendFollowUp(sdk,request);
    if (state==='accepted') return clear();
    operations.set(key,{request,state});
    update();
  }
  const submit=(intent:'rewrite'|'retry',text:string,attachments:string[]=[])=>{
    if (!session || !created || !turn || blocked || current?.state==='unknown') return;
    void run({id:crypto.randomUUID(),session,created,turn,preset,text,attachments,
      intent,expires:Date.now()+120000});
  };
  const canStart=!blocked && session && created && turn && current?.state!=='pending' && current?.state!=='unknown';
  return {
    retry:canStart ? (prompt:string,ids?:string[])=>submit('retry',prompt,ids) : undefined,
    rewrite:canStart ? (reply:string)=>submit('rewrite',
      translateLocal('retry.instruction', locale)+
      '\n'+JSON.stringify(reply)) : undefined,
    notice:current && <div className="hitl-actions" role="status">
      {current.state==='pending' ? translateLocal('retry.submitting', locale) :
        current.state==='unknown' ? translateLocal('queue.unknown', locale) :
        translateLocal('retry.rejected', locale)}
      {current.state==='unknown' && <button type="button" className="btn sm" onClick={()=>void run(current.request,true)}>
        {translateLocal('delivery.checkReceipt', locale)}</button>}
      {current.state==='rejected' && <button type="button" className="btn sm" onClick={clear}>
        {translateLocal('retry.dismiss', locale)}</button>}
    </div>,
  };
}
