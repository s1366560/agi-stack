import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { DeliveryPreview } from './DeliveryPreview';
import WebPage, { readPublic } from './WebPage';

const receipt={id:'r1',session_id:'s',title:'Budget',kind:'file_ref',content:'Saved text',path:'a.docx'};
function setup() {
  const fetch=vi.fn().mockResolvedValue(receipt);
  const fetchBlob=vi.fn().mockRejectedValue(Error('conversion offline'));
  const listeners=new Set<()=>void>();
  let sessionId='s';
  const sdk={scope:{
    getSnapshot:()=>({sessionId,folderCount:0}),
    subscribe:(cb:()=>void)=>{listeners.add(cb);return ()=>listeners.delete(cb);},
  },routes:{fetch,fetchBlob}} as unknown as PluginUiSdk;
  const close=vi.fn();
  const mount=()=>render(<DeliveryPreview id="r1" session="s" sdk={sdk} agent={sdk} close={close}/>);
  return {fetch,fetchBlob,mount,close,revoke:()=>{sessionId='other';listeners.forEach(f=>f());}};
}
afterEach(()=>{cleanup();vi.unstubAllGlobals();});

it('opens only the requested version and restores focus on dismissal',async()=>{
  const {mount,fetch,fetchBlob,close}=setup();
  const from=document.createElement('button');
  document.body.append(from);
  from.focus();
  const ui=mount();
  await screen.findByText('Saved text');
  expect(fetch.mock.calls[0][0]).toBe('/sessions/s/deliverables?id=r1');
  expect(fetchBlob).not.toHaveBeenCalled();
  expect(screen.getByText(/No file snapshot/)).toBeTruthy();
  fireEvent.keyDown(window,{key:'Escape'});
  expect(close).toHaveBeenCalledOnce();
  ui.unmount();
  expect(document.activeElement).toBe(from);
  from.remove();
});

it('keeps the original available when Office conversion fails and cancels on scope loss',async()=>{
  const {mount,fetch,fetchBlob,close,revoke}=setup();
  fetch.mockResolvedValue({...receipt,attachment:{id:'original',filename:'a.docx',byte_size:5}});
  mount();
  await screen.findByRole('alert');
  expect(fetchBlob.mock.calls[0][0]).toBe('/attachments/original?session_id=s&preview=pdf');
  expect(screen.getByText('Download original')).toBeTruthy();
  revoke();
  expect(close).toHaveBeenCalled();
  expect(fetch.mock.calls[0][1].signal.aborted).toBe(true);
});

it('does not read an attachment from another session or show its notes',async()=>{
  const {fetch,fetchBlob,mount}=setup();
  fetch.mockResolvedValue({...receipt,session_id:'other',attachment:{id:'x',filename:'a.pdf'}});
  mount();
  await screen.findByRole('alert');
  expect(screen.queryByText('Saved text')).toBeNull();
  expect(fetchBlob).not.toHaveBeenCalled();
});

it('can undo a denial for one domain without retrying a request or granting access',()=>{
  const {container}=render(<WebPage html="" zh={false}/>);
  const source=container.querySelector('iframe')!.contentWindow;
  const request=vi.fn();
  vi.stubGlobal('fetch',request);
  const send=()=>{
    const port={postMessage:vi.fn(),close:vi.fn()};
    const event=new MessageEvent('message',{source,origin:'null',data:{url:'https://data.example/items'}});
    Object.defineProperty(event,'ports',{value:[port]});
    fireEvent(window,event);
    return port;
  };
  const port=send();
  fireEvent.click(screen.getByText('Deny'));
  expect(port.postMessage).toHaveBeenCalledWith({error:true});
  expect(send().close).toHaveBeenCalledOnce();
  fireEvent.click(screen.getByText('Ask again next time'));
  expect(screen.queryByText('Allow for this page')).toBeNull();
  send();
  expect(screen.getByText('Allow for this page')).toBeTruthy();
  expect(request).not.toHaveBeenCalled();
});

it('uses a credentialless, redirect-free CORS request and stops oversized responses',async()=>{
  const cancel=vi.fn();
  const request=vi.fn().mockResolvedValue({body:{getReader:()=>({cancel,read:async()=>({value:new Uint8Array(2097153)})})}});
  vi.stubGlobal('fetch',request);
  await expect(readPublic(new URL('https://api.example.org'),new AbortController().signal)).rejects.toThrow();
  await waitFor(()=>expect(cancel).toHaveBeenCalledOnce());
  expect(request.mock.calls[0][1]).toMatchObject({credentials:'omit',redirect:'error',mode:'cors',referrerPolicy:'no-referrer'});
});
