//! Container validation (`video/mp4` ISO-BMFF `ftyp` + legacy `video/webm` EBML),
//! identifier sanitization, symlink-escape protection, and atomic `0o600`
//! managed persistence for [`crate::DesktopControlPort`] recordings.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_RECORDING_BYTES: usize = 32 * 1024 * 1024;

const EBML_HEADER_MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];
const ISO_BMFF_FTYP_TAG: [u8; 4] = *b"ftyp";

/// Supported container formats for managed screen recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingFormat {
    /// Primary native H.264 ISO-BMFF MP4 container (`video/mp4`, `.mp4`).
    Mp4,
    /// Legacy read/ingest compatibility container (`video/webm`, `.webm`).
    Webm,
}

impl RecordingFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Mp4 => "video/mp4",
            Self::Webm => "video/webm",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn validate_recording_plugin_id(plugin_id: &str) -> Result<(), String> {
    if plugin_id.is_empty() || plugin_id.len() > 128 {
        return Err("invalid_plugin_id: plugin_id must be 1..=128 characters".into());
    }
    if plugin_id == "."
        || plugin_id == ".."
        || plugin_id.contains("..")
        || plugin_id.contains('/')
        || plugin_id.contains('\\')
        || plugin_id.contains('\0')
    {
        return Err("invalid_plugin_id: path separators, NUL bytes, and '..' are forbidden".into());
    }
    let bytes = plugin_id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid_plugin_id: unsupported characters in plugin_id".into());
    }
    Ok(())
}

pub(crate) fn validate_recording_id(recording_id: &str) -> Result<String, String> {
    if recording_id.is_empty() || recording_id.len() > 64 {
        return Err("invalid_recording_id: recording_id must be 1..=64 characters".into());
    }
    if !recording_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(
            "invalid_recording_id: only ASCII alphanumeric, '_' and '-' are allowed".into(),
        );
    }
    Ok(recording_id.to_string())
}

pub(super) fn validate_or_generate_recording_id(raw: Option<&str>) -> Result<String, String> {
    match raw {
        Some(id) => validate_recording_id(id),
        None => Ok(format!("rec-{}", uuid::Uuid::new_v4().simple())),
    }
}

/// Resolves and creates `<data_dir>/plugins/<plugin_id>/recordings`, rejecting
/// any symlink or escape outside the canonical `data_dir`.
pub(crate) fn resolve_managed_recordings_dir(
    data_dir: &Path,
    plugin_id: &str,
) -> Result<PathBuf, String> {
    validate_recording_plugin_id(plugin_id)?;
    let mut root_builder = fs::DirBuilder::new();
    root_builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        root_builder.mode(0o700);
    }
    if let Err(err) = root_builder.create(data_dir) {
        if err.kind() != ErrorKind::AlreadyExists {
            return Err(format!("failed to initialize desktop data_dir: {err}"));
        }
    }
    let canonical_root = fs::canonicalize(data_dir)
        .map_err(|e| format!("failed to canonicalize desktop data_dir: {e}"))?;

    let mut current = canonical_root.clone();
    for segment in ["plugins", plugin_id, "recordings"] {
        let candidate = current.join(segment);
        #[cfg(unix)]
        let dir_builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut b = fs::DirBuilder::new();
            b.mode(0o700);
            b
        };
        #[cfg(not(unix))]
        let dir_builder = fs::DirBuilder::new();
        match dir_builder.create(&candidate) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(format!(
                    "failed to create recordings directory '{segment}': {err}"
                ));
            }
        }
        let meta = fs::symlink_metadata(&candidate)
            .map_err(|err| format!("failed to inspect recordings directory '{segment}': {err}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "symlink_escape: refusing symlink at managed recordings segment '{segment}'"
            ));
        }
        if !meta.is_dir() {
            return Err(format!(
                "invalid_recordings_path: '{segment}' exists and is not a directory"
            ));
        }
        let canonical_next = fs::canonicalize(&candidate)
            .map_err(|e| format!("failed to canonicalize recordings segment '{segment}': {e}"))?;
        if !canonical_next.starts_with(&canonical_root)
            || canonical_next.parent() != Some(current.as_path())
        {
            return Err(format!(
                "symlink_escape: recordings segment '{segment}' escaped canonical data_dir"
            ));
        }
        current = canonical_next;
    }

    Ok(current)
}

fn is_valid_mp4_ftyp_header(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || bytes[4..8] != ISO_BMFF_FTYP_TAG {
        return false;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match box_size {
        0 => true,
        1 => {
            if bytes.len() < 20 {
                return false;
            }
            let ext_size = u64::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]);
            ext_size >= 16 && ext_size <= bytes.len() as u64
        }
        size => size >= 12 && (size as usize) <= bytes.len(),
    }
}

