//! Linux native `video/mp4` screen recording via fixed-path `/usr/bin/ffmpeg`
//! (or `/bin/ffmpeg`) with `libx264`, zero shell, `env_clear()` + display
//! allowlist, process-group isolation (`setpgid` + `PR_SET_PDEATHSIG`), and
//! clean `SIGINT` finalize with `SIGKILL` fallback.

use std::fs;
use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use crate::native_recording::{
    create_private_staging_file, read_bounded_recording_file, NativeRecordingHandle,
    NativeRecordingOutput, NativeRecordingRequest, RecordingRegion,
    LINUX_RECORDING_ALLOWED_ENV_VARS, MAX_RECORDING_ENCODE_BYTES, RECORDING_ENCODER_UNAVAILABLE,
    RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
use crate::port::recording::MAX_RECORDING_BYTES;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const FINALIZE_GRACE: Duration = Duration::from_secs(3);
const POLL_SLEEP: Duration = Duration::from_millis(10);

pub(crate) fn build_linux_recording_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for key in LINUX_RECORDING_ALLOWED_ENV_VARS {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                cmd.env(key, val);
            }
        }
    }
    // SAFETY: `setpgid` and `prctl(PR_SET_PDEATHSIG)` are async-signal-safe
    // syscalls invoked after fork and before exec to isolate the encoder in
    // its own process group and guarantee cleanup if Host dies.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setpgid(0, 0);
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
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
        // SAFETY: Sends `SIGINT` to `ffmpeg` so it flushes the MP4 `moov` atom cleanly.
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

pub(crate) fn probe_ffmpeg_libx264(candidates: &[PathBuf]) -> Result<PathBuf, String> {
    let Some(bin) = candidates.iter().find(|p| p.is_file()).cloned() else {
        return Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: /usr/bin/ffmpeg is not installed"
        ));
    };
    let mut child = build_linux_recording_command(&bin)
        .args(["-hide_banner", "-loglevel", "error", "-encoders"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "{RECORDING_ENCODER_UNAVAILABLE}: failed executing '{}': {e}",
                bin.display()
            )
        })?;
    let mut stdout_pipe = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(pipe) = stdout_pipe.take() {
            let _ = pipe.take(512 * 1024).read_to_end(&mut out);
        }
        out
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_SLEEP),
            _ => {
                kill_and_reap_process_group(&mut child);
                break None;
            }
        }
    };
    let stdout_bytes = reader.join().unwrap_or_default();
    let Some(status) = status else {
        return Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: '{}' encoder probe timed out",
            bin.display()
        ));
    };
    let text = String::from_utf8_lossy(&stdout_bytes);
    if !status.success() || !text.contains("libx264") {
        return Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: '{}' does not support libx264 H.264 encoding",
            bin.display()
        ));
    }
    Ok(bin)
}

struct LinuxFfmpegHandle {
    staging_path: PathBuf,
    started_at: Instant,
    child: StdMutex<Option<Child>>,
}

impl Drop for LinuxFfmpegHandle {
    fn drop(&mut self) {
        self.abort();
    }
}

impl NativeRecordingHandle for LinuxFfmpegHandle {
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

fn clamp_x11_region(region: RecordingRegion) -> Result<(u32, u32, u32, u32), String> {
    let trim_x = if region.x < 0 {
        region.x.unsigned_abs()
    } else {
        0
    };
    let trim_y = if region.y < 0 {
        region.y.unsigned_abs()
    } else {
        0
    };
    let x = region.x.max(0) as u32;
    let y = region.y.max(0) as u32;
    let w = region.width.saturating_sub(trim_x) & !1;
    let h = region.height.saturating_sub(trim_y) & !1;
    if w < 2 || h < 2 {
        return Err(format!(
            "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window bounds ({}x{} at {},{}) are outside visible screen or smaller than 2x2",
            region.width, region.height, region.x, region.y
        ));
    }
    Ok((x, y, w, h))
}

pub(crate) fn build_linux_ffmpeg_args(
    display: &str,
    request: &NativeRecordingRequest,
) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-f".into(),
        "x11grab".into(),
        "-framerate".into(),
        request.fps.to_string(),
    ];
    if let Some(wid) = request.window_id.as_deref() {
        let bounds = request.window_bounds.ok_or_else(|| {
            format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: cannot enforce window-scoped Linux recording for '{wid}' without resolved window bounds"
            )
        })?;
        let (x, y, w, h) = clamp_x11_region(bounds)?;
        args.push("-video_size".into());
        args.push(format!("{w}x{h}"));
        args.push("-i".into());
        args.push(format!("{display}+{x},{y}"));
    } else if let Some(geom) = &request.display_geometry {
        let (x, y, w, h) = clamp_x11_region(RecordingRegion {
            x: geom.x,
            y: geom.y,
            width: geom.width,
            height: geom.height,
        })?;
        args.push("-video_size".into());
        args.push(format!("{w}x{h}"));
        args.push("-i".into());
        args.push(format!("{display}+{x},{y}"));
    } else {
        args.push("-i".into());
        args.push(display.to_string());
    }

    let duration_secs = format!("{:.3}", request.max_duration_ms as f64 / 1_000.0);
    args.extend([
        "-t".into(),
        duration_secs,
        "-an".into(),
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-vf".into(),
        "scale=trunc(iw/2)*2:trunc(ih/2)*2".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-fs".into(),
        MAX_RECORDING_ENCODE_BYTES.to_string(),
        "-f".into(),
        "mp4".into(),
        "-y".into(),
        request.staging_path.to_string_lossy().into_owned(),
    ]);
    Ok(args)
}

