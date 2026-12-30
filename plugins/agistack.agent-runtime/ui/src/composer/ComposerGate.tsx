import { Children, isValidElement, useLayoutEffect, useState, type ReactNode } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal } from '../locale';

export function ComposerGate({ children }: { children: ReactNode }) {
  const {t,locale}=useI18n();
  const entries = Children.toArray(children).filter(isValidElement);
  const [selected,setSelected] = useState(entries[0]?.key);
  const index = Math.max(0,entries.findIndex(entry=>entry.key === selected));
  const key = entries[index]?.key;
  useLayoutEffect(()=>setSelected(key),[key]);
  // Keep drafts, pending promises and receipts attached to their own request.
  // Hidden requests cannot receive focus or trigger a keyboard action.
  return (
    <div className="composer-gate-wrap" data-testid="hitl-takeover-gate">
      {entries.length>1 && <div className="hitl-actions">
        <button type="button" className="btn ghost sm" disabled={!index}
          onClick={()=>setSelected(entries[index-1].key)}>{translateLocal('composer.previousReview',locale,t)}</button>
        <output>{index+1} / {entries.length}</output>
        <button type="button" className="btn ghost sm" disabled={index===entries.length-1}
          onClick={()=>setSelected(entries[index+1].key)}>{translateLocal('composer.nextReview',locale,t)}</button>
      </div>}
      {entries.map((entry,i)=><div key={entry.key} hidden={i!==index} inert={i!==index}>{entry}</div>)}
    </div>
  );
}
