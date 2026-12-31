import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import type { EvalTrialDto } from '@agistack/evals-contracts/generated/EvalTrialDto';
import { Evaluations } from './index';

afterEach(() => {cleanup(); vi.useRealTimers();});

const catalog: EvalCatalogDto = {
  agents: [
    {id:'agistack',name:'AGI Stack',version:'1',tools:['read','write']},
    {id:'pi',name:'Pi',version:'2',tools:['read']},
  ],
  providers:['deepseek'], models:[{id:'deepseek-flash',provider:'deepseek',configured:true}],
  suites:[
    {id:'local',name:'Workspace',version:'1',kind:'workspace',count:4,profiles:['curated'],
      agents:['agistack','pi'],status:'published',owned:false,reason:null},
    {id:'tau',name:'τ-bench',version:'2',kind:'tau',count:15,profiles:['adapted','official'],
      agents:['agistack'],status:'published',owned:false,reason:null},
  ],
  max_concurrency:2,max_calls:100,role:'member',can_publish:true,
};
const trial: EvalTrialDto = {
  id:'trial',agent_id:'agistack',case_id:'task1',status:'fail',reason:'failed_check',attempt:1,
  input_tokens:100,output_tokens:null,elapsed_s:1.1,cost_usd:null,calls:2,
};
const run: EvalRunDto = {
  id:'example',suite_id:'local',suite_name:'Workspace',profile:'curated',agent_ids:['agistack'],
  suite_version:'1',protocol_version:'files-v1',versions:{agistack:'1'},price_id:'test-price',
  model:'deepseek-flash',status:'completed',created_at:'2026-01-01T12:00:00Z',owned:true,shared:false,
  rounds:3,concurrency:1,timeout_s:300,max_calls:10,finished:1,total:1,passed:0,failed:1,infra:0,calls:2,
  input_tokens:100,output_tokens:null,cost_usd:null,pass_at_1:0,pass_at_k:null,pass_all:null,
  trials:[trial],by_agent:[],
};
type Reply = (path:string, body?: Record<string,unknown>) => unknown;
function mount(reply:Reply, access=catalog, runs:EvalRunDto[]=[], locale='en') {
  const request = vi.fn(reply);
  const host = createTestUiSdk('agistack.evals',{scope:{locale},fetch:async (path,init)=>{
    if (path === '/catalog') return access;
    if (path === '/runs' && !init?.body) return {runs};
    return request(path,init?.body ? JSON.parse(String(init.body)) : undefined);
  }});
  render(<Evaluations sdk={host.sdk}/>);
  return {...host,request};
}
const button = (name:string|RegExp) => screen.getByRole('button',{name});
const click = (name:string|RegExp) => fireEvent.click(button(name));
const tab = async (name:string) => fireEvent.click(await screen.findByRole('tab',{name}));
const change = (label:string,value:string) => fireEvent.change(screen.getByLabelText(label),{target:{value}});
const openRun = async () => fireEvent.click(await screen.findByRole('button',{name:/View Workspace/}));

it('estimates the selected agents, invalidates on edits and reuses the reviewed request for submission', async () => {
  const {request} = mount(path => path === '/runs/estimate' ?
    {trials:24,max_calls:240,cost_usd:0.019,warnings:[]} : run);
  await screen.findByText('No evaluations yet');
  click('New evaluation');
  fireEvent.click(screen.getByRole('checkbox',{name:/Pi/}));
  click('Review estimate');
  await screen.findByText('240');
  change('Attempts per task','2');
  expect(screen.queryByRole('button',{name:'Start evaluation'})).toBeNull();
  click('Review estimate');
  fireEvent.click(await screen.findByRole('button',{name:'Start evaluation'}));
  await screen.findByText('Trials');
  const payload = request.mock.calls[1][1];
  expect(payload).toMatchObject({agent_ids:['agistack','pi'],model:'deepseek-flash',suite_id:'local',
    profile:'curated',rounds:2,concurrency:1,timeout_s:300,max_calls:10,shared:false,request_id:expect.any(String)});
  expect(request.mock.calls[2]).toEqual(['/runs',payload]);
});

