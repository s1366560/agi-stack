import '@testing-library/jest-dom/vitest';
import { afterEach, expect, it, vi } from 'vitest';
import type { DraftEdit, LocalRecovery } from '@agistack/plugin-ui-sdk';
import { workflowTestSdk } from './testSdk';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { WorkflowPanel } from './WorkflowPanel';
import { WorkflowProvider } from './WorkflowProvider';

afterEach(cleanup);

const hostRuntime = {
  notify: vi.fn(),
  navigate: vi.fn(),
  setConnectionStatus: vi.fn(),
  setRuntimeError: vi.fn(),
  setActiveScopeKey: vi.fn(),
};

it('translates approval steps and an existing history error without reloading on a locale change', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path.startsWith('/runs?')) throw Error('Unavailable');
    return [{ id: 'wf', name: 'Workflow', step_count: 2, steps: [{ kind: 'agent_prompt' }, { kind: 'approval_gate' }] }];
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 's', locale: 'en' } });
  render(<WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  expect(await screen.findByText('Approval at step 2. Rejection cannot undo earlier steps.')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Load history' }));
  expect(await screen.findByText('Could not load workflow run history.')).toBeVisible();
  const requests = fetch.mock.calls.length;

  await act(async () => scope.setScope({ locale: 'zh-CN' }));
  expect(screen.getByText('第 2 步审批，拒绝不会撤销之前的操作')).toBeVisible();
  expect(screen.getByText('无法加载工作流运行历史。')).toBeVisible();
  expect(fetch).toHaveBeenCalledTimes(requests);
});

it('drops slow responses from the previous session and hides the form when disabled', async () => {
  let resolve!: (rows: unknown[]) => void;
  const fetch = vi.fn(async (path: string) =>
    path === '/workflows?session_id=first'
      ? new Promise<unknown[]>((done) => {
          resolve = done;
        })
      : [{ id: 'second', name: 'Current workflow', step_count: 1 }],
  );
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 'first' } });
  const { rerender } = render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  act(() => scope.setScope({ sessionId: 'second' }));
  expect(await screen.findByText('Current workflow')).toBeInTheDocument();
  expect(screen.getByText('{{input.project.name}}')).toBeInTheDocument();
  await act(async () => resolve([{ id: 'first', name: 'Stale workflow', step_count: 1 }]));
  expect(screen.queryByText('Stale workflow')).toBeNull();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual([
    '/workflows?session_id=first',
    '/runs?limit=20&session_id=first',
    '/workflows?session_id=second',
    '/runs?limit=20&session_id=second',
  ]);
  rerender(<WorkflowPanel />);
  expect(screen.queryByLabelText('Workflow id')).toBeNull();
});

it('decides on the returned workflow gate once and clears it on session change', async () => {
  const requests: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (!path.split('?')[0].endsWith('/run')) return [{ id: 'wf', name: 'Gated workflow', step_count: 1 }];
    requests.push(JSON.parse(String(init?.body)));
    const status = requests.length === 1 ? 'awaiting_approval' : 'completed';
    return {
      run_id: 'run-1',
      workflow_id: 'wf',
      session_id: 'review-session',
      status,
      steps: [
        {
          step_id: 'gate',
          kind: 'approval_gate',
          status,
          output: JSON.stringify({
            approval_call_id: 'call-1',
            prompt: 'Allow the following step?',
          }),
        },
      ],
    };
  });
  const scope = workflowTestSdk({
    fetch,
    scope: { sessionId: 'review-session' },
  });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Run' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Approve' }));
  expect(await screen.findByText('[completed]')).toBeInTheDocument();
  expect(requests[1]).toEqual({
    session_id: 'review-session',
    decision: { run_id: 'run-1', approval_call_id: 'call-1', approve: true },
  });
  await act(async () => {
    scope.setScope({ sessionId: 'next' });
  });
  expect(screen.queryByText(/Last run/)).toBeNull();
});

