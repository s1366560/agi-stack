import type { ScopeSources } from '@/plugins/packages/uiServices';

type SessionSource = NonNullable<ScopeSources['session']>;
export interface WorkspaceExecutionTarget {
  readonly mode: 'local' | 'cloud' | 'remote' | 'unknown';
  readonly label?: string;
}
const unknown: WorkspaceExecutionTarget = { mode: 'unknown' };

// The source belongs to a single chat runtime. Neither the session ID nor the
// device name is persisted or passed to another plugin.
function createReport(source: SessionSource) {
  const listeners = new Set<() => void>();
  let current: WorkspaceExecutionTarget | undefined;
  let owner: AbortSignal | undefined;
  let session: string | null = null;
  const publish = (next?: WorkspaceExecutionTarget) => {
    current = next;
    listeners.forEach((notify) => notify());
  };
  return {
    subscribe(notify: () => void) {
      listeners.add(notify);
      return () => { listeners.delete(notify); };
    },
    read: () => current,
    report(frame: AbortSignal, lifetime: AbortSignal, args: Record<string, unknown>) {
      const active = source.getSnapshot().sessionId;
      if (!active || active !== args.session || lifetime.aborted || frame.aborted
          || (owner && owner !== frame)) throw Error('Inactive execution selector');
      if (!owner) {
        owner = frame;
        const off = source.subscribe(() => {
          const next = source.getSnapshot().sessionId;
          if (next === session) return;
          session = next;
          publish(next ? unknown : undefined);
        });
        AbortSignal.any([frame, lifetime]).addEventListener('abort', () => {
          off();
          owner = undefined;
          session = null;
          publish();
        }, { once: true });
      }
      session = active;
      const { mode, label } = args;
      if (mode === 'remote' && typeof label === 'string' && label.trim() && label.length <= 128
          && !/[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/u.test(label)) {
        publish({ mode, label: label.trim() });
      } else {
        publish(mode === 'local' || mode === 'cloud' ? { mode } : unknown);
      }
    },
  };
}

const reports = new WeakMap<SessionSource, ReturnType<typeof createReport>>();

export function sessionExecution(source: SessionSource) {
  let entry = reports.get(source);
  if (!entry) {
    entry = createReport(source);
    reports.set(source, entry);
  }
  return entry;
}
