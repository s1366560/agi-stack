//! Pure DTO conversions between `agistack-storage-pg::plugin_registry` records and
//! `agistack-plugins::cluster_backend` domain types.

use agistack_plugins::cluster_backend::{
    ClusterArtifactGcState, ClusterArtifactRecord, ClusterBootstrapStatus, ClusterCommitOutcome,
    ClusterCompatExemptionRecord, ClusterDesiredMutation, ClusterDesiredPackageRecord,
    ClusterDesiredRowRecord, ClusterDesiredSnapshot, ClusterEnqueueTaskInput,
    ClusterEnqueueTaskOutcome, ClusterFinishTaskInput, ClusterHeadRecord, ClusterHubLogRecord,
    ClusterMarketIndexRecord, ClusterNewHubLog, ClusterReplicaStateRecord,
    ClusterReserveArtifactInput, ClusterReserveArtifactOutcome, ClusterRowSource,
    ClusterS3GcQueueEntry, ClusterStageGcOptions, ClusterSyncHintEnvelope, ClusterSyncHintKind,
    ClusterSyncPhase, ClusterSyncStatus, ClusterSyncSummary, ClusterTaskOperation,
    ClusterTaskRecord, ClusterTaskStatus, ClusterTrustedPublisherRecord,
    ClusterUpsertReplicaStateInput,
};
use agistack_storage_pg::plugin_registry::{
    ClusterSyncStatus as PgClusterSyncStatus, ClusterSyncSummary as PgClusterSyncSummary,
    CommitDesiredOutcome as PgCommitDesiredOutcome, DesiredStateMutation as PgDesiredStateMutation,
    EnqueuePluginTaskInput as PgEnqueuePluginTaskInput, EnqueueTaskOutcome as PgEnqueueTaskOutcome,
    FinishPluginTaskInput as PgFinishPluginTaskInput, NewPluginHubLog as PgNewPluginHubLog,
    PluginArtifactGcState as PgArtifactGcState, PluginArtifactRecord as PgArtifactRecord,
    PluginBootstrapStatus as PgBootstrapStatus, PluginClusterHeadRecord as PgHeadRecord,
    PluginCompatExemptionRecord as PgCompatExemptionRecord,
    PluginDesiredPackageRecord as PgDesiredPackageRecord,
    PluginDesiredRowRecord as PgDesiredRowRecord, PluginDesiredSnapshot as PgDesiredSnapshot,
    PluginHubLogRecord as PgHubLogRecord, PluginMarketIndexRecord as PgMarketIndexRecord,
    PluginReplicaStateRecord as PgReplicaStateRecord, PluginRowSource as PgRowSource,
    PluginS3GcQueueEntry as PgS3GcQueueEntry, PluginSyncHintEnvelope as PgSyncHintEnvelope,
    PluginSyncHintKind as PgSyncHintKind, PluginSyncPhase as PgSyncPhase,
    PluginTaskOperation as PgTaskOperation, PluginTaskRecord as PgTaskRecord,
    PluginTaskStatus as PgTaskStatus, PluginTrustedPublisherRecord as PgTrustedPublisherRecord,
    ReserveArtifactInput as PgReserveArtifactInput,
    ReserveArtifactOutcome as PgReserveArtifactOutcome, StageGcOptions as PgStageGcOptions,
    UpsertReplicaStateInput as PgUpsertReplicaStateInput,
};

pub(super) fn from_pg_gc_state(s: PgArtifactGcState) -> ClusterArtifactGcState {
    match s {
        PgArtifactGcState::Staging => ClusterArtifactGcState::Staging,
        PgArtifactGcState::Active => ClusterArtifactGcState::Active,
        PgArtifactGcState::Deleting => ClusterArtifactGcState::Deleting,
        PgArtifactGcState::Deleted => ClusterArtifactGcState::Deleted,
    }
}

