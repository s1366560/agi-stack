//! Streaming staging, checksum verification, and safe upsert-before-delete S3 restore helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::manifest::{sha256_file_hex, validate_relative_object_key, BackupS3Object};
use super::s3_sync::{
    normalize_s3_prefix, validate_restore_purge_safety, verify_backup_s3_objects,
    ObjectTransferStore, S3RestoreOutcome, S3RestoreParams,
};

/// Maximum cumulative S3 artifact bytes staged in local scratch during Phase 1 of restore
/// to eliminate redundant 2nd downloads without exhausting container `/tmp` `emptyDir`.
pub const DEFAULT_RESTORE_STAGING_BUDGET_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn verify_file_checksum(
    label: &str,
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), String> {
    let (actual_sha, actual_bytes) = sha256_file_hex(path)?;
    if actual_bytes != expected_bytes {
        return Err(format!(
            "checksum size mismatch for '{label}': expected {expected_bytes} bytes, got {actual_bytes}"
        ));
    }
    if !actual_sha.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "SHA-256 checksum mismatch for '{label}': expected {expected_sha256}, got {actual_sha}"
        ));
    }
    Ok(())
}

/// Download and SHA-256 verify all S3 objects once into `staging_dir` when their total size fits
/// within `max_staged_bytes`; otherwise verify streamingly via a single temporary file and return `None`.
pub async fn stage_and_verify_backup_s3_objects(
    backup_store: &dyn ObjectTransferStore,
    objects: &[BackupS3Object],
    staging_dir: &Path,
    max_staged_bytes: u64,
) -> Result<Option<BTreeMap<String, PathBuf>>, String> {
    if objects.is_empty() {
        return Ok(Some(BTreeMap::new()));
    }
    let mut total_bytes: u64 = 0;
    for obj in objects {
        validate_relative_object_key(&obj.relative_key, "s3Object.relativeKey")?;
        validate_relative_object_key(&obj.backup_key, "s3Object.backupKey")?;
        total_bytes = total_bytes.saturating_add(obj.bytes);
    }
    if total_bytes > max_staged_bytes {
        verify_backup_s3_objects(backup_store, objects).await?;
        return Ok(None);
    }

    fs::create_dir_all(staging_dir).map_err(|err| {
        format!(
            "failed to create S3 restore staging directory '{}': {err}",
            staging_dir.display()
        )
    })?;
    let mut staged = BTreeMap::new();
    for (idx, obj) in objects.iter().enumerate() {
        let dest = staging_dir.join(format!("obj-{idx}.bin"));
        let downloaded = backup_store
            .get_object_file(&obj.backup_key, &dest)
            .await?
            .ok_or_else(|| format!("backup S3 object '{}' is missing", obj.backup_key))?;
        if downloaded != obj.bytes {
            let _ = fs::remove_file(&dest);
            return Err(format!(
                "checksum size mismatch for '{}': expected {} bytes, got {downloaded}",
                obj.backup_key, obj.bytes
            ));
        }
        if let Err(err) = verify_file_checksum(&obj.backup_key, &dest, obj.bytes, &obj.sha256) {
            let _ = fs::remove_file(&dest);
            return Err(err);
        }
        staged.insert(obj.backup_key.clone(), dest);
    }
    Ok(Some(staged))
}

/// Restore S3 objects into `source_store` using optional pre-verified staged files.
///
/// Always upserts ALL restored objects FIRST (streaming from staged file or temp file so large
/// objects use multipart upload without buffering in heap RAM). When `purge_before_restore` is
/// enabled, deletes ONLY surplus keys not in the backup manifest AFTER every restored object has
/// succeeded, using batched `DeleteObjects` (`delete_keys_batch`).
pub async fn restore_s3_objects_with_staged(
    source_store: &dyn ObjectTransferStore,
    backup_store: &dyn ObjectTransferStore,
    params: &S3RestoreParams<'_>,
    staged: Option<&BTreeMap<String, PathBuf>>,
) -> Result<S3RestoreOutcome, String> {
    validate_restore_purge_safety(
        params.source_bucket,
        params.source_prefix,
        params.backup_bucket,
        params.backup_prefix,
        params.manifest_key,
        params.manifest,
        params.purge_before_restore,
    )?;

    let norm_src = normalize_s3_prefix(params.source_prefix)?;
    let mut scratch_dir: Option<tempfile::TempDir> = None;
    let mut restored_keys = BTreeSet::new();
    let mut restored_count: u64 = 0;

    for (idx, obj) in params.manifest.s3_objects.iter().enumerate() {
        validate_relative_object_key(&obj.relative_key, "s3Object.relativeKey")?;
        validate_relative_object_key(&obj.backup_key, "s3Object.backupKey")?;

        let target_key = match norm_src {
            Some(ref p) => format!("{p}/{}", obj.relative_key),
            None => obj.relative_key.clone(),
        };

        if let Some(staged_path) = staged.and_then(|m| m.get(&obj.backup_key)) {
            source_store
                .put_object_file(&target_key, staged_path, None)
                .await?;
            let _ = fs::remove_file(staged_path);
        } else {
            let dir = match scratch_dir.as_ref() {
                Some(d) => d,
                None => {
                    let created = tempfile::Builder::new()
                        .prefix("agistack-s3-restore-")
                        .tempdir()
                        .map_err(|err| {
                            format!("failed to create S3 restore temp directory: {err}")
                        })?;
                    scratch_dir.insert(created)
                }
            };
            let tmp_path = dir.path().join(format!("obj-{idx}.bin"));
            let downloaded = backup_store
                .get_object_file(&obj.backup_key, &tmp_path)
                .await?
                .ok_or_else(|| format!("backup S3 object '{}' is missing", obj.backup_key))?;
            if downloaded != obj.bytes {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "checksum size mismatch for '{}': expected {} bytes, got {downloaded}",
                    obj.backup_key, obj.bytes
                ));
            }
            if let Err(err) =
                verify_file_checksum(&obj.backup_key, &tmp_path, obj.bytes, &obj.sha256)
            {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
            let put_res = source_store
                .put_object_file(&target_key, &tmp_path, None)
                .await;
            let _ = fs::remove_file(&tmp_path);
            put_res?;
        }

        restored_keys.insert(target_key);
        restored_count += 1;
    }

    let mut purged_count: u64 = 0;
    if params.purge_before_restore {
        let target_prefix = norm_src.as_deref().ok_or_else(|| {
            "purgeS3PrefixBeforeRestore requires a non-empty target S3 keyPrefix".to_string()
        })?;
        let purge_scope = format!("{target_prefix}/");
        let existing_keys = source_store.list_keys(&purge_scope).await?;
        let mut surplus = Vec::new();
        for key in existing_keys {
            if !key.starts_with(&purge_scope) {
                return Err(format!(
                    "refusing to delete key '{key}' outside validated purge prefix '{purge_scope}'"
                ));
            }
            if !restored_keys.contains(&key) {
                surplus.push(key);
            }
        }
        if !surplus.is_empty() {
            purged_count = source_store.delete_keys_batch(&surplus).await?;
        }
    }

    Ok(S3RestoreOutcome {
        restored_count,
        purged_count,
    })
}