it('loads the original gate by run ID after remount without resubmitting new inputs', async () => {
  const responses = {
    workflow_id: 'same',
    run_id: 'wf-one',
    session_id: 'session-a',
    status: 'awaiting_approval',
    steps: [
      { step_id: 'first', kind: 'agent_prompt', status: 'completed', output: 'Executed once' },
      {
        step_id: 'approval',
        kind: 'approval_gate',
        status: 'awaiting_approval',
        output: JSON.stringify({ approval_call_id: 'original-call', prompt: 'Original approval' }),
      },
    ],
  };
  const sent: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path.includes('run_id=')) return responses;
    if (path.split('?')[0].endsWith('/run')) {
      sent.push(JSON.parse(String(init?.body)));
      return sent.length === 1 ? responses : { ...responses, status: 'completed', steps: [] };
    }
    return [{ id: 'same', name: 'New definition', step_count: 1 }];
  });
  const scope = workflowTestSdk({
    fetch,
    scope: { sessionId: 'session-a' },
  });
  const mount = () =>
    render(
      <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
        <WorkflowPanel />
      </WorkflowProvider>,
    );
  const first = mount();
  await screen.findByText('New definition');
  const input = screen.getByLabelText('Workflow input (JSON)');
  fireEvent.change(input, { target: { value: '[]' } });
  fireEvent.click(screen.getByRole('button', { name: 'Run' }));
  expect(await screen.findByText('Enter a JSON object for the workflow input.')).toBeInTheDocument();
  expect(sent).toHaveLength(0);
  fireEvent.change(input, { target: { value: '{"code":"A"}' } });
  fireEvent.click(screen.getByRole('button', { name: 'Run' }));
  expect(await screen.findByText('Original approval')).toBeInTheDocument();
  expect(sent).toEqual([{ session_id: 'session-a', input: { code: 'A' } }]);
  first.unmount();
  mount();
  await screen.findByText('New definition');
  fireEvent.click(screen.getByText('Advanced options'));
  fireEvent.change(screen.getByLabelText('Workflow run ID'), { target: { value: 'wf-one' } });
  fireEvent.click(screen.getByRole('button', { name: 'Load run' }));
  expect(await screen.findByText('Executed once')).toBeInTheDocument();
  expect(fetch.mock.calls.map(([path]) => path)).toContain(
    '/workflows?session_id=session-a&run_id=wf-one',
  );
  expect(sent).toHaveLength(1);
  fireEvent.change(screen.getByLabelText('Workflow input (JSON)'), {
    target: { value: '{"code":"B"}' },
  });
  fireEvent.click(screen.getByRole('button', { name: 'Approve' }));
  expect(sent[1]).toEqual({
    session_id: 'session-a',
    decision: { run_id: 'wf-one', approval_call_id: 'original-call', approve: true },
  });
  await act(async () => scope.setScope({ sessionId: 'session-b' }));
  expect(screen.getByLabelText('Workflow input (JSON)')).toHaveValue('');
  expect(screen.getByLabelText('Workflow run ID')).toHaveValue('');
});

it('drops a delayed restore and refuses a different session or run returned by the backend', async () => {
  const pending = {
    workflow_id: 'old',
    run_id: 'wf-1',
    session_id: 'a',
    status: 'awaiting_approval',
    steps: [
      {
        step_id: 'gate',
        kind: 'approval_gate',
        status: 'awaiting_approval',
        output: JSON.stringify({ approval_call_id: 'private', prompt: 'Hidden prompt' }),
      },
    ],
  };
  let release!: (value: unknown) => void;
  const fetch = vi.fn(async (path: string) => {
    if (!path.includes('run_id=')) return [];
    if (path.includes('session_id=a'))
      return new Promise((done) => {
        release = done;
      });
    return pending;
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 'a' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  const restore = () => {
    if (!screen.getByLabelText('Workflow run ID').closest('details')?.open) fireEvent.click(screen.getByText('Advanced options'));
    fireEvent.change(screen.getByLabelText('Workflow run ID'), { target: { value: 'wf-1' } });
    fireEvent.click(screen.getByRole('button', { name: 'Load run' }));
  };
  restore();
  await act(async () => scope.setScope({ sessionId: 'b' }));
  await act(async () => release(pending));
  expect(screen.queryByText('Hidden prompt')).toBeNull();
  restore();
  expect(
    await screen.findByText('Could not load this run in the selected session.'),
  ).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Approve' })).toBeNull();
});

it('resumes only the returned run without submitting a new input', async () => {
  const requests: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (!path.split('?')[0].endsWith('/run')) return [{ id: 'wf', name: 'Workflow', step_count: 2 }];
    requests.push(JSON.parse(String(init?.body)));
    const status = requests.length === 1 ? 'resumable' : 'completed';
    return {
      run_id: 'wf-1',
      workflow_id: 'wf',
      session_id: 'sid',
      status,
      steps: [
        {
          step_id: 'b',
          kind: 'agent_prompt',
          status,
          output:
            status === 'resumable'
              ? JSON.stringify({
                  operation_id: 'wfstep-1',
                  status: 'failed',
                  revision: 4,
                  actions: ['resume'],
                })
              : '',
        },
      ],
    };
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 'sid' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Run' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Resume' }));
  expect(await screen.findByText('[completed]')).toBeInTheDocument();
  expect(requests[1]).toEqual({ session_id: 'sid', resume_run_id: 'wf-1' });
});

