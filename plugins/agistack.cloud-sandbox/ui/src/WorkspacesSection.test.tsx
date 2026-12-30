import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

afterEach(cleanup);
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CloudWorkspaceDetailDto } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceDetailDto';
import type { CloudWorkspaceDto } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceDto';
import type { CloudWorkspaceListResponse } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceListResponse';
import { translateCloudSandbox } from './locale';
import type { CloudSandboxI18nKey } from './locale';
import { WorkspacesSection } from './WorkspacesSection';

const tr = (key: CloudSandboxI18nKey, params?: Record<string, string | number>) =>
  translateCloudSandbox(key, 'en', undefined, params);

function sampleWorkspace(overrides: Partial<CloudWorkspaceDto> = {}): CloudWorkspaceDto {
  return {
    workspace_id: 'ws-alpha',
    tenant_id: 'tenant-a',
    project_id: 'default',
    owner_user_id: 'alice',
    name: 'Alpha Repo',
    visibility: 'private',
    provider_id: 'cubesandbox',
    persistence_mode: 'durable_volume',
    cube_volume_id: 'ws-000000000001-alpha',
    volume_driver: 'juicefs',
    mount_path: '/workspace',
    writeback_mode: 'sync_on_close',
    active_sandbox_id: 'sbx-1',
    active_sandbox_state: 'running',
    active_sandbox_backend: 'cubestor',
    active_pause_snapshot_id: null,
    active_pause_remote_status: null,
    pending_create_intent_id: null,
    lifecycle_state: 'attached',
    persistence_status: 'durable_confirmed',
    quota_max_bytes: 1073741824,
    gc_pending: false,
    created_at_ms: 1000,
    updated_at_ms: 2000,
    ...overrides,
  };
}

