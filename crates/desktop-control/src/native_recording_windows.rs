//! Windows native H.264 `.mp4` screen recording via dynamically loaded
//! Media Foundation (`mfplat.dll` / `mfreadwrite.dll`, `IMFSinkWriter`) and
//! GDI screen capture (`BitBlt` + `GetDIBits`).
//!
//! Dynamic DLL loading guarantees `agistack-host.exe` still boots on Windows N
//! or Server editions without Media Feature Pack and fails closed cleanly with
//! `recording_encoder_unavailable`.

use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS,
    HBITMAP, HDC, SRCCOPY,
};
use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowRect, IsIconic, IsWindow, SM_CXSCREEN, SM_CYSCREEN,
};

use crate::native_recording::{
    read_bounded_recording_file, NativeRecordingHandle, NativeRecordingOutput,
    NativeRecordingRequest, MAX_RECORDING_ENCODE_BYTES, RECORDING_ENCODER_UNAVAILABLE,
    RECORDING_WINDOW_CAPTURE_UNAVAILABLE,
};
use crate::port::recording::MAX_RECORDING_BYTES;

#[path = "native_recording_windows_mf.rs"]
mod mf;
use mf::*;

struct GdiCapture {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    bmi: BITMAPINFO,
}

impl GdiCapture {
    fn new(origin_x: i32, origin_y: i32, width: u32, height: u32) -> Result<Self, String> {
        // SAFETY: Standard Win32 screen DC + compatible memory DC/bitmap creation.
        unsafe {
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err("windows screen capture GetDC failed".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                return Err("windows screen capture CreateCompatibleDC failed".into());
            }
            let bitmap = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
            if bitmap.is_null() {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(ptr::null_mut(), screen_dc);
                return Err("windows screen capture CreateCompatibleBitmap failed".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: height as i32,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                ..BITMAPINFO::default()
            };
            Ok(Self {
                screen_dc,
                mem_dc,
                bitmap,
                origin_x,
                origin_y,
                width,
                height,
                bmi,
            })
        }
    }

    fn capture_into(&mut self, dest: &mut [u8]) -> Result<(), String> {
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "windows screen capture frame dimensions overflow".to_string())?;
        if dest.len() < expected {
            return Err(format!(
                "windows screen capture destination buffer too small ({} < {expected})",
                dest.len()
            ));
        }
        // SAFETY: `dest` holds at least `expected` bytes matching `bmiHeader`,
        // and `self.bitmap` is deselected from `self.mem_dc` before `GetDIBits`
        // per the Win32 `GetDIBits` contract.
        unsafe {
            let prev = SelectObject(self.mem_dc, self.bitmap);
            if prev.is_null() {
                return Err("windows screen capture SelectObject failed".into());
            }
            let blt_ok = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                self.screen_dc,
                self.origin_x,
                self.origin_y,
                SRCCOPY | CAPTUREBLT,
            );
            let _ = SelectObject(self.mem_dc, prev);
            if blt_ok == 0 {
                return Err("windows screen capture BitBlt failed".into());
            }
            let lines = GetDIBits(
                self.mem_dc,
                self.bitmap,
                0,
                self.height,
                dest.as_mut_ptr() as *mut c_void,
                &mut self.bmi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                return Err("windows screen capture GetDIBits failed".into());
            }
        }
        Ok(())
    }
}

impl Drop for GdiCapture {
    fn drop(&mut self) {
        // SAFETY: Releases owned GDI handles allocated in `GdiCapture::new`.
        unsafe {
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.mem_dc);
            let _ = ReleaseDC(ptr::null_mut(), self.screen_dc);
        }
    }
}

pub(crate) fn is_windows_encoder_available() -> bool {
    load_mf_api().is_ok()
}

fn parse_win32_hwnd(raw: &str) -> Option<*mut c_void> {
    let trimmed = raw.trim();
    let numeric = if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        usize::from_str_radix(hex, 16).ok()?
    } else {
        trimmed.parse::<usize>().ok()?
    };
    (numeric != 0).then_some(numeric as *mut c_void)
}

