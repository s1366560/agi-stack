import type { PluginUiBindingSpec } from '@/generated/PluginUiBindingSpec';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiAssemblySlotDto } from '@/generated/UiAssemblySlotDto';

type Surface = Omit<PluginUiBindingSpec, 'role' | 'version'>;
type Adapter = { owner: string; legacy: Surface };

// Historic, scoped host bridges. The owner and bridge type are upper bounds
// on a package's authority. Only packages without a binding may use these old
// local keys. Ordinary views need no registration here (useViewPages).
const bridges = {
  chat: { owner:'agistack.agent-runtime', legacy:{target:'view', key:'chat'} },
  workspace: { owner:'agistack.dev-workspace', legacy:{target:'view', key:'terminal', provider:'WorkspaceSurface'} },
  'model-selector': { owner:'agistack.llm-router', legacy:{target:'settings', key:'models-config', provider:'LlmProvider'} },
  changes: { owner:'agistack.deliverables', legacy:{target:'view', key:'changes', provider:'DeliverablesProvider'} },
  connections: { owner:'agistack.mcp', legacy:{target:'view', key:'mcp'} },
  resources: { owner:'agistack.skills-rules', legacy:{target:'slot', key:'skills', slot:'workspace.resources', provider:'SkillsProvider'} },
  workflows: { owner:'agistack.workflows', legacy:{target:'slot', key:'workflows', slot:'orchestration.workflows', provider:'WorkflowProvider'} },
  schedules: { owner:'agistack.orchestration', legacy:{target:'view', key:'schedules', provider:'SchedulesProvider'} },
  team: { owner:'agistack.subagent-team', legacy:{target:'view', key:'team', provider:'TeamProvider'} },
  standalone: { owner:'agistack.bot', legacy:{target:'view', key:'workspace', provider:'StandaloneProvider'} },
  plan: { owner:'agistack.plan-todo', legacy:{target:'slot', key:'plan', slot:'rightbar.tab.body', provider:'PlanSurface'} },
} satisfies Record<string, Adapter>;

export type Role = keyof typeof bridges;
export function resolveSurface(assembly: UiAssemblyDto | undefined, role: Role) {
  const { owner, legacy }: Adapter = bridges[role];
  const hints = assembly?.surface_bindings;
  if (hints === undefined || (hints && !Object.hasOwn(hints, owner))) {
    return { owner, valid:true, legacy:true, surface:legacy };
  }
  const source = hints?.[owner];
  // Never fall back on an explicit incompatible declaration, or accept an
  // arbitrary provider/slot exported by another module of the same plugin.
  const valid = !!source && !!assembly?.sandbox_plugins?.includes(owner) && source.version === 1 && source.role === role
    && source.target === legacy.target && source.provider === legacy.provider && source.slot === legacy.slot
    && typeof source.key === 'string' && /^[a-zA-Z0-9_.-]{1,96}$/.test(source.key)
    && !['__proto__','constructor','prototype'].includes(source.key);
  return { owner, valid, legacy:false, surface:valid ? source : legacy };
}

// Slot-specific callbacks are exposed only for the same owner and key the
// page acquired. Without a lease, historical packages retain their old key.
export function surfaceSlot(assembly:UiAssemblyDto | undefined, role:Role, item:UiAssemblySlotDto) {
  const {owner,valid,surface} = resolveSurface(assembly,role);
  return valid && item.plugin_id === owner && item.slot === surface.slot && item.id === surface.key &&
    item.renderer === 'client_module';
}

export const legacyChatKey = bridges.chat.legacy.key;
export const legacyChatView = bridges.chat.owner + ':' + legacyChatKey;
export const botOwner = bridges.standalone.owner;

export function surfaceViewId(assembly: UiAssemblyDto | undefined, role: 'chat' | 'standalone') {
  const {owner, valid, surface} = resolveSurface(assembly, role);
  return valid ? owner + ':' + surface.key : undefined;
}
