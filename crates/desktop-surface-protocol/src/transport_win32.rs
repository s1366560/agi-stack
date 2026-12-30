//! Authenticated Win32 Named Pipe transport:
//! - Endpoint: `\\.\pipe\agistack-surface-<USER_SID>-<host_pid>-<id>`
//! - Server sets `reject_remote_clients(true)` and protected SDDL
//!   `O:{user}D:P(A;;GA;;;{user})` (explicitly excluding `ALL APPLICATION PACKAGES`)
//! - Client verifies server pipe owner SID via `GetSecurityInfo` + `EqualSid`.

use std::ffi::c_void;
use std::io;
use std::iter;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::pin::Pin;
use std::ptr::null_mut;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
};
use tokio::sync::Mutex;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY,
    ERROR_SUCCESS, HANDLE, HLOCAL,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetLengthSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::SECURITY_ANONYMOUS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use xxhash_rust::xxh3::xxh3_64;

use crate::ProtocolError;

const PIPE_PREFIX: &str = r"\\.\pipe\agistack-surface-";
const CONNECT_BUSY_RETRIES: usize = 25;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: OwnedHandle wraps a valid process token handle returned by OpenProcessToken.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

struct LocalAllocGuard(HLOCAL);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: LocalAllocGuard owns memory allocated by advapi32 Win32 APIs.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn aligned_storage(byte_len: usize) -> Vec<usize> {
    vec![0; byte_len.div_ceil(size_of::<usize>())]
}

fn with_current_user_sid<T>(
    action: impl FnOnce(PSID) -> Result<T, ProtocolError>,
) -> Result<T, ProtocolError> {
    let mut token = null_mut();
    // SAFETY: `token` is a valid out pointer; `GetCurrentProcess()` returns a pseudo-handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(ProtocolError::Io(io::Error::last_os_error()));
    }
    let token = OwnedHandle(token);

    let mut required_bytes = 0_u32;
    // SAFETY: zero-length probe queries the exact TOKEN_USER size.
    let probe =
        unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut required_bytes) };
    if probe != 0
        || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER
        || required_bytes < size_of::<TOKEN_USER>() as u32
    {
        return Err(ProtocolError::Io(io::Error::last_os_error()));
    }

    let mut buffer = aligned_storage(required_bytes as usize);
    // SAFETY: `buffer` is pointer-aligned and has `required_bytes` writable capacity.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast::<c_void>(),
            required_bytes,
            &mut required_bytes,
        )
    } == 0
    {
        return Err(ProtocolError::Io(io::Error::last_os_error()));
    }

    // SAFETY: `GetTokenInformation` initialized a `TOKEN_USER` at the start of `buffer`.
    let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    if token_user.User.Sid.is_null() || unsafe { GetLengthSid(token_user.User.Sid) } == 0 {
        return Err(ProtocolError::PeerAuthFailed(
            "current Windows process token has no valid user SID".into(),
        ));
    }
    action(token_user.User.Sid)
}

fn current_user_sid_string() -> Result<String, ProtocolError> {
    with_current_user_sid(|sid| {
        let mut wide_ptr = null_mut();
        // SAFETY: `sid` is validated above and `wide_ptr` receives a LocalAlloc UTF-16 string.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide_ptr) } == 0 || wide_ptr.is_null() {
            return Err(ProtocolError::Io(io::Error::last_os_error()));
        }
        let _guard = LocalAllocGuard(wide_ptr.cast::<c_void>());
        let mut len = 0_usize;
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 buffer.
        while unsafe { *wide_ptr.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: slice covers the live UTF-16 code units before the NUL terminator.
        let slice = unsafe { std::slice::from_raw_parts(wide_ptr, len) };
        String::from_utf16(slice).map_err(|_| {
            ProtocolError::UnsafeEndpoint("current Windows user SID is not valid UTF-16".into())
        })
    })
}

fn build_user_sddl(user_sid: &str) -> String {
    format!("O:{user_sid}D:P(A;;GA;;;{user_sid})")
}

fn create_secured_pipe_server(
    pipe_name: &str,
    sddl: &str,
    first_instance: bool,
) -> Result<NamedPipeServer, ProtocolError> {
    let wide_sddl: Vec<u16> = sddl.encode_utf16().chain(iter::once(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `wide_sddl` is a valid NUL-terminated UTF-16 SDDL string.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    } == 0
        || sd.is_null()
    {
        return Err(ProtocolError::Io(io::Error::last_os_error()));
    }
    let _sd_guard = LocalAllocGuard(sd);

    let mut sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };

    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first_instance)
        .pipe_mode(PipeMode::Byte)
        .reject_remote_clients(true);

    // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` with a live `PSECURITY_DESCRIPTOR`
    // for the entire duration of `CreateNamedPipeW`.
    let server = unsafe {
        options.create_with_security_attributes_raw(
            pipe_name,
            std::ptr::from_mut(&mut sa).cast::<c_void>(),
        )
    }?;
    Ok(server)
}

