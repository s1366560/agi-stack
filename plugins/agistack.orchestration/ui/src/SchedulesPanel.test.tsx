import '@testing-library/jest-dom/vitest';
import { afterEach, expect, it, vi } from 'vitest';
import type { DraftEdit, LocalRecovery } from '@agistack/plugin-ui-sdk';
import { scheduleTestSdk } from './scheduleTestSdk';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { SchedulesPanel } from './SchedulesPanel';

afterEach(cleanup);

it('updates the editor, validation and occurrence review together on a locale change', async () => {
  const fetch = vi.fn(async () => []);
  const scope = scheduleTestSdk({ fetch, scope: { locale: 'en' } });
  render(<SchedulesPanel sdk={scope.sdk} />);
  fireEvent.change(screen.getByLabelText('kind'),{target:{value:'every'}});
  fireEvent.change(screen.getByLabelText('Schedule time or interval'), { target: { value: '30' } });
  expect(await screen.findByText('Enter a whole number of seconds from 60 to 4294967295.')).toBeVisible();
  const requests = fetch.mock.calls.length;

  await act(async () => scope.setScope({ locale: 'zh-CN' }));
  expect(screen.getByLabelText('调度时间或间隔')).toHaveValue('30');
  expect(screen.getByText('请输入 60 至 4294967295 之间的整数秒。')).toBeVisible();
  expect(screen.getByRole('button', { name: '核对待处理的定时运行' })).toBeVisible();
  expect(fetch).toHaveBeenCalledTimes(requests);
});

const preview = (body?: BodyInit | null) => {
  const request = JSON.parse(String(body));
  return {
    time_zone:request.time_zone,scope_id:request.target.session_id ?? 'tenant:default',
    anchor_ms: Date.now(), next_fire_at_ms:Date.now()+300000,
    session_created_at_ms: request.target.session_id ? 1 : null,
  };
};

it('creates an interval without a workflow provider or a cross-plugin request', async () => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) =>
    path === '/schedules?action=preview' ? preview(init?.body) :
      path === '/schedules?action=create' ? {id:'new'} : []);
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk} />);
  fireEvent.change(screen.getByLabelText('kind'),{target:{value:'every'}});
  expect(screen.getByRole('option', { name: 'Weekly' })).toBeInTheDocument();
  fireEvent.change(screen.getByPlaceholderText(/Schedule title/), { target: { value: 'Nightly' } });
  const submit = screen.getByRole('button', { name: 'Create' });
  expect(submit).toBeDisabled();
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'Summarize work'}});
  await waitFor(()=>expect(submit).toBeEnabled());
  fireEvent.click(submit);
  await waitFor(() => expect(fetch).toHaveBeenCalledTimes(5));
  const list = '/schedules?scope=default';
  expect(
    fetch.mock.calls.map(([path]) => path).filter((path) => path !== '/schedules?review=1'),
  ).toEqual([list, '/schedules?action=preview','/schedules?action=create', list]);
  expect(
    JSON.parse(String(fetch.mock.calls.find(([path]) => path==='/schedules?action=create')?.[1]?.body)),
  ).toMatchObject({ title:'Nightly', prompt:'Summarize work', timing:{kind:'every',seconds:300}, target:{kind:'isolated'}, preview:{scope_id:'tenant:default'} });
  expect(screen.queryByText('Register Workflow')).toBeNull();
});

it('exposes all 7 civil-time schedule kinds and loads /jobs and /goals tabs on demand', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path.startsWith('/jobs')) return [{
      job_id: 'j-1', session_id: 'sess-goal', label: 'Index workspace', status: 'running',
      output_preview: 'private', created_at_ms: 10, updated_at_ms: 13,
    }];
    if (path.startsWith('/goals/')) return {
      title: 'Ship Phase 5', acceptance_criteria: ['Test changes', 'Verify deployment'], updated_at_ms: 13,
    };
    return [];
  });
  const { sdk } = scheduleTestSdk({
    fetch,
    scope: { sessionId: 'sess-goal' },
  });
  render(<SchedulesPanel sdk={sdk} />);

  const options = Array.from(screen.getByLabelText('kind').querySelectorAll('option')).map((el) => (el as HTMLOptionElement).value);
  expect(options).toEqual(['after', 'at', 'every', 'daily', 'weekly', 'cron', 'rrule']);

  fireEvent.click(screen.getByRole('tab', { name: 'Background Jobs' }));
  expect(await screen.findByText('Index workspace')).toBeInTheDocument();
  expect(screen.queryByText('private')).toBeNull();

  fireEvent.click(screen.getByRole('tab', { name: 'Session Goal' }));
  expect(await screen.findByText('Ship Phase 5')).toBeInTheDocument();
  expect(screen.getAllByRole('listitem').map(el => el.textContent)).toEqual(['Test changes', 'Verify deployment']);
});

