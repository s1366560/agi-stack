import { useEffect, useId, useRef, useState } from 'react';
import { Plus } from 'lucide-react';
import { ScheduleTitleSuggestion } from './ScheduleTitleSuggestion';
import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { PlanScheduleRequest } from '@agistack/orchestration-contracts/generated/PlanScheduleRequest';
import type { SchedulePreviewDto } from '@agistack/orchestration-contracts/generated/SchedulePreviewDto';
import type { OrchestrationTranslator } from './locale';
import { defaultTime, initial, kinds, ordinaryFields, plainInstruction, readSchedule, timeError, timing, weekdays, type Form } from './schedulePlan';

const zones = [...new Set(['UTC', ...Intl.supportedValuesOf('timeZone')])];

type Props = {
  scope:string;
  access:string;
  sdk:PluginUiSdk;
  visible:boolean;
  sessionId:string|null;
  locale:string;
  tr:OrchestrationTranslator;
  locked:boolean;
  onCreate:(request:PlanScheduleRequest)=>Promise<boolean>;
};

type Result = {body:string; access:string; data?:SchedulePreviewDto; error?:number};

function previewError(status:number,tr:OrchestrationTranslator) {
  if (status===403 || status===404) {
    return tr('orchestration.preview.target');
  }
  if (status===400) return tr('orchestration.preview.time');
  if (status===409) return tr('orchestration.preview.expired');
  return tr('orchestration.preview.unavailable');
}

