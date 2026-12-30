import { expect, it, vi } from 'vitest';
import { FileReview } from './fileReview';

it('keeps only opaque file versions and serializes a revert across two documents',()=>{
  const shared=new FileReview();
  const a=new AbortController(), b=new AbortController();
  const tab=shared.bind(a.signal), page=shared.bind(b.signal);
  const version='a'.repeat(64);
  const read=()=>page.snapshot('session',1);
  const before=read();
  const notify=vi.fn();
  tab.subscribe(notify);
  expect(tab.execute({epoch:before.epoch,action:'select',version:'/secret/path'},read())).toBe(false);
  expect(page.execute({epoch:before.epoch,action:'select',version},read())).toBe(true);
  expect(notify).toHaveBeenCalledOnce();
  expect(tab.snapshot('session',1)).toMatchObject({version});
  const args={epoch:read().epoch,action:'begin',version};
  expect(page.execute(args,read())).toBe(true);
  expect(tab.execute(args,read())).toBe(false);
  expect(tab.execute({...args,action:'reverted'},read())).toBe(false);
  b.abort();
  expect(tab.snapshot('session',1).action).toBe('uncertain');
  const next=tab.snapshot('other',1);
  expect(next.version).toBeUndefined();
  expect(tab.execute({...args,action:'select'},next)).toBe(false);
  expect(tab.snapshot('other',2).epoch).not.toBe(next.epoch);
});

it('shares completion without copying a path or the contents and ignores stale checks',()=>{
  const shared=new FileReview();
  const one=shared.bind(new AbortController().signal);
  const two=shared.bind(new AbortController().signal);
  const read=()=>one.snapshot('A',7);
  const first=read();
  const args={epoch:first.epoch,version:'b'.repeat(64)};
  expect(one.execute({...args,action:'begin'},read())).toBe(true);
  expect(one.execute({...args,action:'reverted',path:'/private'},read())).toBe(true);
  expect(two.snapshot('A',7).action).toBe('reverted');
  expect(JSON.stringify(read())).not.toContain('/private');
  expect(two.execute({...args,action:'select'},read())).toBe(false);
});

it('rejects writes from read-only projections and unlocks an uncertain write only after a new check',()=>{
  const files=new FileReview();
  const frame=files.bind(new AbortController().signal);
  const args={version:'b'.repeat(64),action:'begin'};
  const readOnly=frame.snapshot('A',7,false);
  expect(frame.execute({...args,epoch:readOnly.epoch},readOnly)).toBe(false);
  const current=()=>frame.snapshot('A',7,true);
  const attempt={...args,epoch:current().epoch};
  expect(frame.execute(attempt,current())).toBe(true);
  expect(frame.execute({...attempt,action:'uncertain'},current())).toBe(true);
  expect(frame.execute({...attempt,epoch:current().epoch},current())).toBe(false);
  expect(frame.execute({action:'select',version:'a'.repeat(64),epoch:current().epoch},current())).toBe(true);
  expect(current()).toMatchObject({version:'a'.repeat(64),action:'uncertain'});
  expect(frame.execute({...attempt,action:'checked'},current())).toBe(false);
  expect(frame.execute({action:'checked',epoch:current().epoch},current())).toBe(true);
  expect(frame.execute({...attempt,epoch:current().epoch},current())).toBe(true);
});