it('binds the supervision decision to one occurrence without cancelling its schedule', async () => {
  const row = {
    schedule_id: 'sched-1',
    session_id: 's',
    due_ms: 1234,
    operation_id: 'sched-2',
    status: 'awaiting_user',
    code: 'SUPERVISOR_UNAVAILABLE',
    revision: 11,
    actions: ['reassess', 'end_task'],
  };
  let done = false;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/schedules?review=1') return done ? [] : [row];
    if (path === '/schedules?action=supervision' && init?.method === 'POST') {
      done = true;
      return { ...row, status: 'cancelled' };
    }
    return [];
  });
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk} />);
  expect(await screen.findByText(/SUPERVISOR_UNAVAILABLE/)).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /skip/i })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'End this occurrence' }));
  await waitFor(() => expect(screen.queryByText(/SUPERVISOR_UNAVAILABLE/)).toBeNull());
  const writes = fetch.mock.calls.filter(([, r]) => r?.method === 'POST');
  expect(writes).toHaveLength(1);
  expect(JSON.parse(String(writes[0][1]?.body))).toMatchObject({
    schedule_id: 'sched-1',
    due_ms: 1234,
    operation_id: 'sched-2',
    supervision: { session_id: 's', expected_revision: 11, action: 'end_task' },
  });
  expect(fetch.mock.calls.some(([, r]) => r?.method === 'DELETE')).toBe(false);
});

it('resumes only the reserved decision against its exact parent without new guidance', async () => {
  const row = {
    schedule_id: 's1',
    session_id: 's',
    due_ms: 512,
    operation_id: 'sched-root',
    current_operation_id: 'step-2',
    status: 'awaiting_user',
    revision: 4,
    actions: ['guide', 'end_task'],
    reserved_supervision_action: 'guide',
  };
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/schedules?review=1') return [row];
    if (init?.method === 'POST') return row;
    return [];
  });
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk} />);
  const retry = await screen.findByRole('button', { name: 'Resume saved decision' });
  expect(screen.queryByLabelText('Occurrence guidance')).toBeNull();
  expect(screen.queryByRole('button', { name: 'End this occurrence' })).toBeNull();
  fireEvent.click(retry);
  const send = fetch.mock.calls.find(([, r]) => r?.method === 'POST');
  expect(JSON.parse(String(send?.[1]?.body))).toEqual({
    schedule_id: 's1',
    due_ms: 512,
    operation_id: 'sched-root',
    current_operation_id: 'step-2',
    supervision: {
      action: 'guide',
      request_id: expect.any(String),
      session_id: 's',
      expected_revision: 4,
    },
  });
  await waitFor(() => expect(retry).toBeEnabled());
});

it('requires a fresh review and an explicit choice after a 409, never replays the old decision', async () => {
  const row = {
    schedule_id: 's1',
    session_id: 's',
    due_ms: 512,
    operation_id: 'sched-root',
    current_operation_id: 'sched-root',
    status: 'awaiting_user',
    actions: ['end_task'],
  };
  const revisions: number[] = [];
  let reads = 0;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/schedules?review=1') {
      reads++;
      return revisions.length === 2 ? [] : [{ ...row, revision: revisions.length + 1 }];
    }
    if (init?.method === 'POST') {
      revisions.push(JSON.parse(String(init.body)).supervision.expected_revision);
      if (revisions.length === 1) throw Object.assign(new Error('stale'), { status: 409 });
      return { ...row, status: 'cancelled' };
    }
    return [];
  });
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk} />);
  const end = { name: 'End this occurrence' };
  fireEvent.click(await screen.findByRole('button', end));
  expect(await screen.findByRole('alert')).toHaveTextContent(/Check the original occurrence/);
  expect(screen.queryByRole('button', end)).toBeNull();
  expect(reads).toBe(1);
  fireEvent.click(screen.getByRole('button', { name: 'Check pending occurrences' }));
  const next = await screen.findByRole('button', end);
  expect(revisions).toEqual([1]);
  fireEvent.click(next);
  await waitFor(() => expect(screen.queryByRole('button', end)).toBeNull());
  expect(revisions).toEqual([1, 2]);
});

