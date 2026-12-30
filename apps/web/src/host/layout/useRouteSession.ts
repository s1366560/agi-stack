import type { PluginNavigation } from '@/components/PluginsPanel';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';
import { useI18n } from '@/i18n/localeRuntime';
import { changesView } from '@/plugins/packages/navigation';
import type { useSettingsNavigation } from '../settings/navigation';
import { resolveRouteToViewId, type HostParsedRoute } from './urlRouter';
import {useCallback, useEffect, useRef, useState} from 'react';
import type {Chat} from '../frame/agentSurface';

type Request = {session:string;view:string;scope:string};

// The URL is only a request. Never publish a route parameter as a workspace
// scope. The active chat document must recognize and select the conversation.
export function useRouteSession(chat:Chat | undefined, active:string, scope:string,
  session:string|null, unavailable:()=>void, failed=false) {
  const [request,select] = useState<Request>();
  const sent = useRef<Request | undefined>(undefined);
  const matches = request && request.view===active && request.scope===scope;
  useEffect(()=>{
    if (!request) return;
    if (!matches || request.session===session) {
      select(undefined);
      return;
    }
    let live=true;
    const reject=()=>{
      if (!live) return;
      live=false;
      select(undefined);
      unavailable();
    };
    if (failed) return reject();
    const timer = setTimeout(reject, 30000);
    if (!chat) return () => clearTimeout(timer);
    const check=()=>{
      if (!live) return;
      const list=chat.read();
      if (sent.current === request || list.activeSessionId===request.session) return;
      if (list.sessions.includes(request.session)) {
        sent.current=request;
        void chat.invoke('select',request.session).catch(reject);
      } else if (list.catalogReady) reject();
    };
    const off=chat.subscribe(check);
    check();
    return ()=>{live=false;clearTimeout(timer);off();};
  },[chat,request,matches,session,unavailable,failed]);
  return {select,waiting:matches && request.session!==session ? request.session : undefined};
}

export function useShellRoutes({
  chat, activeViewId, grants, activeScopeKey, workflowSlot, chatUnavailable, showNotice,
  showSettingsRoute, canvasViews, setPluginTab, setActiveViewId, closePalette,
}:{
  chat?:Chat; activeViewId:string; grants:string; activeScopeKey:string|null;
  workflowSlot:boolean; chatUnavailable:boolean; showNotice:(text:string)=>void;
  showSettingsRoute:ReturnType<typeof useSettingsNavigation>['show'];
  canvasViews:readonly UiAssemblyViewDto[];
  setPluginTab:(tab:PluginNavigation['tab'])=>void; setActiveViewId:(view:string)=>void;
  closePalette:()=>void;
}) {
  const { t } = useI18n();
  const routeUnavailable = useCallback(()=>{
    if (activeViewId === changesView) setActiveViewId('agistack.agent-runtime:chat');
    showNotice(t('shell.sessionUnavailable'));
  },[activeViewId, setActiveViewId, showNotice, t]);
  const {select:selectRouteSession, waiting:waitingSession} =
    useRouteSession(chat, activeViewId, grants, activeScopeKey, routeUnavailable, chatUnavailable);
  const applyHostRoute = useCallback(
    (route: HostParsedRoute) => {
      selectRouteSession(undefined);
      if (route.kind === 'settings') {
        closePalette();
        showSettingsRoute(route.category, route.viewId ? {viewId:route.viewId, tab:''} : undefined);
        return;
      }
      if (route.kind === 'plugins') {
        if (route.tab) setPluginTab(route.tab);
        setActiveViewId('host:plugins');
        return;
      }
      const targetView = resolveRouteToViewId(route, canvasViews, workflowSlot);
      if (!targetView) {
        showNotice(t('shell.destinationUnavailable'));
        return;
      }
      if (route.sessionId && !canvasViews.some(v=>v.full_view_id==='agistack.agent-runtime:chat')) {
        showNotice(t('shell.sessionUnavailable'));
        return;
      }
      setActiveViewId(targetView);
      if (route.sessionId) {
        selectRouteSession({session:route.sessionId,view:targetView,scope:grants});
      }
    },
    [canvasViews, showSettingsRoute, setActiveViewId, showNotice, t, grants, selectRouteSession, workflowSlot, closePalette],
  );

  return {waitingSession, applyHostRoute};
}