it('offers the tested industry budgets while preserving custom limits', async () => {
  mount(() => null, {...catalog, suites:[...catalog.suites, {
    ...catalog.suites[0], id:'terminal', kind:'terminal', name:'Terminal-Bench',
  }]});
  await screen.findByText('No evaluations yet');
  click('New evaluation');
  change('Suite','terminal');
  expect(screen.getByLabelText('Timeout per trial (s)')).toHaveValue(1200);
  expect(screen.getByLabelText('Model calls per trial')).toHaveValue(40);
  change('Model calls per trial','15');
  change('Suite','tau');
  expect(screen.getByLabelText('Timeout per trial (s)')).toHaveValue(1800);
  expect(screen.getByLabelText('Model calls per trial')).toHaveValue(15);
});

it('blocks official τ-bench without a simulator credential and narrows agents', async () => {
  mount(() => null);
  await screen.findByText('No evaluations yet');
  click('New evaluation');
  fireEvent.change(screen.getByRole('combobox',{name:'Suite'}),{target:{value:'tau'}});
  expect(screen.queryByRole('checkbox',{name:/Pi/})).toBeNull();
  fireEvent.change(screen.getByRole('combobox',{name:'Profile'}),{target:{value:'official'}});
  expect(button('Review estimate')).toBeDisabled();
  expect(screen.getByText(/requires OpenAI/)).toBeVisible();
});

it('keeps read-only shared results private to the current capability generation', async () => {
  let resolve!: (value:unknown)=>void;
  const {setScope} = mount(() => new Promise(done => {resolve=done;}),
    {...catalog,role:'viewer',can_publish:false},[{...run,shared:true,owned:false}],'zh-CN');
  await screen.findByText('评测记录');
  await screen.findByText('Workspace');
  expect(screen.queryByText('新建评测')).toBeNull();
  expect(screen.queryByText('密钥')).toBeNull();
  click(/查看 Workspace/);
  await act(async () => setScope({capabilityGeneration:2}));
  await act(async () => resolve({...run,suite_name:'Old project'}));
  expect(screen.queryByText('Old project')).toBeNull();
});

it('inspects checks, redacted trajectory and exports without opening an unscoped URL', async () => {
  mount(path => {
    if (path.endsWith('/export')) return {csv:'id,trial',jsonl:'{"task":1}',atif:'{"trace":1}'};
    if (path.startsWith('/trials/')) return {trial,checks:{read:false},evidence:{observed:'missing.txt'},
      trajectory:'{"trace":"filtered"}',usage:[{role:'agent',calls:2,cost_usd:null}]};
    return run;
  },catalog,[run]);
  await openRun();
  fireEvent.click(await screen.findByRole('button',{name:/Inspect task1/}));
  await screen.findByText('missing.txt');
  fireEvent.click(screen.getByText('Redacted trajectory'));
  expect(screen.getByText(/filtered/)).toBeVisible();
  click('Export');
  const area = await screen.findByLabelText('CSV');
  expect(area).toHaveValue('id,trial');
  change('Export format','atif');
  click('Select all');
  expect(area).toHaveFocus();
  expect(area).toHaveValue('{"trace":1}');
  expect((area as HTMLTextAreaElement).selectionEnd).toBe(11);
});

it('requires confirmation and creates an idempotent retry for failures', async () => {
  const {request} = mount(path => path === '/runs/example' ? run : {...run,id:'second'},catalog,[run]);
  await openRun();
  fireEvent.click(await screen.findByRole('button',{name:'Retry failed trials'}));
  expect(request).toHaveBeenCalledTimes(1);
  fireEvent.click(within(screen.getByRole('dialog')).getByRole('button',{name:'Retry failed trials'}));
  await screen.findByText('second');
  expect(request.mock.calls[1]).toEqual(['/runs/example/retry',{request_id:expect.any(String)}]);
});