it('restores an unsubmitted weekly schedule, never resubmits it and keeps edits made during creation',async()=>{
  let saved: LocalRecovery = {draft:'',operations:[]};
  const port = {
    load: async()=>saved,
    saveDraft: vi.fn(async(draft:string,edit?:DraftEdit)=>{saved={draft,edit,operations:[]};}),
    clearDraft: vi.fn(async(revision:string)=>{
      if (saved.edit?.revision===revision) saved={draft:'',operations:[]};
    }),
  };
  let finish!: (data: unknown) => void;
  const post = vi.fn(()=>new Promise(resolve=>{finish=resolve;}));
  const host = scheduleTestSdk({fetch:async (path,init) =>
    path==='/schedules?action=preview' ? preview(init?.body) : init?.method==='POST' ? post() : []});
  const sdk = {...host.sdk,drafts:{open:()=>port}};
  const first = render(<SchedulesPanel sdk={sdk}/>);
  const title = () => screen.getByLabelText('Schedule title');
  const kind = () => screen.getByLabelText('kind');
  const time = () => screen.getByLabelText('Schedule time or interval');
  const zone = () => screen.getByPlaceholderText(/Time zone/);
  const create = () => screen.getByRole('button',{name:'Create'});
  await waitFor(()=>expect(title()).toBeEnabled());
  fireEvent.change(title(),{target:{value:'每周回顾'}});
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'汇总本周提交'}});
  fireEvent.change(kind(),{target:{value:'weekly'}});
  fireEvent.change(time(),{target:{value:'08:45'}});
  fireEvent.click(screen.getByRole('checkbox',{name:'Wednesday'}));
  fireEvent.change(zone(),{target:{value:'Asia/Shanghai'}});
  await waitFor(()=>expect(saved.draft).toContain('Asia/Shanghai'));
  first.unmount();
  render(<SchedulesPanel sdk={sdk}/>);
  await waitFor(()=>expect(title()).toHaveValue('每周回顾'));
  expect(kind()).toHaveValue('weekly');
  expect(time()).toHaveValue('08:45');
  expect(screen.getByRole('checkbox',{name:'Wednesday'})).not.toBeChecked();
  expect(zone()).toHaveValue('Asia/Shanghai');
  expect(post).not.toHaveBeenCalled();
  expect(screen.getByLabelText('Task instructions')).toHaveValue('汇总本周提交');
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'Review the week'}});
  await waitFor(()=>expect(create()).toBeEnabled());
  fireEvent.click(create());
  expect(create()).toBeDisabled();
  expect(title()).toBeEnabled();
  fireEvent.change(title(),{target:{value:'另一个计划'}});
  await act(async()=>finish({id:'first'}));
  expect(title()).toHaveValue('另一个计划');
  expect(saved.draft).toContain('另一个计划');
  await waitFor(()=>expect(create()).toBeEnabled());
  fireEvent.click(create());
  await act(async()=>finish({id:'second'}));
  expect(saved.draft).toBe('');
  expect(title()).toHaveValue('');
  expect(kind()).toHaveValue('at');
  expect(time()).toHaveValue('');
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'--key=test-only'}});
  fireEvent.change(title(),{target:{value:'https://private.invalid/?key=test-only'}});
  await act(async()=>{});
  expect(JSON.stringify(port.saveDraft.mock.calls)).not.toMatch(/private|test-only/);
});

