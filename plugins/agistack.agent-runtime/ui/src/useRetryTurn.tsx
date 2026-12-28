import { useMemo, useReducer } from 'react';
import { getSessionStoreResetEpoch } from './sessionStore';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { checkFollowUp, sendFollowUp, type Request, type Result } from './followUp';

export function useRetryTurn(sdk:PluginUiSdk,session:string|null,created:number|undefined,turn:number,
  preset:string|null,blocked:boolean,zh:boolean,checkModel?:()=>Promise<boolean>) {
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
      (zh?'仅根据以下已有结果重写回答，不执行任务。':'Rewrite the following answer using only the existing result.')+
      '\n'+JSON.stringify(reply)) : undefined,
    notice:current && <div className="hitl-actions" role="status">
      {current.state==='pending' ? (zh?'正在提交…':'Submitting…') :
        current.state==='unknown' ? (zh?'送达情况待核实':'Delivery unconfirmed') :
        (zh?'未提交。请核对会话、执行设备和附件。':'Not submitted. Check the session, execution device and attachments.')}
      {current.state==='unknown' && <button type="button" className="btn sm" onClick={()=>void run(current.request,true)}>
        {zh?'核对回执':'Check receipt'}</button>}
      {current.state==='rejected' && <button type="button" className="btn sm" onClick={clear}>
        {zh?'关闭':'Dismiss'}</button>}
    </div>,
  };
}