it('loads workflow run history via GET /runs and cancels active runs via POST /runs/{id}/cancel', async () => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path.startsWith('/runs?') && (!init?.method || init.method === 'GET')) {
      return [
        {
          run_id: 'run-hist-1',
          workflow_id: 'wf',
          session_id: 'sid',
          status: 'awaiting_approval',
          steps: [],
        },
      ];
    }
    if (path === '/runs/run-hist-1/cancel?session_id=sid' && init?.method === 'POST') {
      return {
        run_id: 'run-hist-1',
        workflow_id: 'wf',
        session_id: 'sid',
        status: 'cancelled',
        steps: [],
      };
    }
    return [];
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 'sid' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );

  fireEvent.click(screen.getByRole('button', { name: 'Load history' }));
  expect(await screen.findByText(/run-hist-1/)).toBeInTheDocument();

  fireEvent.click(screen.getByRole('button', { name: 'Cancel run' }));
  expect(fetch).not.toHaveBeenCalledWith('/runs/run-hist-1/cancel?session_id=sid', { method: 'POST' });
  fireEvent.click(screen.getByRole('button', { name: 'Keep running' }));
  expect(fetch).not.toHaveBeenCalledWith('/runs/run-hist-1/cancel?session_id=sid', { method: 'POST' });
  fireEvent.click(screen.getByRole('button', { name: 'Cancel run' }));
  fireEvent.click(screen.getByRole('button', { name: 'Confirm cancel' }));
  expect(await screen.findByText('cancelled')).toBeInTheDocument();
  expect(fetch).toHaveBeenCalledWith('/runs/run-hist-1/cancel?session_id=sid', { method: 'POST' });
});

it('keeps an unverified legacy step read-only', async () => {
  const fetch = vi.fn(async (path: string) =>
    path.split('?')[0].endsWith('/run')
      ? {
          workflow_id: 'w',
          run_id: 'wf-1',
          session_id: 's',
          status: 'resumable',
          steps: [{ step_id: 'agent', kind: 'agent_prompt', status: 'resumable', output: '{"index":0}' }],
        }
      : [{ id: 'w', name: 'Legacy', step_count: 1 }],
  );
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 's' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Run' }));
  expect(await screen.findByText(/no verified operation ID/)).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: /Resume|Check original step/ })).toBeNull();
  expect(fetch.mock.calls.filter(([url]) => url.split('?')[0].endsWith('/run'))).toHaveLength(1);
});

