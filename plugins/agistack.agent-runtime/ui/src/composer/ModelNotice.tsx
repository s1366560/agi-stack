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
  const zh=useI18n().locale.startsWith('zh');
  if (!modelState || modelState==='unknown') return null;
  if (modelState==='ready') return changedModel ? <div className="model-notice" role="status">
    {zh ? '模型已切换，消息未发出。请确认后再发送。' : 'Model changed. Review the new model before sending again.'} {changedModel}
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
      ? zh ? '当前仅能测试连接，无法执行任务。' : 'Local echo can test the connection but cannot run tasks.'
      : zh ? '无法确认可用的模型。请检查连接或模型设置。' : 'No model confirmed. Check the connection or model settings.'}</span>
    {configure && <button className="btn sm" type="button" onClick={()=>configure()}>
      {zh?'配置模型':'Configure model'}
    </button>}
    {echo && <button className="btn sm" type="button" disabled={busy || !draft.trim()} onClick={()=>void check(true)}>
      {zh?'试用回显':'Try echo'}
    </button>}
    {!echo && <button className="btn sm" type="button" disabled={busy} onClick={()=>void check(false)}>
      {zh?'重新检查':'Check again'}
    </button>}
    {echo && preview!==undefined && <section className="echo-test">
      {zh?'连接测试 · 仅在本机显示原文，未发送任务或附件':'Connection test · Local preview only. No task or attachments sent.'}
      <button type="button" className="btn sm" onClick={()=>setPreview(undefined)}>{zh?'收起':'Hide'}</button>
      <pre data-testid="echo-preview">{preview}</pre>
    </section>}
  </div>;
}