describe('WorkspacesSection', () => {
  it('renders workspaces and separates VM snapshots from external volume versions', async () => {
    const ws = sampleWorkspace();
    const detail: CloudWorkspaceDetailDto = {
      workspace: ws,
      vm_snapshots: [
        {
          vm_snapshot_id: 'snap-xfs-local',
          workspace_id: ws.workspace_id,
          mode: 'full',
          backend: 'xfs',
          remote_status: 'local_only',
          attached_volume_ids: ['ws-000000000001-alpha'],
          covers_external_volume: false,
          cross_node_ready: false,
          expires_at_ms: null,
          created_by_user_id: 'alice',
          created_at_ms: 1500,
        },
        {
          vm_snapshot_id: 'snap-cubestor-ready',
          workspace_id: ws.workspace_id,
          mode: 'full',
          backend: 'cubestor',
          remote_status: 'ready',
          attached_volume_ids: ['ws-000000000001-alpha'],
          covers_external_volume: false,
          cross_node_ready: true,
          expires_at_ms: null,
          created_by_user_id: 'alice',
          created_at_ms: 1600,
        },
      ],
      volume_versions: [
        {
          version_id: 'ver-1',
          workspace_id: ws.workspace_id,
          version_kind: 'git_commit',
          ref_value: '9f86d08',
          verified_durable: true,
          summary: { branch: 'main' },
          created_by_user_id: 'alice',
          created_at_ms: 1700,
        },
      ],
    };

    const fetchMock = vi.fn(async (path: string) => {
      if (path === '/workspaces') {
        return { coordinated: true, workspaces: [ws] } satisfies CloudWorkspaceListResponse;
      }
      if (path === '/workspaces/ws-alpha') {
        return detail;
      }
      throw new Error(`unexpected path ${path}`);
    });
    const sdk = { routes: { fetch: fetchMock } } as unknown as PluginUiSdk;

    render(
      <WorkspacesSection
        sdk={sdk}
        tr={tr}
        locked={false}
        refreshToken={0}
        isPlatformSuperadmin={false}
      />,
    );

    await screen.findByText('Alpha Repo (ws-alpha)');
    expect(screen.getByText('durable_volume')).toBeTruthy();
    expect(screen.getByText('durable_confirmed')).toBeTruthy();
    expect(screen.getByText('Driver: juicefs')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: /Inspect details/i }));

    const snapPanel = await screen.findByTestId('vm-snapshots-panel');
    const verPanel = await screen.findByTestId('volume-versions-panel');

    expect(within(snapPanel).getByText(/Excludes External Volume/)).toBeTruthy();
    expect(within(snapPanel).getByText('snap-xfs-local')).toBeTruthy();
    expect(within(snapPanel).getByText(/Node-local only \(local_only\)/)).toBeTruthy();
    expect(within(snapPanel).getByText('snap-cubestor-ready')).toBeTruthy();
    expect(within(snapPanel).getByText(/Cross-node ready \(ready\)/)).toBeTruthy();
    expect(within(snapPanel).queryByText('9f86d08')).toBeNull();

    expect(within(verPanel).getByText('9f86d08')).toBeTruthy();
    expect(within(verPanel).getByText('git_commit')).toBeTruthy();
    expect(within(verPanel).getByText('Verified durable')).toBeTruthy();
    expect(within(verPanel).queryByText('snap-xfs-local')).toBeNull();
  });

  it('restricts reconciling recovery to platform superadmin and requires reason + CubeMaster check', async () => {
    const reconcilingWs = sampleWorkspace({
      workspace_id: 'ws-rec',
      name: 'Stuck Workspace',
      lifecycle_state: 'reconciling',
      persistence_status: 'interrupted',
      pending_create_intent_id: 'intent-77',
    });

    const fetchMock = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/workspaces') {
        return {
          coordinated: true,
          workspaces: [reconcilingWs],
        } satisfies CloudWorkspaceListResponse;
      }
      if (path === '/workspaces/ws-rec/recover' && init?.method === 'POST') {
        return { ok: true, workspace_id: 'ws-rec', lifecycle_state: 'ready', recovered: true };
      }
      return { coordinated: true, workspaces: [] };
    });
    const sdk = { routes: { fetch: fetchMock } } as unknown as PluginUiSdk;

    // Non-superadmin sees warning notice but NO Recover button.
    const nonAdmin = render(
      <WorkspacesSection
        sdk={sdk}
        tr={tr}
        locked={false}
        refreshToken={0}
        isPlatformSuperadmin={false}
      />,
    );
    await screen.findByText('Stuck Workspace (ws-rec)');
    expect(screen.getByText(/Reconciling \(Fail-Closed\)/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: /Recover reconciling/i })).toBeNull();
    nonAdmin.unmount();

    // Platform superadmin gets audited recovery form requiring both reason and checkbox.
    render(
      <WorkspacesSection
        sdk={sdk}
        tr={tr}
        locked={false}
        refreshToken={1}
        isPlatformSuperadmin={true}
      />,
    );
    const recoverBtn = await screen.findByRole('button', { name: /Recover reconciling/i });
    fireEvent.click(recoverBtn);

    const submit = screen.getByRole('button', {
      name: /Confirm audited recovery/i,
    }) as HTMLButtonElement;
    expect(submit.disabled).toBe(true);

    fireEvent.change(screen.getByLabelText(/Audit recovery reason/i), {
      target: { value: 'Verified CubeMaster has no in-flight create' },
    });
    expect(submit.disabled).toBe(true);

    fireEvent.click(screen.getByLabelText(/I verified CubeAPI\/CubeMaster/i));
    expect(submit.disabled).toBe(false);

    fireEvent.click(submit);
    await waitFor(() =>
      expect(fetchMock).toHaveBeenCalledWith(
        '/workspaces/ws-rec/recover',
        expect.objectContaining({
          method: 'POST',
          body: JSON.stringify({
            reason: 'Verified CubeMaster has no in-flight create',
            confirm_cube_master_checked: true,
          }),
        }),
      ),
    );
  });

  it('opens ConfirmDialog for safe workspace deletion and surfaces gc_pending status', async () => {
    const ws = sampleWorkspace();
    const fetchMock = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/workspaces') {
        return { coordinated: true, workspaces: [ws] } satisfies CloudWorkspaceListResponse;
      }
      if (path === '/workspaces/ws-alpha' && init?.method === 'DELETE') {
        return {
          ok: true,
          workspace_id: 'ws-alpha',
          lifecycle_state: 'deleting',
          gc_pending: true,
          destroyed_sandbox_ids: ['sbx-1'],
          message: 'queued for background GC',
        };
      }
      throw new Error(`unexpected ${path}`);
    });
    const sdk = { routes: { fetch: fetchMock } } as unknown as PluginUiSdk;

    render(
      <WorkspacesSection
        sdk={sdk}
        tr={tr}
        locked={false}
        refreshToken={0}
        currentUserId="alice"
        isTenantAdmin={false}
        isPlatformSuperadmin={false}
      />,
    );

    await screen.findByText('Alpha Repo (ws-alpha)');
    fireEvent.click(screen.getByRole('button', { name: /Delete workspace ws-alpha/i }));

    await screen.findByText('Delete cloud workspace?');
    fireEvent.click(screen.getByRole('button', { name: 'Delete workspace' }));

    await screen.findByText(/background volume GC is pending/i);
    expect(fetchMock).toHaveBeenCalledWith(
      '/workspaces/ws-alpha',
      expect.objectContaining({ method: 'DELETE' }),
    );
  });

  it('hides delete button for non-owner non-admin members on shared workspaces', async () => {
    const sharedWs = sampleWorkspace({
      workspace_id: 'ws-shared',
      owner_user_id: 'alice',
      visibility: 'project_shared',
    });
    const fetchMock = vi.fn(async () => ({
      coordinated: true,
      workspaces: [sharedWs],
    }) satisfies CloudWorkspaceListResponse);
    const sdk = { routes: { fetch: fetchMock } } as unknown as PluginUiSdk;

    render(
      <WorkspacesSection
        sdk={sdk}
        tr={tr}
        locked={false}
        refreshToken={0}
        currentUserId="bob-member"
        isTenantAdmin={false}
        isPlatformSuperadmin={false}
      />,
    );

    await screen.findByText('Alpha Repo (ws-shared)');
    expect(screen.queryByRole('button', { name: /Delete workspace ws-shared/i })).toBeNull();
  });
});
