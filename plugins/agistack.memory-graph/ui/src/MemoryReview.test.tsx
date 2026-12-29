import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { MemoryGraphPanel } from './MemoryGraphPanel';
import { memoryTestSdk } from './memoryTestSdk';

afterEach(cleanup);
it('starts with search, loads graph only on demand, preserves drafts and removes write paths on revocation',async()=>{
  const fetch=vi.fn(async(path:string)=>path.startsWith('/graph') ? {nodes:[],edges:[]} : []);
  const {sdk,setScope}=memoryTestSdk('agistack.memory-graph',{fetch,scope:{sessionId:'session'}});
  render(<MemoryGraphPanel sdk={sdk}/>);
  await screen.findByText('No memories recorded yet.');
  expect(screen.getByRole('searchbox')).toBeVisible();
  expect(screen.queryByLabelText('Title')).toBeNull();
  expect(fetch.mock.calls.map(([path])=>path)).toEqual(['/memories']);
  const button=screen.getByRole('button',{name:'New memory'});
  fireEvent.click(button);
  fireEvent.change(screen.getByLabelText('Title'),{target:{value:'keep me'}});
  fireEvent.click(button);
  expect(screen.queryByLabelText('Title')).toBeNull();
  fireEvent.click(button);
  expect(screen.getByLabelText('Title')).toHaveValue('keep me');
  fireEvent.click(screen.getByRole('button',{name:'Knowledge Graph'}));
  await screen.findByText('No graph entities yet.');
  sdk.auth.getPrincipal=()=>null;
  await act(async()=>setScope({capabilityGeneration:1}));
  expect(screen.queryByDisplayValue('keep me')).toBeNull();
  expect(screen.queryByRole('button',{name:'New memory'})).toBeNull();
  expect(screen.queryByText(/Distill Active Session/)).toBeNull();
});

it('shows the authorized model and destination before sending one explicit command from a linked review',async()=>{
  const execute=vi.fn(async(name:string)=> name==='memory.model' ? {provider:'demo',model:'agent'}
    : {session_id:'one',memories_saved:1,graph_edges_upserted:2,latency_ms:3});
  const {sdk}=memoryTestSdk('agistack.memory-graph',{fetch:async()=>[],scope:{
    sessionId:'one',memoryReview:{phase:'idle',canReview:true,reviewing:true,canReturn:true}},
    commands:{available:()=>true,execute:execute as import('@agistack/plugin-ui-sdk').PluginUiSdk['commands']['execute']}});
  render(<MemoryGraphPanel sdk={sdk}/>);
  await screen.findByText(/demo.*agent/);
  expect(screen.getByText(/one/)).toBeVisible();
  expect(execute).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole('button',{name:'Distill Active Session'}));
  await screen.findByText(/Distilled 1 memories/);
  await waitFor(()=>expect(execute.mock.calls.map(([key])=>key)).toEqual(['memory.model','memory.submit','memory.model']));
  await screen.findByText(/demo.*agent/);
});
