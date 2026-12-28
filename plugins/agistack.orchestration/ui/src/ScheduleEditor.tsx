import { useEffect, useId, useRef, useState } from 'react';
import { Plus } from 'lucide-react';
import { ScheduleTitleSuggestion } from './ScheduleTitleSuggestion';
import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { PlanScheduleRequest } from '@agistack/orchestration-contracts/generated/PlanScheduleRequest';
import type { SchedulePreviewDto } from '@agistack/orchestration-contracts/generated/SchedulePreviewDto';
import type { OrchestrationI18nKey } from './locale';
import { defaultTime, kinds, ordinaryFields, plainInstruction, readSchedule, timeError, timing, weekdays, type Form } from './schedulePlan';

const zones = [...new Set(['UTC', ...Intl.supportedValuesOf('timeZone')])];

type Props = {
  scope:string;
  access:string;
  sdk:PluginUiSdk;
  visible:boolean;
  sessionId:string|null;
  zh:boolean;
  tr:(key:OrchestrationI18nKey)=>string;
  locked:boolean;
  onCreate:(request:PlanScheduleRequest)=>Promise<boolean>;
};

type Result = {body:string; access:string; data?:SchedulePreviewDto; error?:number};

function previewError(status:number,zh:boolean) {
  if (status===403 || status===404) {
    return zh ? '请选择当前主机上有权限的会话，或使用独立调度会话。远端设备暂不支持定时执行。'
      : 'Choose an accessible session on this host or a separate scheduled session. Remote devices cannot run schedules.';
  }
  if (status===400) return zh?'请检查时间、时区和规则，指定时间需晚于现在。'
    :'Check the schedule, time zone and rule. Use a future date and time.';
  if (status===409) return zh?'预览已过期或执行目标发生变化，请重新预览。'
    :'The preview expired or the target changed. Preview again.';
  return zh?'暂时无法确认运行时间和权限。':'Could not verify the time and permissions.';
}

