import { focusSurface } from './frame/focus';
import { canPreviewDelivery, principalPermission } from './principalPermission';
import { IncompatibleUi } from './clientBootGraph';
import { PausedPlugin } from './PausedPlugin';
import { PluginSurface } from './PluginSurface';
import { activePackageProviders, activePackageWidgets } from '@/plugins/packages';
import { RetainedViews } from '@/plugins/packages/retainedViews';
import { hasWorkflowSlot, ScheduleSurfaces } from '@/plugins/packages/ScheduleSurfaces';
import { PackageBindings, usePackageComposition } from '@/plugins/packages/composition';
import { SessionPackage } from './SessionPackage';
import { useAssemblyRecovery } from './useAssemblyRecovery';
import { NavSidebar } from './NavSidebar';
import { isWorkspaceStatusTopic, useWorkspaceStatusEvents, WORKSPACE_STATUS_TOPICS, WorkspaceStatusBar } from './WorkspaceStatusBar';
import { RecoveryBanner, useIdentityPause } from './RecoveryBanner';
import { useSafePageReload } from './PageReloadBanner';
import { usePluginUpdateDiscovery } from './usePluginUpdateDiscovery';
import {
  BackgroundFailure, NotificationButton, NotificationCenter, StorageWarning, TransientFeedback, UnavailableView,
} from './notifications/NotificationCenter';
import { useNotificationPreferences } from './notifications/preferences';
import { usePendingNotifications } from './notifications/pending';
import { NotificationStore } from './notifications/store';
import { PanelFeedback } from './notifications/panels';
import { useReconnect } from './notifications/useReconnect';
import { useFeedback } from './notifications/useFeedback';
import { useSkillsPage } from './frame/skillsPage';
import { useHostPluginSdk } from './useHostPluginSdk';
import { DeliveryPreview } from './preview/DeliveryPreview';
import { useShellRoutes } from './layout/useRouteSession';
import { useRecentSessions } from './useRecentSessions';
import { usePaletteActions } from './usePaletteActions';
import { useDesktopUpdater } from './useDesktopUpdater';
import { useViewCommands } from './useViewCommands';
import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Command, PanelLeft, PanelRight, PanelBottom } from 'lucide-react';
import { formatShortcut } from '@agistack/ui-primitives';
import { CommandPalette } from '@/components/CommandPalette';
import { FirstBootSetup } from '@/components/FirstBootSetupOverlay';
import type { PluginNavigation } from '@/components/PluginsPanel';
import { HostBootstrap, type HostSession } from '@/host/HostBootstrap';
import { HostCanvasRenderer } from '@/host/HostCanvasRenderer';
import { isStandalone, StandaloneSurfaces } from '@/host/StandaloneView';
import {
  clampLeftWidth, computeLayoutColumns, needsPanelOverlay, readStoredNumber,
  SIDEBAR_AUTO_COLLAPSE, SIDEBAR_DEFAULT, SIDEBAR_DRAWER_BREAKPOINT,
} from '@/host/layout/columns';
import { useSidebarLayout } from './layout/useSidebarLayout';
import { localizeViewTitle } from '@/host/layout/viewLabels';
import { splitScheduleTarget, useHostUrlRouter } from '@/host/layout/urlRouter';
import type { HostRuntimeBridgeApi, HostViewContext, PluginSettingsTarget } from '@/host/PluginUiSdk';
import { releaseDisabledLayouts } from './rightbar/panelLeases';
import { useRightbar } from './rightbar/useRightbar';
import { changesView, fileResource, useChangesNavigation } from '@/plugins/packages/navigation';
import { SettingsModal } from '@/host/SettingsModal';
import { clearPluginUiSlots, syncPluginUiSlots } from '@/host/syncPluginUiSlots';
import { CLIENT_SLOTS_TOPICS, useClientSlotsBridge } from '@/host/useClientSlotsBridge';
import { SESSION_DYNAMIC_PLUGIN_TOPICS, useSessionDynamicPlugins } from '@/host/useSessionDynamicPlugins';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient, subscribeHostEvents } from '@/services/hostApiClient';
import { ChatSurface } from '@/plugins/packages/ChatSurface';
import { SlotEntryBoundary, SlotHost, SlotSessionProvider, useSlotRegistry } from '@/slots/SlotRegistry';

import { useSettingsNavigation } from '@/host/settings/navigation';
import { canOpen, categoryOf, targetOf } from '@/host/settings/catalog';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';

export function HostAppShell(): React.JSX.Element {
  return <HostBootstrap>{session => <MountedShell {...session} />}</HostBootstrap>;
}