pub(super) fn from_pg_bootstrap(s: PgBootstrapStatus) -> ClusterBootstrapStatus {
    match s {
        PgBootstrapStatus::Pending => ClusterBootstrapStatus::Pending,
        PgBootstrapStatus::Running => ClusterBootstrapStatus::Running,
        PgBootstrapStatus::Completed => ClusterBootstrapStatus::Completed,
        PgBootstrapStatus::Failed => ClusterBootstrapStatus::Failed,
    }
}

pub(super) fn to_pg_bootstrap(s: ClusterBootstrapStatus) -> PgBootstrapStatus {
    match s {
        ClusterBootstrapStatus::Pending => PgBootstrapStatus::Pending,
        ClusterBootstrapStatus::Running => PgBootstrapStatus::Running,
        ClusterBootstrapStatus::Completed => PgBootstrapStatus::Completed,
        ClusterBootstrapStatus::Failed => PgBootstrapStatus::Failed,
    }
}

pub(super) fn from_pg_row_source(s: PgRowSource) -> ClusterRowSource {
    match s {
        PgRowSource::Installed => ClusterRowSource::Installed,
        PgRowSource::Native => ClusterRowSource::Native,
    }
}

pub(super) fn to_pg_row_source(s: ClusterRowSource) -> PgRowSource {
    match s {
        ClusterRowSource::Installed => PgRowSource::Installed,
        ClusterRowSource::Native => PgRowSource::Native,
    }
}

pub(super) fn from_pg_task_op(op: PgTaskOperation) -> ClusterTaskOperation {
    match op {
        PgTaskOperation::Install => ClusterTaskOperation::Install,
        PgTaskOperation::Update => ClusterTaskOperation::Update,
        PgTaskOperation::Rollback => ClusterTaskOperation::Rollback,
        PgTaskOperation::Uninstall => ClusterTaskOperation::Uninstall,
        PgTaskOperation::Bootstrap => ClusterTaskOperation::Bootstrap,
    }
}

pub(super) fn to_pg_task_op(op: ClusterTaskOperation) -> PgTaskOperation {
    match op {
        ClusterTaskOperation::Install => PgTaskOperation::Install,
        ClusterTaskOperation::Update => PgTaskOperation::Update,
        ClusterTaskOperation::Rollback => PgTaskOperation::Rollback,
        ClusterTaskOperation::Uninstall => PgTaskOperation::Uninstall,
        ClusterTaskOperation::Bootstrap => PgTaskOperation::Bootstrap,
    }
}

pub(super) fn from_pg_task_status(s: PgTaskStatus) -> ClusterTaskStatus {
    match s {
        PgTaskStatus::Pending => ClusterTaskStatus::Pending,
        PgTaskStatus::Running => ClusterTaskStatus::Running,
        PgTaskStatus::Succeeded => ClusterTaskStatus::Succeeded,
        PgTaskStatus::Failed => ClusterTaskStatus::Failed,
        PgTaskStatus::Cancelled => ClusterTaskStatus::Cancelled,
    }
}

pub(super) fn to_pg_task_status(s: ClusterTaskStatus) -> PgTaskStatus {
    match s {
        ClusterTaskStatus::Pending => PgTaskStatus::Pending,
        ClusterTaskStatus::Running => PgTaskStatus::Running,
        ClusterTaskStatus::Succeeded => PgTaskStatus::Succeeded,
        ClusterTaskStatus::Failed => PgTaskStatus::Failed,
        ClusterTaskStatus::Cancelled => PgTaskStatus::Cancelled,
    }
}

pub(super) fn from_pg_sync_phase(p: PgSyncPhase) -> ClusterSyncPhase {
    match p {
        PgSyncPhase::Bootstrapping => ClusterSyncPhase::Bootstrapping,
        PgSyncPhase::Synced => ClusterSyncPhase::Synced,
        PgSyncPhase::Syncing => ClusterSyncPhase::Syncing,
        PgSyncPhase::Degraded => ClusterSyncPhase::Degraded,
        PgSyncPhase::Draining => ClusterSyncPhase::Draining,
    }
}