it('reuses an accepted workflow decision without accepting replacement guidance', async () => {
  const sent: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (!path.split('?')[0].endsWith('/run')) return [{ id: 'w', name: 'Steps', step_count: 1 }];
    sent.push(JSON.parse(String(init?.body)));
    if (sent.length > 1) {
      return { workflow_id: 'w', run_id: 'wf-a', session_id: 's', status: 'completed', steps: [] };
    }
    return {
      workflow_id: 'w',
      run_id: 'wf-a',
      session_id: 's',
      status: 'resumable',
      steps: [
        {
          step_id: 'agent',
          kind: 'agent_prompt',
          status: 'resumable',
          output: JSON.stringify({
            operation_id: 'wf-step',
            current_operation_id: 'child',
            status: 'awaiting_user',
            revision: 3,
            actions: ['guide', 'skip_once'],
            reserved_supervision_action: 'guide',
          }),
        },
      ],
    };
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 's' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Run' }));
  const retry = await screen.findByRole('button', { name: 'Resume saved decision' });
  expect(screen.queryByLabelText('Step guidance')).toBeNull();
  expect(screen.queryByRole('button', { name: /skip/i })).toBeNull();
  fireEvent.click(retry);
  await screen.findAllByText('completed');
  expect(sent[1]).toEqual({
    session_id: 's',
    resume_run_id: 'wf-a',
    intervention: {
      operation_id: 'child',
      supervision: {
        action: 'guide',
        request_id: expect.any(String),
        session_id: 's',
        expected_revision: 3,
      },
    },
  });
});

it('sends guidance only to the bound step and never approves a paused supervision check', async () => {
  const sent: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (!path.split('?')[0].endsWith('/run')) return [{ id: 'w', name: 'Steps', step_count: 2 }];
    sent.push(JSON.parse(String(init?.body)));
    if (sent.length > 1) {
      return { workflow_id: 'w', run_id: 'wf-a', session_id: 's', status: 'completed', steps: [] };
    }
    return {
      workflow_id: 'w',
      run_id: 'wf-a',
      session_id: 's',
      status: 'resumable',
      steps: [
        {
          step_id: 'agent',
          kind: 'agent_prompt',
          status: 'resumable',
          output: JSON.stringify({
            operation_id: 'wf-step',
            status: 'awaiting_user',
            code: 'LOOP_PAUSED',
            actions: ['guide', 'end_task'],
            revision: 7,
          }),
        },
      ],
    };
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 's' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Run' }));
  expect(await screen.findByText(/LOOP_PAUSED/)).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Approve' })).toBeNull();
  expect(screen.queryByRole('button', { name: /skip/i })).toBeNull();
  fireEvent.change(screen.getByLabelText('Step guidance'), {
    target: { value: 'Use existing data' },
  });
  fireEvent.click(screen.getByRole('button', { name: 'Send guidance' }));
  await screen.findAllByText('completed');
  expect(sent[1]).toMatchObject({
    session_id: 's',
    resume_run_id: 'wf-a',
    intervention: {
      operation_id: 'wf-step',
      supervision: {
        session_id: 's',
        action: 'guide',
        expected_revision: 7,
        guidance: 'Use existing data',
      },
    },
  });
});

it('puts approval before execution and leaves a newer form intact after the registration returns', async () => {
  let finish!:(v:unknown)=>void;
  const saved: {steps:{kind:string}[]}[]=[];
  const {sdk}=workflowTestSdk({scope:{sessionId:'s'}, fetch:async (_path,init)=>{
    if (init?.method==='POST') {
      saved.push(JSON.parse(String(init.body)));
      return new Promise(resolve=>{finish=resolve});
    }
    return [];
  }});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  const prompt=screen.getByLabelText('Workflow prompt');
  for (const name of ['Workflow id','Workflow name','Workflow prompt']) {
    fireEvent.change(screen.getByLabelText(name),{target:{value:'test'}});
  }
  fireEvent.click(screen.getByRole('checkbox'));
  fireEvent.click(screen.getByRole('button',{name:'Register Workflow'}));
  fireEvent.change(prompt,{target:{value:'new'}});
  fireEvent.change(prompt,{target:{value:'test'}});
  await act(async()=>finish({id:'test',name:'test',step_count:2}));
  expect(saved[0].steps.map(s=>s.kind)).toEqual(['approval_gate','agent_prompt']);
  expect(prompt).toHaveValue('test');
  expect(screen.getByLabelText('Workflow id')).toHaveValue('test');
});

