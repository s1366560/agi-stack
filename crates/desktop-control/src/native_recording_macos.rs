//! macOS native H.264 screen recording via fixed-path
//! `/usr/sbin/screencapture -v` (AVFoundation / VideoToolbox), `env_clear()`,
//! process-group isolation (`setpgid`), and clean `SIGINT` finalize with
//! `SIGKILL` fallback.

use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use crate::native_recording::{
    read_bounded_recording_file, NativeRecordingHandle, NativeRecordingOutput,
    NativeRecordingRequest, RECORDING_ENCODER_UNAVAILABLE, RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
use crate::port::recording::MAX_RECORDING_BYTES;

const SCREENCAPTURE_BIN: &str = "/usr/sbin/screencapture";
const MACOS_RECORDING_ALLOWED_ENV_VARS: &[&str] = &["HOME", "TMPDIR", "USER", "LOGNAME"];
const FINALIZE_GRACE: Duration = Duration::from_secs(3);
const POLL_SLEEP: Duration = Duration::from_millis(10);

pub(crate) fn is_macos_encoder_available() -> bool {
    Path::new(SCREENCAPTURE_BIN).is_file()
}

fn build_macos_recording_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for key in MACOS_RECORDING_ALLOWED_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                cmd.env(key, val);
            }
        }
    }
    // SAFETY: `setpgid` and `umask` are async-signal-safe; this isolates the
    // capture child in its own process group and enforces `0o600` file mode on
    // the staging `.mp4` created by `AVAssetWriter` inside `screencapture -v`.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setpgid(0, 0);
            libc::umask(0o077);
            Ok(())
        });
    }
    cmd
}

fn kill_and_reap_process_group(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: Sends `SIGKILL` strictly to this child's isolated process group.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    for _ in 0..50 {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    let _ = child.wait();
}

fn finalize_and_reap_sigint(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: Sends `SIGINT` so `screencapture -v` flushes its AVAssetWriter container.
        unsafe {
            let _ = libc::kill(pid, libc::SIGINT);
        }
    }
    let deadline = Instant::now() + FINALIZE_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(POLL_SLEEP),
        }
    }
    kill_and_reap_process_group(child);
}

struct MacOsRecordingHandle {
    staging_path: PathBuf,
    started_at: Instant,
    child: StdMutex<Option<Child>>,
}

impl Drop for MacOsRecordingHandle {
    fn drop(&mut self) {
        self.abort();
    }
}

impl NativeRecordingHandle for MacOsRecordingHandle {
    fn stop(&self) -> Result<NativeRecordingOutput, String> {
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            finalize_and_reap_sigint(&mut child);
        }
        let duration_ms = self.started_at.elapsed().as_millis() as u64;
        let bytes = read_bounded_recording_file(&self.staging_path, MAX_RECORDING_BYTES);
        let _ = fs::remove_file(&self.staging_path);
        Ok(NativeRecordingOutput {
            mime_type: "video/mp4".into(),
            bytes: bytes?,
            duration_ms,
        })
    }

    fn abort(&self) {
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            kill_and_reap_process_group(&mut child);
        }
        let _ = fs::remove_file(&self.staging_path);
    }

    fn staging_path(&self) -> Option<&Path> {
        Some(&self.staging_path)
    }
}

pub(crate) fn build_macos_screencapture_args(
    request: &NativeRecordingRequest,
) -> Result<Vec<String>, String> {
    let secs = request.max_duration_ms.div_ceil(1_000).clamp(1, 15);
    let mut args: Vec<String> = vec!["-v".into(), "-x".into(), "-V".into(), secs.to_string()];
    if let Some(raw_wid) = request.window_id.as_deref() {
        let wid = raw_wid
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| {
                format!(
                    "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: macOS window recording requires a positive numeric CGWindowID, got '{raw_wid}'"
                )
            })?;
        args.push("-l".into());
        args.push(wid.to_string());
    } else if let Some(geom) = &request.display_geometry {
        args.push("-R".into());
        args.push(format!(
            "{},{},{},{}",
            geom.x,
            geom.y,
            geom.width.max(1),
            geom.height.max(1)
        ));
    }
    args.push(request.staging_path.to_string_lossy().into_owned());
    Ok(args)
}

pub(crate) fn start_macos_recording(
    request: NativeRecordingRequest,
) -> Result<Box<dyn NativeRecordingHandle>, String> {
    let args = build_macos_screencapture_args(&request)?;
    let bin = Path::new(SCREENCAPTURE_BIN);
    if !bin.is_file() {
        return Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: {SCREENCAPTURE_BIN} is unavailable"
        ));
    }

    let _ = fs::remove_file(&request.staging_path);

    let child = match build_macos_recording_command(bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(&request.staging_path);
            return Err(format!(
                "{RECORDING_ENCODER_UNAVAILABLE}: failed spawning '{SCREENCAPTURE_BIN}': {err}"
            ));
        }
    };

    Ok(Box::new(MacOsRecordingHandle {
        staging_path: request.staging_path,
        started_at: Instant::now(),
        child: StdMutex::new(Some(child)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_request() -> NativeRecordingRequest {
        NativeRecordingRequest {
            recording_id: "rec-macos-1".into(),
            display_id: None,
            window_id: None,
            window_bounds: None,
            display_geometry: None,
            fps: 15,
            max_duration_ms: 5_000,
            staging_path: PathBuf::from("/tmp/rec-macos-1.mp4"),
        }
    }

    #[test]
    fn macos_window_scoped_recording_requires_positive_cg_window_id() {
        let mut bad = sample_request();
        bad.window_id = Some("non-numeric-win".into());
        let err = build_macos_screencapture_args(&bad)
            .expect_err("non-numeric window_id must fail closed on macOS");
        assert!(err.contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE));

        let mut zero = sample_request();
        zero.window_id = Some("0".into());
        let err_zero = build_macos_screencapture_args(&zero)
            .expect_err("zero CGWindowID must fail closed on macOS");
        assert!(err_zero.contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE));

        let mut valid = sample_request();
        valid.window_id = Some("4242".into());
        let args = build_macos_screencapture_args(&valid).expect("numeric CGWindowID args");
        let idx = args.iter().position(|a| a == "-l").unwrap();
        assert_eq!(args[idx + 1], "4242");
    }
}
