import { legacyChatView } from '@/plugins/packages/surfacePolicy';
import { useEffect, useRef, type RefObject } from 'react';
import type { GuardNavigation } from '@/host/settings/navigation';
import { NAV_GROUP_META, resolveNavGroup, type NavGroupId } from '@/host/layout/navGroups';
import type { PluginNavigation } from '@/components/PluginsPanel';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';

const schedulesView = 'agistack.orchestration:schedules';
export type ScheduleTab = 'jobs' | 'goals';

export function splitScheduleTarget(target?: string): {canvas?: string; scheduleTab?: ScheduleTab} {
  if (target === schedulesView + '/goals') return {canvas:schedulesView,scheduleTab:'goals'};
  if (target === schedulesView + '/jobs') return {canvas:schedulesView,scheduleTab:'jobs'};
  return {canvas:target};
}

export type HostParsedRoute =
  | { kind: 'view'; group: NavGroupId; tab?: string; sessionId?: string; resultId?: string; scheduleTab?: ScheduleTab }
  | { kind: 'plugins'; tab?: PluginNavigation['tab'] }
  | { kind: 'settings'; category: string; viewId?: string };

const PLUGIN_TABS = new Set<string>(['market', 'installed', 'custom', 'tasks', 'diagnostics']);

function normalizeRouteInput(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  const withoutHash = trimmed.startsWith('#') ? trimmed.slice(1) : trimmed;
  if (!withoutHash || withoutHash === '/') return '';
  return withoutHash.startsWith('/') ? withoutHash : '/' + withoutHash;
}

export function parseHostRoute(raw: string): HostParsedRoute | null {
  const normalized = normalizeRouteInput(raw);
  if (!normalized) return null;
  const segments = normalized
    .split('/')
    .filter(Boolean)
    .map((part) => {
      try {
        return decodeURIComponent(part);
      } catch {
        return part;
      }
    });
  if (segments.length === 0) return null;
  const [head, second] = segments;
  if (head === 'chat') {
    const result = segments.length === 4 && segments[2] === 'results' && /^[\w-]{1,128}$/.test(segments[3]);
    return { kind: 'view', group: 'work', tab: 'chat', sessionId: second || undefined,
      ...(result ? { resultId: segments[3] } : {}) };
  }
  if (head === 'automations' && second === 'schedules' && segments.length > 2) {
    const scheduleTab = segments[2];
    if (segments.length !== 3 || (scheduleTab !== 'goals' && scheduleTab !== 'jobs')) return null;
    return { kind:'view', group:head, tab:second, scheduleTab };
  }
  if (head === 'work') {
    return {kind:'view', group:'work', tab:second, sessionId:segments[2]};
  }
  if (head === 'automations' || head === 'environment' || head === 'insights') {
    return { kind: 'view', group: head, tab: second || undefined };
  }
  if (head === 'plugins') {
    const tab = second && PLUGIN_TABS.has(second) ? (second as PluginNavigation['tab']) : undefined;
    return { kind: 'plugins', tab };
  }
  if (head === 'settings') {
    return { kind: 'settings', category: second || 'general', ...(segments[2] ? {viewId:segments[2]} : {}) };
  }
  return null;
}

export function readCurrentLocationRoute(): HostParsedRoute | null {
  if (typeof window === 'undefined') return null;
  const fromHash = parseHostRoute(window.location.hash);
  if (fromHash) return fromHash;
  if (window.location.protocol !== 'file:') {
    return parseHostRoute(window.location.pathname);
  }
  return null;
}

