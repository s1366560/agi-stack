import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { UiSurfaceProvider, type UiSurface } from '@agistack/plugin-ui-sdk';
import { en, zhCN } from '../locale';
import type { TimelineToolItem } from './timelineExtractors';
import { SpecializedToolRow } from './ToolViews';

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

it('separates desktop consent and unconfirmed writes from recorded failures and exposes no retry',()=>{
  const {container}=mount(step({name:'cua_run_code',category:'code',rawArguments:'{"code":"private desktop text"}',
    unknownOutcome:true,status:'failed',isError:true}),'zh-CN');
  expect(container).toHaveTextContent('电脑控制');
  expect(container).toHaveTextContent('按应用授权');
  expect(container).toHaveTextContent('结果待核实');
  expect(container).not.toHaveTextContent(/private|会话工具|执行失败|重试/);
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

it('does not call an unconfirmed write a failed action even if it returned an error',()=>{
  const {container}=mount(step({status:'failed',isError:true,unknownOutcome:true,
    subCalls:[
      step({name:'read',category:'read',rawArguments:'{}'}),
      step({name:'write',category:'write',unknownOutcome:true,status:'failed',isError:true,rawArguments:'{}'}),
    ]}));
  expect(container).toHaveTextContent('1 completed');
  expect(container).toHaveTextContent('Outcome unconfirmed');
  expect(container).not.toHaveTextContent(/failed|write/);
  fireEvent.click(screen.getByRole('button',{expanded:false}));
  expect(container).not.toHaveTextContent(/failed|retry/i);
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
