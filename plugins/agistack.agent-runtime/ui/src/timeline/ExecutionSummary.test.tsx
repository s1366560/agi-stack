import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { UiSurfaceProvider, type UiSurface } from '@agistack/plugin-ui-sdk';
import { en, zhCN } from '../locale';
import type { TimelineToolItem } from './timelineExtractors';
import { SpecializedToolRow } from './ToolViews';
import { summarizeProcess } from './executionSummary';

function step(overrides: Partial<TimelineToolItem> = {}): TimelineToolItem {
  return {
    callId:'outer', turn:1, step:3, name:'run_code', category:'code', status:'succeeded', isError:false,
    rawArguments:JSON.stringify({source:'private source',allowed_tools:['read','write'],input:{secret:'private'}}),
    outputPreview:'private output', subCalls:[], ...overrides,
  };
}

function surface(locale: 'zh-CN'|'en'):UiSurface {
  const dictionary: Record<string,string> = locale === 'zh-CN' ? zhCN : en;
  return {
    i18n:{locale, t:(key, params) => Object.entries(params ?? {}).reduce(
      (text,[key,value]) => text.replaceAll('{' + key + '}',String(value)), dictionary[key] ?? key),
    formatDuration: String, formatRelativeTime: String},
    Outlet:({children,fallback})=>children ?? fallback ?? null,
  };
}

function mount(tool:TimelineToolItem,locale:'zh-CN'|'en'='en', open?:()=>void) {
  return render(<UiSurfaceProvider value={surface(locale)}>
    <SpecializedToolRow tool={tool} onOpenFile={open}/>
  </UiSurfaceProvider>);
}

afterEach(cleanup);

it('shows recorded progress and the first failed step, keeps source and output behind deliberate clicks',()=>{
  const subCalls=Array.from({length:23},(_,index)=>step({
    callId:'s'+index, name:index===21?'grep':'read', category:'read', status:index===21?'failed':'succeeded',
    isError:index===21,rawArguments:'{}',outputPreview:'private step output',
  }));
  const {container}=mount(step({subCalls}));
  const toggle=screen.getByRole('button',{expanded:false});
  expect(container).toHaveTextContent('22 completed');
  expect(container).toHaveTextContent('Step 22 failed');
  expect(container).toHaveTextContent('grep');
  expect(container).toHaveTextContent('Session tools');
  expect(toggle).toHaveAccessibleDescription(/Step 22 failed/);
  expect(container).not.toHaveTextContent('private');
  fireEvent.click(toggle);
  expect(screen.getByTestId('timeline-tool-s21')).toBeInTheDocument();
  expect(container).not.toHaveTextContent('private');
  fireEvent.click(screen.getByRole('button',{name:'Source code'}));
  expect(container).toHaveTextContent('private source');
  fireEvent.click(screen.getByRole('button',{name:'Execution output'}));
  expect(container).toHaveTextContent('private output');
  fireEvent.click(toggle);
  expect(container).not.toHaveTextContent('private');
});

it('shows a desktop execution failure with its consent scope and no per-step retry',()=>{
  const {container}=mount(step({name:'cua_run_code',category:'code',rawArguments:'{"code":"private desktop text"}',
    status:'failed',isError:true}),'zh-CN');
  expect(container).toHaveTextContent('电脑控制');
  expect(container).toHaveTextContent('按应用授权');
  expect(container).toHaveTextContent('执行失败');
  expect(container).not.toHaveTextContent(/private|会话工具|结果待核实|重试/);
  expect(screen.getAllByRole('button')).toHaveLength(1);
});

it('does not claim requested permissions as granted or leak code while arguments stream',()=>{
  const {container}=mount(step({status:'preparing',rawArguments:'{"source":"private code',card:{
    name:'run_code',status:'running',turn:1,step:3,call_id:'outer',is_error:false,
    view:{card:'generic',title:'private header',summary:'private detail'},
  }}));
  expect(container).toHaveTextContent('Preparing');
  expect(container).not.toHaveTextContent(/private|write|completed/);
});

it('keeps file navigation out of the disclosure and leaves IME and repeated keys alone',()=>{
  const open=vi.fn();
  const {container}=mount(step({name:'read',category:'read',rawArguments:'{"path":"a.ts"}'}),'en',open);
  const header=screen.getByRole('button',{expanded:false});
  expect(within(header).queryByRole('button')).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'a.ts'}));
  expect(open).toHaveBeenCalledWith('a.ts',undefined);
  for(const opts of [{isComposing:true},{keyCode:229},{repeat:true}]) {
    fireEvent.keyDown(header,{key:'Enter',...opts});
    expect(header).toHaveAttribute('aria-expanded','false');
  }
  fireEvent.keyDown(header,{key:' '});
  expect(header).toHaveAttribute('aria-expanded','true');
  expect(document.getElementById(header.getAttribute('aria-controls')!)).toBeInTheDocument();
  fireEvent.keyDown(header,{key:'Enter'});
  expect(header).toHaveAttribute('aria-expanded','false');
  expect(container).not.toHaveTextContent('private');
});

