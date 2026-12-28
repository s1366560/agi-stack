import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { localeRuntime } from '@/i18n/localeRuntime';
import { agentSurface } from './frame/agentSurface';
import { useRecentSessions } from './useRecentSessions';

const locale = localeRuntime.getSnapshot().active;
afterEach(() => { cleanup(); localeRuntime.setLocale(locale); });

it('resolves recent names only from the authorized page and follows live titles, locale and removal', () => {
  const chat = agentSurface(()=>null)!;
  const abort = new AbortController();
  chat.connect(()=>{},abort.signal);
  const first='private-a',second='private-b';
  const publish = (sessions:string[],title?:string) => chat.sessions({sessions,sessionSummaries:{
    [first]:{created_at_ms:12,title},[second]:{created_at_ms:12},
  }});
  localeRuntime.setLocale('en');
  publish([first,second]);
  const {result,rerender} = renderHook(({active,open}) => useRecentSessions(chat,active,open),
    {initialProps:{active:first,open:false}});
  expect(result.current).toEqual([]);
  rerender({active:second,open:true});
  expect(result.current.map(({id})=>id)).toEqual([second,first]);
  const [a,b]=result.current;
  expect(a.title).toMatch(/^New chat/);
  expect(a.title).not.toBe(b.title);
  act(()=>publish([second,first],'Manual title'));
  expect(result.current[0].title).toBe(a.title);
  expect(result.current[1].title).toBe('Manual title');
  act(()=>localeRuntime.setLocale('zh-CN'));
  expect(result.current[0].title).toMatch(/^新对话/);
  act(()=>publish([first],'Manual title'));
  expect(result.current).toEqual([{id:first,title:'Manual title'}]);
  act(()=>abort.abort());
  expect(result.current).toEqual([]);
});
