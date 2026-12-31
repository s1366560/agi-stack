import { translateLocal } from '../locale';
import { useLayoutEffect, useRef, useState } from 'react';
import { useAgentRuntime } from '../AgentRuntimeContext';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { useAgentPorts } from '../ports';

export function ModelNotice({draft,configure}:{draft:string;configure?:()=>void}) {
  const {modelState,refreshModel,changedModel,execution}=useAgentRuntime();
  const {media,canConfigureModel,refreshModelAccess}=useAgentPorts();
  const [preview,setPreview]=useState<string>();
  const [busy,setBusy]=useState(false);
  const [copy,setCopy]=useState<'copying'|'copied'|'manual'>();
  const generation = useRef(0);
  useLayoutEffect(() => {
    generation.current++;
    setPreview(undefined);
    setBusy(false);
    setCopy(undefined);
  }, [draft, modelState, execution?.target, canConfigureModel]);
  const { t, locale } = useI18n();
  if (!modelState || modelState==='unknown') return null;
  if (modelState==='ready') return changedModel ? <div className="model-notice" role="status">
    {translateLocal('modelNotice.changed', locale, t)} {changedModel}
  </div> : null;

  const remote=execution===null || (execution && execution.target!=='local');
  const echo=modelState==='echo';
  const allowSetup=canConfigureModel === true && configure;
  // This fixed request deliberately contains no user, session or provider data.
  const request=translateLocal('modelNotice.request', locale);
  const copyRequest=async()=>{
    const version=++generation.current;
    setCopy('copying');
    try {
      if (media) await media.copyText(request);
      else await navigator.clipboard.writeText(request);
      if (generation.current === version) setCopy('copied');
    } catch {
      if (generation.current === version) setCopy('manual');
    }
  };
  const check=async (test:boolean)=>{
    const version = ++generation.current;
    setBusy(true);
    if (!remote) refreshModelAccess?.();
    // Check the host connection with metadata alone. No draft, attachments,
    // conversation or system messages are ever sent to a model for this test.
    const state=await refreshModel?.().catch(()=>'unavailable');
    if (generation.current !== version) return;
    setPreview(state==='echo' && test ? draft : undefined);
    setBusy(false);
  };
  if (remote) return <div className="model-notice">
    <span role="status">{translateLocal('modelNotice.executionUnavailable',locale,t)}</span>
    <button className="btn sm" type="button" disabled={busy} onClick={()=>void check(false)}>
      {translateLocal(busy ? 'modelNotice.checking' : 'chat.checkAgain',locale,t)}
    </button>
  </div>;
  const checkButton = <button className="btn sm" type="button" disabled={busy || copy==='copying'} onClick={()=>void check(echo)}>
      {translateLocal(busy ? 'modelNotice.checking' : echo ? 'modelNotice.tryEcho' : 'chat.checkAgain', locale, t)}
    </button>;
  return <div className="model-notice">
    <span role="status">{echo
      ? translateLocal('modelNotice.echoOnly', locale, t)
      : translateLocal('modelNotice.noModel', locale, t)}
      {!allowSetup && <> {translateLocal('modelNotice.askAdmin',locale,t)}</>}
    </span>
    {allowSetup ? <button className="btn sm primary" type="button" onClick={()=>allowSetup()}>
      {translateLocal('modelNotice.configure', locale, t)}
    </button> : <button className="btn sm" type="button" disabled={busy || copy==='copying'}
      onClick={()=>void copyRequest()}>
      {translateLocal(copy==='copying' ? 'modelNotice.copying' : 'modelNotice.copy', locale, t)}
    </button>}
    {echo && allowSetup ? <details onToggle={event=>{if (!event.currentTarget.open) setPreview(undefined);}}>
      <summary>{translateLocal('modelNotice.diagnostics', locale, t)}</summary>
      {checkButton}
    </details> : checkButton}
    {!allowSetup && copy==='copied' && <span role="status">{translateLocal('modelNotice.copied',locale,t)}</span>}
    {!allowSetup && copy==='manual' && <section className="echo-test">
      <span role="status">{translateLocal('modelNotice.copyFailed',locale,t)}</span>
      <pre tabIndex={0}>{request}</pre>
    </section>}
    {echo && preview!==undefined && <section className="echo-test">
      {translateLocal('modelNotice.preview', locale, t)}
      <button type="button" className="btn sm" onClick={()=>setPreview(undefined)}>{translateLocal('modelNotice.hide', locale, t)}</button>
      {preview && <pre data-testid="echo-preview">{preview}</pre>}
    </section>}
  </div>;
}
