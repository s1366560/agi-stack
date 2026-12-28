import { useEffect, useState } from 'react';
import { usePlan } from './provider';

// A document can receive several input events before its controller echoes the first.
export function useFeedback() {
  const {sdk, plan, previousFeedback, feedback = '', feedbackReady, editFeedback} = usePlan();
  const key = JSON.stringify([plan?.session_id, plan?.version, plan?.updated_at_ms]);
  const [local, setLocal] = useState<{key:string;text:string}>();
  const text = local?.key === key ? local.text : feedback;
  useEffect(()=>{
    if (local && (local.key !== key || feedback === local.text)) setLocal(undefined);
  }, [local,key,feedback]);
  const busy = feedbackReady === false;
  const field = (disabled:boolean) => (
    <textarea rows={2} className="text-input" style={{flex:1, minWidth:150, resize:'vertical'}}
      aria-label={sdk?.scope.getSnapshot().locale.startsWith('zh') ? '计划意见' : 'Plan feedback'}
      placeholder={sdk?.ui.translate('hitl.planFeedbackPlaceholder')}
      disabled={busy || disabled}
      value={text}
      onChange={event=>{
        const value = event.currentTarget.value;
        setLocal({key,text:value});
        if (plan) editFeedback?.(plan.version,value,plan.updated_at_ms);
      }}/>
  );
  const comparison = previousFeedback && <details style={{margin:'4px 10px'}}>
    <summary style={{cursor:'pointer'}}>{sdk?.scope.getSnapshot().locale.startsWith('zh')
      ? '查看第 '+previousFeedback.version+' 版的旧意见（仅供对照，不会提交）'
      : 'Compare feedback for version '+previousFeedback.version+' (will not be submitted)'}</summary>
    <p style={{whiteSpace:'pre-wrap',overflowWrap:'anywhere'}}>{previousFeedback.text}</p>
  </details>;
  return {key,text,field,busy,comparison};
}
