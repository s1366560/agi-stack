import type { PluginScope } from '@agistack/plugin-ui-sdk';
import type { LlmRouterStatusDto } from '@agistack/llm-router-contracts/generated/LlmRouterStatusDto';
import type { DistillSessionResponse } from '@/generated/DistillSessionResponse';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import { principalPermission } from '@/host/principalPermission';
import { PLUGIN_IDS as ids, pluginFetch } from '@/services/httpBase';

type State = NonNullable<PluginScope['memoryReview']>;
type Model = Pick<LlmRouterStatusDto, 'model' | 'provider'>;
type Ports = {
  owner: string;
  principal: () => PrincipalDto | null;
  active: (id:string) => boolean;
  session: () => string | null;
  sourceProject: () => string | undefined;
  navigate: (view:string) => void;
  post: (path:string) => Promise<DistillSessionResponse>;
  lifetime: AbortSignal;
};
const memory = ids.MEMORY_GRAPH, audit = ids.OBSERVABILITY;
const idle: State = Object.freeze({phase:'idle'});
const filters = new Set(['all','model_route','supervisor_verdict','memory_distill','workspace_switch','capability']);
const count = (value:number) => Number.isSafeInteger(value) && value >= 0;

/** Owned by one authenticated shell. Survives a guest unmount, never crosses grants. */
export class MemoryReview {
  private records = new Map<string, State>();
  private listeners = new Set<()=>void>();
  private memoryVisible=true;
  private auditVisible=true;
  update(views:readonly string[]) {
    const nextMemory=views.includes(memory+':memory');
    const nextAudit=views.includes(audit+':observability');
    if (nextMemory===this.memoryVisible && nextAudit===this.auditVisible) return;
    this.memoryVisible=nextMemory;
    this.auditVisible=nextAudit;
    this.refresh();
  }
  refresh = () => { this.listeners.forEach(listener=>listener()); };
  subscribe = (listener:()=>void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };
  private change(id:string, state:State) {
    this.records.set(id, Object.freeze(state));
    this.listeners.forEach(listener=>listener());
  }

  bind({owner,principal,active,session,sourceProject,navigate,post,lifetime}:Ports) {
    if (owner !== memory && owner !== audit) return;
    const canAudit=()=>this.auditVisible && active(audit);
    const enabled = () => !lifetime.aborted && this.memoryVisible && active(memory) &&
      (owner!==audit || canAudit()) && active(ids.LLM_ROUTER) &&
      principalPermission(principal(),ids.AGENT_RUNTIME+':read') && principalPermission(principal(),ids.LLM_ROUTER+':read') &&
      active(ids.AGENT_RUNTIME) && principalPermission(principal(),memory+':read') &&
      principalPermission(principal(),memory+':write');
    const available = (name:string) => {
      if (lifetime.aborted || !active(owner)) return false;
      if (owner === audit) return name === 'memory.review' && enabled();
      if (name === 'memory.audit') return canAudit() && enabled();
      return ['memory.model','memory.submit','memory.checked'].includes(name) && enabled();
    };
    let last:State | undefined, current:State | undefined;
    const snapshot = () => {
      const id=session();
      const canReview=enabled(), canReturn=canAudit() && canReview;
      const project = id && canReview && owner===memory ? sourceProject() : undefined;
      const value = id && canReview ? this.records.get(id) ?? idle : idle;
      if (last !== value || current?.project !== project || current?.canReview !== canReview || current.canReturn !== canReturn) {
        last=value;
        current=Object.freeze({...value,canReview,canReturn,project});
      }
      return current;
    };
    const model = async ():Promise<Model|null> => {
      if (!active(ids.LLM_ROUTER)) return null;
      const status = await pluginFetch<LlmRouterStatusDto>(ids.LLM_ROUTER,'/status',{cache:'no-store',signal:lifetime});
      if (!status?.llm_intelligence || !status.provider || !status.model || status.supports_tools === false) return null;
      return { provider:status.provider, model:status.model };
    };
    const execute = async (name:string,args?:Record<string,unknown>) => {
      const id = session();
      if (!id || id !== args?.sessionId || !available(name)) throw Error('Inactive session');
      const record = () => this.records.get(id) ?? idle;
      const before = record();
      if (name === 'memory.review') {
        const filter = typeof args.filter === 'string' && filters.has(args.filter) ? args.filter : 'all';
        this.change(id,{...before,reviewing:true,filter});
        navigate(memory+':memory');
        return;
      }
      if (name === 'memory.audit') {
        this.change(id,{...before,reviewing:false});
        navigate(audit+':observability');
        return;
      }
      if (name === 'memory.model') {
        const selected = await model();
        if (!enabled() || id !== session()) throw Error('Inactive session');
        return selected;
      }
      if (name === 'memory.checked' && before.phase === 'uncertain') {
        this.change(id,{phase:'idle',filter:before.filter,reviewing:before.reviewing});
        return;
      }
      if (name !== 'memory.submit' || before.phase === 'pending' || before.phase === 'uncertain') {
        throw Error('Review required');
      }
      this.change(id,{phase:'pending',filter:before.filter,reviewing:before.reviewing});
      let sent = false;
      try {
        const expected = args.model as Model | undefined;
        const selected = await model();
        if (!selected || selected.model !== expected?.model || selected.provider !== expected.provider ||
            id !== session() || args.project !== sourceProject() || !enabled()) throw Error('Review required');
        sent = true;
        const result = await post('/distill/'+encodeURIComponent(id));
        if (!enabled() || result?.session_id !== id || typeof result.skipped !== 'boolean' ||
            !count(result.memories_saved) || !count(result.graph_edges_upserted) || !count(result.index_failures ?? 0)) {
          throw Error('Receipt unavailable');
        }
        this.change(id,{...record(),phase:'done',memories:result.memories_saved,
          edges:result.graph_edges_upserted,skipped:result.skipped,indexFailures:result.index_failures});
        return result;
      } catch (error) {
        const status = (error as {status?:number} | null)?.status;
        const uncertain = sent && status !== 401 && status !== 403;
        this.change(id,{...(uncertain ? record() : before),filter:record().filter,
          reviewing:record().reviewing,phase:uncertain ? 'uncertain' : before.phase});
        throw error;
      }
    };
    return {available,execute,snapshot,subscribe:this.subscribe};
  }
}