pub(super) fn to_pg_sync_phase(p: ClusterSyncPhase) -> PgSyncPhase {
    match p {
        ClusterSyncPhase::Bootstrapping => PgSyncPhase::Bootstrapping,
        ClusterSyncPhase::Synced => PgSyncPhase::Synced,
        ClusterSyncPhase::Syncing => PgSyncPhase::Syncing,
        ClusterSyncPhase::Degraded => PgSyncPhase::Degraded,
        ClusterSyncPhase::Draining => PgSyncPhase::Draining,
    }
}

pub(super) fn from_pg_sync_status(s: PgClusterSyncStatus) -> ClusterSyncStatus {
    match s {
        PgClusterSyncStatus::Synced => ClusterSyncStatus::Synced,
        PgClusterSyncStatus::Syncing => ClusterSyncStatus::Syncing,
        PgClusterSyncStatus::PartiallyReady => ClusterSyncStatus::PartiallyReady,
        PgClusterSyncStatus::Degraded => ClusterSyncStatus::Degraded,
        PgClusterSyncStatus::Unknown => ClusterSyncStatus::Unknown,
    }
}

pub(super) fn from_pg_hint_kind(k: PgSyncHintKind) -> ClusterSyncHintKind {
    match k {
        PgSyncHintKind::DesiredRevision => ClusterSyncHintKind::DesiredRevision,
        PgSyncHintKind::TrustPublishers => ClusterSyncHintKind::TrustPublishers,
        PgSyncHintKind::NetworkPolicy => ClusterSyncHintKind::NetworkPolicy,
        PgSyncHintKind::TaskUpdated => ClusterSyncHintKind::TaskUpdated,
    }
}

pub(super) fn to_pg_hint_kind(k: ClusterSyncHintKind) -> PgSyncHintKind {
    match k {
        ClusterSyncHintKind::DesiredRevision => PgSyncHintKind::DesiredRevision,
        ClusterSyncHintKind::TrustPublishers => PgSyncHintKind::TrustPublishers,
        ClusterSyncHintKind::NetworkPolicy => PgSyncHintKind::NetworkPolicy,
        ClusterSyncHintKind::TaskUpdated => PgSyncHintKind::TaskUpdated,
    }
}

pub(super) fn from_pg_hint(env: PgSyncHintEnvelope) -> ClusterSyncHintEnvelope {
    ClusterSyncHintEnvelope {
        origin_replica_id: env.origin_replica_id,
        project_id: env.project_id,
        profile_name: env.profile_name,
        desired_revision: env.desired_revision,
        trust_generation: env.trust_generation,
        kind: from_pg_hint_kind(env.kind),
    }
}

pub(super) fn from_pg_artifact(a: PgArtifactRecord) -> ClusterArtifactRecord {
    ClusterArtifactRecord {
        project_id: a.project_id,
        archive_sha256: a.archive_sha256,
        storage_generation: a.storage_generation,
        gc_state: from_pg_gc_state(a.gc_state),
        dir_sha256: a.dir_sha256,
        plugin_id: a.plugin_id,
        version: a.version,
        schema_version: a.schema_version,
        runtime_kind: a.runtime_kind,
        parallel: a.parallel,
        signer_key_id: a.signer_key_id,
        package_trust_json: a.package_trust_json,
        manifest_json: a.manifest_json,
        s3_object_key: a.s3_object_key,
        archive_bytes: a.archive_bytes,
        created_at_ms: a.created_at_ms,
        gc_after_ms: a.gc_after_ms,
    }
}

pub(super) fn to_pg_reserve_input(i: &ClusterReserveArtifactInput) -> PgReserveArtifactInput {
    PgReserveArtifactInput {
        archive_sha256: i.archive_sha256.clone(),
        dir_sha256: i.dir_sha256.clone(),
        plugin_id: i.plugin_id.clone(),
        version: i.version.clone(),
        schema_version: i.schema_version.clone(),
        runtime_kind: i.runtime_kind.clone(),
        parallel: i.parallel,
        signer_key_id: i.signer_key_id.clone(),
        package_trust_json: i.package_trust_json.clone(),
        manifest_json: i.manifest_json.clone(),
        archive_bytes: i.archive_bytes,
        now_ms: 0,
    }
}

