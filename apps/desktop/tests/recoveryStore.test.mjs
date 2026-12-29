import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import {localRecovery} from '../dist/recoveryStore.js';
import {PageRecovery} from '../dist/pageRecovery.js';

test('draft survives localhost port changes, filters secrets and rejects another account', async t => {
  const root = await mkdtemp(path.join(os.tmpdir(), 'agistack-desktop-qa-'));
  t.after(() => rm(root, {recursive:true,force:true}));
  const scope = JSON.stringify(['A','agistack.bot','room']);
  await localRecovery(root,'A',scope,{draft:'user words'});
  await localRecovery(root,'A',scope,{put:{id:'1',kind:'send',extra:'never stored'}});
  await assert.rejects(localRecovery(root,'B',scope));
  const saved = await localRecovery(root,'A',scope);
  assert.deepEqual(saved, {draft:'user words',operations:[{id:'1',kind:'send'}]});
  await localRecovery(root,'A',scope,{remove:'1'});
  assert.equal((await localRecovery(root,'A',scope)).operations.length,0);
});
test('three renderer failures in five minutes require explicit recovery', async () => {
  let now = 0;
  const tracker = new PageRecovery(()=>now);
  assert.deepEqual([tracker.canReload(),tracker.canReload(),tracker.canReload()],[true,true,false]);
  now = 300001;
  assert.equal(tracker.canReload(),true);
  const failures = [];
  tracker.watch(async () => { throw new Error('hidden'); },stage=>failures.push(stage));
  await Promise.resolve();
  assert.deepEqual(failures,['PAGE_FAILED']);
});

test('simultaneous draft and pending writes for one desktop conversation never clobber receipts', async t => {
  const root = await mkdtemp(path.join(os.tmpdir(), 'agistack-desktop-qa-'));
  t.after(() => rm(root, {recursive:true,force:true}));
  const key = JSON.stringify(['A', 'agistack.agent-runtime', 'session']);
  const operations = Array.from({length: 12}, (_, i) => ({id:String(i), kind:'send'}));
  await Promise.all([
    ...operations.map(put => localRecovery(root, 'A', key, {put})),
    localRecovery(root, 'A', key, {draft:'next prompt'}),
  ]);
  assert.deepEqual(await localRecovery(root, 'A', key), {draft:'next prompt', operations});
});

test('startup diagnostics accept only registered stages and bounded timing fields', async () => {
  const {stageSummary} = await import('../dist/pageRecovery.js');
  assert.equal(stageSummary('identity', 'ready', 56), 'identity ready 56ms');
  assert.equal(stageSummary('raw request', 'ready', 99), undefined);
  assert.equal(stageSummary('service', 'user message', 12), undefined);
  assert.equal(stageSummary('service', 'ready', -1), undefined);
});

test('newer identical drafts survive old receipts and form storage is scoped', async t => {
  const root = await mkdtemp(path.join(os.tmpdir(), 'agistack-edit-'));
  t.after(() => rm(root, {recursive:true,force:true}));
  const key = JSON.stringify(['A','agistack.agent-runtime','session']);
  await localRecovery(root,'A',key,{draft:'same',edit:{revision:'b',selection:[2,3],extra:'ignore'}});
  await localRecovery(root,'A',key,{put:{id:'a',kind:'send',text:'same'},clearMatchingDraft:'a'});
  assert.deepEqual((await localRecovery(root,'A',key)).edit,{revision:'b',selection:[2,3]});
  const form = JSON.stringify(['A','agistack.skills-rules','form:new']);
  await localRecovery(root,'A',form,{draft:'memo',edit:{revision:'a'}});
  await assert.rejects(localRecovery(root,'B',form));
  await assert.rejects(localRecovery(root,'A',form,{put:{id:'1',kind:'send'}}));
  await localRecovery(root,'A',form,{clearDraft:'a'});
  assert.equal((await localRecovery(root,'A',form)).draft,'');
});

test('approval recovery persists only the receipt identity and never consumes a matching draft', async t=>{
  const root=await mkdtemp(path.join(os.tmpdir(),'agistack-approval-'));
  t.after(()=>rm(root,{recursive:true,force:true}));
  const key=JSON.stringify(['A','agistack.agent-runtime','sid']);
  await localRecovery(root,'A',key,{draft:'leave intact',edit:{revision:'r'}});
  await localRecovery(root,'A',key,{put:{id:'pending',kind:'approval',turn:4,text:'sensitive answer',
    reply:'approval detail',decision:'accept',attachmentIds:['private']},clearMatchingDraft:'r'});
  assert.deepEqual(await localRecovery(root,'A',key),{draft:'leave intact',edit:{revision:'r'},
    operations:[{id:'pending',kind:'approval',turn:4}]});
});
