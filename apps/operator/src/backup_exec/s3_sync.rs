//! S3 object transfer abstraction, SHA-256 copy/verify, merge vs guarded-purge restore,
//! and disjoint-prefix safety validation.

use std::path::Path;

use agistack_core::ports::ObjectStore;
use agistack_storage_s3::S3ObjectStore;
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

pub use crate::crd::validate_disjoint_s3_prefixes;

use super::manifest::{
    validate_relative_object_key, validate_single_segment, BackupManifest, BackupS3Object,
};

/// Default maximum object size (`512 MiB`) permitted when transferring individual S3 artifacts.
pub const DEFAULT_TRANSFER_MAX_OBJECT_BYTES: usize = 512 * 1024 * 1024;
/// Default maximum PostgreSQL dump size (`8 GiB`) streamed to/from disk during backup and restore.
pub const DEFAULT_TRANSFER_MAX_DUMP_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Symmetric upload and download transfer limits enforced across backup, validate, and restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferLimits {
    pub max_object_bytes: usize,
    pub max_dump_bytes: u64,
}

impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            max_object_bytes: DEFAULT_TRANSFER_MAX_OBJECT_BYTES,
            max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        }
    }
}

/// Abstract S3 key-value and file transfer port for deterministic testing and S3 execution.
#[async_trait]
pub trait ObjectTransferStore: Send + Sync {
    fn max_object_bytes(&self) -> usize {
        DEFAULT_TRANSFER_MAX_OBJECT_BYTES
    }

    fn max_dump_bytes(&self) -> u64 {
        DEFAULT_TRANSFER_MAX_DUMP_BYTES
    }

    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String>;
    async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), String>;
    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64, String>;

    async fn put_file_cancellable(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<u64, String> {
        if cancel.is_cancelled() {
            return Err("operation cancelled by signal".into());
        }
        self.put_file(key, path, content_type).await
    }

    async fn get_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String>;

    /// Stream an individual S3 artifact to a local file bounded by `max_object_bytes`.
    async fn get_object_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
        let Some(bytes) = self.get_bytes(key).await? else {
            return Ok(None);
        };
        let len = bytes.len() as u64;
        std::fs::write(dest, &bytes).map_err(|e| {
            format!(
                "failed to write object '{key}' to '{}': {e}",
                dest.display()
            )
        })?;
        Ok(Some(len))
    }

    /// Stream an individual S3 artifact from a local file bounded by `max_object_bytes`
    /// (automatically using multipart upload on S3 for objects > 16 MiB).
    async fn put_object_file(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64, String> {
        let meta = std::fs::metadata(path).map_err(|e| {
            format!(
                "failed to stat object file '{}' for '{key}': {e}",
                path.display()
            )
        })?;
        if meta.len() > self.max_object_bytes() as u64 {
            return Err(format!(
                "S3 put rejected for key '{key}': object size {} bytes exceeds max_object_bytes limit ({} bytes); raise AGISTACK_BACKUP_MAX_OBJECT_BYTES if larger artifacts are required",
                meta.len(),
                self.max_object_bytes()
            ));
        }
        let bytes = std::fs::read(path).map_err(|e| {
            format!(
                "failed to read object file '{}' for '{key}': {e}",
                path.display()
            )
        })?;
        let len = bytes.len() as u64;
        self.put_bytes(key, bytes, content_type).await?;
        Ok(len)
    }

    async fn delete_key(&self, key: &str) -> Result<(), String>;

    async fn delete_keys_batch(&self, keys: &[String]) -> Result<u64, String> {
        let mut deleted = 0u64;
        for key in keys {
            self.delete_key(key).await?;
            deleted += 1;
        }
        Ok(deleted)
    }
}

/// Production [`ObjectTransferStore`] backed by [`S3ObjectStore`].
#[derive(Clone)]
pub struct S3TransferAdapter {
    store: S3ObjectStore,
    max_object_bytes: usize,
    max_dump_bytes: u64,
}

impl S3TransferAdapter {
    pub fn new(store: S3ObjectStore) -> Self {
        Self::with_limits(store, TransferLimits::default())
    }

    pub fn with_max_object_bytes(store: S3ObjectStore, max_object_bytes: usize) -> Self {
        Self {
            store,
            max_object_bytes,
            max_dump_bytes: DEFAULT_TRANSFER_MAX_DUMP_BYTES,
        }
    }

    pub fn with_limits(store: S3ObjectStore, limits: TransferLimits) -> Self {
        Self {
            store,
            max_object_bytes: limits.max_object_bytes,
            max_dump_bytes: limits.max_dump_bytes,
        }
    }
}

