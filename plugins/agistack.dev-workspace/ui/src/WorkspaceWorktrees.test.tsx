import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WorkspacePortsProvider } from './ports';
import { useWorkspaceStore } from './activeWorkspace';
import { WorkspaceWorktrees } from './WorkspaceWorktrees';

describe('WorkspaceWorktrees guarded removal', () => {
  afterEach(() => {
    cleanup();
    useWorkspaceStore.setState({ workspaceInfo: null });
  });

  it('requires ConfirmDialog before sending DELETE /worktrees for removable worktrees', async () => {
    useWorkspaceStore.setState({
      workspaceInfo: {
        revision: 7,
        workspace_id: 'ws-main',
        current_root: '/repos/app',
        folders: [{ name: 'app', path: '/repos/app', is_primary: true, git_branch: 'main' }],
        recent_workspaces: ['/repos/app'],
        workspaces: [
          {
            workspace_id: 'ws-main',
            primary_root: '/repos/app',
            name: 'app',
            folders: [{ name: 'app', path: '/repos/app', is_primary: true, git_branch: 'main' }],
          },
        ],
      },
    });

    const deletedUrls: string[] = [];
    let trees = [
      { path: '/repos/app', branch: 'main', head: 'aaaa1111', bare: false },
      { path: '/repos/app-wt', branch: 'feat/cleanup', head: 'bbbb2222', bare: false },
    ];
    const routesFetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (init?.method === 'DELETE') {
        deletedUrls.push(path);
        trees = trees.filter((t) => t.path !== '/repos/app-wt');
        return { ok: true };
      }
      return {
        branches: ['main', 'feat/cleanup'],
        remotes: [],
        worktrees: trees,
      };
    });

    render(
      <WorkspacePortsProvider
        value={{
          files: { routes: { fetch: routesFetch } } as never,
          terminal: (() => ({ connect() {}, send() {}, close() {} })) as never,
          mcp: null,
          openFolder: () => {},
        }}
      >
        <WorkspaceWorktrees />
      </WorkspacePortsProvider>,
    );

    const removeBtn = await screen.findByTestId('worktree-remove-feat/cleanup');
    expect(screen.queryByTestId('worktree-remove-main')).toBeNull();
    fireEvent.click(removeBtn);
    expect(deletedUrls).toHaveLength(0);
    expect(screen.getByRole('dialog')).toHaveTextContent('/repos/app-wt');

    fireEvent.click(screen.getByRole('button', { name: 'Remove worktree' }));
    await waitFor(() => expect(deletedUrls).toHaveLength(1));
    expect(deletedUrls[0]).toContain('/worktrees?');
    expect(deletedUrls[0]).toContain('path=%2Frepos%2Fapp-wt');
    expect(deletedUrls[0]).toContain('folder_root=%2Frepos%2Fapp');
    expect(deletedUrls[0]).toContain('workspace_id=ws-main');
  });
});
