import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { StatusBanner } from '@agistack/ui-primitives';

import { sidecarRenderer, type SidecarOptions } from './PluginSidecar';
import { FirstBootSetup, SetupDetails } from '@/components/FirstBootSetupOverlay';
import { isClusterWritesPaused, PluginClusterSyncBanner } from '@/components/PluginClusterSyncBanner';
import { PluginInstallReview } from '@/components/PluginInstallReview';
import { PluginInstalledTab, type PluginEditorOptions, type InstalledLocation } from '@/components/PluginInstalledTab';
import { matchesBatchSelection, needsApproval, PluginBatchUpdateReview, validReview } from './PluginUpdateReview';
import { PluginPanelHeader, type PluginSubTab } from './PluginPanelHeader';
import { TaskReceipt, taskRenderer, usePluginListNavigation } from './PluginListNavigation';
import { PluginMarketTab } from '@/components/PluginMarketTab';
import { PluginCustomInstallTab, PluginTasksTab } from '@/components/PluginOpsTabs';
import { PluginDiagnosticsTab } from '@/components/PluginDiagnosticsTab';
import { syncPluginUiSlots } from '@/host/syncPluginUiSlots';
import { notifyPluginsMutated, publishDiscoveredPluginUpdates } from '@/host/usePluginUpdateDiscovery';
import { useDeveloperMode } from '@/host/developerMode';
import { useI18n, type I18nKey, type TranslationParams } from '@/i18n/localeRuntime';
import { InlineIssues } from '@/host/notifications/InlineIssues';
import { declaresNotifications } from './NotificationGrant';
import { usePanel } from '@/host/notifications/panels';
import { inProgress, pluginLabel, usePluginTaskPolling, usePluginTasks, useVisibleTasks } from '@/host/notifications/pluginTasks';
import { MarketConnection } from './MarketConnection';
import { marketIssue, marketIssueArgs } from './marketIssues';
import { HttpError } from '@/services/httpBase';
import { hostApiClient } from '@/services/hostApiClient';
import { useSlotRegistry } from '@/slots/SlotRegistry';
import type { CompatibilityExemptionDto } from '@/generated/CompatibilityExemptionDto';
import type { InstallPlanDto } from '@/generated/InstallPlanDto';
import type { MarketIndexConfigDto } from '@/generated/MarketIndexConfigDto';
import type { MarketPackSummaryDto } from '@/generated/MarketPackSummaryDto';
import type { MarketSearchResponseDto } from '@/generated/MarketSearchResponseDto';
import type { PluginDiagnosticsDto } from '@/generated/PluginDiagnosticsDto';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';
import type { PluginInstallRequestDto } from '@/generated/PluginInstallRequestDto';
import type { PluginLogEntryDto } from '@/generated/PluginLogEntryDto';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';
import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';
import type { PluginUpdatePreviewErrorDto } from '@/generated/PluginUpdatePreviewErrorDto';
import type { PluginUpdateRequestDto } from '@/generated/PluginUpdateRequestDto';
import type { PluginUpdateReviewDto } from '@/generated/PluginUpdateReviewDto';
import type { TrustedPublisherDto } from '@/generated/TrustedPublisherDto';

type PanelMessage = { key: I18nKey; params?: TranslationParams; detail?: string };

function reviewError(error: unknown): PanelMessage {
  return marketIssue(error) ?? { key: error instanceof HttpError && [400,409].includes(error.status)
    ? 'plugin.update.stale' : 'notice.reviewAction' };
}

type BatchUpdate =
  | { phase: 'previewing' | 'applying' }
  | { phase: 'review'; rows: PluginUpdateReviewDto[]; errors: PluginUpdatePreviewErrorDto[] };

export type PluginNavigation = { tab: PluginSubTab; select: (tab: PluginSubTab) => void };

