import React, { useState } from 'react';
import { ConfirmDialog } from '@agistack/ui-primitives';
import type { PluginRetirementDto } from '@/generated/PluginRetirementDto';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { onHostAuthTokenChange } from '@/services/httpBase';

type Preview = PluginRetirementDto & { generation: string; tenants: number; keys: number };

const clusterScope = 'plugin_kv_all_cluster_tenants';

function canDelete(row: PluginRetirementDto): row is Preview {
  return row.state === 'retained'
    && (row.data_scope === 'plugin_kv_all_local_tenants' || row.data_scope === clusterScope)
    && !!row.generation && row.tenants !== null && row.keys !== null
    && Number.isSafeInteger(row.tenants) && Number.isSafeInteger(row.keys)
    && row.tenants >= 0 && row.keys >= 0;
}

export function PluginRetirements({ onChanged }: { onChanged?: () => Promise<void> }): React.JSX.Element {
  const { t } = useI18n();
  const [rows, setRows] = useState<PluginRetirementDto[]>();
  const [confirm, setConfirm] = useState<Preview>();
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);

  const request = React.useRef<AbortController | null>(null);
  React.useLayoutEffect(() => {
    const unsubscribe = onHostAuthTokenChange(() => {
      request.current?.abort();
      request.current = null;
      setRows(undefined);
      setConfirm(undefined);
      setFailed(false);
      setBusy(false);
    });
    return () => {
      unsubscribe();
      request.current?.abort();
    };
  }, []);

  const review = async (operation?: () => Promise<boolean>) => {
    if (request.current) return;
    const controller = new AbortController();
    request.current = controller;
    setBusy(true);
    setFailed(false);
    setConfirm(undefined);
    try {
      if (operation) {
        await operation();
        if (!controller.signal.aborted) await onChanged?.();
      }
      if (controller.signal.aborted) return;
      const result = await hostApiClient.pluginRetirements(controller.signal);
      if (!controller.signal.aborted) setRows(result);
    } catch {
      if (controller.signal.aborted) return;
      setRows(undefined);
      setFailed(true);
    } finally {
      if (!controller.signal.aborted) {
        request.current = null;
        setBusy(false);
      }
    }
  };

  return (
    <section style={{ display: 'grid', gap: 10, justifyItems: 'start' }}>
      <button type="button" className="btn sm" disabled={busy} onClick={() => void review()}>
        {t('plugin.retirement.review')}
      </button>
      {failed && <span role="alert">{t('plugin.retirement.failed')}</span>}
      {rows?.length === 0 && <span role="status">{t('plugin.retirement.empty')}</span>}
      {rows?.map(row => {
        const pending = row.state === 'cleanup_pending' || row.state === 'deletion_pending';
        const state = row.state === 'retained' ? t('plugin.retirement.retained')
          : row.state === 'cleanup_pending' ? t('plugin.retirement.cleanup')
          : row.state === 'deletion_pending' ? t('plugin.retirement.deletion')
          : t('plugin.retirement.quarantined');
        const id = row.plugin_id;
        const generation = row.generation;
        return (
          <div key={id} className="card installed-plugin">
            <div className="plugin-summary">
              <div className="plugin-name">
                <strong>{id} · {row.version}</strong>
                <span>{state}</span>
                {row.state === 'retained' && <span>{canDelete(row)
                  ? t(row.data_scope === clusterScope ? 'plugin.retirement.clusterCounts' : 'plugin.retirement.counts', { tenants: row.tenants, keys: row.keys })
                  : t('plugin.retirement.unavailable')}</span>}
              </div>
              {pending && generation && (
                <button type="button" className="btn sm" disabled={busy}
                  aria-label={t('plugin.retirement.retry') + ' · ' + id}
                  onClick={() => void review(() => hostApiClient.retryPluginRetirement(id, generation))}>
                  {t('plugin.retirement.retry')}
                </button>
              )}
              {canDelete(row) && (
                <button type="button" className="btn ghost sm" disabled={busy}
                  aria-label={t('plugin.retirement.delete') + ' · ' + id}
                  onClick={event => { event.currentTarget.focus(); setConfirm(row); }}>
                  {t('plugin.retirement.delete')}
                </button>
              )}
            </div>
          </div>
        );
      })}
      <ConfirmDialog open={!!confirm} tone="danger" busy={busy}
        title={t('plugin.retirement.title', { id: confirm?.plugin_id ?? '' })}
        description={confirm && t(confirm.data_scope === clusterScope ? 'plugin.retirement.clusterDescription' : 'plugin.retirement.description', {
          id: confirm.plugin_id, tenants: confirm.tenants, keys: confirm.keys,
        })}
        confirmLabel={t('plugin.retirement.delete')}
        cancelLabel={t('common.cancel')}
        onCancel={() => setConfirm(undefined)}
        onConfirm={() => {
          if (confirm) void review(() => hostApiClient.deletePluginData(confirm.plugin_id, {
            confirm_plugin_id: confirm.plugin_id, generation: confirm.generation,
            expected_tenants: confirm.tenants, expected_keys: confirm.keys,
          }));
        }}
      />
    </section>
  );
}
