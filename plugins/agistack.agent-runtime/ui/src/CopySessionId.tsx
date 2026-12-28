import { useEffect, useState } from 'react';
import { Check, Copy } from 'lucide-react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { translateLocal } from './locale';

export function CopySessionId({id, copyId}: {id:string; copyId?:()=>Promise<void>}) {
  const {t,locale} = useI18n();
  const [status,setStatus] = useState<'copyId'|'copyingId'|'copiedId'|'copyIdFailed'>('copyId');
  useEffect(() => {
    if (status !== 'copiedId') return;
    const timer = setTimeout(() => setStatus('copyId'),1800);
    return () => clearTimeout(timer);
  },[status]);
  const copy = async () => {
    if (status === 'copyingId') return;
    setStatus('copyingId');
    try {
      await (copyId ? copyId() : navigator.clipboard.writeText(id));
      setStatus('copiedId');
    } catch {
      setStatus('copyIdFailed');
    }
  };
  return <button type="button" onClick={copy} aria-disabled={status === 'copyingId'}>
    {status === 'copiedId' ? <Check size={14}/> : <Copy size={14}/>}
    <span aria-live="polite">{translateLocal(`session.${status}`,locale,t)}</span>
  </button>;
}
