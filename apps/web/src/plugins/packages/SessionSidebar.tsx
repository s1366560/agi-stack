import { sessionNames } from '@agistack/plugin-ui-sdk/session-names';
import { useI18n } from '@/i18n/localeRuntime';
import { focusSurface } from '@/host/frame/focus';
import type { ClientPluginViewProps } from '@agistack/plugin-ui-sdk';
import { usePackageBindings } from './composition';

import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { createPortal } from 'react-dom';
import type { Chat } from '@/host/frame/agentSurface';
import type { SidebarProps } from '@/host/frame/workspaceChannel';

type Point={id:string;x:number;y:number;origin:HTMLIFrameElement|null;finish:(restore:boolean)=>void};

function RemoteSidebar({chat,sdk,host}:ClientPluginViewProps & {chat:Chat}) {
  const {workspace}=usePackageBindings();
  const {locale}=useI18n();
  const [menu,open]=useState<Point>();
  const [height,resize]=useState(240);
  const list=useSyncExternalStore(chat.subscribe,chat.read);
  const frame=useRef<HTMLIFrameElement>(null);
  const menuFrame=useRef<HTMLIFrameElement>(null);
  useEffect(()=>{
    if (!menu) return;
    const dismiss=()=>open(undefined);
    const controller=new AbortController();
    const {signal}=controller;
    window.addEventListener('resize',dismiss,{signal});
    document.addEventListener('pointerdown',dismiss,{signal,capture:true});
    document.addEventListener('keydown',dismiss,{signal,capture:true});
    window.addEventListener('blur',()=>{if(document.activeElement!==menuFrame.current) dismiss();},{signal});
    return ()=>{controller.abort();menu.finish(false);};
  },[menu]);
  const openSessionMenu=(id:string,x:number,y:number)=>{
    const source=document.activeElement;
    const origin=source instanceof HTMLIFrameElement &&
      (source.dataset.channel==='agent-sidebar' || source.dataset.workspaceRole==='sidebar') ? source : null;
    resize(240);
    return new Promise<boolean>(finish=>open({id,x,y,origin,finish}));
  };
  useEffect(()=>{
    if(menu && !list.sessions.includes(menu.id)) open(undefined);
  },[list,menu]);
  const navigation:SidebarProps['navigation']={
    ...list,search:q=>chat.invoke('search',q),
    handleNewSession:root=>chat.invoke('new',root),
    selectAndHydrate:id=>chat.invoke('select',id),
    openSessionMenu,
  };
  return <>
    {workspace && 'controller' in workspace ? <workspace.WorkspaceTreeSidebar navigation={navigation} host={host}/> :
    <div style={{flex:1,minHeight:0,display:'flex'}}>
      <chat.Frame sdk={sdk} channel={{kind:'agent-sidebar',state:list,
        connect:(_post,_signal,element)=>{frame.current=element;},
        request(method,[a,b,c],gesture) {
          if(method==='search' && typeof a==='string' && a.length<=4096) return navigation.search(a);
          if(!gesture) return;
          if(method==='new') return navigation.handleNewSession();
          if(typeof a!=='string'||!list.sessions.includes(a)) return;
          if(method==='select') {
            host.onNavigateView(sdk.pluginId+':chat');
            return navigation.selectAndHydrate(a);
          }
          if(method==='menu' && frame.current && typeof b==='number' && typeof c==='number' &&
              Number.isFinite(b) && Number.isFinite(c)) {
            const rect=frame.current.getBoundingClientRect();
            return openSessionMenu(a,rect.left+Math.min(rect.width,Math.max(0,b)),rect.top+Math.min(rect.height,Math.max(0,c)));
          }
        }}}/>
    </div>}
    {menu && list.sessions.includes(menu.id) && createPortal(<div style={{position:'fixed',zIndex:75,
      width:'min(240px,95vw)',height,maxHeight:'90vh',left:Math.max(4,Math.min(window.innerWidth-244,menu.x-226)),
      top:Math.max(4,Math.min(window.innerHeight-height-6,menu.y+4))}}>
      <chat.Frame key={menu.id} sdk={sdk} channel={{kind:'agent-menu',
        state:{id:menu.id,summary:list.sessionSummaries[menu.id],
          name:sessionNames(list.sessions,list.sessionSummaries,locale)(menu.id)},
        connect:(_post,_signal,element)=>{menuFrame.current=element;focusSurface(element);},
        request(method,[a],gesture) {
          if(method==='height' && typeof a==='number' && Number.isFinite(a)) {
            return resize(Math.max(60,Math.min(Math.ceil(a),260)));
          }
          if(method==='close') {
            const restore=document.activeElement===menuFrame.current && !!menu.origin?.isConnected;
            if(restore) focusSurface(menu.origin);
            menu.finish(restore);
            return open(undefined);
          }
          if(method==='copy') {
            if(!gesture || !chat.read().sessions.includes(menu.id)) throw Error('Unavailable session');
            return navigator.clipboard.writeText(menu.id);
          }
          if(!gesture) return;
          if(method==='delete') return chat.send('delete',menu.id);
          if(method==='rename' && typeof a==='string' && a.length<=4096) return chat.send('rename',menu.id,a);
          if(method==='meta' && a && typeof a==='object') {
            if('archived' in a && typeof a.archived==='boolean') return chat.send('meta',menu.id,{archived:a.archived});
            if('pinned' in a && typeof a.pinned==='boolean') return chat.send('meta',menu.id,{pinned:a.pinned});
          }
        }}}/>
    </div>,document.body)}
  </>;
}

export function SessionSidebar(props:ClientPluginViewProps) {
  const {chat}=usePackageBindings();
  return chat ? <RemoteSidebar {...props} chat={chat}/> : null;
}
