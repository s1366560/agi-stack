import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { Panel } from '@agistack/ui-primitives';
import { ChangesReviewTab } from './ChangesReviewTab';

export function ChangesDeliverablesPanel({ sdk, params }: {
  sdk: PluginUiSdk;
  params?: Record<string,unknown>;
}) {
  return <Panel className="workspace-body panel-stack">
    <ChangesReviewTab sdk={sdk} params={params} revision={0} fullPage />
  </Panel>;
}