pub(crate) fn start_linux_recording(
    candidates: &[PathBuf],
    request: NativeRecordingRequest,
) -> Result<Box<dyn NativeRecordingHandle>, String> {
    if let Some(wid) = request.window_id.as_deref() {
        let bounds = request.window_bounds.ok_or_else(|| {
            format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: cannot enforce window-scoped Linux recording for '{wid}' without resolved window bounds"
            )
        })?;
        let _ = clamp_x11_region(bounds)?;
    }

    let bin = probe_ffmpeg_libx264(candidates)?;
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "{RECORDING_ENCODER_UNAVAILABLE}: DISPLAY is unset (X11/XWayland required for Linux ffmpeg screen capture)"
            )
        })?;

    let args = build_linux_ffmpeg_args(&display, &request)?;
    create_private_staging_file(&request.staging_path)?;

    let child = match build_linux_recording_command(&bin)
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
                "{RECORDING_ENCODER_UNAVAILABLE}: failed spawning '{}': {err}",
                bin.display()
            ));
        }
    };

    Ok(Box::new(LinuxFfmpegHandle {
        staging_path: request.staging_path,
        started_at: Instant::now(),
        child: StdMutex::new(Some(child)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::DisplayInfo;
    use crate::native_recording::RECORDING_MOOV_HEADROOM_BYTES;

    fn sample_request() -> NativeRecordingRequest {
        NativeRecordingRequest {
            recording_id: "rec-linux-1".into(),
            display_id: None,
            window_id: None,
            window_bounds: None,
            display_geometry: None,
            fps: 15,
            max_duration_ms: 5_000,
            staging_path: PathBuf::from("/tmp/rec-linux-1.mp4"),
        }
    }

    #[test]
    fn linux_window_scoped_recording_never_falls_back_to_full_screen() {
        let mut missing_bounds = sample_request();
        missing_bounds.window_id = Some("win-locked".into());
        missing_bounds.window_bounds = None;
        let err = build_linux_ffmpeg_args(":0", &missing_bounds)
            .expect_err("window_id without resolved window_bounds must fail closed");
        assert!(
            err.contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE),
            "expected {RECORDING_WINDOW_CAPTURE_UNAVAILABLE}, got: {err}"
        );

        // Resolved window bounds emit clamped even-aligned -video_size and +x,y crop.
        let mut with_bounds = sample_request();
        with_bounds.window_id = Some("win-locked".into());
        with_bounds.window_bounds = Some(RecordingRegion {
            x: 120,
            y: 80,
            width: 641,
            height: 481,
        });
        let args = build_linux_ffmpeg_args(":0", &with_bounds).expect("window bounds args");
        let vs_idx = args.iter().position(|a| a == "-video_size").unwrap();
        assert_eq!(args[vs_idx + 1], "640x480");
        let in_idx = args.iter().position(|a| a == "-i").unwrap();
        assert_eq!(args[in_idx + 1], ":0+120,80");
    }

    #[test]
    fn linux_ffmpeg_reserves_512kib_moov_headroom_below_32mib_cap() {
        let mut req = sample_request();
        req.display_geometry = Some(DisplayInfo {
            id: "HDMI-1".into(),
            name: "HDMI-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            primary: true,
        });
        let args = build_linux_ffmpeg_args(":1", &req).expect("display args");
        let fs_idx = args.iter().position(|a| a == "-fs").unwrap();
        let fs_val: usize = args[fs_idx + 1].parse().unwrap();
        assert_eq!(fs_val, MAX_RECORDING_BYTES - RECORDING_MOOV_HEADROOM_BYTES);
        assert_eq!(fs_val, 32 * 1024 * 1024 - 512 * 1024);
    }
}
