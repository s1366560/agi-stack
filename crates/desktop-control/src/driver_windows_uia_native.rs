//! Out-of-process Job-Object supervisor spawning `agistack-host --agistack-uia-helper`
//! suspended, assigning it to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object
//! before `ResumeThread`, restricting inherited handles strictly to stdin/stdout
//! pipes via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, and clearing the environment
//! to [`ALLOWED_LAUNCH_ENV_VARS`].

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::ptr::{null, null_mut};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, ResumeThread,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::{
    decode_framed_uia_message, encode_framed_uia_message, UiaHelperRequest, UiaHelperResponse,
    MAX_UIA_REPLY_BYTES, MAX_UIA_REQUEST_BYTES, UIA_HELPER_ARG,
};
use crate::driver::ALLOWED_LAUNCH_ENV_VARS;

const UIA_HELPER_TIMEOUT: Duration = Duration::from_millis(2_500);

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn take(&mut self) -> HANDLE {
        std::mem::replace(&mut self.0, null_mut())
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Owned Win32 kernel handle closed exactly once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct JobGuard(HANDLE);

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Kills any remaining helper processes and closes the Job Object.
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ProcAttrList {
    _buf: Vec<usize>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcAttrList {
    fn with_handle_list(handles: &[HANDLE]) -> Result<Self, String> {
        let mut size: usize = 0;
        // SAFETY: First call queries required byte size for a single attribute entry.
        unsafe {
            let _ = InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(format!(
                "InitializeProcThreadAttributeList size query failed: {}",
                io::Error::last_os_error()
            ));
        }
        let words = size.div_ceil(size_of::<usize>());
        let mut buf = vec![0usize; words];
        let ptr = buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        // SAFETY: `buf` is pointer-aligned and holds at least `size` bytes for the attribute list.
        if unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) } == 0 {
            return Err(format!(
                "InitializeProcThreadAttributeList failed: {}",
                io::Error::last_os_error()
            ));
        }
        let list = Self { _buf: buf, ptr };
        // SAFETY: `handles` stays valid until `CreateProcessW` returns; `UpdateProcThreadAttribute`
        // copies the pointer reference into `list.ptr`.
        if unsafe {
            UpdateProcThreadAttribute(
                list.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                std::mem::size_of_val(handles),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(format!(
                "UpdateProcThreadAttribute(HANDLE_LIST) failed: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(list)
    }
}

impl Drop for ProcAttrList {
    fn drop(&mut self) {
        // SAFETY: Matches successful `InitializeProcThreadAttributeList`.
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

fn create_inheritable_pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let mut read_h: HANDLE = null_mut();
    let mut write_h: HANDLE = null_mut();
    // SAFETY: Valid pointers and `SECURITY_ATTRIBUTES` for anonymous pipe creation.
    if unsafe { CreatePipe(&mut read_h, &mut write_h, &sa, 0) } == 0 {
        return Err(format!("CreatePipe failed: {}", io::Error::last_os_error()));
    }
    Ok((OwnedHandle(read_h), OwnedHandle(write_h)))
}

fn clear_inherit(handle: HANDLE) -> Result<(), String> {
    // SAFETY: Clears `HANDLE_FLAG_INHERIT` on the parent-side pipe end.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(format!(
            "SetHandleInformation failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn build_clean_unicode_env() -> Vec<u16> {
    let mut entries: Vec<(String, String)> = ALLOWED_LAUNCH_ENV_VARS
        .iter()
        .filter_map(|&key| std::env::var(key).ok().map(|v| (key.to_owned(), v)))
        .collect();
    entries.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
    let mut block = Vec::new();
    for (k, v) in entries {
        block.extend(OsStr::new(&k).encode_wide());
        block.push(b'=' as u16);
        block.extend(OsStr::new(&v).encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn build_helper_cmdline(exe: &std::path::Path) -> Vec<u16> {
    let mut cmd = Vec::new();
    cmd.push(b'"' as u16);
    cmd.extend(exe.as_os_str().encode_wide());
    cmd.push(b'"' as u16);
    cmd.push(b' ' as u16);
    cmd.extend(UIA_HELPER_ARG.encode_utf16());
    cmd.push(0);
    cmd
}

/// Executes one isolated UIA helper request inside a dedicated Kill-On-Close
/// Job Object with bounded timeout and strict clean-environment confinement.
pub(crate) fn run_uia_helper_request(req: &UiaHelperRequest) -> Result<UiaHelperResponse, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed resolving current executable for UIA helper: {e}"))?;
    let exe_wide: Vec<u16> = exe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut cmdline = build_helper_cmdline(&exe);
    let env_block = build_clean_unicode_env();

    // SAFETY: Creates an anonymous Job Object with `KILL_ON_JOB_CLOSE`.
    let raw_job = unsafe { CreateJobObjectW(null(), null()) };
    if raw_job.is_null() {
        return Err(format!(
            "CreateJobObjectW failed: {}",
            io::Error::last_os_error()
        ));
    }
    let job = JobGuard(raw_job);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(format!(
            "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {}",
            io::Error::last_os_error()
        ));
    }

    let (stdin_read, mut stdin_write) = create_inheritable_pipe()?;
    let (mut stdout_read, stdout_write) = create_inheritable_pipe()?;
    clear_inherit(stdin_write.0)?;
    clear_inherit(stdout_read.0)?;

    let inherited = [stdin_read.0, stdout_write.0];
    let attr_list = ProcAttrList::with_handle_list(&inherited)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin_read.0;
    startup.StartupInfo.hStdOutput = stdout_write.0;
    startup.StartupInfo.hStdError = null_mut();
    startup.lpAttributeList = attr_list.ptr;

    let mut proc_info = PROCESS_INFORMATION::default();
    let flags = CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    // SAFETY: `CreateProcessW` launches suspended helper with explicit handle allowlist and clean env.
    if unsafe {
        CreateProcessW(
            exe_wide.as_ptr(),
            cmdline.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            env_block.as_ptr().cast(),
            null(),
            std::ptr::from_ref(&startup).cast(),
            &mut proc_info,
        )
    } == 0
    {
        return Err(format!(
            "CreateProcessW for UIA helper failed: {}",
            io::Error::last_os_error()
        ));
    }
    let child_proc = OwnedHandle(proc_info.hProcess);
    let child_thread = OwnedHandle(proc_info.hThread);
    // Close child pipe ends in parent immediately so EOF propagates cleanly.
    drop(stdin_read);
    drop(stdout_write);
    drop(attr_list);

    // SAFETY: Assigns suspended process to Job Object BEFORE resuming its main thread.
    if unsafe { AssignProcessToJobObject(job.0, child_proc.0) } == 0 {
        let err = io::Error::last_os_error();
        // SAFETY: Child was created `CREATE_SUSPENDED` outside `job`; terminate before returning.
        unsafe {
            let _ = TerminateProcess(child_proc.0, 1);
        }
        return Err(format!("AssignProcessToJobObject failed: {err}"));
    }
    // SAFETY: Resumes main thread after Job Object confinement is active.
    if unsafe { ResumeThread(child_thread.0) } == u32::MAX {
        return Err(format!(
            "ResumeThread for UIA helper failed: {}",
            io::Error::last_os_error()
        ));
    }
    drop(child_thread);

    // SAFETY: Transfers owned parent pipe handles to `std::fs::File`.
    let mut writer = unsafe { File::from_raw_handle(stdin_write.take()) };
    let mut reader = unsafe { File::from_raw_handle(stdout_read.take()) };

    encode_framed_uia_message(&mut writer, req, MAX_UIA_REQUEST_BYTES)?;
    drop(writer);

    let (tx, rx) = mpsc::sync_channel::<Result<UiaHelperResponse, String>>(1);
    let _reader_thread = thread::Builder::new()
        .name("agistack-uia-pipe-read".into())
        .spawn(move || {
            let res =
                decode_framed_uia_message::<_, UiaHelperResponse>(&mut reader, MAX_UIA_REPLY_BYTES);
            let _ = tx.send(res);
        });

    let reply = match rx.recv_timeout(UIA_HELPER_TIMEOUT) {
        Ok(res) => res,
        Err(_) => {
            // `job` drop calls `TerminateJobObject`, breaking the pipe read immediately.
            return Err("Windows UIA helper timed out and was terminated by Job Object".into());
        }
    };
    // Wait briefly for clean exit; `job` drop enforces unconditional termination otherwise.
    let _ = unsafe { WaitForSingleObject(child_proc.0, 150) == WAIT_OBJECT_0 };
    drop(child_proc);
    drop(job);
    reply
}