pub(super) fn from_pg_reserve_outcome(
    o: PgReserveArtifactOutcome,
) -> ClusterReserveArtifactOutcome {
    match o {
        PgReserveArtifactOutcome::AlreadyActive(rec) => {
            ClusterReserveArtifactOutcome::AlreadyActive(from_pg_artifact(rec))
        }
        PgReserveArtifactOutcome::MustUpload {
            record,
            reallocated_from_tombstone,
        } => ClusterReserveArtifactOutcome::MustUpload {
            record: from_pg_artifact(record),
            reallocated_from_tombstone,
        },
    }
}

pub(super) fn from_pg_head(h: PgHeadRecord) -> ClusterHeadRecord {
    ClusterHeadRecord {
        project_id: h.project_id,
        profile_name: h.profile_name,
        desired_revision: h.desired_revision,
        patch_schema_version: h.patch_schema_version,
        bundles_json: h.bundles_json,
        cascade_disabled_json: h.cascade_disabled_json,
        bootstrap_status: from_pg_bootstrap(h.bootstrap_status),
        bootstrap_meta_json: h.bootstrap_meta_json,
        trust_generation: h.trust_generation,
        updated_at_ms: h.updated_at_ms,
        updated_by: h.updated_by,
    }
}

pub(super) fn from_pg_package(p: PgDesiredPackageRecord) -> ClusterDesiredPackageRecord {
    ClusterDesiredPackageRecord {
        plugin_id: p.plugin_id,
        installation_id: p.installation_id,
        parallel_revision: p.parallel_revision,
        current_archive_sha256: p.current_archive_sha256,
        current_dir_sha256: p.current_dir_sha256,
        current_version: p.current_version,
        previous_archive_sha256: p.previous_archive_sha256,
        previous_dir_sha256: p.previous_dir_sha256,
        previous_version: p.previous_version,
        source: p.source,
        unavailable_optional_json: p.unavailable_optional_json,
        updated_at_ms: p.updated_at_ms,
    }
}

pub(super) fn to_pg_package(p: &ClusterDesiredPackageRecord) -> PgDesiredPackageRecord {
    PgDesiredPackageRecord {
        plugin_id: p.plugin_id.clone(),
        installation_id: p.installation_id.clone(),
        parallel_revision: p.parallel_revision,
        current_archive_sha256: p.current_archive_sha256.clone(),
        current_dir_sha256: p.current_dir_sha256.clone(),
        current_version: p.current_version.clone(),
        previous_archive_sha256: p.previous_archive_sha256.clone(),
        previous_dir_sha256: p.previous_dir_sha256.clone(),
        previous_version: p.previous_version.clone(),
        source: p.source.clone(),
        unavailable_optional_json: p.unavailable_optional_json.clone(),
        updated_at_ms: p.updated_at_ms,
    }
}

pub(super) fn from_pg_row(r: PgDesiredRowRecord) -> ClusterDesiredRowRecord {
    ClusterDesiredRowRecord {
        row_id: r.row_id,
        plugin_id: r.plugin_id,
        instance_key: r.instance_key,
        source: from_pg_row_source(r.source),
        enabled: r.enabled,
        config_json: r.config_json,
        config_revision: r.config_revision,
        granted_permissions_json: r.granted_permissions_json,
        updated_at_ms: r.updated_at_ms,
    }
}

pub(super) fn to_pg_row(r: &ClusterDesiredRowRecord) -> PgDesiredRowRecord {
    PgDesiredRowRecord {
        row_id: r.row_id.clone(),
        plugin_id: r.plugin_id.clone(),
        instance_key: r.instance_key.clone(),
        source: to_pg_row_source(r.source),
        enabled: r.enabled,
        config_json: r.config_json.clone(),
        config_revision: r.config_revision,
        granted_permissions_json: r.granted_permissions_json.clone(),
        updated_at_ms: r.updated_at_ms,
    }
}

