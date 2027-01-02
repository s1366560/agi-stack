import { legacyChatView } from './surfacePolicy';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import { principalPermission } from '@/host/principalPermission';

const destinations = [
  { command: 'automation.jobs', plugin: 'agistack.orchestration', view: 'agistack.orchestration:schedules', tab: '/jobs' },
  { command: 'automation.workflows', plugin: 'agistack.workflows', view: 'host:workflows' },
  { command: 'automation.team', plugin: 'agistack.subagent-team', view: 'agistack.subagent-team:team' },
  { command: 'automation.remote', plugin: 'agistack.cloud-edge', view: 'agistack.cloud-edge:cloud-edge-devices' },
  { command: 'automation.chat', plugin: 'agistack.agent-runtime', view: legacyChatView },
] as const;

export const recordCommands = destinations.map(d => d.command);
export function recordSurface(owner: string, name: string) {
  return destinations.some(d => d.plugin === owner && d.command !== 'automation.chat' && d.view === owner + ':' + name);
}

type Ports = {
  owner: string;
  active: (plugin: string) => boolean;
  principal: () => PrincipalDto | null;
  session: () => string | null;
  navigate: (view: string) => void;
  lifetime: AbortSignal;
};

/** A link can only reveal another view in the current session. No caller-
 * supplied URL, request payload, session switch or remote session is accepted. */
export class AutomationNavigation {
  private chatView: string | null = legacyChatView;
  private views = new Set<string>();
  private listeners = new Set<() => void>();

  update(views: readonly string[], chatView: string | null = legacyChatView) {
    const next = new Set(views);
    if (this.chatView === chatView && next.size === this.views.size && views.every(view => this.views.has(view))) return;
    this.chatView = chatView;
    this.views = next;
    this.listeners.forEach(listener => listener());
  }

  bind({ owner, active, principal, session, navigate, lifetime }: Ports) {
    const source = destinations.find(d => d.plugin === owner && d.command !== 'automation.chat');
    if (!source) return;
    const allowed = ({ plugin, view }: typeof destinations[number]) => {
      const provider = plugin === 'agistack.subagent-team' ? 'agistack.agent-runtime' : plugin;
      return this.views.has(view) && active(plugin) && principalPermission(principal(), provider + ':read');
    };
    const resolve = (command: string) => {
      const entry = destinations.find(d => d.command === command);
      const target = entry?.command === 'automation.chat' ? {...entry,view:this.chatView ?? ''} : entry;
      return target && target !== source && !lifetime.aborted && session() && active('agistack.agent-runtime') &&
        principalPermission(principal(), 'agistack.agent-runtime:read') && allowed(source) && allowed(target)
        ? target : undefined;
    };
    return {
      subscribe: (listener: () => void) => {
        this.listeners.add(listener);
        return () => this.listeners.delete(listener);
      },
      available: (command: string) => !!resolve(command),
      execute: (command: string, args?: Record<string, unknown>) => {
        const target = resolve(command);
        if (!target || session() !== args?.sessionId || !args || Object.keys(args).length !== 1) {
          throw new Error('Inactive record');
        }
        navigate(target.view + ('tab' in target ? target.tab : ''));
      },
    };
  }
}
