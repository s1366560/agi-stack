//! Bounded streaming file upload (with multipart support) and download for [`S3ObjectStore`].

use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::Path;

use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};

use agistack_core::ports::{CoreError, CoreResult, ObjectStore};

use crate::{gerr, is_not_found, S3ObjectStore, DEFAULT_STREAM_IDLE_TIMEOUT_MS};

/// Threshold and part size (`16 MiB`) for S3 multipart file uploads.
/// Exceeds S3's 5 MiB minimum part size while bounding in-flight RAM per part.
pub const MULTIPART_PART_SIZE_BYTES: usize = 16 * 1024 * 1024;
/// Objects larger than `16 MiB` stream via S3 Multipart Upload instead of single `PutObject`.
pub const MULTIPART_THRESHOLD_BYTES: usize = MULTIPART_PART_SIZE_BYTES;
/// Default per-chunk stream idle timeout (`60s`) for S3 downloads.
pub const DEFAULT_STREAM_IDLE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(DEFAULT_STREAM_IDLE_TIMEOUT_MS);
const MAX_MULTIPART_PARTS: i32 = 10_000;

impl S3ObjectStore {
    /// Upload a local file to S3 while enforcing `max_bytes` before and during transfer.
    ///
    /// Files up to `MULTIPART_PART_SIZE_BYTES` (16 MiB) use a single `PutObject`; larger
    /// files stream via S3 Multipart Upload in 16 MiB parts with best-effort abort on error,
    /// avoiding loading multi-GiB PostgreSQL dumps into memory.
    pub async fn put_file_bounded(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        max_bytes: u64,
    ) -> CoreResult<u64> {
        self.put_file_bounded_with_part_size(
            key,
            path,
            content_type,
            max_bytes,
            MULTIPART_PART_SIZE_BYTES,
        )
        .await
    }

    /// Upload a local file to S3 while racing against a cancellation future (`SIGTERM`/`SIGINT`).
    ///
    /// If cancelled mid-multipart upload, stops uploading immediately and performs a bounded
    /// best-effort `AbortMultipartUpload` before returning an error.
    pub async fn put_file_bounded_cancellable<C>(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        max_bytes: u64,
        cancel: C,
    ) -> CoreResult<u64>
    where
        C: std::future::Future<Output = ()> + Send,
    {
        self.put_file_bounded_with_part_size_cancellable(
            key,
            path,
            content_type,
            max_bytes,
            MULTIPART_PART_SIZE_BYTES,
            cancel,
        )
        .await
    }

    pub(crate) async fn put_file_bounded_with_part_size(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        max_bytes: u64,
        part_size: usize,
    ) -> CoreResult<u64> {
        self.put_file_bounded_with_part_size_cancellable(
            key,
            path,
            content_type,
            max_bytes,
            part_size,
            std::future::pending::<()>(),
        )
        .await
    }

