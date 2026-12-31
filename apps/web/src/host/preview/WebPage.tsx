import { useEffect, useRef, useState } from 'react';
import { permittedTarget } from './webAccess';

// The untrusted script never sees an SDK, the app's origin, or a session token.
// Grants and unanswered requests live only for this mounted document version.
type RequestPort={url:URL;port:MessagePort};
function reject({port}:RequestPort) {port.postMessage({error:true});port.close();}

export async function readPublic(url:URL,signal:AbortSignal) {
  const timeout=AbortSignal.any([signal,AbortSignal.timeout(15000)]);
  const response=await fetch(url,{credentials:'omit',referrerPolicy:'no-referrer',redirect:'error',
    mode:'cors',cache:'no-store',signal:timeout});
  const reader=response.body?.getReader();
  const chunks:Uint8Array<ArrayBuffer>[]=[];
  let bytes=0;
  while (reader) {
    const part=await reader.read();
    if (part.done) break;
    bytes+=part.value.byteLength;
    if (bytes>2*1024*1024) {await reader.cancel();throw Error();}
    chunks.push(part.value.slice());
  }
  return {type:response.headers.get('content-type')??'text/plain',status:response.status,
    body:reader ? await new Blob(chunks).arrayBuffer() : null};
}

export default function WebPage({html,zh}:{html:string;zh:boolean}) {
  const frame=useRef<HTMLIFrameElement>(null);
  const permits=useRef(new Map<string,AbortController>());
  const denied=useRef(new Set<string>());
  const pending=useRef<RequestPort[]>([]);
  const [requests,ask]=useState<string[]>([]);
  const [allowed,list]=useState<string[]>([]);
  const [blocked,setBlocked]=useState<string[]>([]);
  const [problem,report]=useState(false);
  const inFlight=useRef(0);
  function askAgain(){ask([...new Set(pending.current.map(p=>p.url.origin))]);}
  async function deliver(request:RequestPort,scope:AbortController) {
    if (inFlight.current>=8 || scope.signal.aborted) return reject(request);
    inFlight.current++;
    try {
      const response=await readPublic(request.url,scope.signal);
      scope.signal.throwIfAborted();
      request.port.postMessage(response);
      request.port.close();
    } catch {
      reject(request);
      if (!scope.signal.aborted) report(true);
    } finally { inFlight.current--; }
  }
  useEffect(()=>{
    function onMessage(e:MessageEvent) {
      if (!frame.current || e.source!==frame.current.contentWindow || e.origin!=='null') return;
      if (e.data==='dismiss') {
        frame.current.dispatchEvent(new KeyboardEvent('keydown',{key:'Escape',bubbles:true}));
        return;
      }
      const [port]=e.ports;
      if (!port) return;
      const url=permittedTarget(e.data?.url);
      if (!url || denied.current.has(url.origin) || pending.current.length>=12) {
        port.postMessage({error:true});port.close();
        if (!url) report(true);
        return;
      }
      const permission=permits.current.get(url.origin);
      if (permission) void deliver({url,port},permission);
      else { pending.current.push({url,port}); askAgain(); }
    }
    window.addEventListener('message',onMessage);
    return ()=>{
      window.removeEventListener('message',onMessage);
      for (const grant of permits.current.values()) grant.abort();
      permits.current.clear();
      pending.current.splice(0).forEach(reject);
    };
  },[]);
  function decide(origin:string,allow:boolean) {
    const grant=allow ? new AbortController() : undefined;
    permits.current.get(origin)?.abort();
    if (grant) permits.current.set(origin,grant);
    else { permits.current.delete(origin); denied.current.add(origin); }
    const waiting=pending.current.filter(req=>req.url.origin===origin);
    pending.current=pending.current.filter(req=>req.url.origin!==origin);
    for (const request of waiting) {
      if (grant) void deliver(request,grant);
      else reject(request);
    }
    askAgain();
    list([...permits.current.keys()]);
    setBlocked([...denied.current]);
  }
  return <div className="result-view">
    <small>{zh?'此页仅可向获准的域名发送无凭据的 HTTPS GET 请求。关闭预览后授权失效。':
      'Only anonymous HTTPS GET requests to approved domains are allowed. Access ends on close.'}</small>
    {requests.map(origin=><div key={origin} className="result-controls">
      <span>{zh?'允许此页向该站点发送数据并读取响应？':'Allow this page to send data to and read from this site?'}</span>
      <strong dir="ltr">{origin}</strong>
      <button type="button" className="btn secondary sm" onClick={()=>decide(origin,true)}>{zh?'仅此页允许':'Allow for this page'}</button>
      <button type="button" className="btn ghost sm" onClick={()=>decide(origin,false)}>{zh?'拒绝':'Deny'}</button>
    </div>)}
    {allowed.map(origin=><div key={origin} className="result-controls">
      <strong dir="ltr">{origin}</strong><button type="button" className="btn ghost sm" onClick={()=>decide(origin,false)}>{zh?'撤销访问':'Revoke access'}</button>
    </div>)}
    {blocked.map(origin=><div key={origin} className="result-controls">
      <strong dir="ltr">{origin}</strong><small>{zh?'访问已阻止':'Access blocked'}</small>
      <button type="button" className="btn ghost sm" onClick={()=>{
        denied.current.delete(origin);
        setBlocked([...denied.current]);
      }}>{zh?'下次再询问':'Ask again next time'}</button>
    </div>)}
    {problem && <small role="status">{zh?'部分请求不可用。目标站点需允许跨域读取。':'Some requests failed. The site must allow cross-origin reads.'}</small>}
    <iframe title={zh?'交互网页':'Interactive page'} sandbox="allow-scripts" referrerPolicy="no-referrer" ref={frame}
      src="/delivery-frame.html" onLoad={()=>frame.current?.contentWindow?.postMessage({html},'*')}/>
  </div>;
}
