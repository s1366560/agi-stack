import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ConsoleBatchModelsPanel } from './TeamConsoleOpsPanels';
import { draftBot, type BotClient } from './client';

afterEach(cleanup);

function setup(supported:boolean) {
  const bots = [
    {...draftBot(),id:'alpha',name:'Alpha',provider:'one',model:'a',reasoning:'high',version:4},
    {...draftBot(),id:'beta',name:'Beta',provider:'two',model:'b',reasoning:'high',version:7},
  ];
  const data = {bots,rooms:[],messages:[],tasks:[],revision:1};
  const batchModels = vi.fn(async () => ({updated:2,failed:0,results:bots.map(bot=>({bot_id:bot.id,ok:true}))}));
  const client = {
    capabilities:async()=>({batch_model_patch:supported,models:[{provider:'one',model:'a',name:'One',active:true}]}),
    batchModels,
    getLocale:()=>'en',
  } as unknown as BotClient;
  const ui = (rows = bots) => <ConsoleBatchModelsPanel data={{...data,bots:rows}} client={client}/>;
  const view = render(ui());
  return {batchModels, update:()=>view.rerender(ui([{...bots[0],version:5},bots[1]]))};
}

const choose = (label:string,value:string)=>fireEvent.change(screen.getByLabelText(label),{target:{value}});
const selectAll = async()=>{
  await screen.findByRole('option',{name:/One/});
  for(const name of [/Alpha/,/Beta/]) fireEvent.click(screen.getByRole('checkbox',{name}));
  return screen.getByRole('button',{name:/Apply to 2/});
};

it('keeps different models when only reasoning changes, and blocks empty or unchanged updates', async()=>{
  const {batchModels}=setup(true);
  const apply=await selectAll();
  expect(screen.getByText(/selected Bots only.*global default/i)).toBeInTheDocument();
  expect(apply).toBeDisabled();
  choose('Reasoning effort','high');
  expect(apply).toBeDisabled();
  choose('Reasoning effort','');
  await act(async()=>{fireEvent.click(apply);});
  expect(batchModels).toHaveBeenCalledWith({
    targets:[{bot_id:'alpha',version:4},{bot_id:'beta',version:7}],
    selection:{kind:'keep'},reasoning:'',
  });
});

it('requests explicit default models without clearing existing reasoning',async()=>{
  const {batchModels}=setup(true);
  const apply=await selectAll();
  choose('Target model','default');
  await act(async()=>{fireEvent.click(apply);});
  expect(batchModels).toHaveBeenCalledWith({
    targets:[{bot_id:'alpha',version:4},{bot_id:'beta',version:7}],selection:{kind:'default'},
  });
});

it('does not send partial patches or implicit resets to older hosts',async()=>{
  const {batchModels}=setup(false);
  const apply=await selectAll();
  choose('Reasoning effort','low');
  expect(apply).toBeDisabled();
  expect(within(screen.getByLabelText('Target model')).getByRole('option',{name:/System default/i})).toBeDisabled();
  choose('Target model','manual');
  expect(apply).toBeDisabled();
  expect(batchModels).not.toHaveBeenCalled();
});

it('requires reselecting a changed bot before applying a batch',async()=>{
  const {update,batchModels}=setup(true);
  const apply=await selectAll();
  choose('Reasoning effort','low');
  expect(apply).toBeEnabled();
  update();
  expect(apply).toBeDisabled();
  expect(batchModels).not.toHaveBeenCalled();
});
