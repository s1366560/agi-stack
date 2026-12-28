import { useState } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import type { TimelineTurnViewProps } from './TimelineTurnView';
import { MessageIconActions } from './MessagePrimitives';

type Props = Pick<TimelineTurnViewProps,'turn'|'isLatestTurn'|'onFork'|'onRetry'|'onRewrite'|'onEditPrompt'|'attachmentMetaById'>
  & {prompt:string;reply:string;timestamp?:number};

export function RetryChoices({turn,isLatestTurn,onFork,onRetry,onRewrite,onEditPrompt,attachmentMetaById,prompt,reply,timestamp}:Props) {
  const [show,setShow]=useState(false);
  const zh=useI18n().locale.startsWith('zh');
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
    {show && available && <section className="turn-result" aria-label={zh?'再次处理':'Response options'}>
      <p style={{whiteSpace:'pre-wrap',maxHeight:'9em',overflow:'auto'}}>{prompt}</p>
      {!!attachments.length && <p>{attachments.map((a,i)=>a?.filename ?? ids[i]).join(', ')}</p>}
      {!!tools.length && <p>{zh?'此前调用过的工具':'Previously called tools'} · {tools.join(', ')}</p>}
      <p>{zh?'重写仅使用已有结果。重新执行可能重复操作并产生费用。':
        'Rewriting uses existing results only. Running again may repeat actions and incur charges.'}</p>
      {missing && <p role="alert">{zh?'原附件不可用，请先补选。':'Original attachment unavailable. Reattach it before running.'}</p>}
      <div className="hitl-actions">
        <button type="button" className="btn sm" onClick={()=>setShow(false)}>{zh?'取消':'Cancel'}</button>
        {reply && onRewrite && <button type="button" className="btn primary sm" onClick={()=>{
          setShow(false); onRewrite(reply);
        }}>{zh?'只重写回答':'Rewrite answer only'}</button>}
        {missing && onEditPrompt && <button type="button" className="btn sm" onClick={()=>{
          setShow(false); onEditPrompt(prompt,ids);
        }}>{zh?'补选附件':'Reattach files'}</button>}
        {onRetry && <button type="button" className="btn sm" disabled={missing} onClick={()=>{
          setShow(false);
          if (ids.length) onRetry(prompt,ids);
          else onRetry(prompt);
        }}>{zh?'重新执行任务':'Run task again'}</button>}
      </div>
    </section>}
  </>;
}
