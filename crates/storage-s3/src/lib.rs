//! S3/MinIO adapter for the [`ObjectStore`] and [`SpillStorePort`](agistack_core::agent::spill::SpillStorePort)
//! ports — the production Cloud blob & spill storage tier.

pub mod attachment_store;
pub mod config;
mod file_transfer;
pub mod plugin_artifact_store;
#[cfg(test)]
mod pr2c_tests;
pub mod prepared_spill_objects;
pub mod spill_store;

use async_trait::async_trait;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::Client;

use agistack_core::ports::{CoreError, CoreResult, ObjectMeta, ObjectStore};

pub use attachment_store::{S3AttachmentBlobStore, S3AttachmentStore, MAX_S3_ATTACHMENT_BYTES};
pub use config::{
    validate_bucket_name, validate_endpoint_url, validate_id, validate_key_prefix, S3Config,
    DEFAULT_CONNECT_TIMEOUT_MS, DEFAULT_OPERATION_TIMEOUT_MS,
    DEFAULT_PLUGIN_ARTIFACT_ATTEMPT_TIMEOUT_MS, DEFAULT_PLUGIN_ARTIFACT_MAX_RETRY_ATTEMPTS,
    DEFAULT_STREAM_IDLE_TIMEOUT_MS, MAX_ALLOWED_RETRY_ATTEMPTS,
};
pub use file_transfer::{
    DEFAULT_STREAM_IDLE_TIMEOUT, MULTIPART_PART_SIZE_BYTES, MULTIPART_THRESHOLD_BYTES,
};
pub use plugin_artifact_store::{
    validate_archive_sha256, validate_storage_generation, PluginArtifactKey, PutPluginArtifact,
    S3PluginArtifactStore, StoredPluginArtifact, MAX_PLUGIN_ARTIFACT_BYTES,
    PLUGIN_ARTIFACT_NAMESPACE,
};
pub use prepared_spill_objects::{PreparedSpillObjects, PutSpillObject};
pub use spill_store::{
    InMemorySpillReservationLedger, S3SpillStore, SpillQuotaPort, SpillReservation,
    SpillReservationLedger, SpillReservationOutcome,
};

/// Default safety ceiling (`64 MiB`) on [`ObjectStore::get`] to prevent OOM on unbounded objects.
pub const DEFAULT_MAX_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Connect to an S3-compatible endpoint (AWS S3 or MinIO) using legacy positional args,
/// forcing path-style addressing and ensuring `bucket` exists.
pub async fn connect(
    endpoint: Option<&str>,
    region: &str,
    access_key: &str,
    secret_key: &str,
    bucket: &str,
) -> CoreResult<S3ObjectStore> {
    let mut cfg = S3Config::new(bucket, region, access_key, secret_key);
    cfg.endpoint = endpoint.map(str::to_string);
    cfg.force_path_style = true;
    cfg.ensure_bucket = true;
    connect_with_config(&cfg).await
}

/// Connect to an S3-compatible endpoint using validated [`S3Config`].
///
/// When `cfg.ensure_bucket` is true, creates the bucket idempotently; otherwise verifies
/// reachability and bucket permissions via `HeadBucket` so misconfigured Cloud boots fail fast.
pub async fn connect_with_config(cfg: &S3Config) -> CoreResult<S3ObjectStore> {
    let client = cfg.build_sdk_client()?;
    if cfg.ensure_bucket {
        match client.create_bucket().bucket(&cfg.bucket).send().await {
            Ok(_) => {}
            Err(e) => {
                let msg = format!("{e:?}");
                if !(msg.contains("BucketAlreadyOwnedByYou") || msg.contains("BucketAlreadyExists"))
                {
                    return Err(gerr(e));
                }
            }
        }
    } else {
        client
            .head_bucket()
            .bucket(&cfg.bucket)
            .send()
            .await
            .map_err(|e| {
                CoreError::Storage(format!(
                    "S3 bucket '{}' preflight check failed: {}",
                    cfg.bucket,
                    summarize_sdk_error(&e)
                ))
            })?;
    }

    let stream_idle_timeout = std::time::Duration::from_millis(
        cfg.stream_idle_timeout_ms
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS),
    );
    Ok(S3ObjectStore {
        client,
        bucket: cfg.bucket.clone(),
        stream_idle_timeout,
    })
}

/// Production [`ObjectStore`] backed by an S3 bucket.
#[derive(Clone)]
pub struct S3ObjectStore {
    client: Client,
    bucket: String,
    stream_idle_timeout: std::time::Duration,
}

impl S3ObjectStore {
    /// Wrap an already-configured client + bucket.
    pub fn new(client: Client, bucket: impl Into<String>) -> Self {
        Self {
            client,
            bucket: bucket.into(),
            stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
        }
    }