it('preserves invalid intervals and never submits a replacement time or target',async()=>{
  let resolve!:(v:unknown)=>void;
  const fetch=vi.fn(async(path:string,_init?:RequestInit)=>{
    if(path==='/schedules?action=preview')return new Promise(r=>{resolve=r;});
    return [];
  });
  const host=scheduleTestSdk({scope:{sessionId:'s1'},fetch});
  render(<SchedulesPanel sdk={host.sdk}/>);
  const field=(name:string,value:string)=>fireEvent.change(screen.getByLabelText(name),{target:{value}});
  const submit=screen.getByRole('button',{name:'Create'});
  fireEvent.change(screen.getByLabelText('kind'),{target:{value:'every'}});
  field('Schedule title','周报');
  field('Task instructions','汇总本周提交');
  field('Run in','s1');
  field('Time zone','UTC');
  for(const invalid of ['abc','0','5','9@09:00','1.5','999999999999']) {
    field('Schedule time or interval',invalid);
    expect(screen.getByLabelText('Schedule time or interval')).toHaveValue(invalid);
    expect(submit).toBeDisabled();
    expect(screen.getByRole('alert')).toHaveTextContent('60');
  }
  expect(fetch.mock.calls.some(([,init])=>init?.method==='POST')).toBe(false);
  field('Schedule time or interval','60');
  const probes=()=>fetch.mock.calls.filter(([path])=>path==='/schedules?action=preview');
  await waitFor(()=>expect(probes()).toHaveLength(1));
  const old=resolve;
  const first=probes()[0][1]?.body;
  expect(JSON.parse(String(first))).toMatchObject({title:'',prompt:'',
    target:{kind:'session',session_id:'s1'},timing:{kind:'every',seconds:60}});
  field('Time zone','Asia/Shanghai');
  await act(async()=>old(preview(first)));
  expect(submit).toBeDisabled();
  await waitFor(()=>expect(probes()).toHaveLength(2));
  await act(async()=>resolve(preview(probes()[1][1]?.body)));
  expect(screen.getByText(/Next run.*Asia\/Shanghai/)).toBeVisible();
  expect(screen.getByText(/on this host/i)).toBeVisible();
  expect(submit).toBeEnabled();
  await act(async()=>host.setScope({sessionId:'s2'}));
  expect(submit).toBeDisabled();
  expect(screen.getByRole('alert')).toHaveTextContent(/session .*unavailable/i);
  expect(JSON.parse(String(probes()[1][1]?.body)).target.session_id).toBe('s1');
});

it('unifies the tenant and current session lists without duplicates and removes unavailable targets', async () => {
  const tenant = { id:'t1', title:'Tenant task', next_fire_at_ms:null, active:true };
  const session = { ...tenant, id:'s1', title:'Session task' };
  const fetch = vi.fn(async (path:string) => {
    if(path === '/schedules?scope=default') return [tenant];
    if(path === '/schedules?scope=current') return [tenant,session];
    if(path === '/schedules?scope=revoked') throw Object.assign(Error(),{status:403});
    return [];
  });
  const host = scheduleTestSdk({ fetch, scope:{sessionId:'current'} });
  render(<SchedulesPanel sdk={host.sdk}/>);
  await screen.findByText('Session task');
  expect(screen.getAllByText('Tenant task')).toHaveLength(1);
  await act(async()=>host.setScope({sessionId:'revoked'}));
  await screen.findByText('Tenant task');
  expect(screen.queryByText('Session task')).toBeNull();
});

it('asks for a title only on a deliberate click and protects changes from late or failed replies',async()=>{
  let reply!:(v:unknown)=>void;
  const sent:unknown[]=[];
  const fetch=vi.fn(async(path:string,init?:RequestInit)=>{
    if(path==='/schedules?action=preview')return preview(init?.body);
    if(path!=='/schedules?action=suggest_title')return [];
    const data=JSON.parse(String(init?.body));
    sent.push(data);
    if(data.probe)return {available:true};
    return new Promise(resolve=>{reply=resolve;});
  });
  const {sdk}=scheduleTestSdk({fetch});
  render(<SchedulesPanel sdk={sdk}/>);
  const title=screen.getByLabelText('Schedule title');
  const field=screen.getByLabelText('Task instructions');
  const offer=()=>screen.findByRole('button',{name:'Suggest a title'});
  expect(screen.queryByText('Suggest a title')).toBeNull();
  fireEvent.change(field,{target:{value:'Summarize work'}});
  const button=await offer();
  expect(sent).toEqual([{probe:true}]);
  expect(screen.getByText(/may incur charges/)).toBeVisible();
  fireEvent.click(button);
  expect(sent[1]).toEqual({prompt:'Summarize work',locale:'en'});
  expect(button).toBeDisabled();
  fireEvent.change(title,{target:{value:'Mine'}});
  await act(async()=>reply({title:'Stale'}));
  expect(title).toHaveValue('Mine');
  fireEvent.change(title,{target:{value:''}});
  fireEvent.click(await offer());
  await act(async()=>reply({title:'x'.repeat(81)}));
  expect(await screen.findByText(/enter a title manually/)).toBeVisible();
  expect(field).toHaveValue('Summarize work');
  expect(title).toHaveValue('');
  fireEvent.click(await offer());
  await act(async()=>reply({title:'Weekly summary'}));
  expect(title).toHaveValue('Weekly summary');
  fireEvent.change(title,{target:{value:'Custom'}});
  expect(field).toHaveValue('Summarize work');
  expect(fetch.mock.calls.some(([path])=>path==='/schedules?action=create')).toBe(false);
});