pub(super) fn from_pg_publisher(p: PgTrustedPublisherRecord) -> ClusterTrustedPublisherRecord {
    ClusterTrustedPublisherRecord {
        key_id: p.key_id,
        public_key_ed25519: p.public_key_ed25519,
        label: p.label,
        created_at_ms: p.created_at_ms,
    }
}

pub(super) fn to_pg_publisher(p: &ClusterTrustedPublisherRecord) -> PgTrustedPublisherRecord {
    PgTrustedPublisherRecord {
        key_id: p.key_id.clone(),
        public_key_ed25519: p.public_key_ed25519.clone(),
        label: p.label.clone(),
        created_at_ms: p.created_at_ms,
    }
}

pub(super) fn from_pg_index(m: PgMarketIndexRecord) -> ClusterMarketIndexRecord {
    ClusterMarketIndexRecord {
        index_id: m.index_id,
        kind: m.kind,
        url: m.url,
        public_key: m.public_key,
        enabled: m.enabled,
        priority: m.priority,
        updated_at_ms: m.updated_at_ms,
    }
}

pub(super) fn to_pg_index(m: &ClusterMarketIndexRecord) -> PgMarketIndexRecord {
    PgMarketIndexRecord {
        index_id: m.index_id.clone(),
        kind: m.kind.clone(),
        url: m.url.clone(),
        public_key: m.public_key.clone(),
        enabled: m.enabled,
        priority: m.priority,
        updated_at_ms: m.updated_at_ms,
    }
}

pub(super) fn from_pg_exemption(e: PgCompatExemptionRecord) -> ClusterCompatExemptionRecord {
    ClusterCompatExemptionRecord {
        plugin_id: e.plugin_id,
        allowed_version: e.allowed_version,
        host_api_version: e.host_api_version,
        created_at_ms: e.created_at_ms,
    }
}

pub(super) fn to_pg_exemption(e: &ClusterCompatExemptionRecord) -> PgCompatExemptionRecord {
    PgCompatExemptionRecord {
        plugin_id: e.plugin_id.clone(),
        allowed_version: e.allowed_version.clone(),
        host_api_version: e.host_api_version.clone(),
        created_at_ms: e.created_at_ms,
    }
}

pub(super) fn from_pg_snapshot(s: PgDesiredSnapshot) -> ClusterDesiredSnapshot {
    ClusterDesiredSnapshot {
        head: from_pg_head(s.head),
        packages: s.packages.into_iter().map(from_pg_package).collect(),
        rows: s.rows.into_iter().map(from_pg_row).collect(),
        trusted_publishers: s
            .trusted_publishers
            .into_iter()
            .map(from_pg_publisher)
            .collect(),
        market_indexes: s.market_indexes.into_iter().map(from_pg_index).collect(),
        compat_exemptions: s
            .compat_exemptions
            .into_iter()
            .map(from_pg_exemption)
            .collect(),
    }
}

pub(super) fn to_pg_mutation(m: &ClusterDesiredMutation) -> PgDesiredStateMutation {
    PgDesiredStateMutation {
        expected_desired_revision: m.expected_desired_revision,
        now_ms: 0,
        updated_by: m.updated_by.clone(),
        artifact_gc_grace_ms: m.artifact_gc_grace_ms,
        bundles_json: m.bundles_json.clone(),
        cascade_disabled_json: m.cascade_disabled_json.clone(),
        bootstrap_status: m.bootstrap_status.map(to_pg_bootstrap),
        bootstrap_meta_json: m.bootstrap_meta_json.clone(),
        activate_artifacts: m.activate_artifacts.clone(),
        upsert_packages: m.upsert_packages.iter().map(to_pg_package).collect(),
        delete_packages: m.delete_packages.clone(),
        prevent_retained_reclaim: m.prevent_retained_reclaim,
        retire_scoped_keys: m.retire_scoped_keys.clone(),
        upsert_rows: m.upsert_rows.iter().map(to_pg_row).collect(),
        delete_rows: m.delete_rows.clone(),
        upsert_publishers: m.upsert_publishers.iter().map(to_pg_publisher).collect(),
        delete_publishers: m.delete_publishers.clone(),
        upsert_market_indexes: m.upsert_market_indexes.iter().map(to_pg_index).collect(),
        delete_market_indexes: m.delete_market_indexes.clone(),
        upsert_compat_exemptions: m
            .upsert_compat_exemptions
            .iter()
            .map(to_pg_exemption)
            .collect(),
        delete_compat_exemptions: m.delete_compat_exemptions.clone(),
    }
}

