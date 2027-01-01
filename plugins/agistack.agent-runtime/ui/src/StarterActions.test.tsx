import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { afterEach, expect, it, vi } from 'vitest';
import { StarterActions } from './StarterActions';

afterEach(cleanup);

const folder = (path:string) => ({
  workspace_id: 'w', revision: 1, folders: [{ path, source_root: path, head: null, branch: null }],
});

it('lists verified actions without inference, drops the old list and never submits a prompt', async () => {
  const onChoose = vi.fn();
  const fetch = vi.fn(async (path:string, init?: RequestInit) => {
    expect(path).toBe('/starters');
    const { workspace_binding, recommend } = JSON.parse(String(init?.body));
    const repo = workspace_binding.folders[0].path === '/repo';
    return { available: repo ? ['files','diff','test'] : ['files'], recommended: recommend ? 'diff' : null };
  });
  const { sdk } = createTestUiSdk('agistack.agent-runtime', { fetch });
  const view = (root:string) => <StarterActions sdk={sdk} workspace={folder(root)}
    locale="en" preset={null} onChoose={onChoose}/>;
  const page=render(view('/repo'));
  await screen.findByText('Check project tests');
  expect(fetch).toHaveBeenCalledTimes(1);
  expect(JSON.parse(String(fetch.mock.calls[0]![1]?.body)).recommend).toBe(false);
  fireEvent.click(screen.getByText('Ask model to recommend'));
  const diff = await screen.findByText(/Recommended · Inspect workspace Git diff/);
  expect(onChoose).not.toHaveBeenCalled();
  fireEvent.click(diff);
  expect(onChoose).toHaveBeenCalledWith('Inspect the current workspace Git diff and summarize the key changes.');
  page.rerender(view('/plain'));
  expect(screen.queryByText(/Git diff/)).toBeNull();
  expect(screen.queryByText(/project tests/)).toBeNull();
  await screen.findByText('List workspace files');
  expect(screen.queryByText(/Ask model/)).toBeNull();
});

it('never shows a task from stale discovery or an unrecognized action', async () => {
  let resolve!: (result:unknown)=>void;
  const fetch = vi.fn().mockImplementationOnce(()=>new Promise(done=>{resolve=done;}))
    .mockResolvedValueOnce({available:['external'], recommended:'external'});
  const {sdk}=createTestUiSdk('agistack.agent-runtime',{fetch});
  const view=(path:string)=><StarterActions sdk={sdk} workspace={folder(path)}
    locale="en" preset={null} onChoose={vi.fn()}/>;
  const page=render(view('/repo'));
  page.rerender(view('/empty'));
  await act(async () => resolve({available:['test'], recommended:'test'}));
  expect(page.container.textContent).toBe('');
});

it('immediately drops verified options when access changes at the same workspace', async () => {
  const first = createTestUiSdk('agistack.agent-runtime',{fetch:async()=>({available:['diff','test']})});
  const second = createTestUiSdk('agistack.agent-runtime',{fetch:async()=>new Promise(()=>{})});
  const view = (sdk:typeof first.sdk) => <StarterActions sdk={sdk} workspace={folder('/repo')}
    locale="en" preset={null} onChoose={vi.fn()}/>;
  const page = render(view(first.sdk));
  await screen.findByText('Check project tests');
  page.rerender(view(second.sdk));
  expect(screen.queryByText('Check project tests')).toBeNull();
});
