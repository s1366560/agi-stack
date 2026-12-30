import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useSuggestions } from './useSuggestions';

const { workspace, listSkills, refocus } = vi.hoisted(() => ({
  workspace:{ files:vi.fn(), draft:true }, listSkills:vi.fn(), refocus:vi.fn(),
}));
vi.mock('../ports', () => ({useAgentPorts: () => ({workspace,listSkills})}));
vi.mock('../AgentRuntimeContext', () => ({useAgentRuntime: () => ({})}));

function Suggestions({mode='at',session='one'}:{mode?:'at'|'slash';session?:string|null}) {
  const {atFiles, skills, feedback} = useSuggestions(mode,session,'read');
  return <>{feedback(!skills.length && !atFiles.length,refocus)}
    {atFiles.map(row=><span key={row.path}>{row.path}</span>)}
    {skills.map(row=><span key={row.name}>{row.name}</span>)}</>;
}

afterEach(() => {cleanup();vi.resetAllMocks();});

it('requires a workspace before searching and retries only the failed read', async () => {
  workspace.files.mockRejectedValueOnce(new Error('private diagnostic')).mockResolvedValueOnce([]);
  const ui = render(<Suggestions session={null}/>);
  expect(screen.getByText('Choose a workspace to browse files.')).toBeVisible();
  expect(workspace.files).not.toHaveBeenCalled();
  ui.rerender(<Suggestions/>);
  expect(screen.getByText('Looking for matches…')).toBeVisible();
  expect(await screen.findByText('Could not search files.')).toBeVisible();
  expect(screen.queryByText(/private diagnostic/)).toBeNull();
  fireEvent.click(screen.getByRole('button',{name:'Check again'}));
  expect(refocus).toHaveBeenCalledOnce();
  expect(await screen.findByText(/No matches/)).toBeVisible();
  expect(workspace.files).toHaveBeenCalledTimes(2);
  expect(workspace.files.mock.calls[1][0].get('session_id')).toBe('one');
  expect(listSkills).not.toHaveBeenCalled();
});

it('keeps command help available and only lists enabled user-invocable skills on retry',async () => {
  listSkills.mockRejectedValueOnce(new Error()).mockResolvedValueOnce([
    {name:'internal',enabled:true,invocation:{user_invocable:false}},
    {name:'disabled',enabled:false},{name:'read',enabled:true},
  ]);
  render(<Suggestions mode="slash"/>);
  await waitFor(()=>expect(screen.getByText(/Built-in commands are still available/)).toBeVisible());
  fireEvent.click(screen.getByRole('button',{name:'Check again'}));
  expect(await screen.findByText('read')).toBeVisible();
  expect(screen.queryByText(/disabled|internal/)).toBeNull();
  expect(workspace.files).not.toHaveBeenCalled();
});
