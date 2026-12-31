import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ResumeTurn, TurnProgress } from './ResumeTurn';

afterEach(cleanup);

it('resumes the verified revision without sending the prompt again', async () => {
  const fetch = vi.fn().mockResolvedValueOnce({
    operation_id:'o1', session_id:'s1', revision:4, status:'failed',
    failure:{code:'FIRST_TOKEN_TIMEOUT', actions:['resume']},
  }).mockResolvedValueOnce({operation_id:'child',session_id:'s1',status:'completed'});
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} />);
  fireEvent.click(await screen.findByText('Continue'));
  await screen.findByText('Completed');
  expect(fetch.mock.calls[1][0]).toBe('/operations/o1/review?action=resume');
  expect(JSON.parse(fetch.mock.calls[1][1].body)).toEqual({
    session_id:'s1', expected_revision:4, request_id:expect.any(String),
  });
});

it('follows a committed successor when the response was lost', async () => {
  const fetch = vi.fn()
    .mockResolvedValueOnce({operation_id:'o1', session_id:'s1', status:'failed', successor_id:'o2'})
    .mockResolvedValueOnce({operation_id:'o2', session_id:'s1', status:'completed'});
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} />);
  await screen.findByText('Completed');
  expect(fetch.mock.calls[1]).toEqual(['/operations/o2?session_id=s1']);
});

it('does not trust a successor that belongs to a different session', async () => {
  const fetch = vi.fn()
    .mockResolvedValueOnce({operation_id:'o1', session_id:'s1', status:'failed', successor_id:'o2'})
    .mockResolvedValueOnce({operation_id:'o2', session_id:'s2', status:'completed'});
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} />);
  await screen.findByText(/Check progress/);
  expect(screen.queryByText('Completed')).not.toBeInTheDocument();
});

it('keeps the parent resume action when a reserved successor never started', async () => {
  const fetch = vi.fn().mockResolvedValueOnce({
    operation_id:'o1', session_id:'s1', revision:4, status:'failed', successor_id:'o2',
    failure:{code:'FIRST_TOKEN_TIMEOUT',actions:['resume']},
  }).mockResolvedValueOnce({operation_id:'o2',session_id:'s1',status:'completed'});
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} />);
  fireEvent.click(await screen.findByText('Continue'));
  await screen.findByText('Completed');
  expect(fetch.mock.calls.map(([path])=>path)).toEqual([
    '/operations/o1?session_id=s1','/operations/o1/review?action=resume',
  ]);
});

it('keeps progress inline and never exposes raw failure codes in a checkpoint', async () => {
  const fetch = vi.fn().mockResolvedValueOnce({operation_id:'o1',session_id:'s1',revision:4,status:'failed',
    failure:{code:'PARTIAL_RESPONSE',actions:['resume']}});
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} />);
  await screen.findByText('Confirm regeneration');
  expect(screen.queryByText(/PARTIAL_RESPONSE/)).toBeNull();
  expect(document.querySelector('.turn-terminal-notice')).toBeNull();
});

it('rechecks desktop access on focus and waits for explicit confirmation', async () => {
  const receipt = {operation_id:'o1', session_id:'s1', revision:7, status:'failed'};
  const code = 'CUA_SCREEN_RECORDING_REQUIRED';
  const fetch = vi.fn()
    .mockResolvedValueOnce({...receipt, failure:{code, actions:[]}})
    .mockResolvedValueOnce({...receipt, failure:{code, actions:['resume']}})
    .mockResolvedValueOnce({operation_id:'child',session_id:'s1',status:'completed'});
  const navigate = vi.fn();
  render(<ResumeTurn operationId="o1" sessionId="s1" routes={{fetch}} navigate={navigate} />);
  fireEvent.click(await screen.findByText('Review permissions'));
  expect(navigate).toHaveBeenCalledWith('agistack.cua:computer-use');
  expect(screen.queryByText('Continue')).toBeNull();
  fireEvent.focus(window);
  const proceed = await screen.findByText('Continue');
  expect(fetch).toHaveBeenCalledTimes(2);
  fireEvent.click(proceed);
  await screen.findByText('Completed');
  expect(fetch).toHaveBeenCalledTimes(3);
});

it('confirms only the verified successor when another permission is required', async () => {
  const fetch = vi.fn()
    .mockResolvedValueOnce({operation_id:'first', session_id:'s1', status:'failed', successor_id:'second'})
    .mockResolvedValueOnce({operation_id:'second', session_id:'s1', status:'failed', revision:8,
      failure:{code:'CUA_SCREEN_RECORDING_REQUIRED', actions:['resume']}})
    .mockResolvedValueOnce({operation_id:'third',session_id:'s1',status:'completed'});
  render(<ResumeTurn operationId="first" sessionId="s1" routes={{fetch}} />);
  fireEvent.click(await screen.findByText('Continue'));
  await screen.findByText('Completed');
  expect(fetch.mock.calls[2][0]).toBe('/operations/second/review?action=resume');
  expect(JSON.parse(fetch.mock.calls[2][1].body)).toMatchObject({expected_revision:8,session_id:'s1'});
});

it.each([
  ['stopped','max_tokens','OUTPUT_LIMIT'],
  ['failed','error','INCOMPLETE_TOOL_CALL'],
  ['failed','error','OUTPUT_LIMIT'],
])('resumes a bound %s turn (%s, %s) without replaying input or partial arguments', async (status,endReason,code) => {
  const fetch = vi.fn()
    .mockResolvedValueOnce({operation_id:'source',session_id:'s1',revision:9,status:'failed',
      failure:{code,actions:['resume']}})
    .mockResolvedValueOnce({operation_id:'child',session_id:'s1',status:'completed'});
  render(<TurnProgress events={[{
    seq:1,timestamp_ms:1,event_type:'plugin_custom',text:null,payload:{
      type:'plugin_custom',data:{plugin_id:'agistack.agent-runtime',event_type:'operation.bound.v1',
        payload:{turn:3,message:'op-source'}},
    },
  }]} turn={3} status={status} endReason={endReason} sessionId="s1" routes={{fetch}}/>);
  const button = await screen.findByText('Resume in smaller steps');
  expect(fetch.mock.calls).toEqual([['/operations/source?session_id=s1']]);
  fireEvent.click(button);
  await screen.findByText('Completed');
  expect(fetch.mock.calls[1][0]).toBe('/operations/source/review?action=resume');
  expect(JSON.parse(fetch.mock.calls[1][1].body)).toEqual({
    session_id:'s1', expected_revision:9, request_id:expect.any(String),
  });
});

it('separates app consent from system permission and prompts to check partial input', async () => {
  const fetch = vi.fn().mockResolvedValue({
    operation_id:'app', session_id:'s1', status:'failed', revision:3,
    failure:{code:'CUA_APP_CONSENT_REQUIRED', effect:'applied', actions:[]},
  });
  const navigate = vi.fn();
  render(<ResumeTurn operationId="app" sessionId="s1" routes={{fetch}} navigate={navigate}/>);
  fireEvent.click(await screen.findByText('Review permissions'));
  expect(navigate).toHaveBeenCalledWith('agistack.cua:computer-use');
  expect(screen.getByText(/Application access/)).toBeVisible();
  expect(screen.getByText(/earlier input/)).toBeVisible();
  expect(screen.queryByText(/Screen Recording|Continue/)).toBeNull();
  expect(fetch).toHaveBeenCalledTimes(1);
});
