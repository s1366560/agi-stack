//! Authenticated Unix domain socket transport (`0o700` `O_NOFOLLOW` parent
//! directory, `xxh3` long-path fallback, `0o600` socket permissions, and
//! bidirectional `peer_cred().uid() == geteuid()` verification).

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::unix::UCred;
use tokio::net::{UnixListener, UnixStream};
use xxhash_rust::xxh3::xxh3_64;

use crate::ProtocolError;

#[cfg(target_os = "macos")]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

#[cfg(not(target_os = "macos"))]
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 104;

const MAX_FALLBACK_SOCKET_PATH_BYTES: usize = 100;

fn absolutize_without_following_symlinks(path: &Path) -> Result<PathBuf, ProtocolError> {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in base.components() {
        if component != std::path::Component::CurDir {
            normalized.push(component.as_os_str());
        }
    }
    Ok(normalized)
}

/// Resolves and prepares the authenticated Unix domain socket path for
/// `(data_dir, host_pid)`.
///
/// Relative `data_dir` inputs are resolved against the current working
/// directory without following symlinks so the returned endpoint is always an
/// absolute path. Uses `<data_dir>/run/surface-<host_pid>.sock` when within
/// the platform `sockaddr_un.sun_path` safety cap (`100` bytes on macOS, `104`
/// bytes on Linux). When the primary path exceeds the cap, hashes
/// `(data_dir, host_pid)` via `xxh3` into a verified `0o700` directory under
/// `$XDG_RUNTIME_DIR` or `/tmp` guaranteed to be `<= 100` bytes.
pub fn resolve_socket_endpoint(data_dir: &Path, host_pid: u32) -> Result<String, ProtocolError> {
    if data_dir.as_os_str().is_empty() {
        return Err(ProtocolError::UnsafeEndpoint(
            "data_dir must not be empty".into(),
        ));
    }

    let resolved_data_dir = absolutize_without_following_symlinks(data_dir)?;
    match fs::symlink_metadata(&resolved_data_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(ProtocolError::UnsafeEndpoint(format!(
                    "data_dir is a symlink: {}",
                    resolved_data_dir.display()
                )));
            }
            if !meta.file_type().is_dir() {
                return Err(ProtocolError::UnsafeEndpoint(format!(
                    "data_dir is not a directory: {}",
                    resolved_data_dir.display()
                )));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&resolved_data_dir)?;
        }
        Err(err) => return Err(ProtocolError::Io(err)),
    }

    let run_dir = resolved_data_dir.join("run");
    if let Ok(meta) = fs::symlink_metadata(&run_dir) {
        if meta.file_type().is_symlink() {
            return Err(ProtocolError::UnsafeEndpoint(format!(
                "socket run directory is a symlink: {}",
                run_dir.display()
            )));
        }
        if !meta.file_type().is_dir() {
            return Err(ProtocolError::UnsafeEndpoint(format!(
                "socket run path is not a directory: {}",
                run_dir.display()
            )));
        }
    }

    let primary_socket = run_dir.join(format!("surface-{host_pid}.sock"));
    if path_byte_len(&primary_socket) <= MAX_UNIX_SOCKET_PATH_BYTES {
        ensure_verified_private_dir(&run_dir)?;
        return path_to_utf8(primary_socket);
    }

    let hash_hex = hash_endpoint_hex(&resolved_data_dir, host_pid);
    if let Some(xdg_socket) = try_xdg_fallback_socket(&hash_hex)? {
        return path_to_utf8(xdg_socket);
    }

    let uid = rustix::process::geteuid().as_raw();
    let fallback_dir = PathBuf::from(format!("/tmp/agistack-surface-{uid}-{hash_hex}"));
    let fallback_socket = fallback_dir.join("ipc.sock");
    if path_byte_len(&fallback_socket) > MAX_FALLBACK_SOCKET_PATH_BYTES {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "hashed fallback socket path exceeds {MAX_FALLBACK_SOCKET_PATH_BYTES} bytes"
        )));
    }
    ensure_verified_private_dir(&fallback_dir)?;
    path_to_utf8(fallback_socket)
}