pub(super) fn from_pg_commit_outcome(o: PgCommitDesiredOutcome) -> ClusterCommitOutcome {
    match o {
        PgCommitDesiredOutcome::Committed(head) => {
            ClusterCommitOutcome::Committed(from_pg_head(head))
        }
        PgCommitDesiredOutcome::RevisionConflict { current_revision } => {
            ClusterCommitOutcome::RevisionConflict { current_revision }
        }
        PgCommitDesiredOutcome::ArtifactGenerationPreempted {
            archive_sha256,
            expected_generation,
        } => ClusterCommitOutcome::ArtifactGenerationPreempted {
            archive_sha256,
            expected_generation,
        },
    }
}

pub(super) fn from_pg_task(t: PgTaskRecord) -> ClusterTaskRecord {
    ClusterTaskRecord {
        task_id: t.task_id,
        project_id: t.project_id,
        profile_name: t.profile_name,
        batch_id: t.batch_id,
        plugin_id: t.plugin_id,
        operation: from_pg_task_op(t.operation),
        idempotency_key: t.idempotency_key,
        expected_patch_revision: t.expected_patch_revision,
        request_json: t.request_json,
        status: from_pg_task_status(t.status),
        claimed_by_replica: t.claimed_by_replica,
        lease_epoch: t.lease_epoch,
        lease_expires_at_ms: t.lease_expires_at_ms,
        attempt_count: t.attempt_count,
        target_desired_revision: t.target_desired_revision,
        result_json: t.result_json,
        error_message: t.error_message,
        log_lines_json: t.log_lines_json,
        created_at_ms: t.created_at_ms,
        started_at_ms: t.started_at_ms,
        finished_at_ms: t.finished_at_ms,
    }
}

pub(super) fn to_pg_enqueue(i: &ClusterEnqueueTaskInput) -> PgEnqueuePluginTaskInput {
    PgEnqueuePluginTaskInput {
        task_id: i.task_id.clone(),
        batch_id: i.batch_id.clone(),
        plugin_id: i.plugin_id.clone(),
        operation: to_pg_task_op(i.operation),
        idempotency_key: i.idempotency_key.clone(),
        expected_patch_revision: i.expected_patch_revision,
        request_json: i.request_json.clone(),
        now_ms: 0,
    }
}

pub(super) fn from_pg_enqueue_outcome(o: PgEnqueueTaskOutcome) -> ClusterEnqueueTaskOutcome {
    match o {
        PgEnqueueTaskOutcome::Enqueued(t) => ClusterEnqueueTaskOutcome::Enqueued(from_pg_task(t)),
        PgEnqueueTaskOutcome::Deduplicated(t) => {
            ClusterEnqueueTaskOutcome::Deduplicated(from_pg_task(t))
        }
        PgEnqueueTaskOutcome::ActivePluginConflict => {
            ClusterEnqueueTaskOutcome::ActivePluginConflict
        }
    }
}

pub(super) fn to_pg_finish<'a>(i: &'a ClusterFinishTaskInput) -> PgFinishPluginTaskInput<'a> {
    PgFinishPluginTaskInput {
        task_id: &i.task_id,
        replica_id: &i.replica_id,
        expected_epoch: i.expected_epoch,
        final_status: to_pg_task_status(i.final_status),
        target_desired_revision: i.target_desired_revision,
        result_json: i.result_json.as_ref(),
        error_message: i.error_message.as_deref(),
        now_ms: 0,
    }
}

