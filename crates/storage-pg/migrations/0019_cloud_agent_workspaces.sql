-- Migration 0019: Cloud Multi-Replica Agent Workspaces (RFC 0002 Stage 3)
-- Strict expand-only migration establishing authoritative workspace metadata,
-- single-writer fencing leases, session bindings, separated VM snapshot refs
-- vs. volume version refs, and the 3-phase volume garbage collection queue.
--
-- Security invariant: NEVER store envdAccessToken or CUBE_API_KEY in these tables.
-- Active sandbox tokens are encrypted with AES-256-GCM AAD in plugin_encrypted_secrets.

CREATE TABLE IF NOT EXISTS agent_workspaces (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    visibility TEXT NOT NULL CHECK (visibility IN ('private', 'project_shared')),
    provider_id TEXT NOT NULL,
    persistence_mode TEXT NOT NULL CHECK (persistence_mode IN ('durable_volume', 'ephemeral_local_dev')),
    cube_volume_id TEXT UNIQUE,
    volume_driver TEXT DEFAULT 'juicefs',
    mount_path TEXT NOT NULL DEFAULT '/workspace',
    writeback_mode TEXT NOT NULL DEFAULT 'sync_on_close'
        CHECK (writeback_mode IN ('sync_on_close', 'async_buffered')),
    active_sandbox_id TEXT,
    active_sandbox_state TEXT
        CHECK (active_sandbox_state IS NULL OR active_sandbox_state IN ('starting', 'running', 'paused', 'stopped', 'unknown')),
    active_sandbox_backend TEXT
        CHECK (active_sandbox_backend IS NULL OR active_sandbox_backend IN ('cubestor', 'jfs', 'xfs')),
    active_pause_snapshot_id TEXT,
    active_pause_remote_status TEXT
        CHECK (active_pause_remote_status IS NULL OR active_pause_remote_status IN ('pending', 'inprogress', 'ready', 'failed')),
    pending_create_intent_id TEXT,
    pending_create_lease_epoch BIGINT,
    pending_create_started_at_ms BIGINT,
    lifecycle_state TEXT NOT NULL
        CHECK (lifecycle_state IN ('provisioning', 'ready', 'attached', 'reconciling', 'detaching', 'deleting', 'deleted', 'failed')),
    persistence_status TEXT NOT NULL
        CHECK (persistence_status IN ('durable_confirmed', 'buffered_pending_flush', 'remote_uploading', 'node_local_only', 'ephemeral_local_dev', 'interrupted', 'unavailable')),
    quota_max_bytes BIGINT,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, project_id, workspace_id)
);

CREATE TABLE IF NOT EXISTS workspace_leases (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    lease_owner TEXT,
    lease_epoch BIGINT NOT NULL DEFAULT 0,
    lease_expires_at_ms BIGINT,
    heartbeat_at_ms BIGINT,
    dirty_exec_in_flight BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (tenant_id, project_id, workspace_id),
    FOREIGN KEY (tenant_id, project_id, workspace_id)
        REFERENCES agent_workspaces (tenant_id, project_id, workspace_id)
        ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workspace_session_bindings (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    access_mode TEXT NOT NULL CHECK (access_mode IN ('read_write', 'read_only')),
    task_state TEXT NOT NULL CHECK (task_state IN ('idle', 'running', 'paused_uploading', 'interrupted', 'failed')),
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, project_id, session_id),
    FOREIGN KEY (tenant_id, project_id, workspace_id)
        REFERENCES agent_workspaces (tenant_id, project_id, workspace_id)
        ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workspace_vm_snapshots (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    vm_snapshot_id TEXT NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('full', 'fs-only')),
    backend TEXT CHECK (backend IS NULL OR backend IN ('cubestor', 'jfs', 'xfs')),
    remote_status TEXT CHECK (remote_status IS NULL OR remote_status IN ('pending', 'inprogress', 'ready', 'failed', 'local_only')),
    attached_volume_ids_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    covers_external_volume BOOLEAN NOT NULL DEFAULT FALSE CHECK (covers_external_volume = FALSE),
    expires_at_ms BIGINT,
    created_by_user_id TEXT,
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, project_id, workspace_id, vm_snapshot_id),
    FOREIGN KEY (tenant_id, project_id, workspace_id)
        REFERENCES agent_workspaces (tenant_id, project_id, workspace_id)
        ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workspace_volume_versions (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    version_id TEXT NOT NULL,
    version_kind TEXT NOT NULL CHECK (version_kind IN ('git_commit', 'storage_native_clone', 'backup_checkpoint')),
    ref_value TEXT NOT NULL,
    verified_durable BOOLEAN NOT NULL DEFAULT FALSE,
    summary_json JSONB,
    created_by_user_id TEXT,
    created_at_ms BIGINT NOT NULL,
    PRIMARY KEY (tenant_id, project_id, workspace_id, version_id),
    FOREIGN KEY (tenant_id, project_id, workspace_id)
        REFERENCES agent_workspaces (tenant_id, project_id, workspace_id)
        ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workspace_volume_gc_queue (
    tenant_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    cube_volume_id TEXT NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('user_delete', 'provision_aborted', 'tenant_offboard')),
    enqueued_at_ms BIGINT NOT NULL,
    last_attempt_ms BIGINT,
    attempt_count INT NOT NULL DEFAULT 0,
    last_error TEXT,
    PRIMARY KEY (tenant_id, project_id, workspace_id, cube_volume_id),
    FOREIGN KEY (tenant_id, project_id, workspace_id)
        REFERENCES agent_workspaces (tenant_id, project_id, workspace_id)
        ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_agent_workspaces_lifecycle
    ON agent_workspaces (lifecycle_state, updated_at_ms);

CREATE INDEX IF NOT EXISTS idx_agent_workspaces_active_sandbox
    ON agent_workspaces (active_sandbox_id)
    WHERE active_sandbox_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_workspace_session_bindings_ws
    ON workspace_session_bindings (tenant_id, project_id, workspace_id);

CREATE INDEX IF NOT EXISTS idx_workspace_volume_gc_queue_enqueued
    ON workspace_volume_gc_queue (enqueued_at_ms ASC);
