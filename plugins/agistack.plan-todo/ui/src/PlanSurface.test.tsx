import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { PlanSurface, type PlanSnapshot } from './PlanSurface';
import { en, zhCN } from './locale';

afterEach(cleanup);

it.each([en,zhCN])('supplies its own localized review title and forwards one decision without running a second provider', async dictionary=>{
  const fetch = vi.fn();
  const {sdk} = createTestUiSdk('agistack.plan-todo',{scope:{sessionId:'one'},fetch});
  const snapshot:PlanSnapshot = {sessionId:'one',mode:'plan',todos:[],plan:{
    session_id:'one',version:7,title:'Workspace cleanup',content_markdown:'Confirm the files',
    status:'pending_approval',updated_at_ms:1000,
  }};
  const port = {bind:vi.fn(),publish:vi.fn(),invoke:vi.fn().mockResolvedValue(undefined)};
  const ui = {...sdk.ui,translate:(key:string,values?:Record<string,string|number>)=>{
    const template = dictionary[key as keyof typeof dictionary];
    return template?.replace(/\{(\w+)\}/g,(_,name)=>String(values?.[name])) ?? key;
  }};
  const tree = (sessionId:string)=><PlanSurface sdk={{...sdk,ui}} planRole="review" planPort={port}
    planSnapshot={{...snapshot,sessionId}}/>;
  const shown = render(tree('one'));
  expect(screen.getByTestId('plan-review-card').textContent).toContain('Workspace cleanup');
  const input = screen.getByRole('textbox');
  for (const event of [{key:'Enter'}, {key:'Enter', shiftKey:true}, {key:'Enter',isComposing:true}, {key:'Escape'}]) {
    fireEvent.keyDown(input, event);
  }
  expect(port.invoke).not.toHaveBeenCalled();
  expect(input.tagName).toBe('TEXTAREA');
  fireEvent.click(screen.getByTestId('plan-approve'));
  await screen.findByRole('button',{name:dictionary['hitl.planApprove']});
  expect(port.invoke).toHaveBeenCalledExactlyOnceWith('approve',true,7,undefined,1000);
  expect(fetch).not.toHaveBeenCalled();
  expect(port.bind).not.toHaveBeenCalled();
  shown.rerender(tree('two'));
  expect(screen.queryByTestId('plan-review-card')).toBeNull();
});

it('drops unacknowledged feedback when a replacement plan reuses the same version', () => {
  const {sdk} = createTestUiSdk('agistack.plan-todo',{scope:{sessionId:'one'}});
  const port = {bind:vi.fn(),publish:vi.fn(),invoke:vi.fn().mockResolvedValue(undefined)};
  const tree = (updated_at_ms:number) => <PlanSurface sdk={sdk} planRole="review" planPort={port}
    planSnapshot={{sessionId:'one',mode:'plan',todos:[],plan:{
      session_id:'one',version:7,title:'Plan',content_markdown:'Confirm',status:'pending_approval',updated_at_ms,
    }}}/>;
  const view = render(tree(1000));
  const text = () => screen.getByRole<HTMLTextAreaElement>('textbox');
  fireEvent.change(text(), {target:{value:'old draft'}});
  expect(text().value).toBe('old draft');
  expect(port.invoke).toHaveBeenCalledWith('editFeedback',7,'old draft',1000);
  view.rerender(tree(2000));
  expect(text().value).toBe('');
});

it('strips feedback from the shared snapshot when access expires and isolates another principal at the same session id', async()=>{
  let denied = false;
  const host = createTestUiSdk('agistack.plan-todo',{scope:{sessionId:'one'},fetch:async path=>{
    if (path.endsWith('/mode')) return {mode:'plan'};
    if (denied) throw Object.assign(Error('access expired'),{status:401});
    return {session_id:'one',version:2,title:'Plan',content_markdown:'Steps',status:'pending_approval',updated_at_ms:20};
  }});
  const port = {bind:vi.fn(),publish:vi.fn(),invoke:vi.fn()};
  const snapshot = () => port.publish.mock.calls.at(-1)?.[1] as PlanSnapshot;
  const drafts = new Map([
    [JSON.stringify(['plan-index','one']),'[[2,20],[1,10]]'],
    [JSON.stringify(['plan','one',1,10]),'previous notes'],
    [JSON.stringify(['plan','one',2,20]),'current notes'],
  ]);
  const clearDraft = vi.fn();
  const tree = (tenant:string) => {
    const sdk = {...host.sdk, auth:{getPrincipal:()=>({tenant_id:tenant,user_id:'u',project_id:'p',
      email:'',role:'user',permissions:[],auth_method:'test'})},
      drafts:{open:(key:string)=>({
        load:async()=>({draft:tenant==='a'?drafts.get(key)??'':'',operations:[]}),
        saveDraft:vi.fn(),clearDraft,
      })}};
    return <PlanSurface sdk={sdk} planRole="controller" planPort={port}/>;
  };
  const refresh = () => act(async()=>host.emit('plan.updated',{session_id:'one'}));
  const view = render(tree('a'));
  await refresh();
  expect(snapshot().previousFeedback?.text).toBe('previous notes');
  expect(snapshot().feedback).toBe('current notes');
  denied = true;
  await refresh();
  expect(snapshot().plan).toBeNull();
  expect(snapshot().previousFeedback).toBeUndefined();
  expect(snapshot().feedback).toBe('');
  expect(clearDraft).not.toHaveBeenCalled();
  denied = false;
  view.rerender(tree('b'));
  await refresh();
  expect(snapshot().plan?.version).toBe(2);
  expect(snapshot().previousFeedback).toBeUndefined();
  expect(snapshot().feedback).toBe('');
  view.rerender(tree('a'));
  await refresh();
  expect(snapshot().previousFeedback?.text).toBe('previous notes');
  expect(snapshot().feedback).toBe('current notes');
});

it('uses only the current chat editor for a decision, falling back when chat is not mounted', async()=>{
  const {sdk}=createTestUiSdk('agistack.plan-todo',{scope:{sessionId:'s'}});
  const port={bind:vi.fn(),publish:vi.fn(),invoke:vi.fn().mockResolvedValue(undefined)};
  const snapshot:PlanSnapshot={sessionId:'s',mode:'plan',todos:[],plan:{
    session_id:'s',version:7,title:'Current',content_markdown:'Review',updated_at_ms:12,status:'pending_approval',
  }};
  const tab=(inChat?:boolean)=><PlanSurface sdk={sdk} planRole="tab" planPort={port} planSnapshot={{...snapshot,inChat}}/>;
  const view=render(tab(true));
  expect(screen.queryByRole('textbox')).toBeNull();
  expect(screen.queryByText('hitl.planApprove')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Review in chat'}));
  expect(port.invoke).toHaveBeenCalledExactlyOnceWith('locate','s',7,12);
  view.rerender(tab());
  expect(screen.getByRole('textbox')).toBeTruthy();
  expect(screen.getByText('hitl.planApprove')).toBeTruthy();
});