export function ScheduleEditor({scope,access,sdk,visible,sessionId,zh,tr,locked,onCreate}:Props) {
  const draft=useLocalDraft(sdk,JSON.stringify(['new-schedule',scope]));
  const [entry,setEntry]=useState<{owner:typeof draft.isCurrent;value:Form}>();
  const form=entry?.owner===draft.isCurrent ? entry.value : readSchedule(draft.value);
  const [result,setResult]=useState<Result>();
  const [retry,setRetry]=useState(0);
  const submitting=useRef(false);
  const {title,prompt,kind,specValue,timeZone,session}=form;
  const localOnly=!ordinaryFields(form)||!plainInstruction(prompt);
  const update=(changes:Partial<Form>)=>{
    const value={...form,...changes};
    setEntry({owner:draft.isCurrent,value});
    if ('session' in changes || 'kind' in changes || 'timeZone' in changes || 'specValue' in changes) {
      setResult(undefined);
    }
    draft.setValue(ordinaryFields(value));
  };
  const unavailable=!!session && session!==sessionId;
  const when=timing(form);
  const zoneId=useId();
  const validZone=(()=>{try {new Intl.DateTimeFormat('en',{timeZone});return true;}catch{return false;}})();
  const plan:PlanScheduleRequest|null=when && validZone && !unavailable && title.trim() && prompt.trim()
    ? {title:title.trim(),prompt,target:session ? {kind:'session',session_id:session} : {kind:'isolated'},
      timing:when,time_zone:timeZone,preview:null}
    : null;
  // The server only needs the clock and the target until the user explicitly creates the task.
  const body=plan && visible && draft.ready ? JSON.stringify({...plan,title:'',prompt:''}) : '';
  const routes=sdk.routes;
  const current=result?.access===access && result.body===body && body ? result : null;

  useEffect(()=>{
    if(!body) return;
    let active=true;
    let expiry:ReturnType<typeof setTimeout>|undefined;
    const timer=setTimeout(async()=>{
      try{
        const data=await routes.fetch<SchedulePreviewDto>('/schedules?action=preview',{method:'POST',body});
        if(!active) return;
        if(data.scope_id!==(session||'tenant:'+scope) || data.time_zone!==timeZone ||
          !Number.isSafeInteger(data.anchor_ms) || !Number.isSafeInteger(data.next_fire_at_ms) ||
          data.next_fire_at_ms<=data.anchor_ms ||
          (session ? !Number.isSafeInteger(data.session_created_at_ms) : data.session_created_at_ms!==null)) {
          throw Error('Preview mismatch');
        }
        setResult({access,body,data});
        const ttl=data.next_fire_at_ms-data.anchor_ms;
        if(ttl<2147483647) expiry=setTimeout(()=>setResult({access,body,error:409}),ttl);
      } catch(error) {
        if(active) setResult({access,body,error:(error as {status?:number})?.status || 503});
      }
    },250);
    return ()=>{active=false;clearTimeout(timer);clearTimeout(expiry);};
  },[routes,access,body,retry,scope,session,timeZone]);

  useEffect(()=>{
    if(!localOnly) return;
    const guard=(event:BeforeUnloadEvent)=>{event.preventDefault();event.returnValue=true;};
    window.addEventListener('beforeunload',guard);
    return ()=>window.removeEventListener('beforeunload',guard);
  },[localOnly]);

  const submit=async()=>{
    if(locked || submitting.current || !plan || !current?.data) return;
    submitting.current=true;
    const revision=draft.revision;
    try{
      if(await onCreate({...plan,preview:current.data}) && draft.isCurrent(revision)){
        draft.clear(revision);
        setEntry({owner:draft.isCurrent,value:{...form,title:'',prompt:''}});
        setResult(undefined);
      }
    } catch (error) {
      if(draft.isCurrent(revision)) setResult({access,body,error:(error as {status?:number})?.status || 503});
    } finally {
      submitting.current=false;
    }
  };
  const [part,clock,...rest]=specValue.split('@');
  const days=kind==='weekly'?weekdays(part):null;
  const composed=(kind==='weekly'&&days!==null || kind==='rrule'&&['daily','weekly','monthly'].includes(part.toLowerCase()))
    && clock!==undefined && !rest.length;
  const seconds=kind==='after'||kind==='every';
  const daysOfWeek=zh?['周一','周二','周三','周四','周五','周六','周日']
    :['Monday','Tuesday','Wednesday','Thursday','Friday','Saturday','Sunday'];
  const zoneMsg=zh?'请选择有效时区。':'Choose a valid time zone.';
  return (
    <form className="schedule-editor" onSubmit={e=>{e.preventDefault();void submit();}}>
      <label className="span-all">
        <span>{zh?'任务内容':'Task instructions'}</span>
        <textarea className="text-input" rows={2} value={prompt} disabled={!draft.ready}
          placeholder={zh?'例如，汇总本周提交':'For example, summarize this week’s commits'}
          onChange={e=>update({prompt:e.target.value})} required />
      </label>
      {visible && draft.ready && !title && prompt.trim() && plainInstruction(prompt) && [...prompt].length<=4096 &&
        <ScheduleTitleSuggestion key={access} routes={routes} prompt={prompt} zh={zh} locked={locked}
          onTitle={title=>{if (draft.isCurrent(draft.revision)) update({title});}}/>}
      <label>
        <span>{zh?'调度名称':'Schedule title'}</span>
        <input className="text-input" placeholder={tr('orchestration.titlePlaceholder')} value={title}
          disabled={!draft.ready} onChange={e=>update({title:e.target.value})} required/>
      </label>
      <label>
        <span>{zh?'运行位置':'Run in'}</span>
        <select className="select-input" aria-label={zh?'运行位置':'Run in'} value={session}
          disabled={!draft.ready} onChange={e=>update({session:e.target.value})}>
          <option value="">{zh?'独立调度会话':'Separate scheduled session'}</option>
          {sessionId && <option value={sessionId}>{zh?'当前会话':'Current session'} · {sessionId}</option>}
          {unavailable && <option value={session} disabled>{session}</option>}
        </select>
      </label>
      {unavailable && <small className="span-all" role="alert">
        {zh?'原会话已不可用，请重新选择运行位置。':'The original session is unavailable. Choose a new target.'}
      </small>}
      <label>
        <span>{zh?'类型':'Frequency'}</span>
        <select className="select-input" aria-label={tr('orchestration.kindLabel')} value={kind} disabled={!draft.ready}
          onChange={e=>{
            const next=e.target.value as Form['kind'];
            update({kind:next,specValue:defaultTime[next]});
          }}>
          {kinds.map(k=><option key={k} value={k}>{tr(('orchestration.kind.'+k) as OrchestrationI18nKey)}</option>)}
        </select>
      </label>
      {composed && kind==='rrule' && <label>
        <span>{zh?'重复周期':'Repeat'}</span>
        <select className="select-input" value={part.toLowerCase()} onChange={e=>update({specValue:e.target.value+'@'+clock})}>
          <option value="daily">{zh?'每天':'Daily'}</option>
          <option value="weekly">{zh?'每周':'Weekly'}</option>
          <option value="monthly">{zh?'每月':'Monthly'}</option>
        </select>
      </label>}
      <label>
        <span>{seconds ? (zh?'秒数':'Seconds') : kind==='at' ? (zh?'日期与时间':'Date and time') :
          kind==='cron' ? 'Cron' : (zh?'时间':'Time')}</span>
        <input className="text-input mono" aria-label={zh?'调度时间或间隔':'Schedule time or interval'}
          inputMode={seconds?'numeric':undefined}
          type={kind==='at' && (!specValue || /^\d{4}-\d\d-\d\dT\d\d:\d\d$/.test(specValue))?'datetime-local':'text'}
          value={composed?clock:specValue} disabled={!draft.ready} aria-invalid={!when}
          onChange={e=>update({specValue:(composed?part+'@':'')+e.target.value})}/>
      </label>
      <label>
        <span>{zh?'时区':'Time zone'}</span>
        <input className="text-input mono" aria-label={zh?'时区':'Time zone'} list={zoneId}
          placeholder={tr('orchestration.timezonePlaceholder')} value={timeZone}
          disabled={!draft.ready} aria-invalid={!validZone} onChange={e=>update({timeZone:e.target.value})}/>
        <datalist id={zoneId}>{zones.filter(zone=>validZone||zone.toLowerCase().includes(timeZone.toLowerCase())).slice(0,25)
          .map(zone=><option key={zone} value={zone}/>)}</datalist>
      </label>
      {composed && days && <fieldset className="span-all">
        <legend>{zh?'每周运行日':'Run on'}</legend>
        {daysOfWeek.map((day,i)=><label key={i}><input type="checkbox" checked={days.includes(i+1)}
          onChange={e=>{
            const selected=e.target.checked?[...days,i+1].sort():days.filter(d=>d!==i+1);
            update({specValue:selected.join(',')+'@'+clock});
          }}/>{day}</label>)}
      </fieldset>}
      {(!when||!validZone) && <small className="span-all" role="alert">
        {!when?timeError(kind,zh):zoneMsg}
      </small>}
      {localOnly && <small className="span-all">{zh?'部分内容仅保留在此页，离开前请妥善保存。'
        :'Some details stay on this page only. Save them before leaving.'}</small>}
      {body && <div className="span-all">
        {current?.error ? <div role="alert">
          {previewError(current.error,zh)}
          <button className="btn sm" type="button" onClick={()=>{setResult(undefined);setRetry(n=>n+1);}}>
            {zh?'重新预览':'Preview again'}
          </button>
        </div> : current?.data ? <div role="status" className="schedule-kv">
          <strong>{zh?'下次运行':'Next run'} · {new Date(current.data.next_fire_at_ms).toLocaleString(
            zh?'zh-CN':'en',{timeZone,hour12:false})} · {timeZone}</strong>
          <span>{session || (zh?'独立调度会话':'Separate scheduled session')} · {zh
            ? '在当前主机按租户调度权限运行，受会话工具授权限制。'
            : 'Runs on this host with scheduler permissions in this tenant and the session’s tool restrictions.'}</span>
          <span style={{whiteSpace:'pre-wrap',overflowWrap:'anywhere'}}>{prompt}</span>
        </div> : <small role="status">{zh?'正在核对时间和权限…':'Checking time and permissions…'}</small>}
      </div>}
      <button className="btn primary" type="submit" disabled={!current?.data||locked}>
        <Plus size={14}/>{tr('orchestration.create')}
      </button>
    </form>
  );
}
