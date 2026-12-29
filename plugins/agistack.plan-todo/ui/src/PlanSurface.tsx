import { useEffect, useLayoutEffect } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { PlanContext, PlanProvider, usePlan, type Snapshot } from './provider';
import { PlanReviewCard, ModeToggle, TodoDock } from './composer';
import { PlanPreviewTab } from './PlanPreviewTab';

export type PlanSnapshot = Snapshot & { sessionId:string|null; modeUnconfirmed?:boolean; singleDecision?:boolean; inChat?:boolean };
type Mode = 'execute'|'plan';
type Port = {
  publish:(event:string,value:unknown)=>void;
  bind:(actions:Pick<ReturnType<typeof usePlan>,'applyDraftMode'|'changeMode'|'approve'|'refreshPlanAndMode'|'refreshTodos'|'verifyMode'|'editFeedback'>)=>()=>void;
  invoke:(method:string,...args:unknown[])=>Promise<void>;
};

// Only the controller owns subscriptions, mode writes and receipt recovery.
// Each other document renders the same lease's data without replaying effects.
function Controller({port}:{port:Port}) {
  const value = usePlan();
  const {mode,plan,todos,failed,deciding,modeUnconfirmed,previousFeedback,feedback,feedbackReady,editFeedback,sdk,onResume} = value;
  const sessionId = sdk?.scope.getSnapshot().sessionId ?? null;
  const {applyDraftMode,changeMode,approve,refreshPlanAndMode,refreshTodos,verifyMode} = value;
  useLayoutEffect(()=>port.bind({applyDraftMode,changeMode,approve,refreshPlanAndMode,refreshTodos,verifyMode,editFeedback}),
    [port,applyDraftMode,changeMode,approve,refreshPlanAndMode,refreshTodos,verifyMode,editFeedback]);
  useLayoutEffect(()=>{
    port.publish('snapshot',{singleDecision:true,sessionId,mode,plan,todos,failed,deciding,modeUnconfirmed,previousFeedback,feedback,feedbackReady} satisfies PlanSnapshot);
  },[port,sessionId,mode,plan,todos,failed,deciding,modeUnconfirmed,previousFeedback,feedback,feedbackReady]);
  useEffect(()=>onResume(id=>port.publish('resume',id)),[port,onResume]);
  return null;
}

export function PlanSurface({sdk,planRole,planSnapshot,planPort:port,draftMode}:{
  sdk:PluginUiSdk; planRole:string; planSnapshot?:PlanSnapshot; planPort:Port; draftMode?:Mode;
}) {
  if (planRole === 'controller') return <PlanProvider sdk={sdk}><Controller port={port}/></PlanProvider>;
  if (!planSnapshot || planSnapshot.sessionId !== sdk.scope.getSnapshot().sessionId) return null;
  const {invoke} = port;
  const plan = planSnapshot.plan;
  const locateDecision = planRole === 'tab' && planSnapshot.inChat && plan ?
    ()=>void invoke('locate',plan.session_id,plan.version,plan.updated_at_ms).catch(()=>{}) : undefined;
  return <PlanContext.Provider value={{...planSnapshot,sdk,locateDecision,
    refreshPlanAndMode:id=>invoke('refreshPlanAndMode',id),
    refreshTodos:id=>invoke('refreshTodos',id),
    changeMode:mode=>invoke('changeMode',mode),
    verifyMode:()=>invoke('verifyMode'),
    editFeedback:(version,text)=>void invoke('editFeedback',version,text,planSnapshot.plan?.updated_at_ms).catch(()=>{}),
    approve:(accept,version,feedback)=>invoke('approve',accept,version,feedback,planSnapshot.plan?.updated_at_ms),
    applyDraftMode:async()=>{ throw Error('Draft belongs to the session controller'); },
    onResume:()=>()=>{},
  }}>
    {planRole === 'review' && <PlanReviewCard/>}
    {planRole === 'todos' && <TodoDock/>}
    {planRole === 'mode' && <ModeToggle draftMode={draftMode} onChangeExecutionMode={mode=>void invoke('select',mode)}/>}
    {planRole === 'tab' && <PlanPreviewTab sdk={sdk}/>}
  </PlanContext.Provider>;
}