function MountedShell({ health, principal, initialAssembly }: HostSession): React.JSX.Element {
  const { t } = useI18n();
  const slotRegistry = useSlotRegistry();
  const [assembly, setAssembly] = useState(initialAssembly);
  const [runtimeConnected, setRuntimeConnected] = useState<boolean | null>(null);
  const onReconnect = useReconnect(runtimeConnected);
  const [runtimeError, setRuntimeError] = useState<string | null>(null);
  const [activeScopeKey, setActiveScopeKey] = useState<string | null>(null);
  // Upgrades remove a view before mounting its replacement. Only render live
  // contributions, but keep the selection until the user navigates elsewhere.
  const [destination, setCanvas] = useState(() => initialAssembly.views.find(v => !isStandalone(v))?.full_view_id);
  const {canvas, scheduleTab} = splitScheduleTarget(destination);
  const canvasViews = useMemo(() => assembly.views.filter(v => !isStandalone(v)), [assembly.views]);
  const workflowSlot = hasWorkflowSlot(assembly, principal);
  const availableBot = principalPermission(principal, 'agistack.bot:use');
  const activeViewId = canvas && (canvas === 'host:workflows' && workflowSlot || canvas === 'host:plugins' && canOpen(canvas, assembly.host_access)
    || canvasViews.some(v => v.full_view_id === canvas))
    ? canvas : canvasViews[0]?.full_view_id ?? (workflowSlot ? 'host:workflows' : 'host:plugins');
  const [pluginTab, setPluginTab] = useState<PluginNavigation['tab']>('installed');
  const [overlayId, setOverlayId] = useState<string>();
  const assemblyRef = useRef(assembly);
  const openSidebarBtnRef = useRef<HTMLButtonElement>(null);
  const closeOverlay = useCallback(() => setOverlayId(undefined), []);
  const { viewportWidth, sidebarOpen, setSidebarOpen } = useSidebarLayout();
  const [paletteOpen, setPaletteOpen] = useState(false);
  const settings = useSettingsNavigation(assemblyRef);
  const { location: selection, configure, open, close: closeSettings, setInactive } = settings;
  const settingsOpen = !!selection;
  const [origin, setOrigin] = useState<HTMLElement | null>(null);
  const grants = JSON.stringify([principal?.tenant_id, principal?.project_id, principal?.user_id, principal?.role, principal?.permissions.slice().sort()]);
  const notices = useMemo(() => new NotificationStore(), [grants]);
  const preferences = useNotificationPreferences(principal, health?.profile, assembly);
  const [notice, showNotice] = useFeedback(grants);

  const [leftWidth, setLeftWidth] = useState<number>(() =>
    clampLeftWidth(readStoredNumber('agistack.layout.leftWidth', SIDEBAR_DEFAULT)),
  );

  const openSettings = useCallback((cat = 'general', target?: PluginSettingsTarget, plugin?: InstalledPluginDto) => {
    if (!target && (cat === 'skills-mcp' || cat === 'extensions')) {
      if (canOpen('host:plugins', assemblyRef.current.host_access)) {
        setOverlayId(undefined);
        setCanvas('host:plugins');
        return;
      }
    }
    setPaletteOpen(false);
    open(cat, target, plugin);
  }, [open]);

  const setActiveViewId = useCallback((id: string) => {
    if (['host:settings', 'host:network', 'host:security', 'host:inspector'].includes(id)) {
      openSettings(id === 'host:settings' ? 'general' : id.slice(5));
      return;
    }
    if (id === 'host:workflows' && !hasWorkflowSlot(assemblyRef.current, principal)) return;
    if (id === 'agistack.bot:workspace' && !availableBot) return;
    if (!canOpen(id, assemblyRef.current.host_access)) return;
    const view = assemblyRef.current.views.find((v) => v.full_view_id === id);
    const standalone = view && isStandalone(view);
    setOverlayId(standalone ? id : undefined);
    if (!standalone) {
      closeSettings();
      setCanvas(id);
    }
  }, [openSettings, closeSettings, availableBot, principal]);
  useLayoutEffect(() => {
    if (overlayId === 'agistack.bot:workspace' && !availableBot) closeOverlay();
  }, [availableBot, overlayId, closeOverlay]);
  const selectPluginTab = useCallback((tab: PluginNavigation['tab']) => {
    setPluginTab(tab);
    setActiveViewId('host:plugins');
  }, [setActiveViewId]);

  const applyAssembly = useCallback(
    (next: UiAssemblyDto) => {
      if (JSON.stringify(assemblyRef.current) === JSON.stringify(next)) {
        // Inactive edits advance the profile revision without changing any
        // active contribution. The plugin panel must reacquire its CAS base.
        const refreshed = { ...assemblyRef.current, settings_sections: next.settings_sections };
        assemblyRef.current = refreshed;
        setAssembly(refreshed);
        return;
      }
      setAssembly(next);
      assemblyRef.current = next;
      setOverlayId((id) =>
        next.views.some((v) => v.full_view_id === id && isStandalone(v)) ? id : undefined,
      );
    },
    [],
  );

  const [stale, setStale] = useState(false);
  const generation = useRef(0);
  const { beginGrantCheck } = preferences;
  const refreshAssembly = useCallback(async (): Promise<void> => {
    const version = ++generation.current;
    const reconcileGrants = beginGrantCheck();
    try {
      const next = await hostApiClient.getUiAssembly();
      if (version !== generation.current) return;
      reconcileGrants(next);
      releaseDisabledLayouts(assemblyRef.current, next.active_plugins);
      applyAssembly(next);
      setStale(false);
    } catch {
      if (version === generation.current) setStale(true);
    }
  }, [applyAssembly, beginGrantCheck]);

  const paused = useIdentityPause(refreshAssembly);
  useLayoutEffect(() => {
    notices.configure(assembly, id => paused ? false : preferences.decision(id));
  }, [notices, assembly, preferences, paused]);
  const previousGrants = useRef(grants);
  useLayoutEffect(() => {
    if (previousGrants.current === grants) return;
    previousGrants.current = grants;
    setRuntimeError(null);
    setOrigin(null);
    // Discard drafts and stop exposing protected content before the new projection arrives.
    applyAssembly({ ...assemblyRef.current, settings_sections: [], host_access: undefined });
    setInactive(undefined);
    void refreshAssembly();
  }, [applyAssembly, grants, refreshAssembly]);

  const canInspectHostEvents = assembly.host_access?.can_inspect_events ?? principal?.permissions.some(
    permission => permission === '*' || permission === 'host:events:inspect',
  ) ?? false;
  useAssemblyRecovery(canInspectHostEvents, refreshAssembly, notices);
  const principalKey = JSON.stringify([principal?.tenant_id, principal?.project_id, principal?.user_id, grants]);
  // A header action can be ready before its page module. Keep the selection
  // pending until the view and its SDK can share the authorized page lease.
  const overlay = assembly.views.find(v => v.full_view_id === overlayId && isStandalone(v));
  const composition = usePackageComposition(assembly, activeScopeKey, principalKey, activeViewId, overlay?.full_view_id, workflowSlot);
  const availableWorkflows = !!composition.scheduleViews.flow && workflowSlot;
  const combinedSchedules = availableWorkflows && !!composition.scheduleViews.schedule;
  const statusEvents = useWorkspaceStatusEvents(canInspectHostEvents ? notices : undefined, setActiveViewId, {
    workflows: availableWorkflows,
    chat: canvasViews.some(view => view.full_view_id === 'agistack.agent-runtime:chat'),
  });
  const handleStatusFrame = statusEvents.handleStatusFrame;
  const handleClientSlotsFrame = useClientSlotsBridge(canInspectHostEvents, activeScopeKey, slotRegistry, true);
  const handleSessionPluginFrame = useSessionDynamicPlugins(
    canInspectHostEvents, activeScopeKey, slotRegistry, showNotice, refreshAssembly, true,
    health?.profile === 'desktop' ? principal?.tenant_id : undefined, notices,
    !paused && assembly.host_access?.can_manage_plugins && assembly.host_access.can_manage_grants,
    !paused && !!assembly.host_access?.can_manage_plugins && !!assembly.host_access.can_inspect_plugins, health?.profile,
  );
  // Live plugin hot-mount/toggle/uninstall + client_slots + session plugins + workspace status on 1 multiplexed SSE stream.
  useEffect(() => {
    if (!canInspectHostEvents) return;
    const topics = [
      'host.plugin.activated',
      'host.plugin.deactivated',
      'host.ui.changed',
      ...CLIENT_SLOTS_TOPICS,
      ...SESSION_DYNAMIC_PLUGIN_TOPICS,
      ...WORKSPACE_STATUS_TOPICS,
    ];
    return subscribeHostEvents(topics, frame => {
      if (frame.topic === 'host.ui.changed') {
        if (frame.source_plugin === 'host') void refreshAssembly();
        return;
      }
      if (isWorkspaceStatusTopic(frame.topic)) {
        if (frame.tenant_id === principal?.tenant_id) handleStatusFrame(frame);
        return;
      }
      if (frame.topic !== 'host.plugin.activated' && frame.topic !== 'host.plugin.deactivated') {
        if (frame.tenant_id !== principal?.tenant_id) return;
        return frame.topic === 'host.ui.client_slots.request' ? handleClientSlotsFrame(frame) : handleSessionPluginFrame(frame);
      }
      if (frame.topic === 'host.plugin.deactivated' && frame.source_plugin === 'host') {
        const id = frame.payload.plugin_id;
        const prev = assemblyRef.current;
        // Retiring an old generation does not unmount its leased panels.
        // The authorized assembly still removes genuinely disabled packages.
        if (typeof id === 'string' && prev.parallel_plugins?.includes(id)) {
          void refreshAssembly();
          return;
        }
        const keep = (item: {plugin_id:string}) => item.plugin_id !== id;
        applyAssembly({...prev,active_plugins:prev.active_plugins.filter(p => p !== id),
          views:prev.views.filter(keep),slots:prev.slots.filter(keep),
          commands:prev.commands.filter(keep),settings_sections:prev.settings_sections.filter(keep)});
      }
      void refreshAssembly();
    });
  }, [applyAssembly, canInspectHostEvents, handleClientSlotsFrame, handleSessionPluginFrame, handleStatusFrame, principal?.tenant_id, refreshAssembly]);

  const owner = principal?.tenant_id && principal.user_id
    ? JSON.stringify([principal.tenant_id, principal.user_id, principal.project_id ?? 'default']) : '';
  const desktopWork = { owner, active: assembly.active_plugins, readChat: composition.bindings.chat?.readForRestart,
    guard: paused ? '' : JSON.stringify([owner, grants, assembly.plugin_generations, assembly.active_plugins]) };
  useDesktopUpdater(notices, openSettings, desktopWork);
  const safeReload = useSafePageReload({ pageUpdates: composition.pageUpdates, profile: health?.profile, notices, work: desktopWork });
  const pluginUpdates = usePluginUpdateDiscovery({ enabled: Boolean(assembly.host_access?.can_manage_plugins && !paused), generationKey: JSON.stringify([assembly.plugin_generations, assembly.active_plugins]) });
  usePendingNotifications(assembly, paused ? null : principal, notices, setActiveViewId, composition.pageUpdates, health?.profile);
  const showPalette = useCallback(() => setPaletteOpen(true), []);
  const showSettings = useCallback(() => openSettings('general'), [openSettings]);
  const { register, isViewActive } = useViewCommands(
    assembly.views.find(v => v.full_view_id === activeViewId), overlay, showPalette, showSettings, settingsOpen,
  );

  const activeProviders = useMemo(
    () => activePackageProviders(composition.visible, composition.bindings),
    [composition.visible, composition.bindings],
  );

  useEffect(() => {
    if (activeProviders.length === 0) {
      setRuntimeConnected(null);
      setRuntimeError(null);
      setActiveScopeKey(null);
    }
  }, [activeProviders.length]);

  const autoCollapseLeft = viewportWidth < SIDEBAR_AUTO_COLLAPSE;
  const compact = needsPanelOverlay(viewportWidth, sidebarOpen && !autoCollapseLeft, leftWidth);
  const dock = useRightbar(assembly, composition.visible, health?.profile ?? 'local', principal, activeScopeKey, compact,
    composition.tabLabels);
  const { read, toggle: handleToggleRightbar, state: rightbarDock, available, toggleBottom } = dock;
  const handleOpenFile = useCallback((path: string, line?: number) => {
    const spec = fileResource(composition.sources.workspace, path, line, undefined, composition.sources.session);
    if (!spec || !read()?.nav.openResource(spec)) showNotice(t('shell.panelUnavailable'));
  }, [read, composition.sources.workspace, composition.sources.session, showNotice, t]);
  const { handleOpenChanges, params: changesParams } = useChangesNavigation({
    page: composition.retained.some(view => view.view === changesView) && canvasViews.some(v => v.full_view_id === changesView),
    sidebar: dock.hasTab(changesView), profile: health?.profile ?? 'local', principal,
    active: activeViewId, session: activeScopeKey, grants,
    openTab: useCallback(spec => !!read()?.nav.openTab(spec), [read]),
    navigate: setActiveViewId, unavailable: useCallback(() => showNotice(t('shell.panelUnavailable')), [showNotice, t]),
    workspace: composition.sources.workspace, sessions: composition.sources.session,
  });

  useEffect(() => {
    if (settingsOpen) return;
    const onKeyDown = (e: KeyboardEvent): void => {
      if (e.defaultPrevented || e.isComposing || e.keyCode === 229 || (overlayId && e.key !== ',')) return;
      if (e.key === 'Escape' && !paletteOpen && sidebarOpen && viewportWidth < SIDEBAR_DRAWER_BREAKPOINT) {
        e.preventDefault();
        setSidebarOpen(false);
      } else if ((e.metaKey || e.ctrlKey) && !e.shiftKey && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setPaletteOpen((v) => !v);
      } else if ((e.metaKey || e.ctrlKey) && e.key === ',') {
        e.preventDefault();
        openSettings();
      } else if (available && (e.metaKey || e.ctrlKey) && e.altKey && (e.code === 'KeyB' || e.key.toLowerCase() === 'b')) {
        e.preventDefault();
        handleToggleRightbar();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [available, handleToggleRightbar, overlayId, paletteOpen, settingsOpen, sidebarOpen, viewportWidth, openSettings, setSidebarOpen]);

  const toggleSidebar = useCallback(() => setSidebarOpen((v) => !v), [setSidebarOpen]);

  const handleDragLeft = useCallback((delta: number) => {
    setLeftWidth((prev) => {
      const next = clampLeftWidth(prev + delta);
      try {
        localStorage.setItem('agistack.layout.leftWidth', String(next));
      } catch {
        // Ignore storage error
      }
      return next;
    });
  }, []);

  const hostContext: HostViewContext = useMemo(
    () => ({
      principal,
      sidebarOpen,
      rightbarOpen: rightbarDock.expanded,
      notificationButton: <NotificationButton />,
      storageWarning: <StorageWarning />,
      onToggleBottom: toggleBottom,
      onToggleSidebar: toggleSidebar,
      onToggleRightbar: available ? handleToggleRightbar : undefined,
      onOpenFile: handleOpenFile,
      onOpenChanges: handleOpenChanges,
      onOpenSettings: openSettings,
      onOpenCommandPalette: showPalette,
      onNavigateView: setActiveViewId,
      onNotify: () => {},
      onAssemblyChanged: refreshAssembly,
    }),
    [
      handleOpenChanges,
      handleOpenFile,
      handleToggleRightbar, available, toggleBottom,
      showPalette,
      openSettings,
      setActiveViewId,
      principal,
      refreshAssembly,
      rightbarDock.expanded,
      showNotice,
      sidebarOpen,
      toggleSidebar,
    ],
  );

  const { bindings, embedded, retained } = composition;
  const {waitingSession, applyHostRoute, preview, routeResult, resultId, closePreview} = useShellRoutes({
    chat:bindings.chat, activeViewId, grants, activeScopeKey, workflowSlot,
    chatUnavailable:composition.unavailable.some(row =>
      row.id === 'agistack.agent-runtime' && (row.denied || !!row.loaded?.error)),
    showNotice, showSettingsRoute:settings.show, canvasViews, setPluginTab, setActiveViewId,
    closePalette:useCallback(()=>setPaletteOpen(false),[]),
  });

  const canPreview = !!bindings.deliverables && canPreviewDelivery(principal);
  const sources = useMemo(()=>({...composition.sources, preview:canPreview ? preview : undefined}),
    [composition.sources,canPreview,preview]);
  const makeSdk = useHostPluginSdk(assembly.active_plugins, principal, setActiveViewId, showNotice,
    refreshAssembly, assembly.plugin_generations, sources, read, composition.pages,
    composition.bindings.messages, notices, composition.bindings.viewPages, [
      ...canvasViews.filter(view => view.full_view_id === 'agistack.cloud-edge:cloud-edge-devices' ||
        ['agistack.memory-graph:memory','agistack.observability:observability'].includes(view.full_view_id) ||
        composition.pages.has(view.plugin_id)).map(view => view.full_view_id),
      ...(availableWorkflows ? ['host:workflows'] : []),
    ]);
  const runtimes = useMemo(() => new Map(activeProviders.map(({ pluginId }) => {
    const runtime: HostRuntimeBridgeApi = {
      setConnectionStatus: setRuntimeConnected, onReconnect,
      setRuntimeError: error => setRuntimeError(old => error ? pluginId : old === pluginId ? null : old),
      setActiveScopeKey,
      notify: makeSdk(pluginId).ui.notify,
      navigate: id => { if (isViewActive()) setActiveViewId(id); },
      isViewAvailable: id => composition.visible.some(plugin =>
        assembly.views.some(view => view.plugin_id === plugin && view.full_view_id === id)),
      isViewActive,
      onMenuCommand: callback => register(pluginId, callback),
    };
    return [pluginId, runtime] as const;
  })), [activeProviders, assembly.views, composition.visible, onReconnect, register, isViewActive, setActiveViewId, makeSdk]);

  const skillsSection = composition.sections.find(s => s.plugin_id === 'agistack.skills-rules' && s.settings_view?.id === 'skills');
  const browserSection = assembly.host_access?.can_manage_plugins &&
    composition.sections.find(s => s.plugin_id === 'agistack.browser' && s.schema);
  const ports = useMemo(() => ({ ...bindings, runtimes,
    cloudEdgeSdk: assembly.active_plugins.includes('agistack.cloud-edge') ? makeSdk('agistack.cloud-edge') : undefined,
    openSkills: skillsSection ? () => openSettings(categoryOf(skillsSection), {viewId:targetOf(skillsSection), tab:''}) : undefined,
    openBrowserSettings: browserSection ? () => openSettings(categoryOf(browserSection), {viewId:targetOf(browserSection), tab:''}) : undefined,
    skillsSdk: bindings.pages?.has('agistack.skills-rules') ? makeSdk('agistack.skills-rules') : undefined,
    workflowSdk: availableWorkflows && bindings.pages?.has('agistack.workflows') ? makeSdk('agistack.workflows') : undefined,
    mcpSdk: bindings.pages?.has('agistack.mcp') ? makeSdk('agistack.mcp') : undefined,
    embedded: embedded ? { sdk: makeSdk(embedded) } : undefined,
  }), [bindings, embedded, makeSdk, runtimes, assembly.active_plugins, availableWorkflows, skillsSection, browserSection, openSettings]);

  useSkillsPage(ports.skillsSdk, openSettings, makeSdk);
  const activePluginView: UiAssemblyViewDto | undefined = useMemo(
    () => assembly.views.find((v) => v.full_view_id === activeViewId),
    [activeViewId, assembly.views],
  );

  useHostUrlRouter({
    activeViewId, scheduleTab,
    activePluginView,
    activeSessionId: waitingSession ?? activeScopeKey, resultId:routeResult,
    canvasViews,
    pluginTab,
    settingsOpen,
    settingsCategory: selection?.category ?? 'general',
    settingsViewId: selection?.viewId,
    guard: settings.guard,
    onApplyRoute: applyHostRoute,
  });

  const basePaletteActions = usePaletteActions({
    assembly,
    canvasViews,
    sections: composition.sections,
    recentSessions: useRecentSessions(bindings.chat,activeScopeKey,paletteOpen),
    availableRightbar: available,
    onToggleBottom: toggleBottom,
    availableWorkflows, combinedSchedules,
    availableBot,
    makeSdk,
    onSelectSession: id => {
      if (bindings.chat?.read().sessions.includes(id)) bindings.chat.send('select',id);
    },
    onSelectView: setActiveViewId,
    onOpenSettings: openSettings,
    onToggleSidebar: () => setSidebarOpen((v) => !v), onToggleRightbar: handleToggleRightbar,
    onNotify: showNotice,
  });

  const noticeLauncher = useRef<HTMLElement | null>(null);
  const restoreChatFocus = (node: HTMLElement) => {
    if (node instanceof HTMLIFrameElement && node.dataset.channel === 'agent') {
      bindings.chat?.send('restorePaletteFocus');
    }
  };
  const restoreNoticeFocus = (anchor: HTMLElement) => {
    const launcher = noticeLauncher.current;
    noticeLauncher.current = null;
    const target = launcher?.isConnected && launcher !== document.body ? launcher : anchor;
    focusSurface(target);
    if (target === launcher) restoreChatFocus(target);
  };
  const paletteActions = useMemo(
    () => [
      ...basePaletteActions,
      {
        id: 'host:notifications',
        label: t('notice.title'),
        group: t('shell.hostPlatform'),
        keywords: 'notifications errors 通知 异常 错误',
        run: (launcher?: HTMLElement | null) => {
          noticeLauncher.current = launcher ?? null;
          setOrigin(
            document.querySelector<HTMLElement>('.host-bell:not(.host-bell-legacy)')
              ?? document.querySelector<HTMLElement>('.host-bell')
              ?? document.body,
          );
        },
      },
    ],
    [basePaletteActions, t],
  );

  const sidebarWidgets = useMemo(
    () => activePackageWidgets(composition.visible),
    [composition.visible],
  );

  useLayoutEffect(() => {
    syncPluginUiSlots(
      slotRegistry,
      assembly.slots.filter(s => assembly.active_plugins.includes(s.plugin_id)),
      (targetView) => setActiveViewId(targetView ?? 'host:plugins'),
      makeSdk, undefined, assembly.plugin_generations, assembly.parallel_plugins, assembly.session_plugins,
    );
  }, [assembly.slots, assembly.active_plugins, assembly.plugin_generations, assembly.parallel_plugins, assembly.session_plugins, slotRegistry, setActiveViewId, makeSdk]);
  useLayoutEffect(() => () => clearPluginUiSlots(slotRegistry), [slotRegistry]);

  const columns = useMemo(
    () => computeLayoutColumns({
      viewportWidth,
      leftOpen: sidebarOpen,
      leftPreferredWidth: leftWidth,
      rightOpen: rightbarDock.expanded,
      rightPreferredWidth: rightbarDock.width,
      rightFullscreen: rightbarDock.fullscreen,
    }),
    [viewportWidth, sidebarOpen, leftWidth, rightbarDock.expanded, rightbarDock.width, rightbarDock.fullscreen],
  );

  const isFullscreenPluginView = activePluginView?.view.chrome === 'fullscreen' &&
    ((bindings.chat && activeViewId === 'agistack.agent-runtime:chat') || !activePluginView.view.entry);

  const rightIsFullscreen =
    rightbarDock.expanded && (rightbarDock.fullscreen || columns.rightAutoFullscreen);
  const showLeftTrack = columns.leftTrack > 0;
  const showLeftDrawer = columns.leftDrawer && sidebarOpen;
  const showLeftSidebar = showLeftTrack || showLeftDrawer;
  const showRightColumn = columns.rightTrack > 0 || rightIsFullscreen;
  const isOnline =
    activeProviders.length > 0 && runtimeConnected !== null ? runtimeConnected : Boolean(health);

  const gridTemplateColumns = [
    showLeftTrack ? `${columns.leftTrack}px` : null,
    `minmax(${columns.centerMin}px, 1fr)`,
    columns.rightTrack > 0 ? `${columns.rightTrack}px` : null,
  ]
    .filter(Boolean)
    .join(' ');

  const modelSettings = composition.sections.find(section => section.plugin_id === embedded &&
    section.settings_view?.id === 'models-config' && categoryOf(section) === 'models');

  const unavailable = (view?: UiAssemblyViewDto) => {
    const item = composition.unavailable.find(row => row.id === view?.plugin_id &&
      (!('fullViewId' in row) || row.fullViewId === view.full_view_id));
    return item && 'blockedBy' in item
      ? composition.unavailable.find(row => row.id === item.blockedBy) ?? item : item;
  };
  const pending = activeViewId === 'host:workflows'
    ? composition.unavailable.find(row => row.id === 'agistack.workflows') : unavailable(activePluginView);
  const blockedOverlay = unavailable(overlay);
  const retry = (item: typeof pending) => item?.loaded?.retry ?? (item?.denied ? refreshAssembly : undefined);
  const pausedUi = (item: typeof pending) => item?.loaded?.error instanceof IncompatibleUi
    ? <PausedPlugin id={item.id} assembly={assembly} open={() => selectPluginTab('installed')} /> : undefined;
  const identity = paused && <RecoveryBanner />;
  const feedback = !paused && notice && <TransientFeedback message={notice} />;
  const shellContent = (
    <div
      inert={!!overlay || settingsOpen}
      className={`app-shell-v2 ${sidebarOpen && !columns.leftAutoCollapsed ? '' : 'sidebar-collapsed'} ${columns.leftDrawer ? 'left-overlay-mode' : ''}`}
      style={{ gridTemplateColumns }}
      data-testid="host-app-shell"
    >
      {showLeftDrawer && (
        <div
          className="sidebar-drawer-backdrop"
          data-testid="sidebar-drawer-backdrop"
          aria-hidden="true"
          onClick={() => setSidebarOpen(false)}
        />
      )}
      {showLeftSidebar && (
        <NavSidebar
          assembly={assembly}
          canvasViews={canvasViews}
          workflows={availableWorkflows}
          combinedSchedules={combinedSchedules}
          activeViewId={activeViewId}
          settingsOpen={settingsOpen}
          rightIsFullscreen={rightIsFullscreen}
          showLeftDrawer={showLeftDrawer}
          isOnline={isOnline}
          profile={health?.profile ?? 'local'}
          sidebarWidgets={sidebarWidgets}
          hostContext={hostContext}
          makeSdk={makeSdk}
          onCollapse={() => setSidebarOpen(false)}
          onRestoreFocus={() => { if (!openSidebarBtnRef.current?.closest('[inert]')) openSidebarBtnRef.current?.focus(); }}
          onSelectView={setActiveViewId}
          onOpenSettings={() => openSettings('general')}
          onDragLeft={handleDragLeft}
          pluginUpdatesCount={pluginUpdates.actionableCount}
        />
      )}

      <main id="main-content" className="main-workspace" aria-label={t('shell.mainWorkspace')} inert={rightIsFullscreen || showLeftDrawer}>
        {/* A fullscreen page owns header.actions. Mount a replacement header
            only on failure, never transiently while that page is loading. */}
        {(!isFullscreenPluginView || !!retry(pending)) && (
          <header className="workspace-header" data-testid="host-workspace-header">
            <div className="workspace-header-left">
              {(!sidebarOpen || columns.leftAutoCollapsed || columns.leftDrawer) && (
                <button
                  ref={openSidebarBtnRef}
                  type="button"
                  className="btn ghost icon-only"
                  onClick={() => setSidebarOpen(true)}
                  aria-label={t('shell.openSidebar')}
                  title={t('shell.openSidebar')}
                >
                  <PanelLeft size={16} />
                </button>
              )}
              <h1 className="workspace-header-title">
                {activePluginView
                  ? localizeViewTitle(t, activePluginView.full_view_id, activePluginView.view.title)
                  : activeViewId === 'host:workflows' ? t('shell.workflows')
                  : activeViewId === 'host:plugins'
                    ? t('plugin.hub.title')
                    : activeViewId.replace(/^host:/, '')}
              </h1>
            </div>
            <div className="workspace-header-right">
              <WorkspaceStatusBar
                profile={health?.profile ?? 'local'}
                runtimeConnected={runtimeConnected}
                hasHealth={Boolean(health)}
              />
              <SlotHost name="header.actions" props={{}} />
              <NotificationButton />
              <button
                type="button"
                className="btn ghost sm workspace-command"
                onClick={() => setPaletteOpen(true)}
                aria-label={t('shell.commandPalette')}
                title={formatShortcut('mod+k')}
              >
                <Command size={13} />
                <span>{t('shell.commandPalette')}</span>
              </button>
              {toggleBottom && <button type="button" className="btn ghost icon-only" onClick={toggleBottom}
                title={t('shell.toggleBottom')} aria-label={t('shell.toggleBottom')}><PanelBottom size={15} /></button>}
              {available && <button
                type="button"
                className={`btn ghost icon-only ${rightbarDock.expanded ? 'active-chrome' : ''}`}
                onClick={handleToggleRightbar}
                aria-pressed={rightbarDock.expanded}
                aria-label={t('shell.openRightSidebar')}
                title={`${t('shell.openRightSidebar')} (${formatShortcut('mod+alt+b')})`}
              >
                <PanelRight size={15} />
              </button>}
            </div>
          </header>
        )}

        {!overlay && !settingsOpen && !rightIsFullscreen && identity}
        {!overlay && !settingsOpen && !rightIsFullscreen && safeReload.banner}
        <FirstBootSetup
          activePluginCount={assembly.active_plugins.length}
          inspect={!!assembly.host_access?.can_inspect_plugins}
          manage={!!assembly.host_access?.can_manage_plugins}
          emptyCanvas={canvasViews.length === 0 && !workflowSlot}
          active={activeViewId === 'host:plugins' && (pluginTab === 'tasks' ||
            (pluginTab === 'installed' && (!canvasViews.length || !assembly.host_access?.can_manage_plugins)))}
          onOpen={selectPluginTab} onRefresh={refreshAssembly}
        >
          {bindings.chat && <ChatSurface key={makeSdk('agistack.agent-runtime').execution?.id}
            modelSettingsView={modelSettings && targetOf(modelSettings)} preview={resultId} onPreview={sources.preview}
            chat={bindings.chat} session={activeScopeKey} sdk={makeSdk('agistack.agent-runtime')} host={hostContext}
            active={activeViewId === 'agistack.agent-runtime:chat'} covered={!!overlay || settingsOpen}/>}
          {waitingSession && activeViewId === changesView && <div role="status">{t('common.loading')}</div>}
          <RetainedViews views={retained} changesParams={changesParams} active={waitingSession ? '' : activeViewId} makeSdk={makeSdk} onReconnect={onReconnect} />
          <ScheduleSurfaces views={composition.scheduleViews} scheduleTab={scheduleTab} active={activeViewId} makeSdk={makeSdk}
            onReconnect={onReconnect} navigate={setActiveViewId} />
          {(bindings.chat && activeViewId === 'agistack.agent-runtime:chat') || retained.some(view=>view.view === activeViewId) || composition.scheduleViews.schedule?.view === activeViewId
            || (activeViewId === 'host:workflows' && composition.scheduleViews.flow)
            ? null : pending ? pausedUi(pending) ?? <UnavailableView retry={retry(pending)} /> : <HostCanvasRenderer
            profile={health?.profile}
            pageUpdates={composition.pageUpdates}
            discoveredUpdates={pluginUpdates.updates}
            onReloadPage={() => void safeReload.requestReload()}
            navigation={{ tab: pluginTab, select: selectPluginTab }}
            onConfigure={configure}
            onCheckMarket={host => openSettings('network', {viewId:'host:network', tab:'market', params:host ? {host} : undefined})}
            activeViewId={activeViewId}
            activePluginView={activePluginView}
            assembly={assembly}
            principal={principal}
            hostContext={hostContext}
            makeSdk={makeSdk}
            onNavigateView={setActiveViewId}
            onNotify={showNotice}
            onRefreshAssembly={refreshAssembly}
          />}
        </FirstBootSetup>
        {activeScopeKey && resultId && canPreview && !settingsOpen && !overlay && !rightIsFullscreen && <DeliveryPreview
          key={JSON.stringify([grants,activeScopeKey,resultId,makeSdk('agistack.deliverables').execution?.id,makeSdk('agistack.agent-runtime').execution?.id])}
          session={activeScopeKey} id={resultId} close={closePreview}
          sdk={makeSdk('agistack.deliverables')} agent={makeSdk('agistack.agent-runtime')} />}
        <StorageWarning legacy />
        {!overlay && !settingsOpen && feedback}
        <div className="shell-bottom-track" style={{ height: rightIsFullscreen ? 0 : rightbarDock.bottomHeight }}>
          {dock.bottom}
        </div>
      </main>
      <div ref={dock.setRight} role="complementary" aria-label={t('shell.rightWorkbench')}
        className={`rightbar-column-wrap${rightIsFullscreen ? ' fullscreen' : ''}`}
        style={{ display: showRightColumn ? 'flex' : 'none' }}>
        {rightIsFullscreen && <div className="host-panel-tools"><NotificationButton /></div>}
      </div>
      <div ref={dock.setOverlay} className="shell-overlay-track" />
      {dock.controller}
      {paused && rightIsFullscreen && !overlay && !settingsOpen &&
        <div className="host-pause-over-dock">{identity}</div>}

      <CommandPalette
        open={paletteOpen}
        onClose={() => setPaletteOpen(false)}
        onRestoreFocus={restoreChatFocus}
        actions={paletteActions}
      />
    </div>
  );

  const content = (
    <>
      {shellContent}
      <SettingsModal
        notificationPreferences={preferences}
        identity={identity}
        feedback={paused ? undefined : notice}
        open={settingsOpen}
        inactiveSection={settings.inactive}
        makeSdk={makeSdk}
        access={assembly.host_access}
        navigation={settings}
        pendingView={composition.unavailable.some(item => 'page' in item && item.page && !item.denied && !item.loaded?.error &&
          assembly.settings_sections.some(section => section.plugin_id === item.id && targetOf(section) === selection?.viewId))}
        sections={composition.sections}
        generations={composition.generations}
        principal={principal}
        profile={health?.profile ?? 'local'}
        onClose={closeSettings}
        onNavigateView={setActiveViewId}
        onNotify={showNotice}
        onRefreshAssembly={refreshAssembly}
      />
    </>
  );

  return (
    <NotificationCenter store={notices} assembly={assembly} status={composition.status} owner={owner}
      view={!settingsOpen && !rightIsFullscreen ? overlay?.full_view_id ?? (scheduleTab && canvas === activeViewId ? destination : activeViewId) : undefined}
      overlaySource={overlay?.plugin_id} closeOverlay={closeOverlay}
      session={activeScopeKey} localIssue={overlay ? (blockedOverlay && 'fullViewId' in blockedOverlay ? blockedOverlay.fullViewId : blockedOverlay?.id) : (pending && 'fullViewId' in pending ? pending.fullViewId : pending?.id)}
      runtime={runtimeError && assembly.active_plugins.includes(runtimeError) ? runtimeError : null}
      openPlugins={() => selectPluginTab('installed')} stale={stale} refresh={refreshAssembly} origin={origin}
      onRestoreFocus={restoreNoticeFocus} onOpen={setOrigin}>
    <PanelFeedback store={notices} assembly={assembly} openSettings={openSettings} select={selectPluginTab}>
    <PackageBindings value={ports}><PluginSurface><SlotSessionProvider value={activeScopeKey}>
      {activeProviders.reduceRight<React.ReactNode>((acc, entry) => {
        const session = composition.sessionEntries.find(row => row.id === entry.pluginId);
        if (session) return <SessionPackage key={entry.pluginId} item={session}
          makeSdk={makeSdk} session={activeScopeKey} runtime={runtimes.get(entry.pluginId)!}>{acc}</SessionPackage>;
        const Provider = entry.provider;
        if (!Provider) return acc;
        return (
          <SlotEntryBoundary
            key={`provider:${entry.pluginId}:${composition.generations?.[entry.pluginId] ?? ''}`}
            entryId={`provider:${entry.pluginId}`}
            renderFailure={reset => <><BackgroundFailure source={entry.pluginId} retry={reset} />{acc}</>}
          >
            <Provider sdk={makeSdk(entry.pluginId)} hostRuntime={runtimes.get(entry.pluginId)!}>
              {acc}
            </Provider>
          </SlotEntryBoundary>
        );
      }, content)}
      <StandaloneSurfaces overlay={overlay} retained={composition.standalone} settingsOpen={settingsOpen || !!origin}
        identity={!settingsOpen && identity} feedback={!settingsOpen && feedback}
        blocked={blockedOverlay && (pausedUi(blockedOverlay) ?? <UnavailableView retry={retry(blockedOverlay)} close={closeOverlay} />)}
        assembly={assembly} principal={principal} hostContext={{ ...hostContext, onCloseView: closeOverlay }}
        makeSdk={makeSdk} onNavigateView={setActiveViewId} onNotify={showNotice} onRefreshAssembly={refreshAssembly}
      />
    </SlotSessionProvider></PluginSurface></PackageBindings>
    </PanelFeedback>
    </NotificationCenter>
  );
}