fn verify_pipe_owner_matches_current_user(client: &NamedPipeClient) -> Result<(), ProtocolError> {
    let handle: HANDLE = client.as_raw_handle();
    let mut owner_sid: PSID = null_mut();
    let mut security_descriptor: PSECURITY_DESCRIPTOR = null_mut();

    // SAFETY: `handle` is a live named-pipe kernel handle and out pointers are valid.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner_sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut security_descriptor,
        )
    };
    let _sd_guard = LocalAllocGuard(security_descriptor);

    if status != ERROR_SUCCESS {
        return Err(ProtocolError::Io(io::Error::from_raw_os_error(
            status as i32,
        )));
    }
    if owner_sid.is_null() {
        return Err(ProtocolError::PeerAuthFailed(
            "named pipe security descriptor has no owner SID".into(),
        ));
    }

    with_current_user_sid(|current_sid| {
        // SAFETY: both pointers refer to live, validated SIDs during this call.
        if unsafe { EqualSid(current_sid, owner_sid) } == 0 {
            return Err(ProtocolError::PeerAuthFailed(
                "named pipe owner SID does not match current user".into(),
            ));
        }
        Ok(())
    })
}

/// Resolves the user-SID-scoped Win32 Named Pipe endpoint for `(data_dir, host_pid)`.
pub fn resolve_socket_endpoint(data_dir: &Path, host_pid: u32) -> Result<String, ProtocolError> {
    if data_dir.as_os_str().is_empty() {
        return Err(ProtocolError::UnsafeEndpoint(
            "data_dir must not be empty".into(),
        ));
    }
    let user_sid = current_user_sid_string()?;
    let id = format!("{:016x}", xxh3_64(data_dir.to_string_lossy().as_bytes()));
    Ok(format!("{PIPE_PREFIX}{user_sid}-{host_pid}-{id}"))
}

/// Authenticated Win32 Named Pipe listener rejecting remote clients and
/// restricting access via a protected user-only SDDL.
#[derive(Debug)]
pub struct SurfaceIpcListener {
    endpoint: String,
    sddl: String,
    next_server: Mutex<NamedPipeServer>,
}

impl SurfaceIpcListener {
    /// Creates the first instance of the user-locked Win32 Named Pipe.
    pub fn bind(data_dir: &Path, host_pid: u32) -> Result<Self, ProtocolError> {
        if data_dir.as_os_str().is_empty() {
            return Err(ProtocolError::UnsafeEndpoint(
                "data_dir must not be empty".into(),
            ));
        }
        let user_sid = current_user_sid_string()?;
        let sddl = build_user_sddl(&user_sid);
        let id = format!("{:016x}", xxh3_64(data_dir.to_string_lossy().as_bytes()));
        let endpoint = format!("{PIPE_PREFIX}{user_sid}-{host_pid}-{id}");
        let first_server = create_secured_pipe_server(&endpoint, &sddl, true)?;
        Ok(Self {
            endpoint,
            sddl,
            next_server: Mutex::new(first_server),
        })
    }

    /// Returns the Win32 Named Pipe path passed to the companion bootstrap pipe.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Waits for a local client connection and immediately arms the next pipe instance.
    ///
    /// Cancel-safe: if the returned future is dropped while pending, the active
    /// listening [`NamedPipeServer`] stays owned inside `next_server` so the
    /// named pipe remains alive in the Windows namespace.
    pub async fn accept(&self) -> Result<SurfaceIpcStream, ProtocolError> {
        let mut guard = self.next_server.lock().await;
        guard.connect().await?;
        let replacement = create_secured_pipe_server(&self.endpoint, &self.sddl, false)?;
        let connected = std::mem::replace(&mut *guard, replacement);
        Ok(SurfaceIpcStream {
            inner: Win32PipeStream::Server(connected),
        })
    }
}

#[derive(Debug)]
enum Win32PipeStream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

/// Authenticated Win32 Named Pipe stream implementing [`AsyncRead`] and [`AsyncWrite`].
#[derive(Debug)]
pub struct SurfaceIpcStream {
    inner: Win32PipeStream,
}

impl SurfaceIpcStream {
    /// Connects to a local `agistack-surface-*` Win32 Named Pipe and verifies
    /// that the pipe's owner SID equals the current process user SID.
    pub async fn connect(endpoint: &str) -> Result<Self, ProtocolError> {
        if !endpoint.starts_with(PIPE_PREFIX) || endpoint.as_bytes().contains(&0) {
            return Err(ProtocolError::UnsafeEndpoint(format!(
                "refusing non-local or unexpected named pipe endpoint: {endpoint}"
            )));
        }

        let mut last_err = None;
        for attempt in 0..CONNECT_BUSY_RETRIES {
            let mut options = ClientOptions::new();
            options
                .read(true)
                .write(true)
                .pipe_mode(PipeMode::Byte)
                .security_qos_flags(SECURITY_ANONYMOUS);
            match options.open(endpoint) {
                Ok(client) => {
                    verify_pipe_owner_matches_current_user(&client)?;
                    return Ok(Self {
                        inner: Win32PipeStream::Client(client),
                    });
                }
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && attempt + 1 < CONNECT_BUSY_RETRIES =>
                {
                    last_err = Some(err);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => return Err(ProtocolError::Io(err)),
            }
        }

        Err(ProtocolError::Io(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::TimedOut, "named pipe remained busy")
        })))
    }
}

impl AsyncRead for SurfaceIpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.inner {
            Win32PipeStream::Server(s) => Pin::new(s).poll_read(cx, buf),
            Win32PipeStream::Client(c) => Pin::new(c).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for SurfaceIpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.inner {
            Win32PipeStream::Server(s) => Pin::new(s).poll_write(cx, buf),
            Win32PipeStream::Client(c) => Pin::new(c).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            Win32PipeStream::Server(s) => Pin::new(s).poll_flush(cx),
            Win32PipeStream::Client(c) => Pin::new(c).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.inner {
            Win32PipeStream::Server(s) => Pin::new(s).poll_shutdown(cx),
            Win32PipeStream::Client(c) => Pin::new(c).poll_shutdown(cx),
        }
    }
}
