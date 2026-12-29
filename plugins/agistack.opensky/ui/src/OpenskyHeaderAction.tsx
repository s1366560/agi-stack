import type React from 'react';
import { Sparkles } from 'lucide-react';
import {
  useI18n,
  usePluginScope,
  type PluginSlotProps,
} from '@agistack/plugin-ui-sdk';
import { translateOpensky } from './locale';

export function OpenskyHeaderAction({
  sdk,
  open,
}: Pick<PluginSlotProps, 'sdk' | 'open'>): React.JSX.Element {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const label = translateOpensky('opensky.header.label', scopeLocale || i18nLocale || 'en', t);
  const handleClick = (): void => {
    if (open) {
      open();
    } else {
      sdk.ui.navigate('agistack.opensky:opensky-workbench');
    }
  };
  return (
    <button
      type="button"
      className="btn ghost sm"
      data-testid="opensky-header-action"
      aria-label={label}
      title={label}
      onClick={handleClick}
    >
      <Sparkles size={15} />
      <span>Opensky</span>
    </button>
  );
}