it.each(['Background Jobs', 'Session Goal'])('ignores delayed %s from the previous session', async tab => {
  let finish!: (value: unknown) => void;
  const data = (label: string, session: string) => tab === 'Background Jobs'
    ? [{job_id:'job',session_id:session,label,status:'running',output_preview:'',created_at_ms:0,updated_at_ms:1}]
    : {title:label, acceptance_criteria:[],updated_at_ms:1};
  const host = scheduleTestSdk({scope:{sessionId:'first'},fetch:async path=>{
    if(!path.startsWith('/jobs') && !path.startsWith('/goals/'))return [];
    if(path.includes('first'))return new Promise(r=>{finish=r;});
    return data('Second result','second');
  }});
  render(<SchedulesPanel sdk={host.sdk}/>);
  fireEvent.click(screen.getByRole('tab',{name:tab}));
  await act(async()=>host.setScope({sessionId:'second'}));
  await act(async()=>finish(data('Stale result','first')));
  expect(screen.queryByText('Stale result')).toBeNull();
  expect(screen.getByText('Second result')).toBeVisible();
});

it('invalidates a confirmed preview as soon as capabilities change', async () => {
  let denied = false;
  const fetch = vi.fn(async (path:string, init?:RequestInit)=>{
    if(path !== '/schedules?action=preview') return [];
    if(denied)throw Object.assign(Error(),{status:403});
    return preview(init?.body);
  });
  const host = scheduleTestSdk({fetch});
  render(<SchedulesPanel sdk={host.sdk}/>);
  fireEvent.change(screen.getByLabelText('kind'),{target:{value:'every'}});
  fireEvent.change(screen.getByPlaceholderText(/Schedule title/),{target:{value:'Weekly'}});
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'List changes'}});
  const submit = screen.getByRole('button',{name:'Create'});
  await waitFor(()=>expect(submit).toBeEnabled());
  denied=true;
  await act(async()=>host.setScope({capabilityGeneration:12}));
  expect(submit).toBeDisabled();
  expect(screen.getByLabelText('Task instructions')).toHaveValue('List changes');
  await waitFor(()=>expect(fetch.mock.calls.filter(([p])=>p.endsWith('action=preview'))).toHaveLength(2));
  expect(submit).toBeDisabled();
  expect(fetch.mock.calls.some(([p])=>p.endsWith('action=create'))).toBe(false);
});

it('hides title generation on revocation and ignores the answer already in flight', async () => {
  let grant=true;
  let reply!:(value:unknown)=>void;
  let calls=0;
  const host=scheduleTestSdk({fetch:async (path,init)=>{
    if(path!=='/schedules?action=suggest_title')return [];
    if(JSON.parse(String(init?.body)).probe)return {available:grant};
    calls++;
    return new Promise(resolve=>{reply=resolve;});
  }});
  render(<SchedulesPanel sdk={host.sdk}/>);
  fireEvent.change(screen.getByLabelText('Task instructions'),{target:{value:'Keep this'}});
  fireEvent.click(await screen.findByRole('button',{name:'Suggest a title'}));
  grant=false;
  await act(async()=>host.setScope({capabilityGeneration:2}));
  await act(async()=>reply({title:'Before revocation'}));
  expect(screen.getByLabelText('Schedule title')).toHaveValue('');
  expect(screen.getByLabelText('Task instructions')).toHaveValue('Keep this');
  expect(screen.queryByRole('button',{name:'Suggest a title'})).toBeNull();
  expect(calls).toBe(1);
});