pub(super) fn to_pg_new_hub_log(entry: &ClusterNewHubLog) -> PgNewPluginHubLog {
    PgNewPluginHubLog {
        replica_id: entry.replica_id.clone(),
        plugin_id: entry.plugin_id.clone(),
        action: entry.action.clone(),
        level: entry.level.clone(),
        message: entry.message.clone(),
        now_ms: 0,
    }
}

pub(super) fn from_pg_hub_log(r: PgHubLogRecord) -> ClusterHubLogRecord {
    ClusterHubLogRecord {
        seq: r.seq,
        project_id: r.project_id,
        profile_name: r.profile_name,
        replica_id: r.replica_id,
        plugin_id: r.plugin_id,
        action: r.action,
        level: r.level,
        message: r.message,
        created_at_ms: r.created_at_ms,
    }
}

pub(super) fn to_pg_upsert_replica(
    i: &ClusterUpsertReplicaStateInput,
) -> PgUpsertReplicaStateInput {
    PgUpsertReplicaStateInput {
        replica_id: i.replica_id.clone(),
        boot_id: i.boot_id.clone(),
        host_version: i.host_version.clone(),
        applied_revision: i.applied_revision,
        applied_trust_generation: i.applied_trust_generation,
        sync_phase: to_pg_sync_phase(i.sync_phase),
        plugins_json: i.plugins_json.clone(),
        last_error: i.last_error.clone(),
        last_sync_ms: i.last_sync_ms,
        heartbeat_at_ms: 0,
        lease_expires_at_ms: i.lease_ttl_ms.max(1),
    }
}

pub(super) fn from_pg_replica(r: PgReplicaStateRecord) -> ClusterReplicaStateRecord {
    ClusterReplicaStateRecord {
        project_id: r.project_id,
        profile_name: r.profile_name,
        replica_id: r.replica_id,
        boot_id: r.boot_id,
        host_version: r.host_version,
        applied_revision: r.applied_revision,
        applied_trust_generation: r.applied_trust_generation,
        sync_phase: from_pg_sync_phase(r.sync_phase),
        plugins_json: r.plugins_json,
        last_error: r.last_error,
        last_sync_ms: r.last_sync_ms,
        heartbeat_at_ms: r.heartbeat_at_ms,
        lease_expires_at_ms: r.lease_expires_at_ms,
    }
}

pub(super) fn from_pg_sync_summary(s: PgClusterSyncSummary) -> ClusterSyncSummary {
    ClusterSyncSummary {
        desired_revision: s.desired_revision,
        active_replicas: s.active_replicas,
        synced_replicas: s.synced_replicas,
        syncing_replicas: s.syncing_replicas,
        degraded_replicas: s.degraded_replicas,
        status: from_pg_sync_status(s.status),
        replicas: s.replicas.into_iter().map(from_pg_replica).collect(),
    }
}

pub(super) fn to_pg_stage_gc(opts: ClusterStageGcOptions) -> PgStageGcOptions {
    PgStageGcOptions {
        now_ms: 0,
        staging_orphan_grace_ms: opts.staging_orphan_grace_ms,
        limit: opts.limit,
    }
}

pub(super) fn from_pg_gc_entry(e: PgS3GcQueueEntry) -> ClusterS3GcQueueEntry {
    ClusterS3GcQueueEntry {
        project_id: e.project_id,
        archive_sha256: e.archive_sha256,
        storage_generation: e.storage_generation,
        s3_object_key: e.s3_object_key,
        enqueued_at_ms: e.enqueued_at_ms,
        last_attempt_ms: e.last_attempt_ms,
        attempt_count: e.attempt_count,
        lease_owner: e.lease_owner,
        lease_expires_at_ms: e.lease_expires_at_ms,
    }
}
