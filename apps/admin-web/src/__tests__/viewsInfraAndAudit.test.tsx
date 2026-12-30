import type { AdminPrincipalDto } from '@agistack/admin-contracts/generated/AdminPrincipalDto';
import { ToastProvider } from '@agistack/ui-primitives';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { adminApi } from '@/api/adminApi';
import { useAdminStore } from '@/store/adminStore';
import { AuditView } from '@/views/AuditView';
import { ClusterPostureView } from '@/views/ClusterPostureView';
import { ClustersView } from '@/views/ClustersView';
import { SandboxesView } from '@/views/SandboxesView';

const OPERATOR_PRINCIPAL: AdminPrincipalDto = {
  user_id: 'u-op',
  email: 'operator@agistack.test',
  display_name: 'Operator',
  tenant_id: 'tenant-alpha',
  tenant_role: 'admin',
  platform_role: 'platform_operator',
  session_id: 'sess-op',
  permissions: ['admin.clusters.operate', 'admin.cubesandbox.operate', 'admin.sandboxes.operate'],
  is_platform_scope: true,
};

describe('Infrastructure, Decision D-1 CubeSandbox, Decision D-2 Posture, and Audit views', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    useAdminStore.setState({
      token: 'tok-op',
      principal: OPERATOR_PRINCIPAL,
      authChecked: true,
      selectedClusterKey: 'agistack-alpha/cluster-alpha',
    });
  });

  afterEach(() => {
    cleanup();
  });

  it('enforces Decision D-1 in SandboxesView: OperatorManaged submits compute_enabled=false with controlPlaneImages', async () => {
    vi.spyOn(adminApi, 'listCubeSandboxes').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listProviders').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listSandboxes').mockResolvedValue([]);
    const createSpy = vi.spyOn(adminApi, 'createCubeSandbox').mockResolvedValue({
      request_id: 'req-cs-1',
      action: 'cubesandbox.create',
      kind: 'AgiStackCubeSandbox',
      namespace: 'agistack-alpha',
      name: 'cube-cp',
      status: 'Accepted',
      rollback_hint: 'Delete CR',
      accepted_at_ms: 1735540000000,
    });

    render(
      <ToastProvider>
        <SandboxesView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('Decision D-1 Stateless Boundary')).toBeInTheDocument();
    });

    fireEvent.change(screen.getByLabelText('Deployment Mode'), {
      target: { value: 'operator_managed' },
    });
    fireEvent.change(screen.getByLabelText('CR Name'), {
      target: { value: 'cube-cp' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Submit AgiStackCubeSandbox CR' }));

    await waitFor(() => {
      expect(createSpy).toHaveBeenCalledTimes(1);
    });
    expect(createSpy.mock.calls[0][0].mode).toBe('operator_managed');
    expect(createSpy.mock.calls[0][0].compute_enabled).toBe(false);
    expect(createSpy.mock.calls[0][0].control_plane_images?.api).toContain('cube-api');
  });

  it('enforces Decision D-2 boundary in ClusterPostureView: PlatformOperator sees read-only posture and cannot forward Host writes', async () => {
    vi.spyOn(adminApi, 'listClusters').mockResolvedValue([
      {
        namespace: 'agistack-alpha',
        name: 'cluster-alpha',
        freshness: 'fresh',
        phase: 'Ready',
        upgrade_phase: 'Idle',
        generation: 2,
        observed_generation: 2,
        desired_image: 'ghcr.io/agistack/host:0.2.0',
        actual_image: 'ghcr.io/agistack/host:0.2.0',
        desired_replicas: 2,
        ready_replicas: 2,
        autoscaling_enabled: true,
        min_replicas: 2,
        max_replicas: 6,
        maintenance_paused: false,
        maintenance_owner: null,
        active_restore_owner: null,
        sandbox_mode: 'external',
        backup_schedule: null,
        last_scheduled_backup_time: null,
        bound_tenant_count: 1,
        conditions: [],
        observed_at_ms: 1735540000000,
        stale_reason: null,
      },
    ]);
    vi.spyOn(adminApi, 'getClusterPlugins').mockResolvedValue({
      cluster_namespace: 'agistack-alpha',
      cluster_name: 'cluster-alpha',
      project_id: 'default',
      profile_name: 'cloud',
      freshness: 'fresh',
      sync_status: 'synced',
      bootstrap_status: 'completed',
      desired_revision: 5,
      active_replicas: 2,
      synced_replicas: 2,
      syncing_replicas: 0,
      degraded_replicas: 0,
      packages: [],
      replicas: [],
      tasks: [],
      artifact_pins: [],
      observed_at_ms: 1735540000000,
      error_detail: null,
    });
    vi.spyOn(adminApi, 'getClusterWorkspaces').mockResolvedValue({
      cluster_namespace: 'agistack-alpha',
      cluster_name: 'cluster-alpha',
      project_id: 'default',
      freshness: 'fresh',
      total_workspaces: 1,
      reconciling_count: 0,
      pending_gc_count: 0,
      workspaces: [],
      volume_gc_queue: [],
      observed_at_ms: 1735540000000,
      error_detail: null,
    });

    render(
      <ToastProvider>
        <ClusterPostureView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('RFC 0001 Multi-Replica Plugin Sync')).toBeInTheDocument();
      expect(screen.getByText('PlatformSuperadmin required')).toBeInTheDocument();
    });
    expect(screen.queryByRole('button', { name: 'Forward Plugin Write' })).not.toBeInTheDocument();
  });

  it('loads existing synced templates on initial SandboxesView mount for read-only visibility (M-2)', async () => {
    vi.spyOn(adminApi, 'listCubeSandboxes').mockResolvedValue([]);
    vi.spyOn(adminApi, 'listProviders').mockResolvedValue([
      {
        provider_id: 'cube-prod',
        kind: 'cube_sandbox',
        display_name: 'Cube Prod',
        endpoint_url: 'https://cube.internal',
        domain: 'cube.internal',
        has_credentials: true,
        operator_cr_ref: null,
        enabled: true,
        health_status: 'healthy',
        freshness: 'fresh',
        last_health_check_ms: 1735540000000,
        capabilities: {
          hardware_isolated: true,
          volumes: true,
          snapshots: false,
          lifecycle_webhooks: true,
          native_multi_tenancy: false,
          list_templates: true,
          list_instances: true,
          pause_resume: false,
          timeout_extend: true,
          egress_rules: false,
        },
        limitations_note: 'Stateless control plane only',
      },
    ]);
    vi.spyOn(adminApi, 'listSandboxes').mockResolvedValue([]);
    const tplSpy = vi.spyOn(adminApi, 'listProviderTemplates').mockResolvedValue([
      {
        provider_id: 'cube-prod',
        template_id: 'tpl-py',
        alias: 'python-3.12',
        status: 'ready',
        vcpu_millis: 2000,
        memory_mb: 2048,
        disk_mb: 4096,
        allowed_tenants: [],
        synced_at_ms: 1735540000000,
      },
    ]);

    render(
      <ToastProvider>
        <SandboxesView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(tplSpy).toHaveBeenCalledWith('cube-prod');
    });
    fireEvent.click(screen.getByRole('tab', { name: /Providers/ }));
    await waitFor(() => {
      expect(screen.getByText('python-3.12 (ready)')).toBeInTheDocument();
    });
  });

  it('renders ClustersView fleet detail, restores table (M-3), triggers backup, and typing in #restore-backup-ref does not refetch getCluster (I-2)', async () => {
    vi.spyOn(adminApi, 'getOperatorStatus').mockResolvedValue({
      freshness: 'fresh',
      reachable: true,
      ready: true,
      is_leader: true,
      watch_namespace: 'agistack-alpha',
      version: '0.2.0',
      reconciles_total: 10,
      reconcile_errors_total: 0,
      uptime_seconds: 120,
      observed_at_ms: 1735540000000,
      error_detail: null,
    });
    const clusterOverview = {
      namespace: 'agistack-alpha',
      name: 'cluster-alpha',
      freshness: 'fresh' as const,
      phase: 'Ready',
      upgrade_phase: 'Idle',
      generation: 2,
      observed_generation: 2,
      desired_image: 'ghcr.io/agistack/host:0.2.0',
      actual_image: 'ghcr.io/agistack/host:0.2.0',
      desired_replicas: 2,
      ready_replicas: 2,
      autoscaling_enabled: true,
      min_replicas: 2,
      max_replicas: 6,
      maintenance_paused: false,
      maintenance_owner: null,
      active_restore_owner: null,
      sandbox_mode: 'external',
      backup_schedule: '0 2 * * *',
      last_scheduled_backup_time: null,
      bound_tenant_count: 1,
      conditions: [],
      observed_at_ms: 1735540000000,
      stale_reason: null,
    };
    const listSpy = vi.spyOn(adminApi, 'listClusters').mockResolvedValue([clusterOverview]);
    const getClusterSpy = vi.spyOn(adminApi, 'getCluster').mockResolvedValue({
      overview: clusterOverview,
      pods: [],
      backups: [
        {
          name: 'cluster-alpha-bk-001',
          namespace: 'agistack-alpha',
          cluster_ref: 'cluster-alpha',
          phase: 'Completed',
          job_name: 'backup-job-1',
          manifest_key: 'backups/cluster-alpha-bk-001/manifest.json',
          cluster_image: 'ghcr.io/agistack/host:0.2.0',
          postgres_dump_bytes: 1048576,
          s3_object_count: 2,
          started_at: '2026-12-30T01:00:00Z',
          completed_at: '2026-12-30T01:02:00Z',
          message: null,
        },
      ],
      restores: [
        {
          name: 'cluster-alpha-rst-001',
          namespace: 'agistack-alpha',
          cluster_ref: 'cluster-alpha',
          backup_ref: 'cluster-alpha-bk-001',
          phase: 'Completed',
          validation_job_name: null,
          restore_job_name: 'restore-job-1',
          migration_job_name: null,
          started_at: '2026-12-30T02:00:00Z',
          completed_at: '2026-12-30T02:03:00Z',
          message: null,
        },
      ],
      bound_tenant_ids: ['tenant-alpha'],
      host_metrics_freshness: 'fresh',
      active_ws_connections: 4,
      active_sse_connections: 2,
      active_plugins: 12,
      host_metrics_error: null,
    });
    const backupSpy = vi.spyOn(adminApi, 'triggerBackup').mockResolvedValue({
      request_id: 'req-bk-1',
      action: 'cluster.backup',
      kind: 'AgiStackBackup',
      namespace: 'agistack-alpha',
      name: 'cluster-alpha-backup-1',
      status: 'Accepted',
      rollback_hint: 'Delete backup CR',
      accepted_at_ms: 1735540000000,
    });

    render(
      <ToastProvider>
        <ClustersView />
      </ToastProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText('Host Metrics: fresh')).toBeInTheDocument();
      expect(screen.getByText('cluster-alpha-rst-001')).toBeInTheDocument();
    });
    expect(getClusterSpy).toHaveBeenCalledTimes(1);
    expect(listSpy).toHaveBeenCalledTimes(1);

    const backupInput = screen.getByLabelText('Backup CR Name to Restore') as HTMLInputElement;
    expect(backupInput.value).toBe('cluster-alpha-bk-001');
    fireEvent.change(backupInput, { target: { value: '' } });
    expect(backupInput.value).toBe('');
    fireEvent.change(backupInput, { target: { value: 'custom-backup-cr-99' } });
    expect(backupInput.value).toBe('custom-backup-cr-99');
    expect(getClusterSpy).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Trigger Ad-Hoc Backup' }));
    await waitFor(() => {
      expect(backupSpy).toHaveBeenCalledTimes(1);
    });
  });

  it('defers AuditView filter fetches until Apply Filters submit (I-2) and renders redacted events', async () => {
    const querySpy = vi.spyOn(adminApi, 'queryAudit').mockResolvedValue({
      total: 1,
      events: [
        {
          event_id: 'ev-1',
          occurred_at_ms: 1735540000000,
          trace_id: 'adm_1234',
          actor_user_id: 'u-sa',
          actor_role: 'platform_superadmin',
          actor_tenant_id: 'tenant-alpha',
          target_tenant_id: 'tenant-beta',
          action: 'tenant.suspend',
          resource_type: 'tenant',
          resource_id: 'tenant-beta',
          access_kind: 'write',
          outcome: 'allowed',
          reason: null,
          summary: { status: 'suspended', api_key: '[REDACTED]' },
        },
      ],
    });

    render(<AuditView />);

    await waitFor(() => {
      expect(screen.getByText('tenant.suspend')).toBeInTheDocument();
    });
    expect(querySpy).toHaveBeenCalledTimes(1);

    fireEvent.change(screen.getByLabelText('Target Tenant'), { target: { value: 'tenant-beta' } });
    fireEvent.change(screen.getByLabelText('Action'), { target: { value: 'tenant.suspend' } });
    expect(querySpy).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole('button', { name: 'Apply Filters' }));
    await waitFor(() => {
      expect(querySpy).toHaveBeenCalledTimes(2);
    });
    expect(querySpy.mock.calls[1][0]).toMatchObject({
      target_tenant_id: 'tenant-beta',
      action: 'tenant.suspend',
    });

    fireEvent.click(screen.getByRole('button', { name: 'Inspect JSON' }));
    expect(screen.getByText(/\[REDACTED\]/)).toBeInTheDocument();
  });
});