#[async_trait]
impl ObjectTransferStore for S3TransferAdapter {
    fn max_object_bytes(&self) -> usize {
        self.max_object_bytes
    }

    fn max_dump_bytes(&self) -> u64 {
        self.max_dump_bytes
    }

    async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String> {
        self.store
            .list(prefix)
            .await
            .map_err(|err| format!("S3 list failed for prefix '{prefix}': {err}"))
    }

    async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        self.store
            .get_bounded(key, self.max_object_bytes)
            .await
            .map_err(|err| format!("S3 get failed for key '{key}': {err}"))
    }

    async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(), String> {
        if bytes.len() > self.max_object_bytes {
            return Err(format!(
                "S3 put rejected for key '{key}': object size {} bytes exceeds max_object_bytes limit ({} bytes); raise AGISTACK_BACKUP_MAX_OBJECT_BYTES if larger artifacts are required",
                bytes.len(),
                self.max_object_bytes
            ));
        }
        self.store
            .put(key, bytes, content_type)
            .await
            .map_err(|err| format!("S3 put failed for key '{key}': {err}"))
    }

    async fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64, String> {
        self.store
            .put_file_bounded(key, path, content_type, self.max_dump_bytes)
            .await
            .map_err(|err| format!("S3 file upload failed for key '{key}': {err}"))
    }

    async fn put_file_cancellable(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<u64, String> {
        self.store
            .put_file_bounded_cancellable(
                key,
                path,
                content_type,
                self.max_dump_bytes,
                cancel.cancelled(),
            )
            .await
            .map_err(|err| format!("S3 file upload failed for key '{key}': {err}"))
    }

    async fn get_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
        self.store
            .get_to_file_bounded(key, dest, self.max_dump_bytes)
            .await
            .map_err(|err| format!("S3 file download failed for key '{key}': {err}"))
    }

    async fn get_object_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
        self.store
            .get_to_file_bounded(key, dest, self.max_object_bytes as u64)
            .await
            .map_err(|err| format!("S3 object download failed for key '{key}': {err}"))
    }

    async fn put_object_file(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64, String> {
        self.store
            .put_file_bounded(key, path, content_type, self.max_object_bytes as u64)
            .await
            .map_err(|err| format!("S3 object upload failed for key '{key}': {err}"))
    }

    async fn delete_key(&self, key: &str) -> Result<(), String> {
        self.store
            .delete(key)
            .await
            .map_err(|err| format!("S3 delete failed for key '{key}': {err}"))
    }

    async fn delete_keys_batch(&self, keys: &[String]) -> Result<u64, String> {
        self.store
            .delete_objects_batch(keys)
            .await
            .map_err(|err| format!("S3 batch delete failed: {err}"))
    }
}

