import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { MarkdownBody } from '@agistack/ui-primitives';
import { FileText } from 'lucide-react';
import type { AgentPorts } from '../ports';
import type { TimelineTurn } from './timelineAssembler';

// The receipt is authoritative. Replayed calls, proposed arguments and the
// latest file at the same path are not evidence of another saved version.
export function turnDeliveries(turn: TimelineTurn, session?: string | null) {
  const cards = new Map<string, DeliverableDto>();
  if (session) for (const item of turn.items) {
    if (item.kind !== 'process_group') continue;
    for (const tool of item.tools) {
      if (tool.name !== 'present_deliverable' || tool.status !== 'succeeded' || tool.isError ||
          tool.effect === 'unknown' || tool.isAborted || !tool.outputPreview) continue;
      try {
        const card: DeliverableDto = JSON.parse(tool.outputPreview);
        if (card?.session_id === session && typeof card.id === 'string' && /^[\w-]{1,128}$/.test(card.id) &&
            typeof card.title === 'string' && typeof card.kind === 'string' && typeof card.content === 'string') {
          cards.set(card.id, card);
        }
      } catch { /* Legacy free-text receipts stay in the process log. */ }
    }
  }
  return [...cards.values()];
}

export function TurnDeliveries({turn, session, preview}: {
  turn: TimelineTurn; session?: string | null; preview?: AgentPorts['preview'];
}) {
  const {locale} = useI18n();
  const zh = locale.startsWith('zh');
  return turnDeliveries(turn,session).map(card => {
    const open = preview?.selected === card.id;
    const file = card.attachment?.filename;
    const title = <><FileText size={15} aria-hidden /><strong style={{overflowWrap:'anywhere'}}>{card.title}</strong>
      <span style={{color:'var(--text-muted)'}}>{typeof file === 'string' ? file : card.kind}</span></>;
    if (!preview) return <details key={card.id}>
      <summary className="turn-deliverable-chip">{title}</summary>
      {card.kind === 'markdown' ? <MarkdownBody text={card.content} allowImages={false}/> : <pre>{card.content}</pre>}
    </details>;
    return <button key={card.id} type="button" className="turn-deliverable-chip"
      style={{display:'flex', flexWrap:'wrap', maxWidth:'100%', whiteSpace:'normal', marginBlock:8, padding:'10px 12px'}}
      aria-expanded={open} onClick={()=>preview.toggle(card.id)}>
      {title}<span>{open ? (zh ? '收起' : 'Close') : (zh ? '查看' : 'View')}</span>
    </button>;
  });
}