    pub fn with_stream_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Verify bucket reachability and credentials via S3 `HeadBucket`.
    pub async fn head_bucket(&self) -> CoreResult<()> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map_err(|e| {
                CoreError::Storage(format!(
                    "S3 bucket '{}' head_bucket check failed: {}",
                    self.bucket,
                    summarize_sdk_error(&e)
                ))
            })?;
        Ok(())
    }

    /// Stream an object with an explicit upper bound (`max_bytes`) checking both
    /// `Content-Length` and incremental chunk counts to prevent unbounded allocations.
    pub async fn get_bounded(&self, key: &str, max_bytes: usize) -> CoreResult<Option<Vec<u8>>> {
        let mut out = match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => out,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(gerr(e)),
        };
        if out
            .content_length()
            .is_some_and(|n| n < 0 || n as u64 > max_bytes as u64)
        {
            return Err(CoreError::Storage(format!(
                "S3 object '{key}' exceeds max_bytes limit ({max_bytes})"
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) =
            match tokio::time::timeout(self.stream_idle_timeout, out.body.try_next()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(e)) => return Err(gerr(e)),
                Err(_) => {
                    return Err(CoreError::Storage(format!(
                        "S3 object '{key}' stream idle timeout after {}ms",
                        self.stream_idle_timeout.as_millis()
                    )));
                }
            }
        {
            if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
                return Err(CoreError::Storage(format!(
                    "S3 object '{key}' exceeded max_bytes limit ({max_bytes}) while streaming"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Some(bytes))
    }

    /// Delete keys in batches of up to 1,000 objects via S3 `DeleteObjects`.
    /// Treats `NoSuchBucket` cleanly as 0 deleted objects.
    pub async fn delete_objects_batch(&self, keys: &[String]) -> CoreResult<u64> {
        use aws_sdk_s3::types::{Delete, ObjectIdentifier};

        const MAX_DELETE_BATCH: usize = 1000;
        let mut deleted: u64 = 0;
        for chunk in keys.chunks(MAX_DELETE_BATCH) {
            if chunk.is_empty() {
                continue;
            }
            let mut objects = Vec::with_capacity(chunk.len());
            for key in chunk {
                let id = ObjectIdentifier::builder()
                    .key(key)
                    .build()
                    .map_err(|e| CoreError::Storage(format!("invalid S3 key '{key}': {e}")))?;
                objects.push(id);
            }
            let delete = Delete::builder()
                .set_objects(Some(objects))
                .quiet(true)
                .build()
                .map_err(|e| CoreError::Storage(format!("build S3 DeleteObjects request: {e}")))?;
            match self
                .client
                .delete_objects()
                .bucket(&self.bucket)
                .delete(delete)
                .send()
                .await
            {
                Ok(out) => {
                    if let Some(first_err) = out.errors().first() {
                        return Err(CoreError::Storage(format!(
                            "S3 batch delete failed for key '{}': {} ({})",
                            first_err.key().unwrap_or("<unknown>"),
                            first_err.code().unwrap_or("Unknown"),
                            first_err.message().unwrap_or("no message"),
                        )));
                    }
                    deleted = deleted.saturating_add(chunk.len() as u64);
                }
                Err(e) if is_no_such_bucket(&e) => return Ok(deleted),
                Err(e) => return Err(gerr(e)),
            }
        }
        Ok(deleted)
    }

    /// List and batch-delete all objects strictly under a non-empty `prefix` directory boundary,
    /// streaming `ListObjectsV2` pages and calling `DeleteObjects` (`<= 1000` keys per page)
    /// as pages arrive so memory stays O(1 page).
    ///
    /// Rejects empty, slash-only, or path-traversal prefixes and enforces a trailing `'/'`
    /// segment boundary so `"nightly/bk-1"` never deletes sibling keys like `"nightly/bk-10/..."`.
    /// Treats `NoSuchBucket` cleanly as 0 objects deleted.
    pub async fn delete_prefix(&self, prefix: &str) -> CoreResult<u64> {
        let trimmed = prefix.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(CoreError::Plan(
                "refusing S3 delete_prefix with an empty or invalid prefix".into(),
            ));
        }
        let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty()
            || segments
                .iter()
                .any(|&seg| seg.trim().is_empty() || seg == "." || seg == "..")
        {
            return Err(CoreError::Plan(format!(
                "refusing S3 delete_prefix with invalid or root-only prefix '{prefix}'"
            )));
        }
        let scope = format!("{}/", segments.join("/"));
        let mut total_deleted: u64 = 0;
        let mut continuation: Option<String> = None;
        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(&scope);
            if let Some(token) = &continuation {
                req = req.continuation_token(token);
            }
            let out = match req.send().await {
                Ok(out) => out,
                Err(e) if is_no_such_bucket(&e) => return Ok(total_deleted),
                Err(e) => return Err(gerr(e)),
            };
            let mut page_keys = Vec::with_capacity(out.contents().len());
            for obj in out.contents() {
                if let Some(k) = obj.key() {
                    if !k.starts_with(&scope) {
                        return Err(CoreError::Storage(format!(
                            "refusing S3 delete_prefix: listed key outside expected prefix '{scope}'"
                        )));
                    }
                    page_keys.push(k.to_string());
                }
            }
            if !page_keys.is_empty() {
                total_deleted =
                    total_deleted.saturating_add(self.delete_objects_batch(&page_keys).await?);
            }
            if out.is_truncated().unwrap_or(false) {
                continuation = out.next_continuation_token().map(str::to_string);
                if continuation.is_none() {
                    return Err(CoreError::Storage(
                        "S3 list response truncated without next_continuation_token".into(),
                    ));
                }
            } else {
                break;
            }
        }
        Ok(total_deleted)
    }
}

/// Return `true` when an S3 error diagnostic clearly indicates a missing bucket (`NoSuchBucket`
/// or a `HeadBucket` 404 `NotFound` response), while never matching `403`/`AccessDenied`.
pub fn is_no_such_bucket_message(msg: &str) -> bool {
    if msg.contains("AccessDenied") || msg.contains("Forbidden") || msg.contains("403") {
        return false;
    }
    if msg.contains("NoSuchBucket") {
        return true;
    }
    msg.contains("preflight check failed")
        && (msg.contains("NotFound") || msg.contains("status: 404"))
}

fn is_no_such_bucket<E, R>(err: &SdkError<E, R>) -> bool
where
    E: std::fmt::Debug,
    R: std::fmt::Debug,
{
    let dbg = format!("{err:?}");
    dbg.contains("NoSuchBucket")
}

fn summarize_sdk_error<E, R>(err: &SdkError<E, R>) -> String
where
    E: std::fmt::Debug,
    R: std::fmt::Debug,
{
    match err {
        SdkError::ServiceError(ctx) => format!("{:?}", ctx.err()),
        other => format!("{other:?}"),
    }
}

fn gerr<E: std::fmt::Debug>(e: E) -> CoreError {
    CoreError::Storage(format!("{e:?}"))
}

fn is_not_found<E, R>(err: &SdkError<E, R>) -> bool
where
    E: std::fmt::Debug,
    R: std::fmt::Debug,
{
    if let SdkError::ServiceError(ctx) = err {
        let dbg = format!("{:?}", ctx.err());
        if dbg.contains("NoSuchBucket") {
            return false;
        }
        if dbg.contains("NoSuchKey") || dbg.contains("NotFound") {
            return true;
        }
    }
    let dbg = format!("{err:?}");
    if dbg.contains("NoSuchBucket") {
        return false;
    }
    dbg.contains("NoSuchKey") || dbg.contains("NotFound") || dbg.contains("status: 404")
}

#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: Option<&str>) -> CoreResult<()> {
        let mut req = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(bytes));
        if let Some(ct) = content_type {
            req = req.content_type(ct);
        }
        req.send().await.map_err(gerr)?;
        Ok(())
    }

    async fn get(&self, key: &str) -> CoreResult<Option<Vec<u8>>> {
        self.get_bounded(key, DEFAULT_MAX_OBJECT_BYTES).await
    }

    async fn stat(&self, key: &str) -> CoreResult<Option<ObjectMeta>> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => Ok(Some(ObjectMeta {
                size: out.content_length().unwrap_or(0).max(0) as u64,
                content_type: out.content_type().map(str::to_string),
            })),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(gerr(e)),
        }
    }

    async fn delete(&self, key: &str) -> CoreResult<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(gerr)?;
        Ok(())
    }

    async fn list(&self, prefix: &str) -> CoreResult<Vec<String>> {
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix);
            if let Some(token) = &continuation {
                req = req.continuation_token(token);
            }
            let out = req.send().await.map_err(gerr)?;
            for obj in out.contents() {
                if let Some(k) = obj.key() {
                    keys.push(k.to_string());
                }
            }
            if out.is_truncated().unwrap_or(false) {
                continuation = out.next_continuation_token().map(str::to_string);
                if continuation.is_none() {
                    return Err(CoreError::Storage(
                        "S3 list response truncated without next_continuation_token".into(),
                    ));
                }
            } else {
                break;
            }
        }
        keys.sort();
        Ok(keys)
    }
}
