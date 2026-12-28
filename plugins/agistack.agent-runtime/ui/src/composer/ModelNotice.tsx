import { translateLocal } from '../locale';
import { useLayoutEffect, useRef, useState } from 'react';
import { useAgentRuntime } from '../AgentRuntimeContext';
import { useI18n } from '@agistack/plugin-ui-sdk';

export function ModelNotice({draft,configure}:{draft:string;configure?:()=>void}) {
  const {modelState,refreshModel,changedModel}=useAgentRuntime();
  const [preview,setPreview]=useState<string>();
  const [busy,setBusy]=useState(false);
  const generation = useRef(0);
  useLayoutEffect(() => {
    generation.current++;
    setPreview(undefined);
    setBusy(false);
  }, [draft, modelState]);
  const { t, locale } = useI18n();
  if (!modelState || modelState==='unknown') return null;
  if (modelState==='ready') return changedModel ? <div className="model-notice" role="status">
    {translateLocal('modelNotice.changed', locale, t)} {changedModel}
  </div> : null;

  const echo=modelState==='echo';
  const check=async (test:boolean)=>{
    const version = ++generation.current;
    setBusy(true);
    // Check the host connection with metadata alone. No draft, attachments,
    // conversation or system messages are ever sent to a model for this test.
    const state=await refreshModel?.();
    if (generation.current !== version) return;
    setPreview(state==='echo' && test ? draft : undefined);
    setBusy(false);
  };
  return <div className="model-notice">
    <span role="status">{echo
      ? translateLocal('modelNotice.echoOnly', locale, t)
      : translateLocal('modelNotice.noModel', locale, t)}</span>
    {configure && <button className="btn sm" type="button" onClick={()=>configure()}>
      {translateLocal('modelNotice.configure', locale, t)}
    </button>}
    {echo && <button className="btn sm" type="button" disabled={busy || !draft.trim()} onClick={()=>void check(true)}>
      {translateLocal('modelNotice.tryEcho', locale, t)}
    </button>}
    {!echo && <button className="btn sm" type="button" disabled={busy} onClick={()=>void check(false)}>
      {translateLocal('chat.checkAgain', locale, t)}
    </button>}
    {echo && preview!==undefined && <section className="echo-test">
      {translateLocal('modelNotice.preview', locale, t)}
      <button type="button" className="btn sm" onClick={()=>setPreview(undefined)}>{translateLocal('modelNotice.hide', locale, t)}</button>
      <pre data-testid="echo-preview">{preview}</pre>
    </section>}
  </div>;
}
