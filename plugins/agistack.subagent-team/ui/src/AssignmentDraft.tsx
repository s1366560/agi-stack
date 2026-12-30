import { useRef, useState } from 'react';
import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { translateTeam, type TeamI18nKey } from './locale';

// Only the user can send this request from the original chat. Never dispatch
// team tools or write to the session's existing composer draft from this panel.
export function AssignmentDraft({ sdk, sid, locale }: {sdk:PluginUiSdk; sid:string; locale:string}) {
  const tr = (key: TeamI18nKey) => translateTeam(key, locale);
  const [expanded,setExpanded] = useState(false);
  const [feedback,setFeedback] = useState<TeamI18nKey>();
  const input = useRef<HTMLTextAreaElement>(null);
  const draft = useLocalDraft(sdk,JSON.stringify(['assignment',sid]),tr('team.template'));
  async function copy() {
    const field = input.current;
    const current = () => field && input.current === field && field.value === draft.value &&
      sdk.scope.getSnapshot().sessionId === sid;
    if (!current()) return;
    try {
      await navigator.clipboard.writeText(draft.value);
      if (current()) setFeedback('team.copied');
    } catch {
      // Sandboxed guests can lack clipboard permission. Keep native copy available.
      if (!current()) return;
      field?.focus();
      field?.select();
      setFeedback('team.selected');
    }
  }
  return <section className="team-assignment">
    <button type="button" aria-expanded={expanded} className="btn sm" onClick={()=>{
      setExpanded(!expanded);
      setFeedback(undefined);
    }}>{tr(expanded ? 'team.hideDraft' : 'team.prepare')}</button>
    {expanded && <>
      <label>{tr('team.draft')}
        <textarea ref={input} className="text-area" rows={4} value={draft.value} disabled={!draft.ready}
          onChange={event=>{ draft.setValue(event.target.value); setFeedback(undefined); }}/>
      </label>
      <div className="dag-toolbar">
        <span role="status">{tr(feedback ?? 'team.instructions')}</span>
        <button type="button" className="btn sm" disabled={!draft.ready || !draft.value.trim()}
          onClick={copy}>{tr('team.copy')}</button>
      </div>
    </>}
  </section>;
}