fn try_xdg_fallback_socket(hash_hex: &str) -> Result<Option<PathBuf>, ProtocolError> {
    let Some(raw_xdg) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Ok(None);
    };
    if raw_xdg.is_empty() {
        return Ok(None);
    }
    let xdg_dir = PathBuf::from(raw_xdg);
    if !xdg_dir.is_absolute() {
        return Ok(None);
    }
    if !is_safe_xdg_runtime_dir(&xdg_dir) {
        return Ok(None);
    }

    let candidate_dir = xdg_dir.join(format!("agistack-surface-{hash_hex}"));
    let candidate_socket = candidate_dir.join("ipc.sock");
    if path_byte_len(&candidate_socket) > MAX_FALLBACK_SOCKET_PATH_BYTES {
        return Ok(None);
    }
    ensure_verified_private_dir(&candidate_dir)?;
    Ok(Some(candidate_socket))
}

fn is_safe_xdg_runtime_dir(dir: &Path) -> bool {
    let Ok(fd) = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    let Ok(stat) = rustix::fs::fstat(&fd) else {
        return false;
    };
    let expected_uid = rustix::process::geteuid().as_raw();
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == expected_uid
        && (stat.st_mode & 0o077) == 0
}

fn hash_endpoint_hex(data_dir: &Path, host_pid: u32) -> String {
    let mut input = Vec::new();
    input.extend_from_slice(data_dir.as_os_str().as_encoded_bytes());
    input.push(0);
    input.extend_from_slice(&host_pid.to_le_bytes());
    format!("{:016x}", xxh3_64(&input))
}

fn path_byte_len(path: &Path) -> usize {
    path.as_os_str().as_encoded_bytes().len()
}

fn path_to_utf8(path: PathBuf) -> Result<String, ProtocolError> {
    path.into_os_string().into_string().map_err(|_| {
        ProtocolError::UnsafeEndpoint("socket endpoint path is not valid UTF-8".into())
    })
}

fn ensure_verified_private_dir(dir: &Path) -> Result<(), ProtocolError> {
    match rustix::fs::mkdir(dir, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(err) => return Err(ProtocolError::Io(io::Error::from(err))),
    }
    verify_existing_private_dir(dir)
}

fn verify_existing_private_dir(dir: &Path) -> Result<(), ProtocolError> {
    let fd = match rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(ProtocolError::UnsafeEndpoint(format!(
                "socket directory is a symlink or not a directory: {}",
                dir.display()
            )));
        }
        Err(err) => return Err(ProtocolError::Io(io::Error::from(err))),
    };

    let stat = rustix::fs::fstat(&fd).map_err(|err| ProtocolError::Io(io::Error::from(err)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "socket parent is not a directory: {}",
            dir.display()
        )));
    }
    let expected_uid = rustix::process::geteuid().as_raw();
    if stat.st_uid != expected_uid {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "socket parent owner uid {} does not match euid {expected_uid}: {}",
            stat.st_uid,
            dir.display()
        )));
    }
    let mode = stat.st_mode & 0o777;
    if (mode & 0o077) != 0 || (mode & 0o700) != 0o700 {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "socket parent permissions {mode:04o} are not private 0700: {}",
            dir.display()
        )));
    }
    Ok(())
}

fn verify_socket_file(socket_path: &Path) -> Result<(), ProtocolError> {
    let meta = fs::symlink_metadata(socket_path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ProtocolError::Io(err)
        } else {
            ProtocolError::UnsafeEndpoint(format!(
                "cannot stat socket {}: {err}",
                socket_path.display()
            ))
        }
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "endpoint is not a Unix domain socket: {}",
            socket_path.display()
        )));
    }
    let expected_uid = rustix::process::geteuid().as_raw();
    if meta.uid() != expected_uid {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "socket owner uid {} does not match euid {expected_uid}: {}",
            meta.uid(),
            socket_path.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(ProtocolError::UnsafeEndpoint(format!(
            "socket permissions {mode:04o} allow group/world access: {}",
            socket_path.display()
        )));
    }
    Ok(())
}

fn verify_peer_uid(stream: &UnixStream) -> Result<(), ProtocolError> {
    let cred = stream.peer_cred()?;
    let expected_uid = rustix::process::geteuid().as_raw();
    if cred.uid() != expected_uid {
        return Err(ProtocolError::PeerAuthFailed(format!(
            "peer uid {} does not match current euid {expected_uid}",
            cred.uid()
        )));
    }
    Ok(())
}