fn resolve_capture_rect(req: &NativeRecordingRequest) -> Result<(i32, i32, u32, u32), String> {
    if let Some(raw_wid) = req.window_id.as_deref() {
        if let Some(bounds) = req.window_bounds {
            let w = bounds.width & !1;
            let h = bounds.height & !1;
            if w < 2 || h < 2 {
                return Err(format!(
                    "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: resolved window bounds for '{raw_wid}' are smaller than 2x2"
                ));
            }
            return Ok((bounds.x, bounds.y, w, h));
        }
        let hwnd = parse_win32_hwnd(raw_wid).ok_or_else(|| {
            format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: cannot resolve Windows HWND or bounds for '{raw_wid}'"
            )
        })?;
        let mut rect = RECT::default();
        // SAFETY: `IsWindow`, `IsIconic`, and `GetWindowRect` validate the HWND safely.
        let valid = unsafe {
            IsWindow(hwnd) != 0 && IsIconic(hwnd) == 0 && GetWindowRect(hwnd, &mut rect) != 0
        };
        if !valid {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{raw_wid}' is missing or minimized"
            ));
        }
        let raw_w = rect.right.saturating_sub(rect.left);
        let raw_h = rect.bottom.saturating_sub(rect.top);
        if raw_w < 2 || raw_h < 2 {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{raw_wid}' has empty bounds"
            ));
        }
        let w = (raw_w as u32) & !1;
        let h = (raw_h as u32) & !1;
        if w < 2 || h < 2 {
            return Err(format!(
                "{RECORDING_WINDOW_CAPTURE_UNAVAILABLE}: target window '{raw_wid}' has sub-2px even bounds"
            ));
        }
        return Ok((rect.left, rect.top, w, h));
    }
    if let Some(geom) = &req.display_geometry {
        let w = (geom.width & !1).max(2);
        let h = (geom.height & !1).max(2);
        return Ok((geom.x, geom.y, w, h));
    }
    // SAFETY: `GetSystemMetrics` is a thread-safe User32 query.
    let raw_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(2) as u32;
    let raw_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(2) as u32;
    Ok((0, 0, (raw_w & !1).max(2), (raw_h & !1).max(2)))
}

fn run_mf_recording_loop(
    request: NativeRecordingRequest,
    stop_flag: Arc<AtomicBool>,
    abort_flag: Arc<AtomicBool>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
) -> Result<(), String> {
    macro_rules! try_init {
        ($expr:expr) => {
            match $expr {
                Ok(val) => val,
                Err(err) => {
                    let _ = init_tx.send(Err(err.clone()));
                    return Err(err);
                }
            }
        };
    }

    let (origin_x, origin_y, width, height) = try_init!(resolve_capture_rect(&request));
    let frame_bytes = try_init!((width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "windows screen capture frame dimensions overflow".to_string()));
    let api = try_init!(load_mf_api());

    // SAFETY: Initialize COM MTA and Media Foundation strictly on this dedicated worker thread.
    let com_hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32) };
    let _com_guard = if com_hr >= 0 {
        ComGuard {
            should_uninit: true,
        }
    } else if com_hr == RPC_E_CHANGED_MODE {
        ComGuard {
            should_uninit: false,
        }
    } else {
        let err = format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: CoInitializeEx failed (0x{:08x})",
            com_hr as u32
        );
        let _ = init_tx.send(Err(err.clone()));
        return Err(err);
    };

    try_init!(check_hr(
        unsafe { (api.mf_startup)(MF_VERSION, MFSTARTUP_NOSOCKET) },
        "MFStartup",
    ));
    let _mf_guard = MfGuard {
        shutdown: api.mf_shutdown,
    };

    let mut gdi = try_init!(GdiCapture::new(origin_x, origin_y, width, height));
    let fps = u32::from(request.fps.clamp(1, 30));
    let wide_path: Vec<u16> = request
        .staging_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let (writer, stream_index) = try_init!(setup_sink_writer(&api, &wide_path, width, height, fps));

    let _ = init_tx.send(Ok(()));

    let mut scratch = vec![0u8; frame_bytes];
    let frame_duration_100ns = 10_000_000_i64 / i64::from(fps);
    let frame_interval = Duration::from_millis((1_000 / u64::from(fps)).max(1));
    let max_duration = Duration::from_millis(request.max_duration_ms);
    let started = Instant::now();
    let mut frame_index: i64 = 0;

    while (!stop_flag.load(Ordering::Acquire) && started.elapsed() < max_duration)
        || (frame_index == 0 && !abort_flag.load(Ordering::Acquire))
    {
        let tick_start = Instant::now();
        gdi.capture_into(&mut scratch)?;
        write_rgb32_sample(
            &api,
            &writer,
            stream_index,
            &scratch,
            frame_index * frame_duration_100ns,
            frame_duration_100ns,
        )?;
        frame_index += 1;
        if let Ok(meta) = fs::metadata(&request.staging_path) {
            if meta.len() as usize >= MAX_RECORDING_ENCODE_BYTES {
                break;
            }
        }
        let elapsed_tick = tick_start.elapsed();
        if elapsed_tick < frame_interval && !stop_flag.load(Ordering::Acquire) {
            std::thread::sleep(frame_interval - elapsed_tick);
        }
    }

    if !abort_flag.load(Ordering::Acquire) {
        // SAFETY: `IMFSinkWriter::Finalize` is at vtable slot 11.
        unsafe {
            let finalize: FnWriterFinalize =
                std::mem::transmute::<*const c_void, FnWriterFinalize>(writer.vtbl_slot(11));
            check_hr(finalize(writer.as_ptr()), "IMFSinkWriter::Finalize")?;
        }
    }
    Ok(())
}

