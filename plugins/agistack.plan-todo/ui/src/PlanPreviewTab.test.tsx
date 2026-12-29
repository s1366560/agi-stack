import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { PlanPreviewTab, PlanTabSlot } from './PlanPreviewTab';
import { PlanProvider } from './provider';
import { PlanReviewCard } from './composer';

afterEach(cleanup);

it('shows planning mode after selection instead of offering the same action again', async () => {
  const fetch = vi.fn(async () => ({ mode: 'plan' }));
  const { sdk } = createTestUiSdk('agistack.plan-todo', { scope: { sessionId: 's1' }, fetch });
  render(<PlanProvider sdk={sdk}><PlanPreviewTab sdk={sdk} host={{ onOpenFile: vi.fn() }}/></PlanProvider>);
  fireEvent.click(screen.getByRole('button', { name: 'composer.cmd.plan' }));
  expect(await screen.findByText('rightbar.plan.waiting')).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'composer.cmd.plan' })).toBeNull();
  expect(fetch).toHaveBeenCalledWith('/sessions/s1/mode', expect.objectContaining({ method: 'PUT' }));
});

it('localizes the status and prevents conflicting decisions during submission', async () => {
  const plan = { status: 'pending_approval', version: 2, title: 'Plan', content_markdown: 'Steps' };
  let complete!: (result: unknown) => void;
  const fetch = vi.fn(async (path: string) => {
    if (path.endsWith('/mode')) return { mode: 'plan' };
    if (path.endsWith('/approve')) return new Promise(resolve => { complete = resolve; });
    return plan;
  });
  const { sdk, emit } = createTestUiSdk('agistack.plan-todo', { scope: { sessionId: 's1' }, fetch });
  render(<PlanProvider sdk={sdk}><PlanPreviewTab sdk={sdk} host={{ onOpenFile: vi.fn() }}/></PlanProvider>);
  await act(async () => emit('plan.updated', { session_id: 's1' }));
  expect(screen.getByText('hitl.planPending')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'hitl.planApprove' }));
  const revise = screen.getByRole('button', { name: 'hitl.planRevise' });
  expect(revise).toBeDisabled();
  fireEvent.click(revise);
  expect(fetch.mock.calls.filter(([path]) => path.endsWith('/approve'))).toHaveLength(1);
  await act(async () => complete({ plan: { ...plan, status: 'approved' } }));
  expect(screen.getByText('rightbar.plan.approved')).toBeInTheDocument();
});

it('shows a session hint instead of an inert plan mode action before a session exists', () => {
  const { sdk } = createTestUiSdk('agistack.plan-todo');
  render(<PlanProvider sdk={sdk}><PlanPreviewTab sdk={sdk} host={{ onOpenFile: vi.fn() }}/></PlanProvider>);
  expect(screen.getByText('rightbar.plan.sessionRequired')).toBeInTheDocument();
  expect(screen.queryByRole('button')).toBeNull();
});

it('blocks repeated changes after a lost mode response and rechecks with a GET only', async () => {
  const fetch = vi.fn().mockRejectedValueOnce(Error('/private/diagnostic')).mockRejectedValueOnce(Error('retry'))
    .mockResolvedValue({mode:'plan'});
  const ui = {publishNotice:vi.fn(),withdrawNotice:vi.fn(),notify:vi.fn()};
  const {sdk,setScope} = createTestUiSdk('agistack.plan-todo',{fetch,ui,scope:{sessionId:'A'}});
  render(<PlanProvider sdk={sdk}><PlanPreviewTab sdk={sdk} host={{onOpenFile:vi.fn()}}/></PlanProvider>);
  fireEvent.click(screen.getByRole('button',{name:'composer.cmd.plan'}));
  expect(await screen.findByRole('alert')).not.toHaveTextContent('private');
  expect(screen.queryByRole('button',{name:'composer.cmd.plan'})).toBeNull();
  const notice = await waitFor(() => {
    const published = ui.publishNotice.mock.calls.at(-1)?.[0];
    expect(published?.sessionId).toBe('A');
    return published;
  });
  await act(async()=>{ fireEvent.click(screen.getByRole('button',{name:'Check mode'})); });
  expect(screen.getByRole('alert')).toHaveTextContent('unconfirmed');
  await act(async()=>{ await notice.action.run(); });
  expect(screen.getByText('rightbar.plan.waiting')).toBeVisible();
  await waitFor(() => expect(ui.withdrawNotice).toHaveBeenCalledWith(notice.id, 'resolved'));
  expect(ui.notify).not.toHaveBeenCalled();
  act(()=>setScope({sessionId:'B'}));
  await notice.action.run();
  expect(fetch.mock.calls.map(([url,init])=>[url,init?.method])).toEqual([
    ['/sessions/A/mode','PUT'],['/sessions/A/mode',undefined],['/sessions/A/mode',undefined],
  ]);
});

