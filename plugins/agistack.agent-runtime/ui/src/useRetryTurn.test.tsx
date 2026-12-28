import { act,cleanup,fireEvent,render,screen } from '@testing-library/react';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { afterEach,expect,it,vi } from 'vitest';
import { useRetryTurn } from './useRetryTurn';

afterEach(cleanup);

it('keeps an unknown write bound to the original session and only queries its operation', async()=>{
  const fetch=vi.fn(async (path:string,init?:RequestInit)=>{
    if (path.includes('/sessions/A/')) throw Error('reply lost');
    if (init?.method==='POST') {
      const body=JSON.parse(String(init.body));
      return {session_id:'B',operation_id:body.operation_id,status:'completed'};
    }
    throw Error('offline');
  });
  const {sdk}=createTestUiSdk('agistack.agent-runtime',{fetch});
  function View({session}:{session:string}) {
    const action=useRetryTurn(sdk,session,10,3,null,false,false);
    return <>
      <button disabled={!action.retry} onClick={()=>action.retry?.('old prompt',['image'])}>Run</button>
      <button disabled={!action.rewrite} onClick={()=>action.rewrite?.('old answer')}>Rewrite</button>
      {action.notice}
    </>;
  }
  const view=render(<View session="A"/>);
  await act(async()=>fireEvent.click(screen.getByText('Run')));
  const [path,init]=fetch.mock.calls[0];
  const body=JSON.parse(String(init?.body));
  expect(path).toContain('intent=retry');
  expect(body.attachment_ids).toEqual(['image']);
  view.rerender(<View session="B"/>);
  await act(async()=>fireEvent.click(screen.getByText('Rewrite')));
  expect(fetch.mock.calls[2][0]).toContain('intent=rewrite');
  expect(JSON.parse(String(fetch.mock.calls[2][1]?.body)).message).toContain('old answer');
  view.rerender(<View session="A"/>);
  expect(screen.getByText('Run').hasAttribute('disabled')).toBe(true);
  await act(async()=>fireEvent.click(screen.getByText('Check receipt')));
  expect(fetch.mock.calls.at(-1)?.[0]).toBe('/operations/'+body.operation_id+'?session_id=A');
  expect(fetch.mock.calls.filter(([,init])=>init?.method==='POST')).toHaveLength(2);
});