    pub(crate) async fn put_file_bounded_with_part_size_cancellable<C>(
        &self,
        key: &str,
        path: &Path,
        content_type: Option<&str>,
        max_bytes: u64,
        part_size: usize,
        cancel: C,
    ) -> CoreResult<u64>
    where
        C: std::future::Future<Output = ()> + Send,
    {
        let mut cancel = std::pin::pin!(cancel);
        let part_size = part_size.max(1);
        let meta = fs::metadata(path).map_err(|e| {
            CoreError::Storage(format!(
                "failed to stat file '{}' for S3 upload '{key}': {e}",
                path.display()
            ))
        })?;
        let file_len = meta.len();
        if file_len > max_bytes {
            return Err(CoreError::Storage(format!(
                "S3 upload '{key}' exceeds max_bytes limit ({file_len} > {max_bytes})"
            )));
        }
        if file_len <= part_size as u64 {
            let bytes = fs::read(path).map_err(|e| {
                CoreError::Storage(format!(
                    "failed to read file '{}' for S3 upload '{key}': {e}",
                    path.display()
                ))
            })?;
            let actual_len = bytes.len() as u64;
            if actual_len > max_bytes {
                return Err(CoreError::Storage(format!(
                    "S3 upload '{key}' exceeds max_bytes limit ({actual_len} > {max_bytes})"
                )));
            }
            match race_cancel(self.put(key, bytes, content_type), cancel.as_mut()).await {
                Some(res) => res?,
                None => {
                    return Err(CoreError::Storage(format!(
                        "S3 upload '{key}' cancelled by termination signal"
                    )));
                }
            }
            return Ok(actual_len);
        }

        let mut create = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key);
        if let Some(ct) = content_type {
            create = create.content_type(ct);
        }
        let created = match race_cancel(create.send(), cancel.as_mut()).await {
            Some(res) => res.map_err(gerr)?,
            None => {
                return Err(CoreError::Storage(format!(
                    "S3 multipart upload '{key}' cancelled by termination signal"
                )));
            }
        };
        let upload_id = created
            .upload_id()
            .ok_or_else(|| {
                CoreError::Storage(format!(
                    "S3 create_multipart_upload for '{key}' returned no upload_id"
                ))
            })?
            .to_string();

        let upload_outcome = match race_cancel(
            self.upload_multipart_parts(key, path, &upload_id, max_bytes, part_size),
            cancel.as_mut(),
        )
        .await
        {
            Some(res) => res,
            None => Err(CoreError::Storage(format!(
                "S3 multipart upload '{key}' cancelled by termination signal"
            ))),
        };