fn setup_sink_writer(
    api: &MfApi,
    wide_path: &[u16],
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(ComPtr, u32), String> {
    // SAFETY: All COM interfaces are created on the worker thread and managed by `ComPtr`.
    unsafe {
        let mut attrs_raw: *mut c_void = ptr::null_mut();
        check_hr(
            (api.mf_create_attributes)(&mut attrs_raw, 1),
            "MFCreateAttributes",
        )?;
        let attrs = ComPtr::from_raw(attrs_raw).ok_or_else(|| {
            format!("{RECORDING_ENCODER_UNAVAILABLE}: null IMFAttributes pointer")
        })?;
        let _ = attr_set_u32(&attrs, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);

        let mut writer_raw: *mut c_void = ptr::null_mut();
        check_hr(
            (api.mf_create_sink_writer_from_url)(
                wide_path.as_ptr(),
                ptr::null_mut(),
                attrs.as_ptr(),
                &mut writer_raw,
            ),
            "MFCreateSinkWriterFromURL",
        )?;
        let writer = ComPtr::from_raw(writer_raw).ok_or_else(|| {
            format!("{RECORDING_ENCODER_UNAVAILABLE}: null IMFSinkWriter pointer")
        })?;

        let mut out_type_raw: *mut c_void = ptr::null_mut();
        check_hr(
            (api.mf_create_media_type)(&mut out_type_raw),
            "MFCreateMediaType(output)",
        )?;
        let out_type = ComPtr::from_raw(out_type_raw)
            .ok_or_else(|| format!("{RECORDING_ENCODER_UNAVAILABLE}: null output IMFMediaType"))?;
        attr_set_guid(&out_type, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)?;
        attr_set_guid(&out_type, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_H264)?;
        attr_set_u32(&out_type, &MF_MT_AVG_BITRATE, 4_000_000)?;
        attr_set_u32(
            &out_type,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )?;
        attr_set_u64(&out_type, &MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        attr_set_u64(&out_type, &MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
        attr_set_u64(&out_type, &MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;

        let mut stream_index: u32 = 0;
        let add_stream: FnWriterAddStream =
            std::mem::transmute::<*const c_void, FnWriterAddStream>(writer.vtbl_slot(3));
        check_hr(
            add_stream(writer.as_ptr(), out_type.as_ptr(), &mut stream_index),
            "IMFSinkWriter::AddStream",
        )?;

        let mut in_type_raw: *mut c_void = ptr::null_mut();
        check_hr(
            (api.mf_create_media_type)(&mut in_type_raw),
            "MFCreateMediaType(input)",
        )?;
        let in_type = ComPtr::from_raw(in_type_raw)
            .ok_or_else(|| format!("{RECORDING_ENCODER_UNAVAILABLE}: null input IMFMediaType"))?;
        attr_set_guid(&in_type, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)?;
        attr_set_guid(&in_type, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32)?;
        attr_set_u32(
            &in_type,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )?;
        attr_set_u64(&in_type, &MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        attr_set_u64(&in_type, &MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
        attr_set_u64(&in_type, &MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;

        let set_input: FnWriterSetInputMediaType =
            std::mem::transmute::<*const c_void, FnWriterSetInputMediaType>(writer.vtbl_slot(4));
        check_hr(
            set_input(
                writer.as_ptr(),
                stream_index,
                in_type.as_ptr(),
                ptr::null_mut(),
            ),
            "IMFSinkWriter::SetInputMediaType",
        )?;

        let begin_writing: FnWriterBeginWriting =
            std::mem::transmute::<*const c_void, FnWriterBeginWriting>(writer.vtbl_slot(5));
        check_hr(
            begin_writing(writer.as_ptr()),
            "IMFSinkWriter::BeginWriting",
        )?;

        Ok((writer, stream_index))
    }
}

fn write_rgb32_sample(
    api: &MfApi,
    writer: &ComPtr,
    stream_index: u32,
    pixels: &[u8],
    sample_time_100ns: i64,
    sample_duration_100ns: i64,
) -> Result<(), String> {
    let byte_len = u32::try_from(pixels.len())
        .map_err(|_| "windows frame buffer exceeds u32 byte length".to_string())?;
    // SAFETY: Buffer lock/unlock and sample attachment follow Media Foundation COM rules.
    unsafe {
        let mut buf_raw: *mut c_void = ptr::null_mut();
        check_hr(
            (api.mf_create_memory_buffer)(byte_len, &mut buf_raw),
            "MFCreateMemoryBuffer",
        )?;
        let buf =
            ComPtr::from_raw(buf_raw).ok_or_else(|| "null IMFMediaBuffer pointer".to_string())?;

        let lock: FnBufLock = std::mem::transmute::<*const c_void, FnBufLock>(buf.vtbl_slot(3));
        let unlock: FnBufUnlock =
            std::mem::transmute::<*const c_void, FnBufUnlock>(buf.vtbl_slot(4));
        let set_len: FnBufSetCurrentLength =
            std::mem::transmute::<*const c_void, FnBufSetCurrentLength>(buf.vtbl_slot(6));

        let mut dst_ptr: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        check_hr(
            lock(buf.as_ptr(), &mut dst_ptr, &mut max_len, ptr::null_mut()),
            "IMFMediaBuffer::Lock",
        )?;
        if dst_ptr.is_null() || max_len < byte_len {
            let _ = unlock(buf.as_ptr());
            return Err(format!(
                "windows Media Foundation buffer capacity insufficient ({max_len} < {byte_len})"
            ));
        }
        ptr::copy_nonoverlapping(pixels.as_ptr(), dst_ptr, pixels.len());
        let unlock_hr = unlock(buf.as_ptr());
        check_hr(unlock_hr, "IMFMediaBuffer::Unlock")?;
        check_hr(
            set_len(buf.as_ptr(), byte_len),
            "IMFMediaBuffer::SetCurrentLength",
        )?;

        let mut sample_raw: *mut c_void = ptr::null_mut();
        check_hr((api.mf_create_sample)(&mut sample_raw), "MFCreateSample")?;
        let sample =
            ComPtr::from_raw(sample_raw).ok_or_else(|| "null IMFSample pointer".to_string())?;

        let add_buf: FnSampleAddBuffer =
            std::mem::transmute::<*const c_void, FnSampleAddBuffer>(sample.vtbl_slot(42));
        let set_time: FnSampleSetTime =
            std::mem::transmute::<*const c_void, FnSampleSetTime>(sample.vtbl_slot(36));
        let set_dur: FnSampleSetDuration =
            std::mem::transmute::<*const c_void, FnSampleSetDuration>(sample.vtbl_slot(38));
        check_hr(
            add_buf(sample.as_ptr(), buf.as_ptr()),
            "IMFSample::AddBuffer",
        )?;
        check_hr(
            set_time(sample.as_ptr(), sample_time_100ns),
            "IMFSample::SetSampleTime",
        )?;
        check_hr(
            set_dur(sample.as_ptr(), sample_duration_100ns),
            "IMFSample::SetSampleDuration",
        )?;

        let write_sample: FnWriterWriteSample =
            std::mem::transmute::<*const c_void, FnWriterWriteSample>(writer.vtbl_slot(6));
        check_hr(
            write_sample(writer.as_ptr(), stream_index, sample.as_ptr()),
            "IMFSinkWriter::WriteSample",
        )?;
    }
    Ok(())
}

struct WindowsMfRecordingHandle {
    staging_path: PathBuf,
    started_at: Instant,
    stop_flag: Arc<AtomicBool>,
    abort_flag: Arc<AtomicBool>,
    worker: StdMutex<Option<JoinHandle<Result<(), String>>>>,
}

impl Drop for WindowsMfRecordingHandle {
    fn drop(&mut self) {
        self.abort();
    }
}

impl NativeRecordingHandle for WindowsMfRecordingHandle {
    fn stop(&self) -> Result<NativeRecordingOutput, String> {
        self.stop_flag.store(true, Ordering::Release);
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = worker {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    let _ = fs::remove_file(&self.staging_path);
                    return Err(err);
                }
                Err(_) => {
                    let _ = fs::remove_file(&self.staging_path);
                    return Err("windows Media Foundation recording thread panicked".into());
                }
            }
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
        self.abort_flag.store(true, Ordering::Release);
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.staging_path);
    }

    fn staging_path(&self) -> Option<&Path> {
        Some(&self.staging_path)
    }
}

pub(crate) fn start_windows_recording(
    request: NativeRecordingRequest,
) -> Result<Box<dyn NativeRecordingHandle>, String> {
    let staging_path = request.staging_path.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let abort_flag = Arc::new(AtomicBool::new(false));
    let (init_tx, init_rx) = mpsc::sync_channel(1);

    let worker_stop = Arc::clone(&stop_flag);
    let worker_abort = Arc::clone(&abort_flag);
    let worker = std::thread::Builder::new()
        .name("agistack-win-rec".into())
        .spawn(move || run_mf_recording_loop(request, worker_stop, worker_abort, init_tx))
        .map_err(|e| format!("failed spawning windows recording thread: {e}"))?;

    match init_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(Box::new(WindowsMfRecordingHandle {
            staging_path,
            started_at: Instant::now(),
            stop_flag,
            abort_flag,
            worker: StdMutex::new(Some(worker)),
        })),
        Ok(Err(err)) => {
            abort_flag.store(true, Ordering::Release);
            stop_flag.store(true, Ordering::Release);
            let _ = worker.join();
            let _ = fs::remove_file(&staging_path);
            Err(err)
        }
        Err(_) => {
            abort_flag.store(true, Ordering::Release);
            stop_flag.store(true, Ordering::Release);
            let _ = worker.join();
            let _ = fs::remove_file(&staging_path);
            Err(format!(
                "{RECORDING_ENCODER_UNAVAILABLE}: Windows Media Foundation initialization timed out"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_recording::{RecordingRegion, RECORDING_MOOV_HEADROOM_BYTES};

    #[test]
    fn windows_window_scoped_capture_fails_closed_on_unresolvable_window_and_honors_bounds() {
        assert!(parse_win32_hwnd("0").is_none());
        assert!(parse_win32_hwnd("0x0").is_none());
        assert!(parse_win32_hwnd("not-an-hwnd").is_none());
        assert!(parse_win32_hwnd("0x1234").is_some());
        assert!(parse_win32_hwnd("4660").is_some());
        assert_eq!(
            MAX_RECORDING_ENCODE_BYTES,
            MAX_RECORDING_BYTES - RECORDING_MOOV_HEADROOM_BYTES
        );

        let base = NativeRecordingRequest {
            recording_id: "rec-win-1".into(),
            display_id: None,
            window_id: Some("invalid-win".into()),
            window_bounds: None,
            display_geometry: None,
            fps: 15,
            max_duration_ms: 5_000,
            staging_path: PathBuf::from("C:\\temp\\rec.mp4"),
        };
        let err = resolve_capture_rect(&base)
            .expect_err("non-HWND window_id without resolved bounds must fail closed");
        assert!(err.contains(RECORDING_WINDOW_CAPTURE_UNAVAILABLE));

        let with_bounds = NativeRecordingRequest {
            window_bounds: Some(RecordingRegion {
                x: 10,
                y: 20,
                width: 641,
                height: 481,
            }),
            ..base
        };
        let rect = resolve_capture_rect(&with_bounds).expect("resolved window bounds");
        assert_eq!(rect, (10, 20, 640, 480));
    }
}