it('stops two independent runs, waits for each receipt and rejects a stale history response', async () => {
  const run = (run_id:string, status='running')=>({run_id,workflow_id:'wf',session_id:'sid',steps:[],status});
  let finishA!:(v:unknown)=>void, finishB!:(v:unknown)=>void, history!:(v:unknown)=>void;
  let loaded=false;
  const fetch=vi.fn(async(path:string)=>{
    if (path==='/workflows/wf/run?background=1') return run('A');
    if (path.startsWith('/runs?')) {
      if (loaded) return new Promise(resolve=>{history=resolve});
      loaded=true;
      return [run('B'),run('A')];
    }
    if (path==='/runs/A/cancel?session_id=sid') return new Promise(resolve=>{finishA=resolve});
    if (path==='/runs/B/cancel?session_id=sid') return new Promise(resolve=>{finishB=resolve});
    if (path.includes('run_id=B')) return run('B');
    if (path.includes('run_id=A')) return run('A');
    return [{id:'wf',name:'Task',step_count:1}];
  });
  const {sdk}=workflowTestSdk({fetch,scope:{sessionId:'sid'}});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  fireEvent.click(await screen.findByRole('button',{name:'Run'}));
  const firstCancel = (await screen.findAllByRole('button',{name:'Cancel run'}))[0];
  fireEvent.click(firstCancel);
  fireEvent.click(screen.getByRole('button',{name:'Confirm cancel'}));
  const secondCancel = (await screen.findAllByRole('button',{name:'Cancel run'}))[0];
  fireEvent.click(secondCancel);
  fireEvent.click(screen.getByRole('button',{name:'Confirm cancel'}));
  expect(screen.queryByText('cancelled')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Load history'}));
  await act(async()=>finishB(run('B','cancelled')));
  expect(screen.getAllByText('cancelled')).toHaveLength(1);
  await act(async()=>finishA(run('A','cancelled')));
  await act(async()=>history([run('A'),run('B')]));
  expect(screen.getAllByText('cancelled')).toHaveLength(2);
  expect(screen.queryByRole('button',{name:'Cancel run'})).toBeNull();
});

it('retains cancellation for older active runs when many newer records complete', async () => {
  const run = (run_id:string,status:string) => ({run_id,status,session_id:'sid',workflow_id:'wf',steps:[]});
  const fetch = vi.fn(async (path:string) => {
    if (path.startsWith('/runs?')) return [
      ...Array.from({length:19},(_,i)=>run('done-'+i,'completed')),run('old','awaiting_approval'),
    ];
    if (path === '/workflows/wf/run?background=1') return run('latest','completed');
    if (path === '/runs/old/cancel?session_id=sid') return run('old','cancelled');
    return [{id:'wf',name:'Task',step_count:1}];
  });
  const {sdk} = workflowTestSdk({fetch,scope:{sessionId:'sid'}});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  fireEvent.click(await screen.findByRole('button',{name:'Load history'}));
  await screen.findByText(/done-0/);
  expect(screen.getByRole('button',{name:'Cancel run'})).toBeEnabled();
  fireEvent.click(screen.getByRole('button',{name:'Run'}));
  await screen.findByText(/latest/);
  fireEvent.click(screen.getByRole('button',{name:'Cancel run'}));
  fireEvent.click(screen.getByRole('button',{name:'Confirm cancel'}));
  expect(await screen.findByText('cancelled')).toBeInTheDocument();
  expect(fetch).toHaveBeenCalledWith('/runs/old/cancel?session_id=sid',{method:'POST'});
});

it('leaves the ID to the server by default and checks the create receipt',async()=>{
  const fetch=vi.fn(async (_path:string,init?:RequestInit) => init?.method==='POST' ?
    {id:'automatic',name:'Review',description:'Look',step_count:1} : []);
  const {sdk}=workflowTestSdk({fetch});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  fireEvent.change(screen.getByLabelText('Workflow name'),{target:{value:'Review'}});
  fireEvent.change(screen.getByLabelText('Workflow prompt'),{target:{value:'Look'}});
  fireEvent.click(screen.getByRole('button',{name:'Register Workflow'}));
  expect(await screen.findByText('Workflow registered.')).toBeVisible();
  const request = fetch.mock.calls.find(([,init]) => init?.method === 'POST');
  const payload = JSON.parse(String(request?.[1]?.body));
  expect(payload).not.toHaveProperty('id');
  expect(payload).not.toHaveProperty('custom_id');
  expect(screen.getByLabelText('Workflow name')).toHaveValue('');
});

it('preserves a conflicting custom ID draft and never submits a legacy overwrite',async()=>{
  const fetch=vi.fn(async (_path:string,init?:RequestInit) => {
    if (init?.method==='POST') throw Object.assign(Error('/private'),{status:409});
    return [];
  });
  const {sdk}=workflowTestSdk({fetch});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  for(const key of ['Workflow id','Workflow name','Workflow prompt']) {
    fireEvent.change(screen.getByLabelText(key),{target:{value:'review'}});
  }
  fireEvent.click(screen.getByRole('button',{name:'Register Workflow'}));
  expect(await screen.findByText(/ID is already in use/)).toBeVisible();
  expect(screen.getByLabelText('Workflow prompt')).toHaveValue('review');
  const posts=fetch.mock.calls.filter(([,init])=>init?.method==='POST');
  expect(posts).toHaveLength(1);
  const payload=JSON.parse(String(posts[0][1]?.body));
  expect(payload).toHaveProperty('custom_id','review');
  expect(payload).not.toHaveProperty('id');
});

it('only reads after a lost registration receipt, even across failed checks, history and remount', async () => {
  let saved: LocalRecovery = { draft: '', operations: [] };
  const port = {
    load: async () => saved,
    saveDraft: async (draft: string, edit?: DraftEdit) => { saved = { draft, edit, operations: [] }; },
  };
  let fail!: () => void;
  let checks = 0;
  const post = vi.fn();
  const fetch = async (path: string, init?: RequestInit) => {
    if (init?.method === 'POST') {
      post();
      throw Error('lost receipt');
    }
    if (path.startsWith('/runs?')) return [];
    if (++checks === 1) return [];
    if (checks === 2) return new Promise((_, reject) => { fail = () => reject(Error('offline')); });
    if (checks === 3) throw Error('still offline');
    return [{
      id: 'wf-created', name: 'Review', description: 'Look', step_count: 1,
      steps: [{ kind: 'agent_prompt', id: 'step-1', prompt: 'Look', preset_id: null }],
    }];
  };
  const host = workflowTestSdk({ fetch });
  const sdk = { ...host.sdk, drafts: { open: () => port } };
  const mount = () => render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  const register = () => screen.getByRole('button', { name: 'Register Workflow' });
  const first = mount();
  await waitFor(() => expect(register()).toBeEnabled());
  fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Review' } });
  fireEvent.change(screen.getByLabelText('Workflow prompt'), { target: { value: 'Look' } });
  fireEvent.click(register());
  await waitFor(() => expect(checks).toBe(2));
  expect(register()).toBeDisabled();
  await act(async () => fail());
  expect(screen.getByText('Could not load workflows.')).toBeVisible();
  expect(register()).toBeDisabled();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Check workflows' })); });
  expect(checks).toBe(3);
  expect(screen.getByText('Could not load workflows.')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Load history' }));
  await waitFor(() => expect(screen.getByRole('button', { name: 'Load history' })).toBeEnabled());
  expect(register()).toBeDisabled();
  fireEvent.submit(register().closest('form')!);
  expect(post).toHaveBeenCalledTimes(1);
  first.unmount();
  mount();
  expect(await screen.findByText(/matching workflow/i)).toHaveTextContent('wf-created');
  expect(screen.getByLabelText('Workflow prompt')).toHaveValue('Look');
  expect(register()).toBeDisabled();
  await act(async () => {
    fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Another' } });
  });
  expect(register()).toBeEnabled();
  await act(async () => {
    fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Review ' } });
  });
  expect(register()).toBeDisabled();
  expect(post).toHaveBeenCalledTimes(1);
});

it('keeps an in-flight draft locked on remount and ignores its late receipt after an edit', async () => {
  let saved: LocalRecovery = { draft: '', operations: [] };
  const port = {
    load: async () => saved,
    saveDraft: async (draft: string, edit?: DraftEdit) => { saved = { draft, edit, operations: [] }; },
  };
  let finish!: (row: unknown) => void;
  const post = vi.fn(() => new Promise(resolve => { finish = resolve; }));
  const host = workflowTestSdk({
    fetch: async (_, init) => init?.method === 'POST' ? post() : [],
  });
  const sdk = { ...host.sdk, drafts: { open: () => port } };
  const mount = () => render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  const register = () => screen.getByRole('button', { name: 'Register Workflow' });
  const first = mount();
  await waitFor(() => expect(register()).toBeEnabled());
  fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Review' } });
  fireEvent.change(screen.getByLabelText('Workflow prompt'), { target: { value: 'Look' } });
  fireEvent.click(register());
  first.unmount();
  mount();
  expect(await screen.findByText(/Registration was not confirmed/)).toBeVisible();
  expect(register()).toBeDisabled();
  fireEvent.change(screen.getByLabelText('Workflow prompt'), { target: { value: 'Next' } });
  await act(async () => finish({ id: 'wf', name: 'Review', description: 'Look', step_count: 1 }));
  expect(screen.getByLabelText('Workflow prompt')).toHaveValue('Next');
  expect(register()).toBeEnabled();
  expect(saved.draft).toContain('Next');
  expect(post).toHaveBeenCalledTimes(1);
});

it('preserves a rejected registration on an older host without retrying as an upsert', async () => {
  const post = vi.fn(async (_body: string) => { throw Object.assign(Error('old host'), { status: 400 }); });
  const { sdk } = workflowTestSdk({
    fetch: async (_, init) => init?.method === 'POST' ? post(String(init.body)) : [],
  });
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Review' } });
  fireEvent.change(screen.getByLabelText('Workflow prompt'), { target: { value: 'Look' } });
  fireEvent.click(screen.getByRole('button', { name: 'Register Workflow' }));
  expect(await screen.findByText(/Registration was declined/)).toBeVisible();
  expect(screen.getByLabelText('Workflow prompt')).toHaveValue('Look');
  expect(screen.getByRole('button', { name: 'Register Workflow' })).toBeEnabled();
  expect(post).toHaveBeenCalledTimes(1);
  expect(JSON.parse(post.mock.calls[0][0])).not.toHaveProperty('id');
});

it('does not mistake a different custom ID or a changed definition for the missing receipt', async () => {
  let requests = 0;
  const post = vi.fn();
  const { sdk } = workflowTestSdk({ fetch: async (_, init) => {
    if (init?.method === 'POST') {
      post();
      return {};
    }
    if (++requests === 1) return [];
    const summary = { name: 'Review', description: 'Look', step_count: 1 };
    return [
      { ...summary, id: 'other', steps: [{ kind: 'agent_prompt', id: 'step-1', prompt: 'Look' }] },
      { ...summary, id: 'mine', steps: [{ kind: 'agent_prompt', id: 'step-1', prompt: 'Changed' }] },
    ];
  }});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  fireEvent.change(screen.getByLabelText('Workflow id'), { target: { value: 'mine' } });
  fireEvent.change(screen.getByLabelText('Workflow name'), { target: { value: 'Review' } });
  fireEvent.change(screen.getByLabelText('Workflow prompt'), { target: { value: 'Look' } });
  fireEvent.click(screen.getByRole('button', { name: 'Register Workflow' }));
  expect(await screen.findByText(/ID is already in use/)).toBeVisible();
  expect(screen.getByLabelText('Workflow prompt')).toHaveValue('Look');
  expect(screen.getByRole('button', { name: 'Register Workflow' })).toBeDisabled();
  expect(screen.queryByText(/matching workflow/i)).toBeNull();
  expect(post).toHaveBeenCalledTimes(1);
});

it('lets members run existing workflows without offering global registration', async () => {
  const {sdk}=workflowTestSdk({fetch:async()=>[
    {id:'wf',name:'Review',description:'Read',step_count:1,steps:[]},
  ]});
  const member = {...sdk,auth:{getPrincipal:()=>({
    tenant_id:'tenant',user_id:'user',email:'',role:'member',permissions:['agistack.workflows:read','agistack.workflows:write'],auth_method:'session',
  })}};
  render(<WorkflowProvider sdk={member} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  expect(await screen.findByRole('button',{name:'Run'})).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:'Register Workflow'})).toBeNull();
});