it('confirms cancellation and retrieves the resulting status', async () => {
  let cancelled = false;
  const {request} = mount(path => {
    if (path.endsWith('/cancel')) cancelled = true;
    return {...run,status:cancelled ? 'cancelled' : 'running'};
  },catalog,[run]);
  await openRun();
  fireEvent.click(await screen.findByRole('button',{name:'Cancel run'}));
  const dialog = within(screen.getByRole('dialog'));
  expect(dialog.getByRole('button',{name:'Cancel'})).toHaveFocus();
  fireEvent.click(dialog.getByRole('button',{name:'Cancel run'}));
  await screen.findByText('Cancelled',{selector:'.ev-status'});
  expect(request.mock.calls[1]).toEqual(['/runs/example/cancel',{}]);
});

it('publishes a private draft with explicit JSON checks and scoped validation', async () => {
  const draft = {...catalog.suites[0],name:'Draft A',id:'draft',owned:true,kind:'declarative',status:'draft'} as const;
  const access = {...catalog,suites:[...catalog.suites]};
  const {request} = mount((path) => {
    const next = {...draft, status:path === '/suites' ? 'draft' as const : 'published' as const};
    access.suites = [next];
    return next;
  },access);
  await screen.findByText('No evaluations yet');
  await tab('Suites');
  click('Create suite');
  change('Suite name','Draft A');
  change('Task ID','../escape');
  change('Prompt','Return JSON');
  fireEvent.change(screen.getByRole('combobox',{name:'Reply check'}),{target:{value:'expectedJson'}});
  change('Expected JSON fields','{"answer":2}');
  click('Save draft');
  expect(screen.getByRole('alert')).toBeVisible();
  expect(request).not.toHaveBeenCalled();
  change('Task ID','t1');
  click('Save draft');
  const publish = await screen.findByRole('button',{name:/Publish · Draft A/});
  expect(request.mock.calls[0][1]).toMatchObject({cases:[{id:'t1',expected_json:{answer:2},expected_text:null}]});
  fireEvent.click(publish);
  click('Publish');
  await screen.findByText('Draft A · Published');
  expect(request.mock.calls[1]).toEqual(['/suites/draft/publish',{}]);
});

it('never displays API keys or raw transport errors and clears the field immediately', async () => {
  mount(() => {throw Error('sensitive upstream body');},{...catalog,role:'owner',providers:[]});
  await tab('API keys');
  const field = screen.getByLabelText('DeepSeek API key');
  expect(field).toHaveAttribute('type','password');
  change('DeepSeek API key',crypto.randomUUID());
  click('Save key · DeepSeek');
  expect(field).toHaveValue('');
  expect(await screen.findByRole('alert')).toHaveTextContent(/Could not confirm/);
  expect(document.body).not.toHaveTextContent('sensitive upstream body');
});

it('compares completed runs in the selected direction, preserving zero rates', async () => {
  const {request} = mount(() => ({delta:-0.25,regressions:['task1'],improvements:[],warnings:[]}),
    catalog,[run,{...run,id:'earlier',pass_at_1:0.25}]);
  await screen.findByText('25%');
  await tab('Compare');
  click('Compare runs');
  expect(await screen.findByText('-25 pp')).toBeVisible();
  expect(screen.getByText('0%')).toBeVisible();
  expect(request.mock.calls[0]).toEqual(['/comparisons',{baseline_id:'earlier',candidate_id:'example'}]);
});

const pairedRun = {...run,agent_ids:['agistack','pi'],versions:{agistack:'1+sha256.aaa',pi:'2+sha256.bbb'},
  trials:[trial,{...trial,agent_id:'pi',id:'second',status:'pass' as const}]};

