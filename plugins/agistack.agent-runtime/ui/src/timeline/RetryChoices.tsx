import { translateLocal } from '../locale';
import { useState } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import type { TimelineTurnViewProps } from './TimelineTurnView';
import { MessageIconActions } from './MessagePrimitives';

type Props = Pick<TimelineTurnViewProps,'turn'|'isLatestTurn'|'onFork'|'onRetry'|'onRewrite'|'onEditPrompt'|'attachmentMetaById'>
  & {prompt:string;reply:string;timestamp?:number};

export function RetryChoices({turn,isLatestTurn,onFork,onRetry,onRewrite,onEditPrompt,attachmentMetaById,prompt,reply,timestamp}:Props) {
  const [show,setShow]=useState(false);
  const { t, locale } = useI18n();
  const ids=turn.userMessages.flatMap(m=>m.images);
  const attachments=ids.map(id=>attachmentMetaById?.get(id));
  const missing=attachments.some(a=>!a);
  const tools=turn.items.flatMap(i=>i.kind==='process_group'
    ? i.entries.flatMap(e=>e.kind==='tool'?[e.item.name]:[]) : []);
  const available=turn.status==='completed' && (onRetry || onRewrite);
  return <>
    <MessageIconActions variant="assistant" copyText={reply} timestampMs={timestamp}
      alwaysVisible={isLatestTurn} onFork={onFork} usage={turn.usage}
      onRetry={available ? ()=>setShow(!show) : undefined}/>
    {show && available && <section className="turn-result" aria-label={translateLocal('retry.options', locale, t)}>
      <p style={{whiteSpace:'pre-wrap',maxHeight:'9em',overflow:'auto'}}>{prompt}</p>
      {!!attachments.length && <p>{attachments.map((a,i)=>a?.filename ?? ids[i]).join(', ')}</p>}
      {!!tools.length && <p>{translateLocal('retry.previousTools', locale, t)} · {tools.join(', ')}</p>}
      <p>{translateLocal('retry.warning', locale, t)}</p>
      {missing && <p role="alert">{translateLocal('retry.missingAttachment', locale, t)}</p>}
      <div className="hitl-actions">
        <button type="button" className="btn sm" onClick={()=>setShow(false)}>{translateLocal('common.cancel', locale, t)}</button>
        {reply && onRewrite && <button type="button" className="btn primary sm" onClick={()=>{
          setShow(false); onRewrite(reply);
        }}>{translateLocal('retry.rewrite', locale, t)}</button>}
        {missing && onEditPrompt && <button type="button" className="btn sm" onClick={()=>{
          setShow(false); onEditPrompt(prompt,ids);
        }}>{translateLocal('retry.reattach', locale, t)}</button>}
        {onRetry && <button type="button" className="btn sm" disabled={missing} onClick={()=>{
          setShow(false);
          if (ids.length) onRetry(prompt,ids);
          else onRetry(prompt);
        }}>{translateLocal('retry.run', locale, t)}</button>}
      </div>
    </section>}
  </>;
}
