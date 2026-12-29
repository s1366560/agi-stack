import { useContext, useEffect, useState } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { useAgentRuntime } from '../AgentRuntimeContext';
import { translateLocal } from '../locale';
import { useRecovery } from '../recovery';
import { useSessionStore } from '../sessionStore';
import { DraftMemory, hasDraftContent } from './draftMemory';

type Choice = {id:string; folder:string; preview:string};

export function DraftPicker({disabled}:{disabled?:boolean}) {
  const {locale} = useI18n();
  const {localSession,drafts,resumeDraft} = useAgentRuntime();
  const memory = useContext(DraftMemory);
  const recovery = useRecovery();
  const sessions = useSessionStore(s=>s.sessions);
  const [options,setOptions] = useState<Choice[]>([]);
  const [pending,setPending] = useState(false);
  const active = localSession?.id;
  const workspace = localSession?.selection?.workspace_id;
  useEffect(()=>{
    let cancelled = false;
    async function load() {
      const choices: Choice[] = [];
      for (const row of drafts ?? []) {
        if (cancelled) return;
        if (row.id === active || sessions.includes(row.id)) continue;
        const cached = memory?.drafts.get(row.id);
        let text = cached?.text ?? '';
        if (!hasDraftContent(cached)) {
          try {
            const [body,copy] = await Promise.all([recovery(row.id).load(),recovery('copy:'+row.id).load()]);
            text = copy.draft || body.draft;
            if (!text && !body.edit?.attachmentIds?.length && !copy.edit?.attachmentIds?.length &&
                !row.prepared && !row.preset && row.mode==='execute') continue;
          } catch {
            // A temporarily unreadable entry can still be reopened explicitly.
          }
        }
        const path = row.selection?.folders[0].source_root;
        choices.push({id:row.id,folder:path?.split(/[\\/]/).filter(Boolean).at(-1) ?? '',
          preview:workspace && workspace === row.selection?.workspace_id ? text.trim().slice(0,36) : ''});
      }
      if (!cancelled) setOptions(choices);
    }
    void load();
    return ()=>{cancelled=true;};
  },[active,workspace,drafts,memory,recovery,sessions]);
  if (!options.length || !resumeDraft) return null;
  const title = translateLocal('composer.drafts',locale);
  return <select className="select-input compact-select composer-drafts" value="" disabled={disabled || pending}
    aria-label={title} onChange={event=>{
      setPending(true);
      void resumeDraft(event.currentTarget.value).finally(()=>setPending(false));
    }}>
    <option disabled value="">{title} ({options.length})</option>
    {options.map(({id,folder,preview},i)=>
      <option key={id} value={id}>{[i+1,folder,preview].filter(Boolean).join(' · ')}</option>)}
  </select>;
}