export function ScheduleEditor({scope,access,sdk,visible,sessionId,locale,tr,locked,onCreate}:Props) {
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
        setEntry({owner:draft.isCurrent,value:{...initial, timeZone, session}});
        setResult(undefined);
      }
    } catch (error) {
      if(draft.isCurrent(revision)) setResult({access,body,error:(error as {status?:number})?.status || 503});
    } finally {
      submitting.current=false;
    }
  };
  // Retain the private draft in memory, without mounting a hidden form.
  if (!visible) return null;
  const [part,clock,...rest]=specValue.split('@');
  const days=kind==='weekly'?weekdays(part):null;
  const composed=(kind==='weekly'&&days!==null || kind==='rrule'&&['daily','weekly','monthly'].includes(part.toLowerCase()))
    && clock!==undefined && !rest.length;
  const seconds=kind==='after'||kind==='every';
  const showTimeError=!when && (kind!=='at' || specValue!=='');
  const daysOfWeek = ['monday', 'tuesday', 'wednesday', 'thursday', 'friday', 'saturday', 'sunday'] as const;
  const zoneMsg=tr('orchestration.invalidZone');
  return (
    <form className="schedule-editor" onSubmit={e=>{e.preventDefault();void submit();}}>
      <label className="span-all">
        <span>{tr('orchestration.instructions')}</span>
        <textarea className="text-input" rows={2} value={prompt} disabled={!draft.ready}
          placeholder={tr('orchestration.instructionsPlaceholder')}
          onChange={e=>update({prompt:e.target.value})} required />
      </label>
      {visible && draft.ready && !title && prompt.trim() && plainInstruction(prompt) && [...prompt].length<=4096 &&
        <ScheduleTitleSuggestion key={access} routes={routes} prompt={prompt} locale={locale} tr={tr} locked={locked}
          onTitle={title=>{if (draft.isCurrent(draft.revision)) update({title});}}/>}
      <label>
        <span>{tr('orchestration.title')}</span>
        <input className="text-input" placeholder={tr('orchestration.titlePlaceholder')} value={title}
          disabled={!draft.ready} onChange={e=>update({title:e.target.value})} required/>
      </label>
      <label>
        <span>{tr('orchestration.runIn')}</span>
        <select className="select-input" aria-label={tr('orchestration.runIn')} value={session}
          disabled={!draft.ready} onChange={e=>update({session:e.target.value})}>
          <option value="">{tr('orchestration.separateSession')}</option>
          {sessionId && <option value={sessionId}>{tr('orchestration.currentSession')} · {sessionId}</option>}
          {unavailable && <option value={session} disabled>{session}</option>}
        </select>
      </label>
      {unavailable && <small className="span-all" role="alert">
        {tr('orchestration.chooseTarget')}
      </small>}
      <label>
        <span>{tr('orchestration.frequency')}</span>
        <select className="select-input" aria-label={tr('orchestration.kindLabel')} value={kind} disabled={!draft.ready}
          onChange={e=>{
            const next=e.target.value as Form['kind'];
            update({kind:next,specValue:defaultTime[next]});
          }}>
          <optgroup label={tr('orchestration.once')}>
            {kinds.filter(k=>k==='after'||k==='at').map(k=>
              <option key={k} value={k}>{tr(`orchestration.kind.${k}`)}</option>)}
          </optgroup>
          <optgroup label={tr('orchestration.repeat')}>
            {kinds.filter(k=>k!=='after'&&k!=='at').map(k=>
              <option key={k} value={k}>{tr(`orchestration.kind.${k}`)}</option>)}
          </optgroup>
        </select>
      </label>
      {composed && kind==='rrule' && <label>
        <span>{tr('orchestration.repeat')}</span>
        <select className="select-input" value={part.toLowerCase()} onChange={e=>update({specValue:e.target.value+'@'+clock})}>
          <option value="daily">{tr('orchestration.daily')}</option>
          <option value="weekly">{tr('orchestration.weekly')}</option>
          <option value="monthly">{tr('orchestration.monthly')}</option>
        </select>
      </label>}
      <label>
        <span>{seconds ? tr('orchestration.seconds') : kind==='at' ? tr('orchestration.dateTime') :
          kind==='cron' ? tr('orchestration.cron') : tr('orchestration.time')}</span>
        <input className="text-input mono" aria-label={tr('orchestration.timeOrInterval')}
          inputMode={seconds?'numeric':undefined}
          type={kind==='at' && (!specValue || /^\d{4}-\d\d-\d\dT\d\d:\d\d$/.test(specValue))?'datetime-local':'text'}
          value={composed?clock:specValue} disabled={!draft.ready} required aria-invalid={showTimeError}
          onChange={e=>update({specValue:(composed?part+'@':'')+e.target.value})}/>
      </label>
      <label>
        <span>{tr('orchestration.timeZone')}</span>
        <input className="text-input mono" aria-label={tr('orchestration.timeZone')} list={zoneId}
          placeholder={tr('orchestration.timezonePlaceholder')} value={timeZone}
          disabled={!draft.ready} aria-invalid={!validZone} onChange={e=>update({timeZone:e.target.value})}/>
        <datalist id={zoneId}>{zones.filter(zone=>validZone||zone.toLowerCase().includes(timeZone.toLowerCase())).slice(0,25)
          .map(zone=><option key={zone} value={zone}/>)}</datalist>
      </label>
      {composed && days && <fieldset className="span-all">
        <legend>{tr('orchestration.runOn')}</legend>
        {daysOfWeek.map((day,i)=><label key={i}><input type="checkbox" checked={days.includes(i+1)}
          onChange={e=>{
            const selected=e.target.checked?[...days,i+1].sort():days.filter(d=>d!==i+1);
            update({specValue:selected.join(',')+'@'+clock});
          }}/>{tr(`orchestration.weekday.${day}`)}</label>)}
      </fieldset>}
      {(showTimeError||!validZone) && <small className="span-all" role="alert">
        {showTimeError?timeError(kind,tr):zoneMsg}
      </small>}
      {localOnly && <small className="span-all">{tr('orchestration.localOnly')}</small>}
      {body && <div className="span-all">
        {current?.error ? <div role="alert">
          {previewError(current.error,tr)}
          <button className="btn sm" type="button" onClick={()=>{setResult(undefined);setRetry(n=>n+1);}}>
            {tr('orchestration.preview.retry')}
          </button>
        </div> : current?.data ? <div role="status" className="schedule-kv">
          <strong>{tr('orchestration.nextRun')} · {new Date(current.data.next_fire_at_ms).toLocaleString(
            locale,{timeZone,hour12:false})} · {timeZone}</strong>
          <span>{kind === 'after' || kind === 'at' ? tr('orchestration.once') : tr('orchestration.repeat') + ' · ' + tr(`orchestration.kind.${kind}`)}</span>
          <span>{session || tr('orchestration.separateSession')} · {tr('orchestration.permissions')}</span>
          <span style={{whiteSpace:'pre-wrap',overflowWrap:'anywhere'}}>{prompt}</span>
        </div> : <small role="status">{tr('orchestration.checking')}</small>}
      </div>}
      <button className="btn primary" type="submit" disabled={!current?.data||locked}>
        <Plus size={14}/>{tr('orchestration.create')}
      </button>
    </form>
  );
}
