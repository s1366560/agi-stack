import { expect, it } from 'vitest';
import { sessionNames } from '@agistack/plugin-ui-sdk/session-names';

it('keeps names stable across ordering, metadata changes and locales', () => {
  const ids = Array.from({length:110},(_,i)=>'private-'+i);
  const rows = Object.fromEntries(ids.map(session_id => [session_id,{title:null,created_at_ms:123456}]));
  const name = sessionNames(ids,rows,'en');
  const updated = sessionNames([...ids].reverse(),{...rows,[ids[0]]:{...rows[ids[0]],title:' Custom ' }},'en');
  expect(new Set(ids.map(name)).size).toBe(ids.length);
  expect(updated(ids[0])).toEqual('Custom');
  expect(ids.slice(1).map(updated)).toEqual(ids.slice(1).map(name));
  expect(name(null)).toBe('New chat');
  expect(sessionNames(ids,rows,'zh-CN')(ids[0])).toMatch(/^新对话/);
});

it('handles missing summaries and ID placeholders without revealing identifiers', () => {
  const ids = ['privateA','privateB','privateC','privateD'];
  const name = sessionNames(ids,{privateA:{title:'  ',created_at_ms:0},privateC:{title:' privateC ',created_at_ms:NaN}},'en');
  expect(ids.map(name)).toEqual(['New chat 1','New chat 2','New chat 3','New chat 4']);
});
