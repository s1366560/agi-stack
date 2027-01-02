import type { PluginNavigation } from '@/components/PluginsPanel';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';
import { useI18n } from '@/i18n/localeRuntime';
import { changesView } from '@/plugins/packages/navigation';
import type { useSettingsNavigation } from '../settings/navigation';
import { resolveRouteToViewId, type HostParsedRoute } from './urlRouter';
import {useCallback, useEffect, useLayoutEffect, useRef, useState} from 'react';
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
  chat, chatView = chat?.view, activeViewId, grants, activeScopeKey, workflowSlot, chatUnavailable, showNotice,
  showSettingsRoute, canvasViews, setPluginTab, setActiveViewId, closePalette,
}:{
  chat?:Chat; chatView?:string|null; activeViewId:string; grants:string; activeScopeKey:string|null;
  workflowSlot:boolean; chatUnavailable:boolean; showNotice:(text:string)=>void;
  showSettingsRoute:ReturnType<typeof useSettingsNavigation>['show'];
  canvasViews:readonly UiAssemblyViewDto[];
  setPluginTab:(tab:PluginNavigation['tab'])=>void; setActiveViewId:(view:string)=>void;
  closePalette:()=>void;
}) {
  const { t } = useI18n();
  const routeUnavailable = useCallback(()=>{
    if (activeViewId === changesView && chatView) setActiveViewId(chatView);
    showNotice(t('shell.sessionUnavailable'));
  },[activeViewId, chatView, setActiveViewId, showNotice, t]);
  const {select:selectRouteSession, waiting:waitingSession} =
    useRouteSession(chat, activeViewId, grants, activeScopeKey, routeUnavailable, chatUnavailable);
  // A delivery route can wait for the existing session selection, but it
  // must not render until the chat confirms the matching active scope.
  const [result,setResult] = useState<Request & {id:string}>();
  const live = useRef({activeViewId,grants,activeScopeKey});
  live.current = {activeViewId,grants,activeScopeKey};
  const preview = useCallback((session:string,id:string)=>{
    const {activeViewId:view,grants:scope,activeScopeKey:current} = live.current;
    if (session !== current || !/^[\w-]{1,128}$/.test(id)) return;
    selectRouteSession(undefined);
    setResult(old=>old?.session===session && old.id===id && old.view===view && old.scope===scope
      ? undefined : {session,view,scope,id});
  },[selectRouteSession]);
  const routeResult = result?.view===activeViewId && result.scope===grants &&
    result.session===(waitingSession ?? activeScopeKey) ? result.id : undefined;
  useLayoutEffect(()=>{
    if (!routeResult) setResult(undefined);
  },[routeResult,result]);
  const applyHostRoute = useCallback(
    (route: HostParsedRoute) => {
      selectRouteSession(undefined);
      setResult(undefined);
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
      const targetView = resolveRouteToViewId(route, canvasViews, workflowSlot,chatView ?? null);
      if (!targetView) {
        showNotice(t('shell.destinationUnavailable'));
        return;
      }
      if (route.sessionId && !canvasViews.some(v=>v.full_view_id===chatView)) {
        showNotice(t('shell.sessionUnavailable'));
        return;
      }
      setActiveViewId(targetView);
      if (route.sessionId) {
        const request = {session:route.sessionId,view:targetView,scope:grants};
        selectRouteSession(request);
        if (route.resultId) setResult({...request,id:route.resultId});
      }
    },
    [canvasViews, chatView, showSettingsRoute, setActiveViewId, showNotice, t, grants, selectRouteSession, workflowSlot, closePalette],
  );

  return {waitingSession, applyHostRoute, preview, routeResult,
    resultId:waitingSession ? undefined : routeResult, closePreview:()=>setResult(undefined)};
}