it('compares agents in a single run and exposes excluded trials separately', async () => {
  const {request} = mount(path => path === '/trials/b' ? {
    trial:{...trial,id:'b',agent_id:'pi',status:'infra',reason:'worker_lost'},
    checks:{},evidence:{where:'Stopped before verification'},usage:[],trajectory:'',
  } : ({
    delta:1,baseline_pass_at_1:0,candidate_pass_at_1:1,paired:1,excluded:1,
    both_passed:0,both_failed:0,candidate_only:1,baseline_only:0,
    regressions:[],improvements:['task1'],warnings:['unscored_pairs_excluded'],
    pairs:[
      {case_id:'task1',attempt:1,baseline_status:'fail',candidate_status:'pass',baseline_agent_id:'agistack',candidate_agent_id:'pi'},
      {case_id:'task2',attempt:2,baseline_trial_id:'a',candidate_trial_id:'b',
        baseline_status:'pass',candidate_status:'infra',candidate_reason:'worker_lost',
        baseline_agent_id:'agistack',candidate_agent_id:'pi'},
    ],
  }),catalog,[pairedRun]);
  await tab('Compare');
  click('Compare runs');
  await screen.findByText('+100 pp');
  expect(request.mock.calls[0]).toEqual(['/comparisons',{baseline_id:run.id,candidate_id:run.id,
    baseline_agent_id:'agistack',candidate_agent_id:'pi'}]);
  expect(screen.getByText('100%')).toBeVisible();
  change('Pair outcome','excluded');
  const table = within(screen.getByRole('table',{name:'Trial pairs'}));
  expect(table.queryByText('task1')).toBeNull();
  expect(table.getByText('task2')).toBeVisible();
  expect(table.getByText(/stopped reporting/)).toBeVisible();
  click('Inspect Candidate · task2 · pi · attempt 2');
  expect(await table.findByText('Stopped before verification')).toBeVisible();
  change('Candidate agent','agistack');
  expect(button('Compare runs')).toBeDisabled();
  expect(screen.queryByText('+100 pp')).toBeNull();
});

it('forwards the chosen agent across runs and blocks different protocols', async () => {
  const {request} = mount(() => ({delta:null,regressions:[],improvements:[],warnings:[]}),
    catalog,[pairedRun,{...run,id:'other'},{...run,id:'old',protocol_version:'legacy-v1'}]);
  await tab('Compare');
  change('Baseline','old');
  expect(button('Compare runs')).toBeDisabled();
  change('Baseline','other');
  change('Candidate agent','pi');
  click('Compare runs');
  expect(request.mock.calls[0]).toEqual(['/comparisons',{baseline_id:'other',candidate_id:run.id,
    baseline_agent_id:'agistack',candidate_agent_id:'pi'}]);
});

it('shows recorded builds and filters agent trials in the run detail', async () => {
  mount(() => pairedRun,catalog,[pairedRun]);
  await openRun();
  fireEvent.click(await screen.findByText('Run details'));
  expect(screen.getByText('2+sha256.bbb')).toBeVisible();
  change('Agent','pi');
  expect(screen.queryByRole('button',{name:/Inspect task1 · agistack/})).toBeNull();
  expect(button(/Inspect task1 · pi/)).toBeVisible();
  expect(button('Compare agents')).toBeEnabled();
});

it('requires a tenant-wide warning for credential replacement and explicit null for removal', async () => {
  const {request} = mount((_path,body) => ({providers:body?.api_key === null ? [] : ['deepseek']}),
    {...catalog,role:'superadmin'});
  await tab('API keys');
  change('DeepSeek API key',crypto.randomUUID());
  click('Replace key · DeepSeek');
  expect(screen.getByRole('dialog')).toHaveTextContent(/across your organization/);
  click('Cancel');
  expect(request).not.toHaveBeenCalled();
  click('Remove key · DeepSeek');
  fireEvent.click(within(screen.getByRole('dialog')).getByRole('button',{name:'Remove key'}));
  await screen.findByText('Provider configuration updated.');
  expect(request.mock.calls[0]).toEqual(['/credentials',{provider:'deepseek',api_key:null}]);
  expect(screen.getByLabelText('DeepSeek API key')).toHaveValue('');
});

