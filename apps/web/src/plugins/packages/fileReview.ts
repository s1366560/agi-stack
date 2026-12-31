import type { PluginScope } from '@agistack/plugin-ui-sdk';

type State = NonNullable<PluginScope['fileReview']>;
let sequence = 0;
const epoch = () => String(++sequence);

/** A document must still fetch and authorize its own diff. Only a version from
 * that diff can identify the same reviewed file in another document. */
export class FileReview {
  private scope?: string;
  private current?: State;
  private owner?: AbortSignal;
  private readonly listeners = new Set<() => void>();

  reset() {
    this.scope = undefined;
    this.current = undefined;
    this.owner = undefined;
    this.listeners.forEach(listener => listener());
  }

  private update(state: State) {
    this.current = Object.freeze(state);
    this.listeners.forEach(listener => listener());
    return true;
  }

  bind(signal: AbortSignal) {
    signal.addEventListener('abort', () => {
      if (signal !== this.owner || !this.current) return;
      this.owner = undefined;
      this.update({...this.current, epoch:epoch(), action:'uncertain'});
    }, {once:true});
    return {
      subscribe: (listener:()=>void) => {
        this.listeners.add(listener);
        return () => this.listeners.delete(listener);
      },
      snapshot: (session:string|null, revision:number|undefined, writable=true): State => {
        const scope = JSON.stringify([session,revision,writable]);
        if (!this.current || this.scope !== scope) {
          this.scope = scope;
          this.owner = undefined;
          this.current = Object.freeze({epoch:epoch(),action:'select',writable});
        }
        return this.current;
      },
      execute: (args:Record<string,unknown>|undefined, state:State):boolean => {
        if (signal.aborted || state !== this.current || args?.epoch !== state.epoch) return false;
        const {version,action} = args;
        if (action === 'checked') {
          if (this.owner || (state.action !== 'uncertain' && state.action !== 'changed')) return false;
          return this.update({...state,action:'select'});
        }
        if (typeof version !== 'string' || !/^[a-f0-9]{64}$/.test(version)) return false;
        if (action === 'select' || action === 'begin') {
          if (this.owner) return false;
          if (action === 'begin') {
            if (!state.writable || state.action === 'uncertain') return false;
            this.owner = signal;
          } else if (state.action === 'uncertain') {
            // Inspecting another file is safe. It cannot confirm an earlier write.
            return state.version === version || this.update({...state,version});
          } else if (state.action === action && state.version === version) return true;
          return this.update({...state,version,action});
        }
        if (signal !== this.owner || version !== state.version) return false;
        if (action !== 'changed' && action !== 'uncertain' && action !== 'reverted' &&
            action !== 'deleted' && action !== 'unchanged') return false;
        this.owner = undefined;
        return this.update({...state,epoch:epoch(),action});
      },
    };
  }
}