export function PluginsPanel({
  navigation, profile, pageUpdates, discoveredUpdates, onReloadPage, onOpenPlugins, onAssemblyChanged,
  access, onConfigure, sections, onCheckMarket, sidecarRoutes, canManageMcp,
}: PluginEditorOptions & SidecarOptions & {
  navigation?: PluginNavigation;
  profile?: string;
  pageUpdates?: readonly string[];
  discoveredUpdates?: readonly PluginUpdateCandidateDto[];
  onReloadPage?: () => void;
  onCheckMarket?: (host?: string) => void;
  onOpenPlugins?: (targetView?: string) => void;
  onAssemblyChanged?: () => Promise<void>;
}): React.JSX.Element {
  const { t } = useI18n();
  const registry = useSlotRegistry();
  const [localTab, selectLocalTab] = useState<PluginSubTab>('installed');
  const { tab: subTab, select: setSubTab } = navigation ?? { tab: localTab, select: selectLocalTab };
  const manage = !!access.can_manage_plugins;
  const selectedTab = manage ? subTab : 'installed';
  const [overview, setOverview] = useState<Awaited<ReturnType<typeof hostApiClient.getPluginsOverview>> | null>(null);
  const [localTasks, setTasks] = useState<PluginTaskDto[]>([]);
  const tasks = useVisibleTasks(localTasks,manage);
  const [receipt, setReceipt] = useState<{tab: PluginSubTab; tasks:PluginTaskDto[]}>();
  const installedLocation = useRef<InstalledLocation>({filter:'all',expanded:null});
  const taskRevision = useRef(0);
  const [taskRequest, setTaskRequest] = useState(selectedTab === 'tasks' ? 1 : 0);
  const taskTabOpen = useRef(selectedTab === 'tasks');
  const activeTasksCount = tasks.filter(inProgress).length;
  const hasRunningTask = activeTasksCount > 0;
  const deferOverview = selectedTab === 'tasks' && (hasRunningTask || taskRequest > 0);
  const [packs, setPacks] = useState<MarketPackSummaryDto[]>([]);
  const [market, setMarket] = useState<MarketSearchResponseDto | null>(null);
  const [searching, setSearching] = useState(false);
  const [marketRevision, setMarketRevision] = useState(0);
  const [indexes, setIndexes] = useState<MarketIndexConfigDto[]>([]);
  const [marketReady, setMarketReady] = useState(false);
  const [canEditIndexes,setCanEditIndexes] = useState(false);
  const [publishers, setPublishers] = useState<TrustedPublisherDto[]>([]);
  const [updates, setUpdates] = useState<PluginUpdateCandidateDto[]>(() => discoveredUpdates ? [...discoveredUpdates] : []);
  const [checkingUpdates, setCheckingUpdates] = useState(false);
  const [pendingUpdate, setPendingUpdate] = useState<{ spec: string; report: PluginInspectDto } | null>(null);
  const [batch, setBatch] = useState<BatchUpdate | null>(null);
  const previewRequest = useRef<AbortController | null>(null);
  const [exemptions, setExemptions] = useState<CompatibilityExemptionDto[]>([]);
  const [logs, setLogs] = useState<PluginLogEntryDto[]>([]);
  const [diagnostics, setDiagnostics] = useState<PluginDiagnosticsDto | null>(null);
  const [query, setQuery] = useState('');
  const [category, setCategory] = useState('all');
  const [kind, setKind] = useState('all');
  const [selectedIndex, setSelectedIndex] = useState<string>();
  const localIndex = indexes.find(index => index.kind === 'local_dir' && index.enabled);
  const indexId = selectedIndex ?? localIndex?.id ?? '';
  const localMarket = indexId === localIndex?.id;
  const [updatesOnly, setUpdatesOnly] = useState(false);
  const [page, setPage] = useState(1);
  const [sort, setSort] = useState('relevance');
  const [loading, setLoading] = useState(false);
  const [notice, setNotice] = useState<PanelMessage | null>(null);
  const location = usePluginListNavigation(selectedTab, selectedTab === 'market' ? !!market : !!overview, setSubTab);
  const openTasks = (id?: string) => location.choose('tasks', id);
  const progress = manage ? taskRenderer(tasks, receipt?.tasks, openTasks) : undefined;
  const panel = usePanel(`plugins:${selectedTab}`);
  const tracking = usePluginTasks();
  const setError = (error: PanelMessage | null) => {
    if (error) panel.report('action',error.key,error.detail);
    else panel.resolve('action','removed');
  };
  useEffect(() => { if (discoveredUpdates) setUpdates([...discoveredUpdates]); }, [discoveredUpdates]);
  useEffect(() => {
    if (!notice) return;
    const timer = setTimeout(() => setNotice(null), 3200);
    return () => clearTimeout(timer);
  },[notice]);

  const overviewRequest = useRef(0);
  const marketRequest = useRef(0);
  const syncRequest = useRef(0);
  const activeTab = useRef<PluginSubTab | null>(selectedTab);
  useLayoutEffect(() => {
    activeTab.current = selectedTab;
    setReceipt(current => current?.tab === selectedTab ? current : undefined);
    return () => { activeTab.current = null; };
  }, [selectedTab]);

  const reportCheck = (result: PanelMessage) => {
    panel.remember(result.key, undefined, result.params);
    if (activeTab.current === selectedTab) setNotice(result);
  };

  const loadMarket = useCallback(async () => {
    const request = ++marketRequest.current;
    setSearching(true);
    try {
      const result = await hostApiClient.searchPluginMarket({
        q: query.trim() || undefined,
        category: category === 'all' ? undefined : category,
        kind: kind === 'all' ? undefined : kind,
        index_id: indexId || undefined,
        updates_only: updatesOnly || undefined,
        page,
        sort,
      });
      if (request === marketRequest.current) {
        setMarket(result);
        panel.resolve('market');
      }
    } catch (err) {
      if (request === marketRequest.current) {
        setMarket(null);
        panel.report('market', ...marketIssueArgs(err, 'notice.marketRead'));
      }
    } finally {
      if (request === marketRequest.current) setSearching(false);
    }
  }, [panel,category, indexId, kind, page, query, sort, updatesOnly]);

  const loadAll = useCallback(async () => {
    const tab = selectedTab;
    if (tab !== activeTab.current) return;
    const request = ++overviewRequest.current;
    const revision = taskRevision.current;
    setLoading(true);
    try {
      if (tab === 'diagnostics') setCanEditIndexes(false);
      const applyTasks = tracking?.beginRead();
      const ov = await hostApiClient.getPluginsOverview();
      if (request !== overviewRequest.current) return;
      setOverview(ov);
      // Once polling starts it owns the terminal transition and refreshes
      // the assembly, even if an overview sees the completed batch first.
      if (revision === taskRevision.current) {
        applyTasks?.(ov.tasks, ov.pending_restarts, ov.cluster_sync);
        setTasks(current => current.some(inProgress) ? current : ov.tasks);
      }
      // The full Host assembly owns slots when this panel is embedded in the shell.
      if (!onAssemblyChanged) syncPluginUiSlots(registry, ov.active_ui_slots, onOpenPlugins);
      // Diagnostics probes every remote index. Market discovery must stay offline.
      if (tab === 'diagnostics' || (tab === 'custom' && !profile)) {
        const next = await hostApiClient.getPluginDiagnostics().catch(() => null);
        if (request !== overviewRequest.current) return;
        setDiagnostics(next);
        if (next) panel.resolve('diagnostics');
        else if (tab === 'diagnostics') panel.report('diagnostics','notice.pluginsRead');
      }
      if (tab === 'market') {
        const idxs = await hostApiClient.listMarketIndexes();
        if (request !== overviewRequest.current) return;
        setIndexes(idxs);
        setSelectedIndex(id => id && !idxs.some(i => i.enabled && i.id === id) ? undefined : id);
        setMarketReady(true);
      }
      if (tab === 'diagnostics') {
        const [idxs, pubs, ex, lg] = await Promise.allSettled([
          hostApiClient.listMarketIndexes(),
          hostApiClient.listTrustedPublishers(),
          hostApiClient.listPluginExemptions(),
          hostApiClient.listPluginLogs({ limit: 80 }),
        ]);
        if (request !== overviewRequest.current) return;
        setCanEditIndexes(idxs.status === 'fulfilled');
        if (idxs.status === 'fulfilled') setIndexes(idxs.value);
        if (pubs.status === 'fulfilled') setPublishers(pubs.value);
        if (ex.status === 'fulfilled') setExemptions(ex.value);
        if (lg.status === 'fulfilled') setLogs(lg.value);
        if ([idxs,pubs,ex,lg].some(result=>result.status==='rejected')) {
          panel.report('read','notice.pluginsRead');
          return;
        }
      }
      panel.resolve('read');
    } catch {
      if (request === overviewRequest.current) panel.report('read',
        tab === 'market' ? 'notice.marketRead' : 'notice.pluginsRead');
    } finally {
      if (request === overviewRequest.current) setLoading(false);
    }
  }, [onAssemblyChanged, onOpenPlugins, profile, registry, panel, tracking, selectedTab]);

  // The settings dialog can save a different instance (including an inactive
  // one) while this panel remains mounted. Refresh the overview with each new
  // assembly so lifecycle actions use its current profile version.
  useEffect(() => {
    // Another window may have queued a batch while Installed is still loading.
    const enteringTasks = selectedTab === 'tasks' && !taskTabOpen.current;
    taskTabOpen.current = selectedTab === 'tasks';
    if (enteringTasks && !deferOverview) setTaskRequest(1);
    // Opening Tasks and each hot-mount event would otherwise queue another
    // profile read behind the installer. Resume when the task feed settles.
    if (deferOverview || enteringTasks) {
      setLoading(false);
      return;
    }
    void loadAll();
    return () => { overviewRequest.current++; };
  }, [loadAll, selectedTab, sections, deferOverview]);

  useEffect(() => {
    if (selectedTab !== 'market') {
      setMarketReady(false);
      setMarket(null);
    } else if (marketReady) {
      void loadMarket();
    }
    return () => { marketRequest.current++; };
  }, [loadMarket, marketReady, marketRevision, selectedTab]);

  useEffect(() => {
    if (!marketReady || localMarket || selectedTab !== 'market') {
      setPacks([]);
      return;
    }
    let current = true;
    void hostApiClient.listMarketPacks().then(next => {
      if (current) { setPacks(next); panel.resolve('packs'); }
    }).catch(() => {
      if (current) { setPacks([]); panel.report('packs','notice.pluginsRead'); }
    });
    return () => { current = false; };
  }, [localMarket, marketReady, selectedTab, indexes, panel]);

  const changeIndex = (id: string) => {
    if (id === indexId) return;
    panel.resolve('sync','removed');
    panel.resolve('packs','removed');
    setSelectedIndex(id);
    setMarket(null);
    setNotice(null);
    setCategory('all');
    if (id === localIndex?.id && (sort === 'stars' || sort === 'forks')) setSort('relevance');
    setPage(1);
  };

  const showQueuedTasks = async (queued: PluginTaskDto[]) => {
    const ids = new Set(queued.map(task => task.id));
    taskRevision.current++;
    // Enqueue returns FIFO order but the task feed displays newest first.
    const newestFirst = [...queued].reverse();
    setTasks(previous => [...newestFirst, ...previous.filter(task => !ids.has(task.id))]);
    if (queued.length && activeTab.current === selectedTab) {
      setNotice(null);
      setReceipt({tab:selectedTab, tasks:queued});
    }
    if (!queued.some(inProgress)) { notifyPluginsMutated(); await onAssemblyChanged?.(); }
  };
  const refreshTasks = () => setTaskRequest(request => request + 1);
  usePluginTaskPolling({
    running: hasRunningTask, request: taskRequest, setRequest: setTaskRequest,
    taskRevision, setTasks, loadAll, onAssemblyChanged, panel,
  });
  const handlePlanInstall = async (specs: string[]): Promise<InstallPlanDto | null> => {
    try {
      setError(null);
      return await hostApiClient.planMarketInstall(specs);
    } catch (err) {
      setError(marketIssue(err) ?? {key:'notice.reviewAction'});
      return null;
    }
  };
  const handleBatchInstall = async (specs: string[], planSha256: string, grants?: string[]): Promise<void> => {
    try {
      setError(null);
      const res = await hostApiClient.installPluginBatch({
        specs,
        plan_sha256: planSha256,
        ...(access.can_manage_grants && grants?.length ? {notification_grants:grants} : {}),
        accept_risk: false,
        accept_compat_exception: false,
      });
      tracking?.submitted(res.enqueued_tasks);
      if (res.unresolved.length) {
        setError({key:'notice.reviewAction'});
        return;
      }
      if (res.enqueued_tasks.length) await showQueuedTasks(res.enqueued_tasks);
      else { notifyPluginsMutated(); await loadAll(); await onAssemblyChanged?.(); }
    } catch (err) {
      panel.report('batch', ...marketIssueArgs(err, 'notice.checkTask'));
    }
  };
  const handleInstall = async (request: PluginInstallRequestDto): Promise<void> => {
    try {
      setError(null);
      const task = await hostApiClient.installPlugin(request);
      tracking?.submitted([task]);
      await showQueuedTasks([task]);
    } catch (err) {
      if (err instanceof HttpError && err.status === 403) {
        panel.report('install', ...marketIssueArgs(err, 'plugin.install.denied'));
        return;
      }
      if (err instanceof HttpError && [400, 409].includes(err.status)) {
        panel.report('install', ...marketIssueArgs(err, 'plugin.install.rejected'));
        return;
      }
      panel.report('install', ...marketIssueArgs(err, 'notice.checkTask'));
    }
  };
  const handleToggle = async (pluginId: string, enabled: boolean, cascade = false): Promise<void> => {
    try {
      setError(null);
      setNotice(null);
      if (overview?.patchRevision == null) return;
      const res = await hostApiClient.togglePlugin(pluginId, {
        enabled, cascade, expected_patch_revision: overview.patchRevision,
      });
      tracking?.toggled(res);
      notifyPluginsMutated(pluginId);
      await loadAll();
      await onAssemblyChanged?.();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        await Promise.allSettled([loadAll(), onAssemblyChanged?.()]);
        setError({ key: 'plugin.toggleConflict' });
        return;
      }
      panel.report('toggle', ...marketIssueArgs(err, 'notice.checkTask'));
    }
  };
  const handleUpdatePermissions = async (pluginId: string, permissions: string[], revision: number) => {
    setError(null);
    await hostApiClient.updatePluginPermissions(pluginId, {
      granted_permissions: permissions, expected_patch_revision: revision,
    });
    panel.remember('common.saved', pluginLabel(pluginId));
    await Promise.allSettled([loadAll(), onAssemblyChanged?.()]);
  };
  const handleUpdate = async (
    pluginId: string, req?: PluginUpdateRequestDto,
    rollback?: [revision: string, review?: PluginUpdateReviewDto],
  ): Promise<void> => {
    const request = previewRequest.current;
    try {
      setError(null);
      const task = rollback
        ? await hostApiClient.rollbackPlugin(pluginId, ...rollback)
        : await hostApiClient.updatePlugin(pluginId, req);
      tracking?.submitted([task]);
      if (request && previewRequest.current !== request) return;
      setPendingUpdate(null);
      await showQueuedTasks([task]);
    } catch (err) {
      // A preview can expire after submitting. Keep the original tab's write outcome.
      const stale = rollback ? 'plugin.rollback.stale' : 'plugin.update.stale';
      const key = err instanceof HttpError && [400,409].includes(err.status) ? stale : 'notice.checkTask';
      panel.report('update:' + pluginId, ...marketIssueArgs(err, key));
    }
  };
  const handleCheckUpdates = async (): Promise<void> => {
    setCheckingUpdates(true);
    setError(null);
    setNotice(null);
    try {
      const found = await hostApiClient.checkPluginUpdates(true);
      setUpdates(found);
      publishDiscoveredPluginUpdates(found);
      reportCheck(found.length
        ? { key: 'plugin.hub.updatesAvailable', params: { count: found.length } }
        : { key: 'plugin.hub.upToDate' });
    } catch (err) {
      setError(marketIssue(err) ?? {key:'notice.reviewAction'});
    } finally {
      setCheckingUpdates(false);
    }
  };

  const cancelPreview = () => {
    previewRequest.current?.abort();
    previewRequest.current = null;
    setBatch(null);
  };

  // A preview is valid only in the tab and permission context that requested it.
  useEffect(() => {
    setBatch(null);
    setPendingUpdate(null);
    return () => {
      previewRequest.current?.abort();
      previewRequest.current = null;
    };
  }, [selectedTab, manage, access.can_manage_grants, overview?.patchRevision]);

  const applyReviewedUpdates = async (rows: PluginUpdateReviewDto[]) => {
    if (!manage || (rows.some(needsApproval) && !access.can_manage_grants)) return;
    const release=tracking?.progress.reserveBatch(rows.map(row=>row.plugin_id));
    if (tracking && !release) { setError({key:'plugin.review.busy'}); setBatch(null); return; }
    setBatch({ phase: 'applying' });
    try {
      setError(null);
      const tasks = await hostApiClient.applyPluginUpdates({ reviewed_updates: rows });
      tracking?.submitted(tasks);
      await showQueuedTasks(tasks);
    } catch (err) {
      if (err instanceof HttpError && [400,409].includes(err.status)) setError(reviewError(err));
      else panel.report('batch', ...marketIssueArgs(err, 'notice.checkTask'));
    } finally {
      release?.();
      setBatch(null);
    }
  };
  const handleUpdateAll = async (selected: PluginUpdateCandidateDto[]) => {
    if (batch || !manage || !selected.length) return;
    const controller = new AbortController();
    previewRequest.current = controller;
    setError(null);
    setNotice(null);
    setPendingUpdate(null);
    setBatch({ phase: 'previewing' });
    try {
      const { reviews: rows, errors: previewErrors = [] } =
        await hostApiClient.previewPluginUpdatesBatch(selected.map(p => p.plugin_id), controller.signal);
      if (controller.signal.aborted) return;
      if (!matchesBatchSelection(selected, rows, previewErrors)) {
        setBatch(null);
        setError({ key: 'plugin.update.stale' });
      } else if (rows.length === 0) {
        setBatch(null);
        setError(marketIssue(previewErrors[0]?.error) ?? { key: 'plugin.update.reviewFailed' });
      } else if (previewErrors.length > 0 || rows.some(needsApproval) || (access.can_manage_grants && rows.some(declaresNotifications))) {
        setBatch({ phase: 'review', rows, errors: previewErrors });
      } else {
        await applyReviewedUpdates(rows);
      }
    } catch (err) {
      if (!controller.signal.aborted) {
        setBatch(null);
        // Preview can fail during download or verification before any task exists.
        setError(marketIssue(err) ?? { key: err instanceof HttpError && err.status === 409
          ? 'plugin.update.stale' : 'plugin.update.reviewFailed' });
      }
    }
  };
  const handleReviewUpdate = async (pluginId: string, targetVersion?: string): Promise<void> => {
    if (batch || !manage) return;
    const controller = new AbortController();
    previewRequest.current = controller;
    const current = () => previewRequest.current === controller && activeTab.current === 'installed';
    setError(null);
    setPendingUpdate(null);
    try {
      // Advanced Update is available before Check Updates. A successful check
      // with no market release is the only fallback to the original source.
      if (!targetVersion) {
        const found = await hostApiClient.checkPluginUpdates(true);
        if (!current()) return;
        setUpdates(found);
        publishDiscoveredPluginUpdates(found);
        const candidate = found.find(item => item.plugin_id === pluginId);
        if (!candidate) return handleUpdate(pluginId);
        if (candidate.requires_client_upgrade) {
          const minVersion = candidate.min_client_version ?? candidate.min_host_version;
          const version = candidate.upgrade_version ?? candidate.latest_version;
          reportCheck(minVersion
            ? { key: 'plugin.installedTab.updateRequiresUpgrade', params: { version, minVersion } }
            : { key: 'plugin.installedTab.updateRequiresUpgradeGeneric', params: { version } });
          return;
        }
        if (candidate.latest_version === candidate.current_version) {
          reportCheck({ key: 'plugin.hub.upToDate' });
          return;
        }
        targetVersion = candidate.latest_version;
      } else if (updates.find(item => item.plugin_id === pluginId)?.requires_client_upgrade) {
        return;
      }
      const spec = `${pluginId}@${targetVersion}`;
      const report = await hostApiClient.inspectPlugin({ spec });
      if (!current()) return;
      if (report.id !== pluginId || report.version !== targetVersion) {
        setError({ key: 'plugin.update.stale' });
        return;
      }
      setPendingUpdate({ spec, report });
    } catch (err) {
      if (current()) setError(reviewError(err));
    }
  };

  // Editing a query does not cancel the index refresh. Switching sources does.
  useEffect(() => () => { syncRequest.current++; }, [selectedTab, indexId]);
  const handleRefreshIndexes = async (targetIndexId?: string): Promise<void> => {
    const request = ++syncRequest.current;
    const refreshingLocal = targetIndexId !== undefined && targetIndexId === localIndex?.id;
    try {
      setError(null);
      setNotice(null);
      if (refreshingLocal) setMarket(null);
      const results = await hostApiClient.refreshMarketIndexes(targetIndexId);
      if (request !== syncRequest.current) return;
      if (refreshingLocal) {
        const local = results.find(result => result.id === targetIndexId);
        if (!local?.ok) {
          panel.report('sync','plugin.localSyncFailed');
          return;
        }
        panel.resolve('sync');
        reportCheck({ key: 'plugin.localSynced', params: { count: local.item_count } });
      } else {
        const ok = results.filter((r) => r.ok).length;
        if (ok === results.length) {
          panel.resolve('sync');
          reportCheck({ key: 'plugin.syncResult', params: { ok, total: results.length } });
        } else {
          const issue = results.map(row => marketIssue(row.error)).find(Boolean);
          panel.report('sync', issue?.key ?? 'notice.marketSync', issue?.detail);
        }
      }
      if (activeTab.current === 'diagnostics') {
        await loadAll();
      } else if (activeTab.current === 'market') {
        // Re-run with the current filters even if they changed while syncing.
        setMarketRevision((revision) => revision + 1);
      }
    } catch (err) {
      if (request === syncRequest.current) {
        panel.report('sync', ...marketIssueArgs(err, refreshingLocal ? 'plugin.localSyncFailed' : 'notice.marketSync'));
      }
    }
  };
  const handleUninstall = async (pluginId: string): Promise<void> => {
    try {
      setError(null);
      const task = await hostApiClient.uninstallPlugin(pluginId);
      tracking?.submitted([task]);
      await showQueuedTasks([task]);
    } catch (err) {
      panel.report('uninstall', ...marketIssueArgs(err, 'notice.checkTask'));
    }
  };
  const handleInspect = async (spec: string): Promise<PluginInspectDto | null> => {
    try {
      setError(null);
      return await hostApiClient.inspectPlugin({ spec });
    } catch (err) {
      setError(marketIssue(err) ?? {key:'notice.reviewAction'});
      return null;
    }
  };

  const writesPaused = isClusterWritesPaused(overview?.cluster_sync);
  const writeAccess = writesPaused ? { ...access, can_manage_plugins: false, can_manage_grants: false } : access;
  const renderSidecar = sidecarRenderer(overview?.plugins, loading, { access:writeAccess, sections,
    sidecarRoutes, canManageMcp, onConfigure });
  const developerMode = useDeveloperMode();
  const hasPluginIssues =
    Boolean(overview?.plugins.some((p) => p.state === 'failed' || Boolean(p.last_error))) ||
    Boolean(market?.warnings?.length) ||
    Boolean(overview?.pending_restarts?.length);
  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }} data-testid="plugins-panel"
      ref={location.root} onClickCapture={location.remember} onFocusCapture={location.remember}>
      <PluginPanelHeader
        selectedTab={selectedTab} feedback={notice ? t(notice.key, notice.params) : undefined}
        manage={manage} showDiagnostics={developerMode || hasPluginIssues} loading={loading}
        installedCount={overview?.plugins.length ?? 0} activeTasksCount={activeTasksCount} taskCount={tasks.length}
        onSelect={(id) => { setNotice(null); location.choose(id); }}
        onRefresh={() => selectedTab === 'tasks' ? refreshTasks() : void loadAll()}
      />
      <PluginClusterSyncBanner clusterSync={overview?.cluster_sync} refreshing={loading} onRefresh={() => void loadAll()} />

      {manage && receipt?.tab === selectedTab && selectedTab !== 'tasks' && (
        <TaskReceipt count={receipt.tasks.length} open={() => openTasks(receipt.tasks.length === 1 ? receipt.tasks[0].id : undefined)} />
      )}
      {!!pageUpdates?.length && (
        <StatusBanner tone="warning" role="status" action={
          <button type="button" className="btn sm primary" data-testid="plugins-reload-now" onClick={() => (onReloadPage ? onReloadPage() : window.location.reload())}>
            {t('plugin.ops.reloadNow')}
          </button>
        }>
          {t((profile ?? diagnostics?.profile) === 'desktop' ? 'plugin.ops.reloadWindow' : 'plugin.ops.reloadPage', { plugins: pageUpdates.join(', ') })}
        </StatusBanner>
      )}
      <InlineIssues panel={panel} action={issue => <MarketConnection issue={issue} check={onCheckMarket}/>}
        busy={loading || searching} reload={() => {
        void loadAll();
        if (selectedTab === 'market' && marketReady) setMarketRevision(n=>n+1);
      }} />

      {navigation && <SetupDetails />}
      {!navigation && access.can_inspect_plugins && (
        <FirstBootSetup activePluginCount={overview?.plugins.length} manage={manage && !writesPaused} onOpen={setSubTab} onRefresh={onAssemblyChanged ?? loadAll} />
      )}

      {selectedTab === 'market' && marketReady && (
        <PluginMarketTab
          key={indexId} onCheckMarket={onCheckMarket} renderSidecar={renderSidecar}
          progress={progress}
          submitted={receipt?.tasks}
          installedPlugins={overview?.plugins}
          market={market}
          indexes={indexes}
          packs={packs}
          loading={loading || searching}
          query={query}
          category={category}
          kind={kind}
          indexId={indexId}
          updatesOnly={updatesOnly}
          page={page}
          sort={sort}
          onQueryChange={(q) => { setQuery(q); setPage(1); }}
          onCategoryChange={(c) => { setCategory(c); setPage(1); }}
          onKindChange={(k) => { setKind(k); setPage(1); }}
          onIndexIdChange={changeIndex}
          onUpdatesOnlyChange={(v) => { setUpdatesOnly(v); setPage(1); }}
          onPageChange={setPage} onSortChange={setSort} onSearch={() => void loadMarket()}
          onRefreshIndexes={() => handleRefreshIndexes(indexId || undefined)}
          onListVersions={(pluginId) => hostApiClient.listMarketVersions(pluginId)}
          onPlanInstall={handlePlanInstall} onBatchInstall={handleBatchInstall}
          profile={profile ?? diagnostics?.profile} onInstall={handleInstall} onUpdate={handleUpdate}
          canManageGrants={writeAccess.can_manage_grants} writesPaused={writesPaused} onInspect={handleInspect}
        />
      )}

      {selectedTab === 'installed' && (
        <>
          {batch && !writesPaused && (batch.phase === 'review' ? (
            <PluginBatchUpdateReview
              reviews={batch.rows} errors={batch.errors} canManageGrants={!!writeAccess.can_manage_grants}
              writesPaused={writesPaused}
              onConfirm={rows => void applyReviewedUpdates(rows)} onCancel={cancelPreview}
            />
          ) : (
            <div className="card" role="status" style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              {t(batch.phase === 'previewing' ? 'plugin.update.previewing' : 'plugin.update.applying')}
              {batch.phase === 'previewing' && (
                <button type="button" className="btn ghost sm" onClick={cancelPreview}>{t('common.cancel')}</button>
              )}
            </div>
          ))}
          {pendingUpdate && !writesPaused && (
            <div className="card" data-testid="installed-update-review-card">
              <div className="card-title">
                {t('plugin.hub.update', {
                  name: pendingUpdate.report.name, id: pendingUpdate.report.id, version: pendingUpdate.report.version,
                })}
              </div>
              <PluginInstallReview
                spec={pendingUpdate.spec} installedPlugins={overview?.plugins} report={pendingUpdate.report}
                profile={profile ?? diagnostics?.profile} mode="update" canManageGrants={writeAccess.can_manage_grants}
                writesPaused={writesPaused}
                onInstall={handleInstall} onUpdate={handleUpdate} onCancel={() => setPendingUpdate(null)}
              />
            </div>
          )}
          <PluginInstalledTab
            renderSidecar={renderSidecar} location={installedLocation} progress={progress} plugins={overview?.plugins ?? []} updates={updates}
            checkingUpdates={checkingUpdates} batchState={batch?.phase} refreshing={loading}
            patchRevision={overview?.patchRevision} access={writeAccess} sections={sections}
            onConfigure={onConfigure} onToggle={handleToggle} onUpdatePermissions={handleUpdatePermissions}
            onUpdate={handleReviewUpdate} onRollback={(id, ...args) => handleUpdate(id, undefined, args)}
            onCheckUpdates={handleCheckUpdates} onUpdateAll={handleUpdateAll} onUninstall={handleUninstall}
            onRetirementChanged={loadAll}
          />
        </>
      )}

      {selectedTab === 'custom' && (
        <PluginCustomInstallTab
          installedPlugins={overview?.plugins} onInspect={handleInspect} profile={profile ?? diagnostics?.profile}
          canManageGrants={writeAccess.can_manage_grants} writesPaused={writesPaused} onInstall={handleInstall}
        />
      )}

      {selectedTab === 'tasks' && (
        <PluginTasksTab
          tasks={tasks} profile={profile ?? diagnostics?.profile} panel={panel} canManage={manage && !writesPaused}
          canInspect={access.can_inspect_plugins} canManageGrants={writeAccess.can_manage_grants}
          plugins={overview?.plugins} patchRevision={overview?.patchRevision}
          pageUpdates={pageUpdates} onReloadPage={onReloadPage} pendingRestarts={overview?.pending_restarts ?? []}
          writesPaused={writesPaused}
          onRollback={(id, ...args) => handleUpdate(id, undefined, args)}
          onRetryTask={async (task) => {
            if (writesPaused) return;
            if (task.spec.startsWith('rollback:')) {
              const target = task.spec.slice('rollback:'.length);
              const cached = overview?.plugins.find((p) => p.id === task.plugin_id)?.release;
              const rel = cached ?? (await hostApiClient.getPluginRelease(task.plugin_id).catch(() => null));
              if (!rel?.revision || (/^[0-9a-f]{64}$/i.test(target) && rel.previous_artifact !== target)) return;
              const preview = await hostApiClient.previewPluginRollback(task.plugin_id, rel.revision).catch(() => null);
              if (preview && preview.plugin_id === task.plugin_id && validReview(preview) && !needsApproval(preview)) {
                await handleUpdate(task.plugin_id, undefined, [rel.revision, preview]);
              } else { panel.report('rollback:' + task.plugin_id, 'plugin.rollback.review'); }
              return;
            }
            if (task.kind === 'update') {
              const ver = task.spec.startsWith(`${task.plugin_id}@`) ? task.spec.slice(task.plugin_id.length + 1) : undefined;
              location.choose('installed'); activeTab.current = 'installed';
              await handleReviewUpdate(task.plugin_id, ver); return;
            }
            if (task.kind === 'install') {
              await handleInstall({ spec: task.spec, allow_incompatible: false, accept_risk: false, risk_reason: null });
            }
          }}
          onCancelTask={async (taskId) => {
            try {
              await hostApiClient.cancelPluginTask(taskId);
              panel.resolve('cancel');
              refreshTasks();
            } catch (err) { panel.report('cancel', ...marketIssueArgs(err, 'notice.checkTask')); }
          }}
        />
      )}

      {selectedTab === 'diagnostics' && (
        <PluginDiagnosticsTab
          plugins={overview?.plugins} canEditIndexes={canEditIndexes && !loading && !writesPaused}
          writesPaused={writesPaused}
          onFailure={(id, label) => {
            if (id === 'indexes') setCanEditIndexes(false);
            panel.report('edit:' + id, 'notice.checkChange', label);
          }}
          onSuccess={id => panel.resolve('edit:' + id)}
          indexes={indexes} publishers={publishers} exemptions={exemptions} logs={logs} diagnostics={diagnostics}
          onSaveIndexes={async (next) => {
            const saved = await hostApiClient.replaceMarketIndexes(next.filter(i => i.kind !== 'local_dir'));
            setIndexes(saved);
            await loadAll();
          }}
          onRefreshIndexes={handleRefreshIndexes}
          onAddPublisher={async (publicKeyEd25519, label) => {
            const added = await hostApiClient.addTrustedPublisher({
              public_key_ed25519: publicKeyEd25519,
              ...(label ? { label } : {}),
            });
            setPublishers((prev) => [...prev.filter((p) => p.key_id !== added.key_id), added]);
            panel.remember('notice.publisherAdded');
          }}
          onRemovePublisher={async (keyId) => {
            await hostApiClient.removeTrustedPublisher(keyId);
            setPublishers((prev) => prev.filter((p) => p.key_id !== keyId));
            panel.remember('notice.publisherRemoved');
          }}
          onRevokeExemption={async (pluginId) => {
            await hostApiClient.revokePluginExemption(pluginId);
            await loadAll();
          }}
          onClearLogs={async () => {
            await hostApiClient.clearPluginLogs();
            setLogs([]);
          }}
        />
      )}
    </div>
  );
}