it('prevents oversized Harbor uploads and sends only base64 task bytes and the suite name', async () => {
  const access = {...catalog,suites:[...catalog.suites]};
  const {request} = mount(() => {
    const suite = {...catalog.suites[0],id:'upload',kind:'harbor' as const,name:'Harbor 1',
      status:'validating' as const,owned:true};
    access.suites=[suite];
    return suite;
  },access);
  await screen.findByText('No evaluations yet');
  await tab('Suites');
  click('Import Harbor ZIP');
  change('Suite name','Harbor 1');
  const choose = (files:File[]) => fireEvent.change(screen.getByLabelText('Harbor ZIP file'),{target:{files}});
  choose([new File([new Uint8Array(4194305)],'big.zip')]);
  expect(button('Import Harbor ZIP')).toBeDisabled();
  expect(request).not.toHaveBeenCalled();
  const file = new File(['bytes'],'task.zip');
  Object.defineProperty(file, 'arrayBuffer', {value: async () => new TextEncoder().encode('bytes').buffer});
  choose([file]);
  expect(button("Import Harbor ZIP")).toBeEnabled();
  fireEvent.submit(button("Import Harbor ZIP").closest("form")!);
  await screen.findByText('Harbor 1 · Validating');
  expect(request.mock.calls[0]).toEqual(['/suites/import',{name:'Harbor 1',archive:'Ynl0ZXM='}]);
});

it('polls active evaluations and stops after a terminal state', async () => {
  vi.useFakeTimers();
  let requests = 0;
  const {sdk} = createTestUiSdk('agistack.evals',{fetch:async path => {
    if (path === '/catalog') return catalog;
    return {runs:[{...run,status:++requests === 1 ? 'running':'completed'}]};
  }});
  await act(async () => {render(<Evaluations sdk={sdk}/>);});
  expect(screen.getByText('Running',{selector:'.ev-status'})).toBeVisible();
  await act(async () => {await vi.advanceTimersByTimeAsync(3000);});
  expect(screen.getByText('Completed',{selector:'.ev-status'})).toBeVisible();
  await act(async () => {await vi.advanceTimersByTimeAsync(9000);});
  expect(requests).toBe(2);
});

it('fails locally for malformed catalog data and retries without showing stale permissions', async () => {
  let current: unknown = {};
  const {sdk} = createTestUiSdk('agistack.evals',{fetch:async path => path === '/catalog' ? current : {runs:[]}});
  render(<Evaluations sdk={sdk}/>);
  expect(await screen.findByRole('alert')).toHaveTextContent(/full record/);
  expect(screen.queryByText('New evaluation')).toBeNull();
  current = catalog;
  click('Try again');
  expect(await screen.findByText('No evaluations yet')).toBeVisible();
});

it('explains missing datasets and excludes unavailable and revoked suites from setup', async () => {
  const missing = {...catalog.suites[1],status:'unavailable' as const,reason:'dataset_not_installed'};
  const revoked = {...catalog.suites[0],id:'old',name:'Retired',kind:'declarative' as const,status:'revoked' as const};
  const noRuntime = {...catalog.suites[0],id:'custom',kind:'declarative' as const,name:'User tasks',agents:[]};
  mount(() => null,{...catalog,suites:[catalog.suites[0],missing,revoked,noRuntime]});
  await screen.findByText('No evaluations yet');
  await tab('Suites');
  expect(screen.getByText('τ-bench')).toBeVisible();
  expect(screen.getByText(/dataset is missing or incomplete/)).toBeVisible();
  expect(screen.getByText(/No supported agents/)).toBeVisible();
  expect(screen.getAllByRole('button',{name:/Evaluate ·/})).toHaveLength(1);
  click('New evaluation');
  const select = screen.getByRole('combobox',{name:'Suite'});
  expect(within(select).getAllByRole('option')).toHaveLength(1);
  expect(within(select).getByRole('option')).toHaveValue('local');
});