/// Normalize an optional S3 key prefix (trimming slashes and rejecting `.`/`..` segments).
pub fn normalize_s3_prefix(prefix: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = prefix else {
        return Ok(None);
    };
    if raw.chars().any(char::is_control) {
        return Err("S3 prefix must not contain control characters".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if segments.iter().any(|&seg| seg == "." || seg == "..") {
        return Err(format!(
            "S3 prefix '{raw}' must not contain '.' or '..' path traversal segments"
        ));
    }
    if segments.is_empty() {
        Ok(None)
    } else {
        Ok(Some(segments.join("/")))
    }
}

/// Build the root prefix `<backup-prefix>/<backup-id>` (or `<backup-id>` when prefix is absent).
pub fn backup_root_prefix(backup_prefix: Option<&str>, backup_id: &str) -> Result<String, String> {
    validate_single_segment(backup_id, "backupId")?;
    match normalize_s3_prefix(backup_prefix)? {
        Some(prefix) => Ok(format!("{prefix}/{backup_id}")),
        None => Ok(backup_id.to_string()),
    }
}

/// Return the parent directory prefix of an object key (`None` when at bucket root).
pub fn object_parent_prefix(key: &str) -> Option<&str> {
    let trimmed = key.trim();
    trimmed
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|p| !p.is_empty())
}

/// Verify that `key` resides under `prefix` at a `/` segment boundary when `prefix` is set.
pub fn ensure_key_under_prefix(key: &str, prefix: Option<&str>, field: &str) -> Result<(), String> {
    let Some(norm) = normalize_s3_prefix(prefix)? else {
        return Ok(());
    };
    let expected = format!("{norm}/");
    if !key.starts_with(&expected) {
        return Err(format!(
            "{field} '{key}' must reside under backup prefix '{expected}'"
        ));
    }
    Ok(())
}

/// Validate that a remote cleanup prefix is non-empty, normalized, and strictly nested under
/// `dest_prefix/` when `dest_prefix` is set.
pub fn validate_cleanup_prefix_scope(
    dest_prefix: Option<&str>,
    cleanup_prefix: &str,
) -> Result<String, String> {
    let norm = normalize_s3_prefix(Some(cleanup_prefix))?
        .ok_or_else(|| "refusing remote S3 backup cleanup with an empty prefix".to_string())?;
    ensure_key_under_prefix(&norm, dest_prefix, "remote backup prefix")?;
    Ok(norm)
}

/// Validate a remote backup prefix against an [`crate::crd::S3BackupDestination`].
pub fn validate_remote_cleanup_prefix(
    dest: &crate::crd::S3BackupDestination,
    backup_prefix: &str,
) -> Result<String, String> {
    validate_cleanup_prefix_scope(dest.prefix.as_deref(), backup_prefix)
}

/// Guard `backup-exec` against recursive self-backup when `include_s3_artifacts == true`
/// and source/backup share a bucket with empty or overlapping prefixes.
pub fn validate_backup_s3_prefixes(
    source_bucket: &str,
    source_prefix: Option<&str>,
    backup_bucket: &str,
    backup_prefix: Option<&str>,
    include_s3_artifacts: bool,
) -> Result<(), String> {
    let _ = normalize_s3_prefix(source_prefix)?;
    let _ = normalize_s3_prefix(backup_prefix)?;
    if !include_s3_artifacts {
        return Ok(());
    }
    if source_bucket.trim() != backup_bucket.trim() {
        return Ok(());
    }
    validate_disjoint_s3_prefixes(
        source_bucket,
        source_prefix,
        backup_bucket,
        backup_prefix,
        true,
    )
    .map_err(|err| format!("recursive self-backup guard rejected S3 configuration: {err}"))
}

fn key_resides_under_prefix(key: &str, normalized_prefix: &str) -> bool {
    key == normalized_prefix || key.starts_with(&format!("{normalized_prefix}/"))
}

/// Guard `restore-exec` purge mode against empty source prefix or any overlap with the
/// backup destination prefix, manifest parent prefix, or listed backup object keys.
pub fn validate_restore_purge_safety(
    source_bucket: &str,
    source_prefix: Option<&str>,
    backup_bucket: &str,
    backup_prefix: Option<&str>,
    manifest_key: &str,
    manifest: &BackupManifest,
    purge_before_restore: bool,
) -> Result<(), String> {
    if !purge_before_restore {
        return Ok(());
    }
    validate_disjoint_s3_prefixes(
        source_bucket,
        source_prefix,
        backup_bucket,
        backup_prefix,
        true,
    )?;
    validate_disjoint_s3_prefixes(
        source_bucket,
        source_prefix,
        backup_bucket,
        object_parent_prefix(manifest_key),
        true,
    )?;
    if source_bucket.trim() == backup_bucket.trim() {
        let src_norm = normalize_s3_prefix(source_prefix)?.ok_or_else(|| {
            "purgeS3PrefixBeforeRestore requires a non-empty target S3 keyPrefix".to_string()
        })?;
        if key_resides_under_prefix(&manifest.postgres_dump_key, &src_norm) {
            return Err(format!(
                "purgeS3PrefixBeforeRestore is unsafe: postgresDumpKey '{}' resides inside target prefix '{}'",
                manifest.postgres_dump_key, src_norm
            ));
        }
        for obj in &manifest.s3_objects {
            if key_resides_under_prefix(&obj.backup_key, &src_norm) {
                return Err(format!(
                    "purgeS3PrefixBeforeRestore is unsafe: backup object '{}' resides inside target prefix '{}'",
                    obj.backup_key, src_norm
                ));
            }
        }
    }
    Ok(())
}

fn is_concurrent_not_found_error(err: &str) -> bool {
    if err.contains("NoSuchBucket") || err.contains("AccessDenied") || err.contains("403") {
        return false;
    }
    err.contains("NoSuchKey") || err.contains("NotFound") || err.contains("status: 404")
}

/// Copy all source S3 objects under `source_prefix` into `<backup_root>/s3/` computing SHA-256.
///
/// Streams each object through a private temporary file (bounding RAM and enabling multipart upload
/// for objects > 16 MiB) and skips objects that vanish concurrently (`NoSuchKey`/404) during hot
/// online backups with a structured warning instead of aborting the entire backup.
pub async fn backup_s3_objects(
    source_store: &dyn ObjectTransferStore,
    backup_store: &dyn ObjectTransferStore,
    source_prefix: Option<&str>,
    backup_root: &str,
) -> Result<Vec<BackupS3Object>, String> {
    let norm_src = normalize_s3_prefix(source_prefix)?;
    let list_prefix = match norm_src {
        Some(ref p) => format!("{p}/"),
        None => String::new(),
    };
    let mut keys = source_store.list_keys(&list_prefix).await?;
    keys.sort();

    let scratch = tempfile::Builder::new()
        .prefix("agistack-s3-backup-")
        .tempdir()
        .map_err(|err| format!("failed to create S3 backup temp directory: {err}"))?;
    let tmp_path = scratch.path().join("object.bin");

    let mut copied = Vec::new();
    for full_key in keys {
        if full_key.ends_with('/') {
            continue;
        }
        let relative_key = if list_prefix.is_empty() {
            full_key.clone()
        } else {
            full_key
                .strip_prefix(&list_prefix)
                .ok_or_else(|| {
                    format!("source S3 key '{full_key}' does not start with expected prefix '{list_prefix}'")
                })?
                .to_string()
        };
        validate_relative_object_key(&relative_key, "source S3 relativeKey")?;

        let _ = std::fs::remove_file(&tmp_path);
        match source_store.get_object_file(&full_key, &tmp_path).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::warn!(
                    key = %full_key,
                    "source S3 object disappeared concurrently during hot backup; skipping"
                );
                continue;
            }
            Err(ref err) if is_concurrent_not_found_error(err) => {
                tracing::warn!(
                    key = %full_key,
                    error = %err,
                    "source S3 object returned 404/NoSuchKey during hot backup; skipping"
                );
                continue;
            }
            Err(err) => return Err(err),
        }

        let (sha256, byte_len) = super::manifest::sha256_file_hex(&tmp_path)?;
        let backup_key = format!("{backup_root}/s3/{relative_key}");
        let put_res = backup_store
            .put_object_file(&backup_key, &tmp_path, None)
            .await;
        let _ = std::fs::remove_file(&tmp_path);
        put_res?;

        copied.push(BackupS3Object {
            relative_key,
            backup_key,
            sha256,
            bytes: byte_len,
        });
    }
    Ok(copied)
}

