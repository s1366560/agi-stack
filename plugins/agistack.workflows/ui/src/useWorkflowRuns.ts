import { useEffect, useRef, useState, type RefObject } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { WorkflowRunDto as Run } from '@agistack/workflows-contracts/generated/WorkflowRunDto';
import type { WorkflowsI18nKey } from './locale';
import { useWorkflowReport } from './WorkflowProvider';

export const cancellable = new Set(['running','awaiting_approval','resumable']);

// History limits apply to settled runs only. A live run must keep its own
// stop control even after the user inspects or starts other executions.
export function withActiveRuns(rows:Run[], limit:number) {
  const active=rows.filter(run=>cancellable.has(run.status));
  const settled=rows.filter(run=>!cancellable.has(run.status));
  return [...active,...settled.slice(0,Math.max(0,limit-active.length))];
}

export function useWorkflowRuns(sdk:PluginUiSdk, session:string|null, generation:RefObject<number>,
  setError:(error:WorkflowsI18nKey|null)=>void) {
  const report = useWorkflowReport();
  const [recent,setRecent] = useState<Run[]>([]);
  const [selected,setSelected] = useState<Run|null>(null);
  const [loading,setLoading] = useState(false);
  const reading = useRef(false);
  const [pending,setPending] = useState<Set<string>>(new Set());
  const confirmed = useRef(new Map<string,Run>()).current;
  const locks = useRef(new Set<string>()).current;
  const order = useRef(0);
  const reset = () => {
    order.current++;
    locks.clear();
    confirmed.clear();
    setPending(new Set());
    setRecent([]);
    setSelected(null);
    reading.current = false;
    setLoading(false);
  };
  const claim = (key:string) => {
    if (locks.has(key)) return false;
    locks.add(key);
    setPending(new Set(locks));
    return true;
  };
  const release = (key:string) => {
    locks.delete(key);
    setPending(new Set(locks));
  };
  const reconcile = (run:Run) => {
    const settled = confirmed.get(run.run_id);
    if (settled) return settled;
    if (['cancelled','completed','rejected','interrupted','failed'].includes(run.status)) confirmed.set(run.run_id,run);
    return run;
  };
  const observe = (result:Run, focus=false) => {
    const row = reconcile(result);
    report?.observe(row);
    setSelected(previous => focus || previous?.run_id===row.run_id ? row : previous);
    setRecent(previous => withActiveRuns([row,...previous.filter(r=>r.run_id!==row.run_id)],20));
  };
  const load = async (silent = false) => {
    if (reading.current) return;
    reading.current = true;
    const ticket=generation.current;
    const params = new URLSearchParams({limit:'20'});
    if (session) params.set('session_id',session);
    if (!silent) {
      setLoading(true);
      setError(null);
    }
    try {
      const runs=await sdk.routes.fetch<Run[]>('/runs?'+params);
      if (ticket!==generation.current) return;
      if (!Array.isArray(runs) || runs.some(r => !r || typeof r.run_id !== 'string')) {
        if (!silent) setError('workflows.historyFailed');
        return;
      }
      const rows=runs.filter(r=>!session || r.session_id===session).map(reconcile);
      setRecent(prev=>[...prev.filter(p=>cancellable.has(p.status) && !rows.some(r=>r.run_id===p.run_id)),...rows]);
      setSelected(prev=>rows.find(r=>r.run_id===prev?.run_id) ?? prev);
    } catch {
      if (ticket===generation.current && !silent) setError('workflows.historyFailed');
    } finally {
      if (ticket === generation.current) {
        reading.current = false;
        setLoading(false);
      }
    }
  };
  const cancel = async (run:Run) => {
    const key='stop:'+run.run_id;
    if (!run.session_id || !run.run_id || confirmed.has(run.run_id) || !claim(key)) return;
    const ticket=generation.current;
    setError(null);
    try {
      const path='/runs/'+encodeURIComponent(run.run_id)+'/cancel?'+new URLSearchParams({session_id:run.session_id});
      const result=await sdk.routes.fetch<Run>(path,{method:'POST'});
      if (ticket!==generation.current) return;
      if (result.run_id!==run.run_id || result.session_id!==run.session_id ||
         result.workflow_id!==run.workflow_id || result.status!=='cancelled') throw new Error();
      observe(result);
    } catch {
      if (ticket===generation.current) setError('workflows.cancelFailed');
    } finally {
      if (ticket===generation.current) release(key);
    }
  };

  // Check the durable run, never replay its original POST. An unrelated
  // response must not move the editor away from the record the user opened.
  const active=recent.filter(r=>r.status==='running');
  const watching=JSON.stringify(active.map(r=>[r.session_id,r.run_id]).sort());
  useEffect(()=>{
    if (!active.length) return;
    let live=true;
    const ticket=generation.current;
    const timers=new Set<number>();
    const check = async (run:Run) => {
      if (!live || ticket!==generation.current || confirmed.has(run.run_id)) return;
      try {
        const params=new URLSearchParams({session_id:run.session_id,run_id:run.run_id});
        const result=await sdk.routes.fetch<Run>('/workflows?'+params);
        if (!live || ticket!==generation.current) return;
        if (result.run_id!==run.run_id || result.session_id!==run.session_id ||
            result.workflow_id!==run.workflow_id) throw new Error();
        observe(result);
        if (result.status==='running') schedule(run);
      } catch {
        if (live && ticket===generation.current) setError('workflows.statusUnconfirmed');
      }
    };
    const schedule=(run:Run)=>{
      const timer=window.setTimeout(()=>{ timers.delete(timer); void check(run); },1500);
      timers.add(timer);
    };
    active.forEach(schedule);
    return ()=>{ live=false; timers.forEach(id=>window.clearTimeout(id)); };
  },[watching,sdk]);
  return {recent,selected,setSelected,loading,load,cancel,pending,claim,release,observe,order,reset};
}