it('keeps a failed file command local and clears the error on session change', async () => {
  const ui = {notify:vi.fn(),Markdown:({onOpenFile}:{onOpenFile?:(path:string)=>void}) =>
    <button onClick={()=>onOpenFile?.('private-file')}>Open file</button>};
  const commands = {available:()=>true,execute:vi.fn().mockRejectedValue(Error('private diagnostic'))};
  const fetch = vi.fn(async (url:string)=>url.endsWith('/mode')?{mode:'plan'}:
    {session_id:'A',status:'draft',version:1,content_markdown:'content'});
  const {sdk,emit,setScope} = createTestUiSdk('agistack.plan-todo',{fetch,ui,commands,scope:{sessionId:'A',locale:'zh-CN'}});
  render(<PlanProvider sdk={sdk}><PlanTabSlot sdk={sdk} scope="session" sessionId="A"
    config={{}} props={{id:'tab',revision:1,update:vi.fn(),visible:true}} outlet={()=>null} inject={()=>()=>{}}/></PlanProvider>);
  await act(async()=>emit('plan.updated',{session_id:'A'}));
  fireEvent.click(screen.getByText('Open file'));
  expect(await screen.findByRole('alert')).toHaveTextContent('无法打开文件');
  expect(ui.notify).not.toHaveBeenCalled();
  act(()=>setScope({sessionId:'B'}));
  expect(screen.queryByRole('alert')).toBeNull();
});

it('shares the actual multiline revision across the chat and sidebar for the same version', async () => {
  const plan = {session_id:'s', version:7, title:'Scope', content_markdown:'Steps', status:'pending_approval', updated_at_ms:1};
  const decisions:unknown[] = [];
  const {sdk,emit} = createTestUiSdk('agistack.plan-todo', {scope:{sessionId:'s'},fetch:async (path,init)=>{
    if (path.endsWith('/mode')) return {mode:'plan'};
    if (path.endsWith('/approve')) {
      decisions.push(JSON.parse(String(init?.body)));
      return {plan:{...plan,status:'rejected'}};
    }
    return plan;
  }});
  render(<PlanProvider sdk={sdk}><PlanReviewCard/><PlanPreviewTab sdk={sdk}/></PlanProvider>);
  await act(async()=>emit('plan.updated',{session_id:'s'}));
  const chat = screen.getByLabelText('Plan feedback');
  const feedback = '保留原文\n补充验收步骤';
  fireEvent.change(chat,{target:{value:feedback}});
  fireEvent.click(screen.getByRole('button',{name:'Review in chat'}));
  expect(chat).toHaveFocus();
  expect(chat).toHaveValue(feedback);
  const revise=screen.getByRole('button',{name:'hitl.planRevise'});
  await act(async()=>{fireEvent.click(revise);fireEvent.click(revise);});
  expect(decisions).toEqual([{version:7,approve:false,feedback}]);
});

it.each([401,403])('hides previous feedback after HTTP %i until access is reverified', async status => {
  const decisions:unknown[] = [];
  let version = 7;
  let denied = false;
  const host = createTestUiSdk('agistack.plan-todo', {scope:{sessionId:'s',locale:'zh-CN'},fetch:async (path,init)=>{
    if (path.endsWith('/mode')) return {mode:'plan'};
    if (denied) throw Object.assign(Error('access revoked'),{status});
    const plan = {session_id:path.split('/')[2],version,updated_at_ms:version,title:'Scope',
      content_markdown:'Steps',status:'pending_approval'};
    if (path.endsWith('/approve')) {
      decisions.push(JSON.parse(String(init?.body)));
      return {plan:{...plan,status:'approved'}};
    }
    return plan;
  }});
  const saved = new Map<string,{draft:string;edit?:{revision:string}}>();
  const sdk:typeof host.sdk = {...host.sdk,drafts:{open:scope=>({
    load:async()=>({draft:'',operations:[],...saved.get(scope)}),
    saveDraft:async(draft,edit,expected)=>{
      if ((saved.get(scope)?.edit?.revision ?? '')!==expected) throw Error('conflict');
      saved.set(scope,{draft,edit});
    },
    clearDraft:async rev=>{if(saved.get(scope)?.edit?.revision===rev) saved.delete(scope);},
  })}};
  const open = () => render(<PlanProvider sdk={sdk}><PlanReviewCard/><PlanPreviewTab sdk={sdk}/></PlanProvider>);
  const refresh = (id='s') => act(async()=>host.emit('plan.updated',{session_id:id}));
  let view = open();
  await refresh();
  const original = '请保留第七版附件';
  fireEvent.change(screen.getAllByRole('textbox')[0],{target:{value:original}});
  view.unmount();
  version++;
  view = open();
  await refresh();
  expect(screen.getAllByText(/第 7 版/)).toHaveLength(1);
  expect(screen.getAllByText(original)).toHaveLength(1);
  for (const field of screen.getAllByRole('textbox')) expect(field).toHaveValue('');
  fireEvent.change(screen.getByRole('textbox'),{target:{value:'仅第八版'}});
  view.unmount();
  open();
  await refresh();
  expect(screen.getAllByText(original)).toHaveLength(1);
  expect(screen.getAllByRole('textbox')[0]).toHaveValue('仅第八版');
  act(()=>host.setScope({sessionId:'other'}));
  await refresh('other');
  expect(screen.queryByText(original)).toBeNull();
  act(()=>host.setScope({sessionId:'s'}));
  await refresh();
  await act(async()=>fireEvent.click(screen.getByTestId('plan-approve')));
  expect(decisions).toEqual([{version:8,approve:true,feedback:'仅第八版'}]);
  version++;
  await refresh();
  expect(screen.getAllByText(original)).toHaveLength(1);
  denied = true;
  await refresh();
  expect(screen.queryByText(original)).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
  denied = false;
  await refresh();
  expect(screen.getAllByText(original)).toHaveLength(1);
  expect(screen.getAllByRole('textbox')[0]).toHaveValue('');
});