fn is_valid_webm_ebml_header(bytes: &[u8]) -> bool {
    bytes.len() >= EBML_HEADER_MAGIC.len() && bytes[..4] == EBML_HEADER_MAGIC
}

/// Validates recording container bytes against the `32 MiB` cap and dual
/// container magic rules: ISO-BMFF `ftyp` (`video/mp4`) and legacy EBML
/// (`video/webm`).
pub fn validate_recording_bytes(
    mime_type: Option<&str>,
    bytes: &[u8],
) -> Result<RecordingFormat, String> {
    if bytes.is_empty() {
        return Err("empty_recording_payload: recording payload is empty".into());
    }
    if bytes.len() > MAX_RECORDING_BYTES {
        return Err("recording_size_exceeded: recording payload exceeds 32 MiB limit".into());
    }
    match mime_type {
        Some(raw) => {
            let mime = raw.trim().to_ascii_lowercase();
            if mime == "video/mp4" || mime.starts_with("video/mp4;") {
                if !is_valid_mp4_ftyp_header(bytes) {
                    return Err(
                        "invalid_mp4_payload: missing or corrupt ISO-BMFF ftyp box header".into(),
                    );
                }
                Ok(RecordingFormat::Mp4)
            } else if mime == "video/webm" || mime.starts_with("video/webm;") {
                if !is_valid_webm_ebml_header(bytes) {
                    return Err("invalid_webm_payload: missing EBML header magic".into());
                }
                Ok(RecordingFormat::Webm)
            } else {
                Err(format!(
                    "unsupported_recording_mime: expected 'video/mp4' or 'video/webm', got '{mime}'"
                ))
            }
        }
        None => {
            if is_valid_mp4_ftyp_header(bytes) {
                Ok(RecordingFormat::Mp4)
            } else if is_valid_webm_ebml_header(bytes) {
                Ok(RecordingFormat::Webm)
            } else {
                Err("invalid_recording_payload: missing ISO-BMFF ftyp or EBML header magic".into())
            }
        }
    }
}

/// Atomically persists validated `video/mp4` or legacy `video/webm` bytes at
/// mode `0o600` (POSIX) strictly under
/// `<data_dir>/plugins/<plugin_id>/recordings/<timestamp>-<id>.{mp4,webm}`.
pub fn persist_managed_recording(
    data_dir: &Path,
    plugin_id: &str,
    recording_id: &str,
    format: RecordingFormat,
    bytes: &[u8],
) -> Result<(PathBuf, String, u64), String> {
    validate_recording_plugin_id(plugin_id)?;
    let safe_rec_id = validate_recording_id(recording_id)?;
    validate_recording_bytes(Some(format.mime_type()), bytes)?;

    let recordings_dir = resolve_managed_recordings_dir(data_dir, plugin_id)?;
    let saved_at_ms = now_ms();
    let filename = format!("{saved_at_ms}-{safe_rec_id}.{}", format.extension());
    let target_path = recordings_dir.join(&filename);
    let tmp_path = recordings_dir.join(format!(".tmp-{}.part", uuid::Uuid::new_v4().simple()));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let mut file = open_opts
        .open(&tmp_path)
        .map_err(|e| format!("failed to create recording staging file: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to secure recording permissions: {err}"));
        }
    }

    if let Err(err) = file
        .write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write recording artifact: {err}"));
    }
    drop(file);

    // Publish atomically without overwriting any existing recording.
    match fs::hard_link(&tmp_path, &target_path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            return Err("recording_collision: target recording file already exists".into());
        }
        Err(err) if err.kind() == ErrorKind::Unsupported => {
            if target_path.exists() {
                let _ = fs::remove_file(&tmp_path);
                return Err("recording_collision: target recording file already exists".into());
            }
            if let Err(rename_err) = fs::rename(&tmp_path, &target_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "failed to publish recording artifact: {rename_err}"
                ));
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to publish recording artifact: {err}"));
        }
    }

    let meta = fs::symlink_metadata(&target_path)
        .map_err(|e| format!("failed to verify saved recording metadata: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        let _ = fs::remove_file(&target_path);
        return Err("symlink_escape: saved recording target is not a regular file".into());
    }
    let canonical_target = fs::canonicalize(&target_path).map_err(|e| {
        let _ = fs::remove_file(&target_path);
        format!("failed to canonicalize saved recording path: {e}")
    })?;
    if canonical_target.parent() != Some(recordings_dir.as_path())
        || !canonical_target.starts_with(&recordings_dir)
    {
        let _ = fs::remove_file(&target_path);
        return Err("symlink_escape: saved recording path escaped recordings directory".into());
    }

    Ok((canonical_target, filename, saved_at_ms))
}
