import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { BotMemoryReceipt } from '@agistack/bot-contracts/generated/BotMemoryReceipt';
import type { BotMemory } from '@agistack/bot-contracts/generated/BotMemory';
import { MemoryModal } from './MemoryModal';
import { draftBot } from './client';

afterEach(cleanup);

const alpha = {...draftBot(),id:'alpha',name:'Alpha'};
const beta = {...draftBot(),id:'beta',name:'Beta'};
const clientFor = (rows:BotMemory[]=[]) => ({
  memoriesByScope:vi.fn(async()=>rows),
  controlMemory:vi.fn<()=>Promise<BotMemoryReceipt>>(),
  memoryJournal:vi.fn(async()=>[]),
  undoMemory:vi.fn(),
  getLocale:()=>'en',
});

const click = (name:string) => fireEvent.click(screen.getByRole('button',{name}));
const text = () => screen.getByLabelText('Memory text');
const topic = () => screen.getByLabelText('Memory topic');
const type = (field:HTMLElement, value:string) => fireEvent.change(field,{target:{value}});

it('keeps Bot, team and subject drafts separate and only clears the submitted snapshot',async()=>{
  const client = clientFor();
  let done!:(r:BotMemoryReceipt)=>void;
  client.controlMemory.mockImplementationOnce(()=>new Promise(resolve=>{done=resolve;}));
  const modal = (bot:typeof alpha,open=true) =>
    <MemoryModal bot={bot} client={client} open={open} onClose={vi.fn()}/>;
  const view=render(modal(alpha));
  await screen.findByText('No memories yet');
  type(text(),'private');
  type(topic(),'private topic');
  click('Team');
  expect(text()).toHaveValue('');
  expect(topic()).toHaveValue('');
  expect(screen.getByRole('button',{name:'Add to team'})).toBeDisabled();
  type(text(),'team');
  type(topic(),'team topic');
  click('Bot');
  expect(text()).toHaveValue('private');
  expect(topic()).toHaveValue('private topic');
  expect(client.controlMemory).not.toHaveBeenCalled();
  click('Add to Alpha');
  expect(client.controlMemory).toHaveBeenCalledWith(expect.objectContaining({
    scope:'bot',scope_id:'alpha',text:'private',topic:'private topic',
  }));
  type(text(),'new private');
  click('Team');
  expect(text()).toHaveValue('team');
  expect(topic()).toHaveValue('team topic');
  await act(async()=>done({id:'one',status:'saved',version:1}));
  expect(text()).toHaveValue('team');
  click('Bot');
  expect(text()).toHaveValue('new private');
  view.rerender(modal(alpha,false));
  view.rerender(modal(beta));
  expect(text()).toHaveValue('');
  expect(topic()).toHaveValue('');
  view.rerender(modal(alpha));
  expect(text()).toHaveValue('new private');
  expect(client.controlMemory).toHaveBeenCalledTimes(1);
  await screen.findByText('No memories yet');
});

it('does not carry an armed dismissal or an edit across memory scopes',async()=>{
  const row:BotMemory = {id:'one',text:'original',version:1,state:'saved',
    source:'setting',conversation_id:'bot:alpha',updated_at:1};
  const client=clientFor([row,{...row,id:'two',text:'suggestion',state:'pending'}]);
  render(<MemoryModal bot={alpha} client={client} onClose={vi.fn()}/>);
  await screen.findByText('original');
  click('Dismiss');
  expect(screen.getByText(/cannot be undone/)).toBeVisible();
  click('Team');
  await screen.findByText('original');
  expect(screen.queryByRole('button',{name:'Confirm removal'})).toBeNull();
  click('Edit');
  type(screen.getByLabelText('Edit memory text'),'team draft');
  click('Bot');
  await screen.findByText('original');
  expect(screen.queryByLabelText('Edit memory text')).toBeNull();
  click('Team');
  expect(await screen.findByLabelText('Edit memory text')).toHaveValue('team draft');
  expect(client.controlMemory).not.toHaveBeenCalled();
});

it('preserves a stale edit for comparison and blocks another keyboard submission', async () => {
  const entry: BotMemory = {
    id: 'one', text: 'first', version: 1, state: 'saved', source: 'setting',
    conversation_id: 'bot:alpha', updated_at: 1,
  };
  const client = clientFor([entry]);
  render(<MemoryModal bot={alpha} client={client} onClose={vi.fn()} />);
  await screen.findByText('first');
  click('Edit');
  type(screen.getByLabelText('Edit memory text'), 'my draft');
  client.memoriesByScope.mockResolvedValueOnce([{ ...entry, version: 2, text: 'external change' }]);
  client.controlMemory.mockRejectedValueOnce({ status: 409 });
  click('Save');
  await screen.findByText(/external change/);
  const editor = screen.getByLabelText('Edit memory text');
  expect(editor).toHaveValue('my draft');
  expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
  fireEvent.keyDown(editor, { key: 'Enter', ctrlKey: true });
  expect(client.controlMemory).toHaveBeenCalledTimes(1);
});

it('drops private and shared drafts when the workspace loses access', async () => {
  const client = clientFor();
  render(<MemoryModal bot={alpha} client={client} onClose={vi.fn()} />);
  await screen.findByText('No memories yet');
  type(text(), 'private draft');
  click('Team');
  await screen.findByText('No memories yet');
  type(text(), 'team draft');
  client.memoriesByScope.mockRejectedValueOnce({ status: 403 });
  click('Bot');
  await screen.findByRole('alert');
  expect(text()).toHaveValue('');
  click('Team');
  await screen.findByText('No memories yet');
  expect(text()).toHaveValue('');
  expect(client.controlMemory).not.toHaveBeenCalled();
});