it('keeps a file name visible without a dead open action if workspace access is missing',()=>{
  const {container}=mount(step({name:'read',category:'read',rawArguments:'{"path":"a.ts"}'}));
  expect(container).toHaveTextContent('a.ts');
  expect(screen.getAllByRole('button')).toHaveLength(1);
});

it('includes a nested write error in the step summary and expanded list',()=>{
  const {container}=mount(step({status:'failed',isError:true,
    subCalls:[
      step({name:'read',category:'read',rawArguments:'{}'}),
      step({name:'write',category:'write',status:'failed',isError:true,rawArguments:'{}'}),
    ]}));
  expect(container).toHaveTextContent('1 completed');
  expect(container).toHaveTextContent('Step 2 failed · write');
  fireEvent.click(screen.getByRole('button',{expanded:false}));
  expect(container).toHaveTextContent('File write · write');
  expect(container).not.toHaveTextContent(/outcome unconfirmed|retry/i);
});

it('reviews edits in their own project and does not send a missing review to a file opener', () => {
  const tool = step({name:'edit',category:'edit',rawArguments:'{"path":"same.ts","folder_root":"/second"}'});
  const open = vi.fn();
  const review = vi.fn();
  const row = (available:boolean) => <UiSurfaceProvider value={surface('en')}>
    <SpecializedToolRow tool={tool} onOpenFile={open} onOpenChanges={available ? review : undefined}/>
  </UiSurfaceProvider>;
  const {container,rerender} = render(row(true));
  fireEvent.click(screen.getByRole('button',{name:'same.ts'}));
  expect(review).toHaveBeenCalledExactlyOnceWith('same.ts','/second');
  expect(open).not.toHaveBeenCalled();
  rerender(row(false));
  expect(container).toHaveTextContent('same.ts');
  expect(screen.queryByRole('button',{name:'same.ts'})).toBeNull();
});

it('S06 distinguishes the outer bash receipt from timeout and process exit',()=>{
  const {container}=mount(step({
    name:'bash',category:'commands',rawArguments:'{}',
    outputPreview:JSON.stringify({timed_out:true,exit_code:124,stderr:'private event'}),
  }));
  expect(container).toHaveTextContent('Tool returned');
  expect(container).toHaveTextContent('Process timed out');
  expect(container).toHaveTextContent('exit code 124');
  expect(container).not.toHaveTextContent('private event');
});

it('S05 exposes a policy rejection without inferring whether it was expected',()=>{
  const {container}=mount(step({
    name:'write',category:'write',isError:true,status:'failed',resultCode:'FS_PERMISSION_DENIED',rawArguments:'{}',
  }));
  expect(container).toHaveTextContent('Blocked by policy');
  expect(container).not.toHaveTextContent('Delivered');
});

it('does not infer a timeout or sandbox denial from stderr',()=>{
  const {container}=mount(step({
    name:'bash',category:'commands',rawArguments:'{}',
    outputPreview:JSON.stringify({exit_code:0,timed_out:false,stderr:'Process timed out, policy_denied'}),
  }));
  expect(container).not.toHaveTextContent('Process timed out');
  expect(container).not.toHaveTextContent('Blocked by policy');
});

it('counts caught CUA failures from legacy receipts without exposing the command or output', () => {
  const {container} = mount(step({name:'cua_run_code', outputPreview:JSON.stringify({
    output:'private', tool_records:[{is_error:false},{is_error:true},{is_error:true}],
  })}));
  expect(container).toHaveTextContent('Partial failure');
  expect(container).toHaveTextContent('1 completed');
  expect(container).toHaveTextContent('2 failed');
  expect(container).not.toHaveTextContent(/private|Completed/);
});

it('keeps skipped batch entries separate from attempted failures', () => {
  const {container} = mount(step({subCalls:[
    step({name:'read', status:'failed', isError:true}),
    step({name:'write', status:'failed', isError:true, resultCode:'TOOL_BATCH_SKIPPED'}),
  ]}));
  expect(container).toHaveTextContent('Step 1 failed');
  expect(container).toHaveTextContent('1 skipped');
  expect(container).not.toHaveTextContent('2 failed');
});

it('reads aggregate desktop counts when individual records are absent', () => {
  const {container} = mount(step({name:'cua_run_code', outputPreview:JSON.stringify({
    execution:{status:'partial_failure',total:7,succeeded:4,failed:3}, output:'private',
  })}));
  expect(container).toHaveTextContent('Partial failure');
  expect(container).toHaveTextContent('4 completed');
  expect(container).toHaveTextContent('3 failed');
  expect(container).not.toHaveTextContent('private');
});

it('does not name a skipped batch sibling as the failed tool', () => {
  const omitted = step({name:'write',status:'failed',isError:true,resultCode:'TOOL_BATCH_SKIPPED'});
  const failed = step({name:'read',status:'failed',isError:true});
  const t = surface('en').i18n.t;
  expect(summarizeProcess([omitted, failed], undefined, t)).toBe('read · Execution failed · 1 skipped');
  expect(summarizeProcess([omitted], undefined, t)).toBe('1 skipped');
});
