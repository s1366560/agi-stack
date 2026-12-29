import { useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { recordCommands } from '@/plugins/packages/automationNavigation';

export function SessionRecords({ sdk, sessionId, t, onOpen }: {
  onOpen?: () => void;
  sdk: PluginUiSdk;
  sessionId: string;
  t: (key: string) => string;
}) {
  const [error, setError] = useState(false);
  const panel = useRef<HTMLDetailsElement>(null);
  const commands = recordCommands.filter(sdk.commands.available);
  if (!sessionId || sessionId !== sdk.scope.getSnapshot().sessionId || !commands.length) return null;
  function open(command: string) {
    setError(false);
    if (panel.current) panel.current.open = false;
    void sdk.commands.execute(command, { sessionId }).then(() => onOpen?.()).catch(() => setError(true));
  }
  return <>
    <details ref={panel}>
      <summary>{t('automation.sameSession')}</summary>
      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', marginBlock: 6 }}>
        {commands.map(command =>
          <button type="button" className="btn sm" key={command} onClick={() => open(command)}>
            {t(command)}
          </button>)}
      </div>
    </details>
    {error && <span role="status">{t('automation.unavailable')}</span>}
  </>;
}
