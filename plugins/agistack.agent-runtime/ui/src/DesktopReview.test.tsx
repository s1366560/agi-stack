import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { ResumeTurn } from './ResumeTurn';

afterEach(cleanup);

const application = {
  operation_id:'op', session_id:'s1', status:'failed', revision:3,
  failure:{code:'CUA_APP_CONSENT_REQUIRED',effect:'none',actions:[]},
  desktop_review:{application_id:'org.test.Calculator', application_name:'Calculator',
    access:'control',granted:'view',state:'request',revision:'app-rev'},
};
const system = {
  ...application, failure:{code:'CUA_ACCESSIBILITY_REQUIRED',effect:'none',actions:[]},
  desktop_review:{...application.desktop_review,access:'view',state:'system'},
};

it('keeps reductions on the original card only while its verified continuation is current',async()=>{
  const saved = {...application, successor_id:'next', desktop_review:{...application.desktop_review,
    state:'allowed',granted:'control'}};
  const fetch = vi.fn().mockResolvedValueOnce(saved).mockResolvedValue({...saved,
    desktop_review:{...saved.desktop_review,granted:'view'}});
  const props = {sessionId:'s1',operationId:'op',routes:{fetch}};
  const {rerender} = render(<ResumeTurn {...props} successorId="next"/>);
  fireEvent.click(await screen.findByRole('button',{name:'Switch to view only'}));
  await screen.findByText('Viewing allowed on this device');
  expect(screen.queryByText('Continue')).toBeNull();
  rerender(<ResumeTurn {...props} successorId="other"/>);
  expect(screen.queryByText('Revoke access')).toBeNull();
});

it('upgrades the verified app inline, never submitting a target from the renderer', async () => {
  const navigate = vi.fn();
  const fetch = vi.fn().mockResolvedValueOnce(application)
    .mockResolvedValueOnce({...application,desktop_review:{...application.desktop_review,state:'allowed',granted:'control',revision:'new'},successor_id:'next'})
    .mockResolvedValue({operation_id:'next',session_id:'s1',status:'completed'});
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}} navigate={navigate}/>);
  const button = await screen.findByRole('button',{name:'Always allow control and continue'});
  expect(screen.getByText('Calculator')).toBeVisible();
  fireEvent.click(button); fireEvent.click(button);
  await waitFor(()=>expect(fetch.mock.calls.filter(([,opts])=>opts?.method==='POST')).toHaveLength(1));
  expect(fetch.mock.calls[1][0]).toBe('/operations/op/review?action=desktop');
  expect(JSON.parse(fetch.mock.calls[1][1].body)).toEqual({
    session_id:'s1',expected_revision:3,request_id:expect.any(String),permission_revision:'app-rev',action:'allow',
  });
  expect(navigate).not.toHaveBeenCalled();
  expect(await screen.findByRole('button',{name:'Revoke access'})).toBeVisible();
});

it('keeps view access after declining an upgrade and offers no repeated approval',async()=>{
  const denied={...application,desktop_review:{...application.desktop_review,state:'declined'}};
  const fetch=vi.fn().mockResolvedValueOnce(application).mockResolvedValue(denied);
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}}/>);
  fireEvent.click(await screen.findByText('Keep view only'));
  expect(await screen.findByText('View only retained')).toBeVisible();
  expect(screen.queryByText('Always allow control and continue')).toBeNull();
  expect(JSON.parse(fetch.mock.calls[1][1].body).action).toBe('decline');
});

it('requires an explicit system request and lets the user cancel auto-resume',async()=>{
  const fetch=vi.fn().mockResolvedValueOnce(system).mockResolvedValueOnce(system)
    .mockResolvedValueOnce({...system,desktop_review:{...system.desktop_review,state:'waiting'}})
    .mockResolvedValue(system);
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}}/>);
  await screen.findByText('Open System Settings and continue when ready');
  fireEvent.focus(window);
  await waitFor(()=>expect(fetch).toHaveBeenCalledTimes(2));
  expect(fetch.mock.calls.every(([,opts])=>!opts)).toBe(true);
  fireEvent.click(screen.getByText('Open System Settings and continue when ready'));
  fireEvent.click(await screen.findByText('Cancel automatic continuation'));
  await screen.findByText('Open System Settings and continue when ready');
  expect(fetch.mock.calls.filter(([,opts])=>opts?.method==='POST').map(([,opts])=>JSON.parse(opts.body).action))
    .toEqual(['request_system','cancel_auto']);
});

it('shows the verified launch scope and reconciles a lost decision without resubmission', async () => {
  const launch = {...application, desktop_review: {...application.desktop_review, launch_if_needed: true}};
  const saved = {...launch, successor_id:'done', desktop_review:{...launch.desktop_review, state:'allowed', granted:'control'}};
  const fetch = vi.fn().mockResolvedValueOnce(launch).mockRejectedValueOnce(new Error('offline'))
    .mockResolvedValue(saved);
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}}/>);
  await screen.findByText(/open this app in the background/);
  fireEvent.click(screen.getByText('Always allow control and continue'));
  expect(await screen.findByText('Revoke access')).toBeVisible();
  expect(screen.queryByRole('alert')).toBeNull();
  expect(fetch.mock.calls.filter(([,opts])=>opts?.method==='POST')).toHaveLength(1);
  expect(screen.queryByText('Always allow control and continue')).toBeNull();
});

it('shows only the missing system prerequisite and keeps stale cards inert', async () => {
  const paused = {...system, failure: {...system.failure, code:'CUA_SCREEN_RECORDING_REQUIRED'},
    desktop_review:{...system.desktop_review, state:'paused',system_permission:'accessibility'}};
  const fetch = vi.fn().mockResolvedValue(paused);
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}}/>);
  await screen.findByText(/Accessibility/);
  expect(screen.queryByText(/Screen Recording/)).toBeNull();
  expect(screen.queryByText('Open System Settings and continue when ready')).toBeNull();
  expect(screen.queryByText('Continue')).toBeNull();
});

it('retains a read-only choice and presents the actual screenshot scope', async () => {
  const read = {...application, desktop_review:{...application.desktop_review, access:'view',granted:null}};
  const fetch = vi.fn().mockResolvedValue(read);
  render(<ResumeTurn sessionId="s1" operationId="op" routes={{fetch}}/>);
  await screen.findByText(/window screenshots/);
  expect(screen.getByText('Always allow viewing and continue')).toBeEnabled();
  expect(screen.queryByText('Always allow control and continue')).toBeNull();
  expect(screen.queryByText('Revoke access')).toBeNull();
});
