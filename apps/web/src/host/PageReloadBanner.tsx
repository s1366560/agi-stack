import { ConfirmDialog, StatusBanner } from '@agistack/ui-primitives';
import { RefreshCw, X } from 'lucide-react';
import type React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useI18n } from '@/i18n/localeRuntime';
import { restartInspection, type DesktopWork } from './desktopRestart';
import { usePluginTasks } from './notifications/pluginTasks';
import { useStorageRisks } from './notifications/storage';
import type { NotificationStore } from './notifications/store';

export interface SafePageReloadController {
  requestReload: () => Promise<void>;
  banner: React.JSX.Element | null;
}

/**
 * Coordinates a global dismissible plugin page-reload banner and safe reload
 * guard (reloads directly when clean, confirms via ConfirmDialog with TOCTOU
 * token re-check when drafts or approvals are active, and blocks when critical
 * saves are running).
 */
export function useSafePageReload({
  pageUpdates,
  profile,
  notices,
  work,
  onReload,
}: {
  pageUpdates: readonly string[];
  profile?: string;
  notices: NotificationStore;
  work: DesktopWork;
  onReload?: () => void;
}): SafePageReloadController {
  const { t, locale } = useI18n();
  const risks = useStorageRisks();
  const taskWatch = usePluginTasks();
  const inspectRef = useRef<ReturnType<typeof restartInspection> | null>(null);
  const latest = useRef({ locale, risks, work, onReload, taskWatch });
  latest.current = { locale, risks, work, onReload, taskWatch };

  const updatesKey = pageUpdates.join(',');
  const [dismissedKey, setDismissedKey] = useState<string>('');
  const [confirmState, setConfirmState] = useState<{ items: string[]; token: string } | null>(null);
  const [blockedItems, setBlockedItems] = useState<string[] | null>(null);

  useEffect(() => {
    if (!updatesKey) {
      setDismissedKey('');
      setBlockedItems(null);
      setConfirmState(null);
    }
  }, [updatesKey]);

  const performReload = useCallback(() => {
    setConfirmState(null);
    setBlockedItems(null);
    if (latest.current.onReload) latest.current.onReload();
    else window.location.reload();
  }, []);

  const runInspection = useCallback(async () => {
    const inspect = (inspectRef.current ??= restartInspection());
    try {
      return await inspect(() => {
        const { work: currentWork, risks: currentRisks, locale: currentLocale, taskWatch: watch } = latest.current;
        return {
          ...currentWork,
          scope: 'page-reload',
          locale: currentLocale,
          notices: notices.read().current,
          risks: currentRisks.filter(
            (risk) => risk.owner === currentWork.owner && currentWork.active.includes(risk.plugin),
          ),
          activePluginTasks: watch?.progress.active().map((row) => row.plugin_id),
        };
      });
    } catch {
      return { blocked: true, items: [t('plugin.ops.reloadBlocked')], token: '' };
    }
  }, [notices, t]);

  const requestReload = useCallback(async () => {
    setBlockedItems(null);
    const report = await runInspection();
    if (report.blocked) {
      setConfirmState(null);
      setBlockedItems(report.items);
      return;
    }
    if (report.items.length > 0) {
      setConfirmState({ items: report.items, token: report.token });
      return;
    }
    performReload();
  }, [performReload, runInspection]);

  const confirmReload = useCallback(async () => {
    const accepted = confirmState?.token;
    const report = await runInspection();
    if (report.blocked) {
      setConfirmState(null);
      setBlockedItems(report.items);
      return;
    }
    if (report.items.length > 0 && report.token !== accepted) {
      setConfirmState({ items: report.items, token: report.token });
      return;
    }
    performReload();
  }, [confirmState?.token, performReload, runInspection]);

  const showBanner = pageUpdates.length > 0 && dismissedKey !== updatesKey;
  const confirmItems = confirmState?.items ?? null;
  const banner =
    showBanner || blockedItems || confirmItems ? (
      <>
        {showBanner && (
          <StatusBanner tone="warning" role="status">
            <div data-testid="global-page-reload-banner" style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap', width: '100%' }}>
              <span>
                {t(profile === 'desktop' ? 'plugin.ops.reloadWindow' : 'plugin.ops.reloadPage', {
                  plugins: pageUpdates.join(', '),
                })}
              </span>
              <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
                <button
                  type="button"
                  className="btn sm"
                  data-testid="global-page-reload-btn"
                  onClick={() => void requestReload()}
                >
                  <RefreshCw size={12} /> {t('plugin.ops.reloadNow')}
                </button>
                <button
                  type="button"
                  className="btn ghost sm"
                  data-testid="global-page-reload-dismiss"
                  onClick={() => setDismissedKey(updatesKey)}
                  aria-label={t('plugin.ops.dismiss')}
                >
                  <X size={12} /> {t('plugin.ops.dismiss')}
                </button>
              </div>
            </div>
          </StatusBanner>
        )}
        {blockedItems && (
          <StatusBanner tone="danger" role="alert">
            <div data-testid="global-page-reload-blocked">
              {t('plugin.ops.reloadBlocked')} {blockedItems.join(' · ')}
            </div>
          </StatusBanner>
        )}
        <ConfirmDialog
          open={Boolean(confirmItems)}
          title={t('plugin.ops.reloadConfirmTitle')}
          description={
            confirmItems ? (
              <div>
                <p style={{ marginTop: 0 }}>{t('plugin.ops.reloadConfirmDescription')}</p>
                <ul style={{ margin: '6px 0 0 18px', padding: 0 }}>
                  {confirmItems.map((item) => (
                    <li key={item}>{item}</li>
                  ))}
                </ul>
              </div>
            ) : undefined
          }
          confirmLabel={t('plugin.ops.reloadConfirmAction')}
          cancelLabel={t('common.cancel')}
          onConfirm={() => void confirmReload()}
          onCancel={() => setConfirmState(null)}
        />
      </>
    ) : null;

  return { requestReload, banner };
}
