import { Component, type ReactNode, lazy, Suspense, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { X } from 'lucide-react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import { MarkdownBody } from '@agistack/ui-primitives';
import { useI18n } from '@/i18n/localeRuntime';
import { save } from '../frame/agentTransport';
import { resolveCard, viewer } from './receipt';
import './preview.css';

const Paged = lazy(()=>import('./Paged'));
const Spreadsheet = lazy(()=>import('./Spreadsheet'));
const WebPage = lazy(()=>import('./WebPage'));
type Props={session:string;id:string;sdk:PluginUiSdk;agent:PluginUiSdk;close:()=>void};

// A failed dynamic import or corrupt renderer should leave download and chat usable.
class ViewerBoundary extends Component<{children:ReactNode;fail:()=>void}> {
  state={failed:false};
  static getDerivedStateFromError(){return {failed:true};}
  componentDidCatch(){this.props.fail();}
  render(){return this.state.failed ? null : this.props.children;}
}

function Image({blob,name,fail}:{blob:Blob;name:string;fail:()=>void}) {
  const [url,setUrl]=useState<string>();
  useEffect(()=>{
    const src=URL.createObjectURL(blob);
    setUrl(src);
    return ()=>URL.revokeObjectURL(src);
  },[blob]);
  return <img alt={name} onError={fail} src={url} style={{maxWidth:'100%'}}/>;
}

function Body({card,agent,zh,fail,loading}:{card:DeliverableDto;agent:PluginUiSdk;zh:boolean;fail:()=>void;loading:string}) {
  const file=card.attachment;
  const format=viewer(card,file?.filename);
  const [blob,setBlob]=useState<Blob>();
  const [text,setText]=useState<string|undefined>(file?undefined:card.content);
  useEffect(()=>{
    if (!file || format==='download') return;
    const job=new AbortController();
    const load=async () => {
      const suffix=format==='office' ? '&preview=pdf' : '';
      if (!agent.routes.fetchBlob || (!suffix && file.byte_size>24*1024*1024)) throw Error();
      const data=await agent.routes.fetchBlob('/attachments/'+encodeURIComponent(file.id)+'?session_id='+encodeURIComponent(card.session_id)+suffix,job.signal);
      if (data.size>64*1024*1024 || (!suffix && file.byte_size!==data.size)) throw Error();
      if (['text','html','markdown','csv'].includes(format)) {
        const content=await data.text();
        if (!job.signal.aborted) setText(content);
      }
      if (!job.signal.aborted) setBlob(data);
    }
    void load().catch(()=>{if(!job.signal.aborted) fail();});
    return ()=>job.abort();
  },[file,agent,format,fail,card.session_id]);
  if (format==='download') return <p>{zh?'此格式暂不支持预览，可下载原件。':'Preview unavailable for this format. Download the original to view it.'}</p>;
  if (blob && (format==='office'||format==='pdf')) return <Paged blob={blob} zh={zh} fail={fail}/>;
  if (blob && format==='image') return <Image name={card.title} blob={blob} fail={fail}/>;
  if (blob && format==='xlsx') return <Spreadsheet data={blob} zh={zh} fail={fail}/>;
  if (text===undefined) return <p role="status">{loading}</p>;
  if (format==='csv') return <Spreadsheet data={text} zh={zh} fail={fail}/>;
  if (format==='markdown') return <MarkdownBody text={text} allowImages={false}/>;
  if (format==='html') return <WebPage html={text} zh={zh}/>;
  return <pre>{text}</pre>;
}

export function DeliveryPreview(props:Props) {
  const [attempt,retry]=useState(0);
  return <Preview key={attempt} {...props} retry={()=>retry(a=>a+1)}/>;
}

// Mount per version and lease. Never retain a previous result on fetch failure.
function Preview({session,id,sdk,agent,close,retry}:Props & {retry:()=>void}) {
  const {locale}=useI18n();
  const zh=locale.startsWith('zh');
  const [card,setCard]=useState<DeliverableDto>();
  const [failed,setFailed]=useState(false);
  const [download,setDownload]=useState<'busy'|'error'>();
  const [fail]=useState(()=>()=>setFailed(true));
  const job=useRef<AbortController | null>(null);
  const button=useRef<HTMLButtonElement>(null);
  const loading=zh?'正在准备预览…':'Preparing preview…';
  const exit=useRef(close);
  exit.current=close;
  useLayoutEffect(()=>{
    const from=document.activeElement;
    button.current?.focus({preventScroll:true});
    const escape=(e:KeyboardEvent)=>{
      if (e.key==='Escape' && !e.isComposing && !e.defaultPrevented) {
        e.preventDefault(); e.stopPropagation(); exit.current();
      }
    };
    window.addEventListener('keydown',escape,true);
    return ()=>{
      window.removeEventListener('keydown',escape,true);
      if (from instanceof HTMLElement && from.isConnected) from.focus({preventScroll:true});
    };
  },[]);
  useEffect(()=>{
    const controller=job.current=new AbortController();
    const valid=()=>sdk.scope.getSnapshot().sessionId===session && agent.scope.getSnapshot().sessionId===session;
    const verify=()=>{if(!valid()) {controller.abort();exit.current();}};
    const stop=sdk.scope.subscribe(verify);
    const stopAgent=agent.scope.subscribe(verify);
    verify();
    if (!controller.signal.aborted) {
      const url='/sessions/'+encodeURIComponent(session)+'/deliverables?id='+encodeURIComponent(id);
      void sdk.routes.fetch<DeliverableDto>(url,{signal:controller.signal}).then(reply=>{
        if (controller.signal.aborted || !valid()) return;
        const item=resolveCard(reply,session,id);
        if (item) setCard(item); else fail();
      }).catch(()=>{if (!controller.signal.aborted) fail();});
    }
    return ()=>{controller.abort();stop();stopAgent();};
  },[session,id,sdk,agent,fail,job]);
  async function downloadFile(item:DeliverableDto) {
    if (!job.current || job.current.signal.aborted) return;
    const {signal}=job.current;
    setDownload('busy');
    try {
      const file=item.attachment;
      const blob=file ? await agent.routes.fetchBlob?.('/attachments/'+encodeURIComponent(file.id)+'?session_id='+encodeURIComponent(session),signal)
        : new Blob([item.content],{type:'text/plain'});
      if (!blob || (file && blob.size!==file.byte_size)) throw Error();
      signal.throwIfAborted();
      save(blob,file?.filename ?? item.title+({markdown:'.md',html:'.html',csv:'.csv'}[item.kind]??'.txt'));
      setDownload(undefined);
    } catch { if (!signal.aborted) setDownload('error'); }
  }
  const file=card?.attachment;
  return <aside className="result-panel" aria-label={zh?'成果预览':'Result preview'}>
    <header>
      <div style={{flex:1,minWidth:0}}>
        <strong>{card?.title ?? (zh?'成果预览':'Result preview')}</strong>
        {file && <small>{file.filename} · {zh?'交付时的版本':'Delivered version'}</small>}
      </div>
      {card && (file || card.content) && <button type="button" className="btn secondary sm"
        disabled={download==='busy'} onClick={()=>void downloadFile(card)}>
        {download==='busy' ? (zh?'正在下载…':'Downloading…') : download==='error' ? (zh?'重试下载':'Retry download')
          : file ? (zh?'下载原件':'Download original') : (zh?'保存内容':'Save content')}
      </button>}
      <button type="button" ref={button} className="btn ghost sm" onClick={close} aria-label={zh?'关闭预览':'Close preview'}><X size={16}/></button>
    </header>
    {card?.path && <div className="result-path">
      <code>{card.path}</code>
      {!file && <small>{zh?'此记录未保存文件快照':'No file snapshot was saved'}</small>}
      {sdk.scope.getSnapshot().folderCount===1 && sdk.commands.available('workspace.openFile') &&
        <button className="btn ghost sm" onClick={()=>void sdk.commands.execute('workspace.openFile',{path:card.path})
          .then(close,()=>sdk.ui.notify(zh?'当前文件无法打开':'Current file unavailable'))}>{zh?'打开当前文件':'Open current file'}</button>}
    </div>}
    <div className="result-content">
      {file && card.content && <details><summary>{zh?'交付说明':'Delivery notes'}</summary><pre>{card.content}</pre></details>}
      {failed ? <div role="alert"><p>{card ? (zh?'预览未能生成，可重试或下载原件。':'Preview unavailable. Retry or download the original.')
        : (zh?'找不到这份成果，或当前账号无权查看。':'Result missing or access unavailable.')}</p>
        <button className="btn secondary" onClick={retry}>{zh?'重试':'Retry'}</button></div>
        : <ViewerBoundary fail={fail}><Suspense fallback={<p role="status">{loading}</p>}>
          {card ? <Body card={card} agent={agent} zh={zh} fail={fail} loading={loading}/> : <p role="status">{loading}</p>}
        </Suspense></ViewerBoundary>}
    </div>
  </aside>;
}
