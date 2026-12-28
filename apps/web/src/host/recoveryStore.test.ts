import { expect, it } from 'vitest';
import { recoveryStore } from './useRecoveryStore';

it('restores scoped drafts and deduplicates local receipts without overwriting new text', async () => {
  const first = recoveryStore('owner-a', 'agistack.bot', 'room');
  await first.saveDraft('first');
  await first.remember({ kind: 'send', id: '1', text: 'first' }, true);
  expect((await first.load()).draft).toBe('');
  await first.saveDraft('second');
  await first.remember({ kind: 'send', id: '1', text: 'first' }, true);
  const saved = await recoveryStore('owner-a', 'agistack.bot', 'room').load();
  expect(saved.operations).toHaveLength(1);
  expect(saved.draft).toBe('second');
  expect((await recoveryStore('owner-b', 'agistack.bot', 'room').load()).draft).toBe('');
  expect((await recoveryStore('owner-a', 'agistack.agent-runtime', 'room').load()).operations).toEqual([]);
  await first.forget('1');
  expect(await first.load()).toEqual({draft: 'second', operations: []});
});

it('fails closed without a verified principal', async () => {
  const guest = recoveryStore('', 'agistack.bot', 'room');
  await guest.saveDraft('private');
  expect((await guest.load()).draft).toBe('');
});

it('compares the submitted revision atomically even for identical text across windows', async () => {
  const first = recoveryStore('owner-a','agistack.bot','room:revision');
  const other = recoveryStore('owner-a','agistack.bot','room:revision');
  await first.saveDraft('same', {revision:'a'});
  await other.saveDraft('same', {revision:'b',selection:[1,2]});
  await first.remember({kind:'send',id:'s',text:'same'}, 'a');
  await first.clearDraft('a');
  await first.saveDraft('stale on blur', {revision:'a',focused:false}, 'a');
  expect(await first.load()).toMatchObject({draft:'same',edit:{revision:'b',selection:[1,2]}});
  await other.clearDraft('b');
  expect(await first.load()).toEqual({draft:'',operations:[{kind:'send',id:'s',text:'same'}]});
});

it('admits a single writer for the same empty queue and refuses stale withdrawals', async () => {
  const api = () => recoveryStore('A','agistack.agent-runtime','form:queue');
  const saved = await Promise.allSettled(['one','two'].map(id=>api().writeForm(id,{revision:id},'')));
  expect(saved.filter(r=>r.status==='fulfilled')).toHaveLength(1);
  const {draft} = await api().load();
  await expect(api().clearForm('other')).rejects.toThrow();
  expect((await api().load()).draft).toBe(draft);
  await api().clearForm(draft);
  expect((await api().load()).draft).toBe('');
});

it('takes no draft data from another owner when the principal changes',async()=>{
  const {draftAccess}=await import('./draftAccess');
  let user='one';
  const sdk={pluginId:'agistack.skills-rules',auth:{getPrincipal:()=>({tenant_id:'tenant',user_id:user})}} as unknown as import('@agistack/plugin-ui-sdk').PluginUiSdk;
  const old=draftAccess(sdk).open('new');
  await old.saveDraft('private',{revision:'a'});
  user='two';
  await expect(old.load()).rejects.toThrow();
  expect((await draftAccess(sdk).open('new').load()).draft).toBe('');
});

it('prevents an older form window from overwriting a newer draft on disk, including after further typing', async () => {
  const {draftAccess} = await import('./draftAccess');
  const {act, renderHook, waitFor} = await import('@testing-library/react');
  const {useDraftPort} = await import('@agistack/plugin-ui-sdk');
  const sdk = {pluginId:'agistack.skills-rules',auth:{getPrincipal:()=>({tenant_id:'work',user_id:'same'})}} as unknown as import('@agistack/plugin-ui-sdk').PluginUiSdk;
  const open = () => draftAccess(sdk).open('windows');
  await open().saveDraft('seed', {revision:'seed'});
  const other = open();
  const stale = renderHook(() => useDraftPort(other, 'windows'));
  await waitFor(() => expect(stale.result.current.value).toBe('seed'));
  await open().saveDraft('other window', {revision:'new'}, 'seed');
  await act(async () => {
    stale.result.current.setValue('stale response');
    stale.result.current.setValue('continue editing');
    await open().load();
  });
  expect(stale.result.current.value).toBe('continue editing');
  expect(stale.result.current.saved).toBe(false);
  expect(await open().load()).toMatchObject({draft:'other window',edit:{revision:'new'}});
  stale.unmount();
});

it('rejects a stale conditional empty write on the direct store without deleting a different edit',async()=>{
  const store=recoveryStore('tenant','agistack.bot','bot:direct');
  await store.saveDraft('keep',{revision:'current'});
  await expect(store.saveDraft('',undefined,'stale')).rejects.toThrow();
  expect((await store.load()).draft).toBe('keep');
  await store.saveDraft('',undefined,'current');
  expect((await store.load()).draft).toBe('');
});
