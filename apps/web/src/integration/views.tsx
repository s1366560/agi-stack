import { useMemo, useState, type ComponentProps } from 'react';
import { ChatWorkbench as Chat } from '@agistack/agent-runtime-ui';
import { WorkspaceTreeSidebar as Sidebar } from '@agistack/dev-workspace-ui/sidebar';
import { useSessionNavigation } from '@agistack/agent-runtime-ui/navigation';
import { LlmProvider } from '@agistack/llm-router-ui/provider';
import { SkillsSettingsView } from '@agistack/skills-rules-ui';
import { SkillsProvider } from '@agistack/skills-rules-ui/provider';
import { WorkflowProvider } from '@agistack/workflows-ui/provider';
import { WorkflowPanel } from '@agistack/workflows-ui';
import { SchedulesPanel as Schedules } from '@agistack/orchestration-ui';
import type { ClientPluginViewProps } from '@agistack/plugin-ui-sdk';
import { AgentBindings } from '@/integration/AgentFixtures';
import { McpSettingsPanel as Panel } from '@agistack/mcp-ui';
import { McpView } from '@/plugins/packages/McpView';
import { WorkspaceProvider } from './WorkspaceFixtures';
import { SlotRegistry, SlotRegistryProvider } from '@/slots/SlotRegistry';
import { host, testSdk } from './render';

export function ChatWorkbench(props: Omit<ComponentProps<typeof Chat>, 'sdk'>) {
  return <AgentBindings><Chat {...props} sdk={testSdk('agent-runtime')} /></AgentBindings>;
}

export function WorkspaceTreeSidebar({ sdk, host }: ClientPluginViewProps) {
  return <Sidebar host={host} navigation={useSessionNavigation(sdk)} />;
}

// The guest frame has no access to host outlets. Keep the source fixture
// from mounting a second resources slot without the host rescan callback.
function McpGuestPanel(props: ComponentProps<typeof Panel>) {
  return <Panel {...props} resources={false} />;
}

export function SkillsView() {
  const [skillsSdk] = useState(() => testSdk('skills-rules'));
  return (
    <SkillsProvider sdk={skillsSdk} hostRuntime={host}>
      <WorkspaceProvider sdk={testSdk('dev-workspace')} hostRuntime={host}>
        <SkillsSettingsView sdk={skillsSdk} />
      </WorkspaceProvider>
    </SkillsProvider>
  );
}

export function McpSettingsPanel() {
  const [mcpSdk] = useState(() => testSdk('mcp'));
  const registry = useMemo(() => new SlotRegistry(), []);
  return (
    <SlotRegistryProvider registry={registry}>
      <LlmProvider sdk={testSdk('llm-router')} hostRuntime={host}>
        <SkillsProvider sdk={testSdk('skills-rules')} hostRuntime={host}>
          <WorkflowProvider sdk={testSdk('workflows')} hostRuntime={host}>
            <WorkspaceProvider sdk={testSdk('dev-workspace')} hostRuntime={host}>
              <McpView Panel={McpGuestPanel} sdk={mcpSdk} />
            </WorkspaceProvider>
          </WorkflowProvider>
        </SkillsProvider>
      </LlmProvider>
    </SlotRegistryProvider>
  );
}

export function SchedulesPanel() {
  const workflows = {...testSdk('workflows'),auth:{getPrincipal:()=>({
    tenant_id:'default',user_id:'desktop',email:'',role:'member',auth_method:'local_ipc',permissions:[],
  })}};
  return <WorkflowProvider sdk={workflows} hostRuntime={host}>
    <Schedules sdk={{...testSdk('orchestration'), auth:workflows.auth}}><WorkflowPanel /></Schedules>
  </WorkflowProvider>;
}