/// Verify that every S3 object listed in `objects` exists in `backup_store` and matches SHA-256 + length.
pub async fn verify_backup_s3_objects(
    backup_store: &dyn ObjectTransferStore,
    objects: &[BackupS3Object],
) -> Result<(), String> {
    if objects.is_empty() {
        return Ok(());
    }
    let scratch = tempfile::Builder::new()
        .prefix("agistack-s3-verify-")
        .tempdir()
        .map_err(|err| format!("failed to create S3 verify temp directory: {err}"))?;
    let tmp_path = scratch.path().join("verify.bin");

    for obj in objects {
        validate_relative_object_key(&obj.relative_key, "s3Object.relativeKey")?;
        validate_relative_object_key(&obj.backup_key, "s3Object.backupKey")?;
        let _ = std::fs::remove_file(&tmp_path);
        let downloaded = backup_store
            .get_object_file(&obj.backup_key, &tmp_path)
            .await?
            .ok_or_else(|| format!("backup S3 object '{}' is missing", obj.backup_key))?;
        if downloaded != obj.bytes {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "checksum size mismatch for '{}': expected {} bytes, got {downloaded}",
                obj.backup_key, obj.bytes
            ));
        }
        let res = super::s3_restore::verify_file_checksum(
            &obj.backup_key,
            &tmp_path,
            obj.bytes,
            &obj.sha256,
        );
        let _ = std::fs::remove_file(&tmp_path);
        res?;
    }
    Ok(())
}

/// Parameters controlling an S3 restore operation.
pub struct S3RestoreParams<'a> {
    pub source_bucket: &'a str,
    pub source_prefix: Option<&'a str>,
    pub backup_bucket: &'a str,
    pub backup_prefix: Option<&'a str>,
    pub manifest_key: &'a str,
    pub manifest: &'a BackupManifest,
    pub purge_before_restore: bool,
}

/// Summary counts produced by [`restore_s3_objects`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct S3RestoreOutcome {
    pub restored_count: u64,
    pub purged_count: u64,
}