export function resolveRouteToViewId(
  route: Extract<HostParsedRoute, { kind: 'view' }>,
  canvasViews: readonly UiAssemblyViewDto[],
  workflows = false,
  chatView: string | null = legacyChatView,
): string | undefined {
  // /chat is a stable platform URL, independent of the package-local key.
  if (route.group === 'work' && route.tab === 'chat') {
    return canvasViews.find(view => view.plugin_id === 'agistack.agent-runtime' && view.full_view_id === chatView)?.full_view_id;
  }
  const groupViews = canvasViews.filter((view) => resolveNavGroup(view) === route.group);
  if (route.scheduleTab) {
    return groupViews.some(view=>view.full_view_id === schedulesView)
      ? schedulesView + '/' + route.scheduleTab : undefined;
  }
  if (route.group === 'automations' && route.tab &&
      ['workflows', 'agistack.workflows', 'agistack.workflows:workflows', 'host:workflows'].includes(route.tab)) {
    return workflows ? 'host:workflows' : undefined;
  }
  if (route.tab) {
    if (route.group==='environment' && route.tab==='devices') {
      return groupViews.find(view=>view.full_view_id==='agistack.cloud-edge:cloud-edge-devices')?.full_view_id;
    }
    if (route.group === 'automations') {
      if (route.tab === 'remote') return canvasViews.find(view =>
        view.full_view_id === 'agistack.cloud-edge:cloud-edge-devices')?.full_view_id;
      if (route.tab === 'jobs' || route.tab === 'goals') {
        return groupViews.some(view=>view.full_view_id === schedulesView)
          ? schedulesView + '/' + route.tab : undefined;
      }
    }
    const exact = groupViews.find(
      (view) =>
        view.full_view_id === route.tab ||
        view.view.id === route.tab ||
        view.plugin_id === route.tab,
    );
    return exact?.full_view_id;
  }
  return groupViews[0]?.full_view_id ?? (route.group === 'automations' && workflows ? 'host:workflows' : undefined);
}

export interface HostRouteFormatInput {
  chatView?: string | null;
  activeViewId: string;
  scheduleTab?: ScheduleTab;
  activePluginView?: UiAssemblyViewDto;
  activeSessionId?: string | null;
  resultId?: string;
  pluginTab: PluginNavigation['tab'];
  settingsOpen: boolean;
  settingsCategory: string;
  settingsViewId?: string;
}

export function formatHostRoute({
  chatView = legacyChatView,
  activeViewId,
  scheduleTab,
  activePluginView,
  activeSessionId, resultId,
  pluginTab,
  settingsOpen,
  settingsCategory,
  settingsViewId,
}: HostRouteFormatInput): string {
  if (settingsOpen) {
    // Only the public view identifier belongs in history. Field values, search
    // terms, tabs and opaque plugin parameters stay in the current document.
    const suffix = settingsViewId ? '/' + encodeURIComponent(settingsViewId) : '';
    return `/settings/${encodeURIComponent(settingsCategory || 'general')}${suffix}`;
  }
  if (activeViewId === schedulesView && scheduleTab) return '/automations/schedules/' + scheduleTab;
  if (activeViewId === 'host:workflows') return '/automations/workflows';
  if (activeViewId === 'host:plugins') {
    return `/plugins/${encodeURIComponent(pluginTab)}`;
  }
  if (activePluginView) {
    const group = resolveNavGroup(activePluginView);
    const prefix = NAV_GROUP_META[group].routePrefix;
    if (activePluginView.plugin_id === 'agistack.agent-runtime' && activePluginView.full_view_id === chatView) {
      const suffix = resultId ? '/results/' + encodeURIComponent(resultId) : '';
      return activeSessionId ? `/chat/${encodeURIComponent(activeSessionId)}` + suffix : '/chat';
    }
    const session = group === 'work' && activeSessionId ? '/' + encodeURIComponent(activeSessionId) : '';
    const tab = group === 'work' && activePluginView.view.id === 'chat' ? activePluginView.full_view_id : activePluginView.view.id;
    return `${prefix}/${encodeURIComponent(tab)}${session}`;
  }
  return '/chat';
}

export interface UseHostUrlRouterOptions extends HostRouteFormatInput {
  canvasViews: readonly UiAssemblyViewDto[];
  guard?: RefObject<GuardNavigation | null>;
  onApplyRoute: (route: HostParsedRoute) => void;
}

/**
 * Bidirectional hash/history URL router compatible with both HTTP and Electron `file://`.
 * Uses `pushState` / `replaceState` and listens to `popstate` and `hashchange`.
 */
