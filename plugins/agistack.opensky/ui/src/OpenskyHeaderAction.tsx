import { useState, type JSX } from 'react';
import { Sparkles } from 'lucide-react';
import {
  useI18n,
  usePluginScope,
  type PluginSlotProps,
} from '@agistack/plugin-ui-sdk';
import { translateOpensky } from './locale';
import { submitCommand } from './openskyApi';

export function OpenskyHeaderAction({
  sdk,
  open,
}: Pick<PluginSlotProps, 'sdk' | 'open'>): JSX.Element {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const label = translateOpensky('opensky.header.label', activeLocale, t);
  const [busy, setBusy] = useState(false);

  const openWorkbench = (): void => {
    if (open) {
      open();
    } else {
      sdk.ui.navigate('agistack.opensky:opensky-workbench');
    }
  };

  const handleClick = async (): Promise<void> => {
    if (busy) return;
    setBusy(true);
    try {
      const res = await submitCommand(sdk, {
        text: '/bar toggle',
        locale: activeLocale,
        source: 'header',
        session_id: null,
        display_id: null,
        window_only: null,
      });
      if (res?.status !== 'completed' && res?.status !== 'ok') {
        openWorkbench();
      }
    } catch {
      openWorkbench();
    } finally {
      setBusy(false);
    }
  };

  return (
    <button
      type="button"
      className="btn ghost sm"
      data-testid="opensky-header-action"
      aria-label={label}
      title={label}
      disabled={busy}
      onClick={() => void handleClick()}
    >
      <Sparkles size={15} />
      <span>Opensky</span>
    </button>
  );
}
