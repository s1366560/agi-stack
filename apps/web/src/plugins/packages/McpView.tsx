import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export function McpView({ sdk, Panel }: {
  sdk: PluginUiSdk; Panel: typeof import('@agistack/mcp-ui').McpSettingsPanel;
}) {
  return (
    <div className="panel-stack" style={{ flex: '1 0 auto' }}>
      <div
        data-testid="mcp-panel-host"
        style={{ display: 'flex', flex: '1 0 360px', flexDirection: 'column', minWidth: 0 }}
      >
        <Panel sdk={sdk} resources={null} />
      </div>
    </div>
  );
}