        match upload_outcome {
            Ok((total, completed_parts)) => {
                let completed = CompletedMultipartUpload::builder()
                    .set_parts(Some(completed_parts))
                    .build();
                let complete_fut = self
                    .client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(completed)
                    .send();
                match race_cancel(complete_fut, cancel.as_mut()).await {
                    Some(Ok(_)) => Ok(total),
                    Some(Err(err)) => {
                        self.abort_multipart_best_effort(key, &upload_id).await;
                        Err(gerr(err))
                    }
                    None => {
                        self.abort_multipart_best_effort(key, &upload_id).await;
                        Err(CoreError::Storage(format!(
                            "S3 multipart upload '{key}' cancelled by termination signal"
                        )))
                    }
                }
            }
            Err(err) => {
                self.abort_multipart_best_effort(key, &upload_id).await;
                Err(err)
            }
        }
    }

    async fn upload_multipart_parts(
        &self,
        key: &str,
        path: &Path,
        upload_id: &str,
        max_bytes: u64,
        part_size: usize,
    ) -> CoreResult<(u64, Vec<CompletedPart>)> {
        let mut file = File::open(path).map_err(|e| {
            CoreError::Storage(format!(
                "failed to open file '{}' for multipart S3 upload '{key}': {e}",
                path.display()
            ))
        })?;
        let mut completed_parts = Vec::new();
        let mut total: u64 = 0;
        let mut part_number: i32 = 1;

        loop {
            let chunk = read_chunk(&mut file, part_size).map_err(|e| {
                CoreError::Storage(format!(
                    "failed to read part {part_number} from '{}' for S3 upload '{key}': {e}",
                    path.display()
                ))
            })?;
            if chunk.is_empty() {
                break;
            }
            if part_number > MAX_MULTIPART_PARTS {
                return Err(CoreError::Storage(format!(
                    "S3 multipart upload '{key}' exceeded maximum {MAX_MULTIPART_PARTS} parts"
                )));
            }
            let next_total = total.saturating_add(chunk.len() as u64);
            if next_total > max_bytes {
                return Err(CoreError::Storage(format!(
                    "S3 upload '{key}' exceeded max_bytes limit ({next_total} > {max_bytes}) while streaming"
                )));
            }
            let out = self
                .client
                .upload_part()
                .bucket(&self.bucket)
                .key(key)
                .upload_id(upload_id)
                .part_number(part_number)
                .body(ByteStream::from(chunk))
                .send()
                .await
                .map_err(gerr)?;
            let etag = out
                .e_tag()
                .ok_or_else(|| {
                    CoreError::Storage(format!(
                        "S3 upload_part {part_number} for '{key}' returned no ETag"
                    ))
                })?
                .to_string();
            completed_parts.push(
                CompletedPart::builder()
                    .e_tag(etag)
                    .part_number(part_number)
                    .build(),
            );
            total = next_total;
            part_number += 1;
        }
        Ok((total, completed_parts))
    }

    async fn abort_multipart_best_effort(&self, key: &str, upload_id: &str) {
        let abort_fut = self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .send();
        match tokio::time::timeout(std::time::Duration::from_secs(5), abort_fut).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    key = %key,
                    upload_id = %upload_id,
                    error = ?err,
                    "failed to abort S3 multipart upload after error/cancellation"
                );
            }
            Err(_) => {
                tracing::warn!(
                    key = %key,
                    upload_id = %upload_id,
                    "timed out aborting S3 multipart upload after error/cancellation"
                );
            }
        }
    }

    /// Stream an S3 object directly to a local file while enforcing `max_bytes`
    /// on both `Content-Length` and streamed chunks, avoiding unbounded RAM usage.
    pub async fn get_to_file_bounded(
        &self,
        key: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> CoreResult<Option<u64>> {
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
            .is_some_and(|n| n < 0 || n as u64 > max_bytes)
        {
            return Err(CoreError::Storage(format!(
                "S3 object '{key}' exceeds max_bytes limit ({max_bytes})"
            )));
        }
        let file = File::create(dest).map_err(|e| {
            CoreError::Storage(format!(
                "failed to create destination file '{}' for S3 object '{key}': {e}",
                dest.display()
            ))
        })?;
        let mut writer = BufWriter::new(file);
        let mut written: u64 = 0;

        while let Some(chunk) =
            match tokio::time::timeout(self.stream_idle_timeout, out.body.try_next()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(e)) => {
                    drop(writer);
                    let _ = fs::remove_file(dest);
                    return Err(gerr(e));
                }
                Err(_) => {
                    drop(writer);
                    let _ = fs::remove_file(dest);
                    return Err(CoreError::Storage(format!(
                        "S3 object '{key}' stream idle timeout after {}ms",
                        self.stream_idle_timeout.as_millis()
                    )));
                }
            }
        {
            let next_written = written.saturating_add(chunk.len() as u64);
            if next_written > max_bytes {
                drop(writer);
                let _ = fs::remove_file(dest);
                return Err(CoreError::Storage(format!(
                    "S3 object '{key}' exceeded max_bytes limit ({max_bytes}) while streaming"
                )));
            }
            if let Err(e) = writer.write_all(&chunk) {
                drop(writer);
                let _ = fs::remove_file(dest);
                return Err(CoreError::Storage(format!(
                    "failed to write streamed S3 object '{key}' to '{}': {e}",
                    dest.display()
                )));
            }
            written = next_written;
        }
        if let Err(e) = writer.flush() {
            drop(writer);
            let _ = fs::remove_file(dest);
            return Err(CoreError::Storage(format!(
                "failed to flush streamed S3 object '{key}' to '{}': {e}",
                dest.display()
            )));
        }
        Ok(Some(written))
    }
}

fn read_chunk(file: &mut File, capacity: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(capacity.min(64 * 1024));
    file.take(capacity as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

async fn race_cancel<F, C, T>(fut: F, cancel: C) -> Option<T>
where
    F: std::future::Future<Output = T>,
    C: std::future::Future<Output = ()>,
{
    let mut fut = std::pin::pin!(fut);
    let mut cancel = std::pin::pin!(cancel);
    std::future::poll_fn(|cx| {
        if cancel.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(val) => std::task::Poll::Ready(Some(val)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

#[cfg(test)]
#[path = "file_transfer_tests.rs"]
mod tests;