/// Authenticated Unix domain socket listener bound with `0o600` permissions
/// inside a verified `0o700` directory.
#[derive(Debug)]
pub struct SurfaceIpcListener {
    listener: UnixListener,
    endpoint: String,
    socket_path: PathBuf,
    cleanup_parent_dir: Option<PathBuf>,
}

impl SurfaceIpcListener {
    /// Binds a new authenticated Unix socket for `(data_dir, host_pid)`.
    pub fn bind(data_dir: &Path, host_pid: u32) -> Result<Self, ProtocolError> {
        let endpoint = resolve_socket_endpoint(data_dir, host_pid)?;
        let socket_path = PathBuf::from(&endpoint);
        let cleanup_parent_dir = socket_path.parent().and_then(|parent| {
            let name = parent.file_name()?.to_str()?;
            if name.starts_with("agistack-surface-") {
                Some(parent.to_path_buf())
            } else {
                None
            }
        });

        match fs::symlink_metadata(&socket_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
                    return Err(ProtocolError::UnsafeEndpoint(format!(
                        "existing endpoint path is not a socket: {}",
                        socket_path.display()
                    )));
                }
                let expected_uid = rustix::process::geteuid().as_raw();
                if meta.uid() != expected_uid {
                    return Err(ProtocolError::UnsafeEndpoint(format!(
                        "existing stale socket belongs to uid {}, expected {expected_uid}",
                        meta.uid()
                    )));
                }
                fs::remove_file(&socket_path)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(ProtocolError::Io(err)),
        }

        let listener = UnixListener::bind(&socket_path)?;
        if let Err(err) = rustix::fs::chmod(&socket_path, Mode::from_bits_truncate(0o600)) {
            let _ = fs::remove_file(&socket_path);
            return Err(ProtocolError::Io(io::Error::from(err)));
        }
        if let Err(err) = verify_socket_file(&socket_path) {
            let _ = fs::remove_file(&socket_path);
            return Err(err);
        }

        Ok(Self {
            listener,
            endpoint,
            socket_path,
            cleanup_parent_dir,
        })
    }

    /// Returns the resolved endpoint path passed to the companion bootstrap pipe.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Accepts one peer connection and verifies `peer_cred().uid() == geteuid()`.
    pub async fn accept(&self) -> Result<SurfaceIpcStream, ProtocolError> {
        let (stream, _addr) = self.listener.accept().await?;
        verify_peer_uid(&stream)?;
        Ok(SurfaceIpcStream { inner: stream })
    }
}

impl Drop for SurfaceIpcListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        if let Some(parent) = &self.cleanup_parent_dir {
            let _ = fs::remove_dir(parent);
        }
    }
}

/// Authenticated local Unix IPC stream implementing [`AsyncRead`] and [`AsyncWrite`].
#[derive(Debug)]
pub struct SurfaceIpcStream {
    inner: UnixStream,
}

impl SurfaceIpcStream {
    /// Connects to a verified local Unix domain socket and validates that the
    /// listening server runs under the same effective UID.
    pub async fn connect(endpoint: &str) -> Result<Self, ProtocolError> {
        if endpoint.is_empty() || endpoint.as_bytes().contains(&0) {
            return Err(ProtocolError::UnsafeEndpoint(
                "endpoint must be non-empty without embedded NUL bytes".into(),
            ));
        }
        let socket_path = Path::new(endpoint);
        if !socket_path.is_absolute() {
            return Err(ProtocolError::UnsafeEndpoint(format!(
                "socket endpoint must be an absolute path: {endpoint}"
            )));
        }
        let parent = socket_path.parent().ok_or_else(|| {
            ProtocolError::UnsafeEndpoint(format!(
                "socket path has no parent directory: {endpoint}"
            ))
        })?;
        verify_existing_private_dir(parent)?;
        verify_socket_file(socket_path)?;

        let stream = UnixStream::connect(socket_path).await?;
        verify_peer_uid(&stream)?;
        Ok(Self { inner: stream })
    }

    /// Returns OS-verified peer credentials (`uid`, `gid`, optional `pid`).
    pub fn peer_cred(&self) -> io::Result<UCred> {
        self.inner.peer_cred()
    }
}

impl AsyncRead for SurfaceIpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for SurfaceIpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