export function useHostUrlRouter(options: UseHostUrlRouterOptions): void {
  const nextRoute = formatHostRoute(options);
  const routeRef = useRef<string | null>(null);
  const position = useRef(0);
  const fromHistory = useRef(false);
  const latest = useRef(options);
  latest.current = options;
  const initialHashRef = useRef<string | null>(null);
  const wroteHashRef = useRef(false);
  const hydratedRef = useRef(false);

  // Hydrate route once on mount and listen to browser Back/Forward (`popstate` / `hashchange`).
  useEffect(() => {
    if (typeof window === 'undefined') return;
    initialHashRef.current = window.location.hash;
    const initial = readCurrentLocationRoute();
    position.current = window.history.state?.agistackPosition ?? 0;
    if (initial) {
      fromHistory.current = true;
      latest.current.onApplyRoute(initial);
    }
    hydratedRef.current = true;

    let lastUrl = '';
    let replay: {index: number; hash: string; origin: string} | undefined;
    const handleNav = (event: Event) => {
      // A single traversal can emit both popstate and hashchange.
      if (event.type === 'hashchange' && lastUrl === window.location.href) return;
      lastUrl = window.location.href;
      const previous = routeRef.current;
      const hash = window.location.hash;
      if (hash === '#' + previous) return;
      const parsed = readCurrentLocationRoute();
      if (!parsed) return;
      const index = window.history.state?.agistackPosition;
      const approved = replay && replay.index === index && replay.hash === hash && replay.origin === previous;
      replay = undefined;
      const guard = latest.current.guard?.current;
      const apply = () => {
        if (typeof index === 'number') position.current = index;
        fromHistory.current = true;
        latest.current.onApplyRoute(parsed);
      };
      if (!guard || !previous || approved) return apply();
      const delta = typeof index === 'number' ? index - position.current : 0;
      let delayed = false;
      const proceed = () => {
        if (delayed && delta) {
          // Replay exactly the confirmed traversal, preserving Forward history.
          replay = {index, hash, origin: previous};
          window.history.go(delta);
        } else {
          apply();
        }
      };
      if (guard(proceed)) return;
      delayed = true;
      // The browser already changed the address. Undo its traversal while the
      // draft is guarded, keeping the original entry available on cancellation.
      if (delta) {
        window.history.go(-delta);
      } else {
        window.history.replaceState({agistackPosition: position.current}, '', '#' + previous);
      }
    };
    window.addEventListener('popstate', handleNav);
    window.addEventListener('hashchange', handleNav);
    return () => {
      window.removeEventListener('popstate', handleNav);
      window.removeEventListener('hashchange', handleNav);
      if (wroteHashRef.current && initialHashRef.current !== null) {
        try {
          const base = `${window.location.pathname}${window.location.search}${initialHashRef.current}`;
          window.history.replaceState(null, '', base);
        } catch {
          // Ignore restricted history API errors
        }
      }
    };
  }, []);

  // Push/replace hash route when active shell destination changes after mount.
  useEffect(() => {
    if (typeof window === 'undefined' || !hydratedRef.current) return;
    if (routeRef.current === null) {
      routeRef.current = nextRoute;
      return;
    }
    if (routeRef.current === nextRoute && !fromHistory.current) return;
    routeRef.current = nextRoute;
    const replace = fromHistory.current;
    fromHistory.current = false;
    const nextHash = '#' + nextRoute;
    if (window.location.hash === nextHash) return;
    const index = position.current + (replace ? 0 : 1);
    const state = {agistackRoute: nextRoute, agistackPosition: index};
    try {
      if (replace) window.history.replaceState(state, '', nextHash);
      else window.history.pushState(state, '', nextHash);
      position.current = index;
      wroteHashRef.current = true;
    } catch {
      try {
        window.history.replaceState(null, '', nextHash);
        wroteHashRef.current = true;
      } catch {
        // Ignore restricted history errors
      }
    }
  });
}