it('allows viewers to inspect runs and approval prompts without sending any writes', async () => {
  const run = {workflow_id:'review',run_id:'r',session_id:'s',status:'awaiting_approval',steps:[
    {kind:'approval_gate',status:'awaiting_approval',step_id:'approval',
      output:JSON.stringify({approval_call_id:'id',prompt:'Check this step'})},
  ]};
  const fetch = vi.fn(async (path:string,_init?:RequestInit) => path.startsWith('/runs?') ? [run] :
    path.includes('run_id=') ? run : [{id:'review',name:'Review docs',step_count:1,steps:[]}]);
  const {sdk}=workflowTestSdk({scope:{sessionId:'s'},fetch});
  const user=sdk.auth.getPrincipal()!;
  sdk.auth.getPrincipal=()=>({...user,auth_method:'jwt',role:'viewer',permissions:['agistack.workflows:read']});
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  expect(await screen.findByText('Review docs')).toBeVisible();
  expect(screen.queryByLabelText('Workflow input (JSON)')).toBeNull();
  expect(screen.queryByRole('button',{name:'Run'})).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Load history'}));
  const review=await screen.findByRole('button',{name:'Review'});
  expect(screen.queryByRole('button',{name:'Cancel run'})).toBeNull();
  fireEvent.click(review);
  expect(await screen.findByText('Check this step')).toBeVisible();
  expect(screen.queryByRole('button',{name:/^(Approve|Reject|Cancel run)$/})).toBeNull();
  expect(fetch.mock.calls.every(([,init])=>!init?.method)).toBe(true);
});