/// Restore S3 objects into `source_store` (upsert/merge by default; safe upsert-before-delete
/// surplus purge when opted in).
pub async fn restore_s3_objects(
    source_store: &dyn ObjectTransferStore,
    backup_store: &dyn ObjectTransferStore,
    params: &S3RestoreParams<'_>,
) -> Result<S3RestoreOutcome, String> {
    super::s3_restore::restore_s3_objects_with_staged(source_store, backup_store, params, None)
        .await
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// Deterministic in-memory [`ObjectTransferStore`] for unit and orchestration tests.
    pub struct MemoryObjectTransferStore {
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
        limits: TransferLimits,
    }

    impl Default for MemoryObjectTransferStore {
        fn default() -> Self {
            Self::with_limits(TransferLimits::default())
        }
    }

    impl MemoryObjectTransferStore {
        pub fn with_limits(limits: TransferLimits) -> Self {
            Self {
                objects: Mutex::new(BTreeMap::new()),
                limits,
            }
        }

        pub fn seed(&self, key: impl Into<String>, bytes: impl Into<Vec<u8>>) {
            self.objects
                .lock()
                .expect("lock memory store")
                .insert(key.into(), bytes.into());
        }

        pub fn snapshot(&self) -> BTreeMap<String, Vec<u8>> {
            self.objects.lock().expect("lock memory store").clone()
        }
    }

    #[async_trait]
    impl ObjectTransferStore for MemoryObjectTransferStore {
        fn max_object_bytes(&self) -> usize {
            self.limits.max_object_bytes
        }

        fn max_dump_bytes(&self) -> u64 {
            self.limits.max_dump_bytes
        }

        async fn list_keys(&self, prefix: &str) -> Result<Vec<String>, String> {
            let guard = self.objects.lock().expect("lock memory store");
            Ok(guard
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }

        async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            let Some(bytes) = self
                .objects
                .lock()
                .expect("lock memory store")
                .get(key)
                .cloned()
            else {
                return Ok(None);
            };
            if bytes.len() > self.limits.max_object_bytes {
                return Err(format!(
                    "S3 get failed for key '{key}': object size {} bytes exceeds max_object_bytes limit ({} bytes)",
                    bytes.len(),
                    self.limits.max_object_bytes
                ));
            }
            Ok(Some(bytes))
        }

        async fn put_bytes(
            &self,
            key: &str,
            bytes: Vec<u8>,
            _content_type: Option<&str>,
        ) -> Result<(), String> {
            if bytes.len() > self.limits.max_object_bytes {
                return Err(format!(
                    "S3 put rejected for key '{key}': object size {} bytes exceeds max_object_bytes limit ({} bytes)",
                    bytes.len(),
                    self.limits.max_object_bytes
                ));
            }
            self.objects
                .lock()
                .expect("lock memory store")
                .insert(key.to_string(), bytes);
            Ok(())
        }

        async fn put_file(
            &self,
            key: &str,
            path: &Path,
            _content_type: Option<&str>,
        ) -> Result<u64, String> {
            let meta = std::fs::metadata(path).map_err(|e| {
                format!("failed to stat file '{}' for '{key}': {e}", path.display())
            })?;
            if meta.len() > self.limits.max_dump_bytes {
                return Err(format!(
                    "S3 file upload failed for key '{key}': file size {} bytes exceeds max_dump_bytes limit ({} bytes)",
                    meta.len(),
                    self.limits.max_dump_bytes
                ));
            }
            let bytes = std::fs::read(path).map_err(|e| {
                format!("failed to read file '{}' for '{key}': {e}", path.display())
            })?;
            let len = bytes.len() as u64;
            if len > self.limits.max_dump_bytes {
                return Err(format!(
                    "S3 file upload failed for key '{key}': file size {len} bytes exceeds max_dump_bytes limit ({} bytes)",
                    self.limits.max_dump_bytes
                ));
            }
            self.objects
                .lock()
                .expect("lock memory store")
                .insert(key.to_string(), bytes);
            Ok(len)
        }

        async fn get_file(&self, key: &str, dest: &Path) -> Result<Option<u64>, String> {
            let Some(bytes) = self
                .objects
                .lock()
                .expect("lock memory store")
                .get(key)
                .cloned()
            else {
                return Ok(None);
            };
            let len = bytes.len() as u64;
            if len > self.limits.max_dump_bytes {
                return Err(format!(
                    "S3 file download failed for key '{key}': object size {len} bytes exceeds max_dump_bytes limit ({} bytes)",
                    self.limits.max_dump_bytes
                ));
            }
            std::fs::write(dest, &bytes)
                .map_err(|e| format!("failed to write '{}' for '{key}': {e}", dest.display()))?;
            Ok(Some(len))
        }

        async fn delete_key(&self, key: &str) -> Result<(), String> {
            self.objects.lock().expect("lock memory store").remove(key);
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "s3_sync_tests.rs"]
mod tests;
