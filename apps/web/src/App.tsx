import type React from 'react';
import { ToastProvider } from '@agistack/ui-primitives';

import { HostAppShell } from '@/host/HostAppShell';
import { useI18n } from '@/i18n/localeRuntime';

export function App(): React.JSX.Element {
  const { t } = useI18n();
  return (
    <ToastProvider dismissLabel={t('common.close')}>
      <HostAppShell />
    </ToastProvider>
  );
}
