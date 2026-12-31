import { expect, it, vi } from 'vitest';
import { restartInspection, registerRestartGuard } from './desktopRestart';

it('rechecks every terminal group, running job, session and unsaved editor without sending draft or terminal content',async()=>{
  const chat={sessions:['a','b'],sessionStatusById:{a:'awaiting_approval' as const},sessionSummaries:{a:{title:'Review'},b:{title:'Build'}}};
  const inspect=restartInspection();
  let dirty=true;
  const stop=registerRestartGuard('settings',()=>dirty?'dirty':'ready');
  const read=vi.fn(async(_plugin:string,path:string)=>{
    if(path==='/terminals?session_id=b') return [{terminal_id:'t1',session_id:'b',shell:'/private/zsh',cwd:'/secret/path',alive:true}];
    if(path==='/jobs?session_id=b')return [{session_id:'b',job_id:'j1',label:'compile',status:'running',output_preview:'secret text'}];
    return [];
  });
  const readChat=()=>chat;
  const current=()=>({owner:'me',active:['agistack.dev-workspace','agistack.orchestration','agistack.agent-runtime'],
    readChat,guard:'owner',notices:[],risks:[],locale:'en',read});
  try {
    const before=await inspect(current);
    expect(before.items.join(' ')).toMatch(/Settings/);
    expect(before.items.join(' ')).toMatch(/Terminal.*Build/);
    expect(before.items.join(' ')).toMatch(/Approval.*Review/);
    expect(before.items.join(' ')).toMatch(/Job.*compile/);
    expect(JSON.stringify(before)).not.toMatch(/secret|private/);
    expect(before.blocked).toBe(false);
    expect((await inspect(current)).token).toBe(before.token);
    dirty=false;
    expect((await inspect(current)).token).not.toBe(before.token);
    expect(read.mock.calls.some(([,path])=>path==='/terminals?session_id=a')).toBe(true);
  } finally {stop();}
});

it('never treats an inaccessible inspection or a busy editor as a clean restart',async()=>{
  const inspect=restartInspection();
  const stop=registerRestartGuard('settings',()=> 'busy');
  const current=()=>({owner:'me',active:['agistack.dev-workspace'],readChat:undefined,guard:'owner',
    notices:[],risks:[],locale:'en',read:async()=>{throw Error('private');}});
  try {
    const report=await inspect(current);
    expect(report.blocked).toBe(true);
    expect(report.items.join(' ')).toMatch(/Settings/);
    expect(JSON.stringify(report)).not.toContain('private');
  } finally {stop();}
});

it('distinguishes a saved draft from a local attachment or unconfirmed approval without disclosing either',async()=>{
  const {updateRecoveryRisk}=await import('./desktopRestart');
  const inspect=restartInspection();
  const current=()=>({owner:'me',active:['agistack.agent-runtime'],guard:'owner',
    readChat:emptyChat,notices:[],risks:[],locale:'en',read:async()=>[]});
  function emptyChat(){return {sessionSummaries:{},sessions:[],sessionStatusById:{}};}
  const saved={draft:'private text',operations:[]};
  updateRecoveryRisk('me','a',saved);
  expect((await inspect(current)).items).toEqual([]);
  updateRecoveryRisk('me','a',{...saved,edit:{revision:'x',attachmentIds:['local-private']},
    operations:[{kind:'approval',id:'private-receipt'}]});
  const report=await inspect(current);
  expect(report.items.join(' ')).toMatch(/attachment/i);
  expect(report.items.join(' ')).toMatch(/approval/i);
  expect(JSON.stringify(report)).not.toMatch(/private/i);
  expect((await inspect(()=>({...current(),owner:'you'}))).items).toEqual([]);
  updateRecoveryRisk('me','a',saved);
  expect((await inspect(current)).items).toEqual([]);
});

it('defers on an unread session catalog and refuses to reuse results across an identity change',async()=>{
  const inspect=restartInspection();
  let guard='me';
  const current=()=>({owner:guard,active:['agistack.agent-runtime'],guard,
    readChat:()=>undefined,notices:[],risks:[],locale:'en',read:async()=>[]});
  const initial=current();
  expect((await inspect(()=>initial)).blocked).toBe(true);
  const read=async()=>{guard='other'; return [];};
  await expect(inspect(()=>({...current(),active:['agistack.dev-workspace'],readChat:undefined,read})))
    .rejects.toThrow('Restart scope changed');
});

it('skips backend terminal/job probes for page-reload while still enforcing frontend guards and drafts', async () => {
  const { inspectPageReload } = await import('./desktopRestart');
  const read = vi.fn(async () => { throw Error('backend probe should not run on page-reload'); });
  let mode: 'ready' | 'dirty' | 'busy' = 'ready';
  const stop = registerRestartGuard('settings', () => mode);
  try {
    const clean = await inspectPageReload(() => ({
      owner: 'me',
      active: ['agistack.dev-workspace', 'agistack.orchestration', 'agistack.agent-runtime'],
      guard: 'g1',
      readChat: undefined,
      notices: [],
      risks: [],
      locale: 'en',
      read,
    }));
    expect(clean.blocked).toBe(false);
    expect(clean.items).toEqual([]);
    expect(read).not.toHaveBeenCalled();

    mode = 'dirty';
    const dirty = await inspectPageReload(() => ({
      owner: 'me',
      active: ['agistack.dev-workspace'],
      guard: 'g1',
      notices: [],
      risks: [],
      locale: 'en',
      read,
    }));
    expect(dirty.blocked).toBe(false);
    expect(dirty.items.join(' ')).toMatch(/Unsaved.*Settings/);
    expect(read).not.toHaveBeenCalled();

    mode = 'busy';
    const busy = await inspectPageReload(() => ({
      owner: 'me',
      active: ['agistack.dev-workspace'],
      guard: 'g1',
      notices: [],
      risks: [],
      locale: 'en',
      read,
    }));
    expect(busy.blocked).toBe(true);
    expect(busy.items.join(' ')).toMatch(/Settings/);
    expect(read).not.toHaveBeenCalled();
  } finally {
    stop();
  }
});

it('scans action_required notices from any plugin, reports active plugin tasks, and uses reload copy for page-reload', async () => {
  const { updateRecoveryRisk, restartInspection } = await import('./desktopRestart');
  const inspect = restartInspection();
  updateRecoveryRisk('me', 's1', {
    draft: '',
    edit: { revision: 'r1', attachmentIds: ['local-img-1'] },
    operations: [],
  });
  const readChat = () => ({ sessions: ['s1'], sessionSummaries: { s1: { title: 'Main' } }, sessionStatusById: {} });
  try {
    const report = await inspect(() => ({
      scope: 'page-reload',
      owner: 'me',
      active: ['agistack.agent-runtime', 'agistack.workflows'],
      guard: 'g1',
      readChat,
      notices: [{
        key: 'wf-approval',
        source: 'agistack.workflows',
        kind: 'action_required',
        title: 'Approve deploy step',
        sessionId: 's1',
      } as never],
      risks: [],
      activePluginTasks: ['agistack.workflows'],
      locale: 'en',
    }));
    expect(report.blocked).toBe(false);
    const joined = report.items.join(' | ');
    expect(joined).toMatch(/Approval.*Main/i);
    expect(joined).toMatch(/Plugin task.*workflows/i);
    expect(joined).toMatch(/Attachments to reselect after reload/i);
    expect(joined).not.toMatch(/after restart/i);
  } finally {
    updateRecoveryRisk('me', 's1', { draft: '', operations: [] });
  }
});


