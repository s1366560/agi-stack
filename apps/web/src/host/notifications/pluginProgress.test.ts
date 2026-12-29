import { expect, it, vi } from 'vitest';
import { PluginProgress } from './pluginProgress';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';

const running:PluginTaskDto={id:'task-a',plugin_id:'/private/build',kind:'install',spec:'/private/build',status:'running',
  progress:37,stage:'extract',created_at_ms:1,started_at_ms:1,finished_at_ms:null,error:null,lines:[],needs_restart:false,needs_reload:false};

it('locks across views before the reply and follows the original task after the host resolves its ID',()=>{
  const feed=new PluginProgress();
  const notify=vi.fn();
  const stop=feed.subscribe(notify);
  const release=feed.reserve('agistack.demo',running.spec);
  expect(release).toBeDefined();
  expect(feed.reserve('agistack.demo','agistack.demo@1')).toBeUndefined();
  feed.accept([running],false);
  release!();
  expect(feed.lookup('agistack.demo')?.progress).toBe(37);
  expect(feed.reserve('agistack.demo',running.spec)).toBeUndefined();
  feed.accept([{...running,plugin_id:'agistack.demo',progress:68}],true);
  expect(feed.lookup('agistack.demo')?.progress).toBe(68);
  feed.accept([{...running,plugin_id:'agistack.demo',status:'done',progress:100}],true);
  expect(feed.lookup('agistack.demo')).toBeUndefined();
  expect(feed.receipt('task-a')?.status).toBe('done');
  feed.accept([running],false);
  expect(feed.lookup('agistack.demo')).toBeUndefined();
  expect(notify).toHaveBeenCalled();
  stop();
});

it('does not mistake a lost receipt or an unrelated update for success',()=>{
  const feed=new PluginProgress();
  feed.accept([{...running,plugin_id:'demo'}],true);
  feed.accept([{...running,plugin_id:'demo',kind:'update',id:'b'}],true);
  expect(feed.receipt('task-a')).toBeUndefined();
  expect(feed.lookup('demo')?.id).toBe('b');
  expect(feed.reserve('demo','demo')).toBeUndefined();
});

it('applyEvent accepts monotonic SSE progress and ignores out-of-order regressions', () => {
  const feed = new PluginProgress();
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'pending', progress: 0 })).toBe(true);
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'running', progress: 40, lines: ['a', 'b'] })).toBe(true);
  // Out-of-order older progress or pending regression must be ignored.
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'pending', progress: 0 })).toBe(false);
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'running', progress: 20, lines: ['a'] })).toBe(false);
  expect(feed.receipt('task-a')?.progress).toBe(40);
  // Terminal state wins and blocks subsequent late running events.
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'done', progress: 100 })).toBe(true);
  expect(feed.applyEvent({ ...running, plugin_id: 'demo', status: 'running', progress: 99 })).toBe(false);
  expect(feed.receipt('task-a')?.status).toBe('done');
});