it('does not fetch records, publish or mount an editor after losing read access', async () => {
  const fetch=vi.fn(async()=>[{run_id:'r',status:'failed'}]);
  const publishNotice=vi.fn();
  const {sdk}=workflowTestSdk({scope:{sessionId:'s'},fetch,ui:{publishNotice}});
  sdk.auth.getPrincipal=()=>null;
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel/></WorkflowProvider>);
  await act(async()=>{});
  expect(fetch).not.toHaveBeenCalled();
  expect(publishNotice).not.toHaveBeenCalled();
  expect(screen.queryByRole('button')).toBeNull();
});

it('extracts {{input.*}} placeholders into structured form fields synced with JSON input', async () => {
  const sent: unknown[] = [];
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path.includes('/run')) {
      sent.push(JSON.parse(String(init?.body)));
      return { run_id: 'r-1', workflow_id: 'deploy', session_id: 's', status: 'completed', steps: [] };
    }
    return [
      {
        id: 'deploy',
        name: 'Deploy Release',
        description: 'Ship {{input.env}}',
        step_count: 1,
        steps: [{ kind: 'agent_prompt', prompt: 'Deploy {{input.branch}} to {{input.env}}' }],
      },
    ];
  });
  const scope = workflowTestSdk({ fetch, scope: { sessionId: 's' } });
  render(
    <WorkflowProvider sdk={scope.sdk} hostRuntime={hostRuntime}>
      <WorkflowPanel />
    </WorkflowProvider>,
  );

  const envField = await screen.findByTestId('workflow-input-field-env');
  const branchField = screen.getByTestId('workflow-input-field-branch');
  fireEvent.change(envField, { target: { value: 'staging' } });
  fireEvent.change(branchField, { target: { value: 'main' } });
  expect(screen.getByLabelText('Workflow input (JSON)')).toHaveValue('{"env":"staging","branch":"main"}');

  fireEvent.click(screen.getByRole('button', { name: 'Run' }));
  await waitFor(() => {
    expect(sent).toEqual([{ session_id: 's', input: { env: 'staging', branch: 'main' } }]);
  });
});
