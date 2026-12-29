//! Windows Graphics Capture (WGC) D3D11/WinRT single-display capture session
//! using COM/WinRT primitives from [`super::wgc_com`].

use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::core::{w, IInspectable_Vtbl, IUnknown_Vtbl, GUID};
use windows_sys::Win32::Foundation::{HMODULE, POINT};
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use super::wgc_com::{
    check_hr, close_com, retain_capture_module, CaptureSessionVtbl, Com, ContextVtbl,
    CursorCaptureVtbl, DeviceVtbl, DxgiAccessVtbl, FrameVtbl, Get, ItemFactoryVtbl, Library,
    MappedSubresource, Out, PoolFactoryVtbl, PoolVtbl, Raw, SizeInt32, TextureDesc, TextureVtbl,
    WgcError, WinRt,
};

const BGRA8: u32 = 87;
const D3D11_RESOURCE_MISC_PROTECTED_MASK: u32 = 0x1000 | 0x80000;
const DXGI_ERROR_WAS_STILL_DRAWING: u32 = 0x887a_000a;
const WGC_FRAME_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

struct CheckedOutFrame(Com<FrameVtbl>);

impl Drop for CheckedOutFrame {
    fn drop(&mut self) {
        close_com(&self.0);
    }
}

struct WgcHandles {
    session: Com<CaptureSessionVtbl>,
    pool: Com<PoolVtbl>,
    context: Com<ContextVtbl>,
    device: Com<DeviceVtbl>,
}

impl Drop for WgcHandles {
    fn drop(&mut self) {
        close_com(&self.session);
        close_com(&self.pool);
        // SAFETY: Flushes deferred GPU object release commands before D3D drop.
        unsafe {
            (self.context.vtbl().flush)(self.context.0);
        }
    }
}

fn qpc_barrier_100ns() -> Result<i64, WgcError> {
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: Valid pointers for QPC counters.
    if unsafe {
        QueryPerformanceFrequency(&mut freq) == 0 || QueryPerformanceCounter(&mut count) == 0
    } || count < 0
        || freq <= 0
    {
        return Err(WgcError::Failed("QueryPerformanceCounter failed".into()));
    }
    let ticks = (count as u128 * 10_000_000).div_ceil(freq as u128);
    i64::try_from(ticks).map_err(|_| WgcError::Failed("QPC barrier overflow".into()))
}

/// Checks whether Windows Graphics Capture runtime DLLs and factories are available.
pub(crate) fn probe_wgc_available() -> bool {
    let Ok(rt) = WinRt::new() else {
        return false;
    };
    let Ok(_d3d) = Library::load(w!("d3d11.dll")) else {
        return false;
    };
    let Ok(factory) = rt.factory::<ItemFactoryVtbl>(
        "Windows.Graphics.Capture.GraphicsCaptureItem",
        GUID::from_u128(0x3628e81b_3cac_4c60_b7f4_23ce0e0c3356),
    ) else {
        return false;
    };
    drop(factory);
    true
}

/// Captures a single monitor via Windows Graphics Capture (D3D11/WinRT), returning
/// tightly packed RGBA8888 pixels.
pub(crate) fn capture_monitor_wgc(
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, WgcError> {
    type CreateDevice = unsafe extern "system" fn(
        Raw,
        i32,
        HMODULE,
        u32,
        *const i32,
        u32,
        u32,
        Out,
        *mut i32,
        Out,
    ) -> i32;

    // Keep `rt` (`RoUninitialize`) and `d3d` (`FreeLibrary`) as the earliest locals so
    // Rust reverse-drop order releases EVERY WinRT/COM object strictly before teardown.
    let rt = WinRt::new()?;
    let d3d = Library::load(w!("d3d11.dll"))?;
    let create_device: CreateDevice = unsafe { d3d.symbol(c"D3D11CreateDevice")? };
    let wrap_dxgi: Get = unsafe { d3d.symbol(c"CreateDirect3D11DeviceFromDXGIDevice")? };
    static D3D11_PIN: OnceLock<()> = OnceLock::new();
    retain_capture_module(&D3D11_PIN, create_device as *const u16)?;

    let mut raw_ctx = null_mut();
    let device = Com::<DeviceVtbl>::new("D3D11CreateDevice", |out| unsafe {
        create_device(
            null_mut(),
            1, // D3D_DRIVER_TYPE_HARDWARE
            null_mut(),
            32, // D3D11_CREATE_DEVICE_BGRA_SUPPORT
            null(),
            0,
            7, // D3D11_SDK_VERSION
            out,
            null_mut(),
            &mut raw_ctx,
        )
    })?;
    if raw_ctx.is_null() {
        return Err(WgcError::Failed("missing D3D11 immediate context".into()));
    }
    // SAFETY: `D3D11CreateDevice` transferred ownership of `raw_ctx`.
    let context = unsafe { Com::<ContextVtbl>::from_raw(raw_ctx) };

    let item_factory = rt.factory::<ItemFactoryVtbl>(
        "Windows.Graphics.Capture.GraphicsCaptureItem",
        GUID::from_u128(0x3628e81b_3cac_4c60_b7f4_23ce0e0c3356),
    )?;
    static WGC_PIN: OnceLock<()> = OnceLock::new();
    retain_capture_module(&WGC_PIN, item_factory.vtbl().for_monitor as *const u16)?;

    // SAFETY: `MonitorFromPoint` resolves the monitor at the target display origin.
    let monitor = unsafe {
        MonitorFromPoint(
            POINT {
                x: origin_x,
                y: origin_y,
            },
            MONITOR_DEFAULTTONULL,
        )
    };
    if monitor.is_null() {
        return Err(WgcError::Unsupported(
            "target monitor handle unavailable".into(),
        ));
    }
    let item_iid = GUID::from_u128(0x79c3f95b_31f7_4ec2_a464_632ef5d30760);
    let item = Com::<IInspectable_Vtbl>::new("CreateForMonitor", |out| unsafe {
        (item_factory.vtbl().for_monitor)(item_factory.0, monitor, &item_iid, out)
    })?;

    let dxgi =
        device.query::<IUnknown_Vtbl>(GUID::from_u128(0x54ec77fa_1377_44e6_8c32_88fd5f44c84c))?;
    let insp =
        Com::<IInspectable_Vtbl>::new("CreateDirect3D11DeviceFromDXGIDevice", |out| unsafe {
            wrap_dxgi(dxgi.0, out)
        })?;
    let d3d_winrt =
        insp.query::<IInspectable_Vtbl>(GUID::from_u128(0xa37624ab_8d5f_4650_9d3e_9eae3d9bc670))?;
    let pool_factory = rt.factory::<PoolFactoryVtbl>(
        "Windows.Graphics.Capture.Direct3D11CaptureFramePool",
        GUID::from_u128(0x589b103f_6bbc_5df5_a991_02e28b3b66d5),
    )?;
    let size = SizeInt32 {
        width: width as i32,
        height: height as i32,
    };
    let pool = Com::<PoolVtbl>::new("CreateFreeThreaded", |out| unsafe {
        (pool_factory.vtbl().free_threaded)(pool_factory.0, d3d_winrt.0, BGRA8 as i32, 2, size, out)
    })?;
    let session = Com::<CaptureSessionVtbl>::new("CreateCaptureSession", |out| unsafe {
        (pool.vtbl().session)(pool.0, item.0, out)
    })
    .inspect_err(|_| close_com(&pool))?;
    if let Ok(cursor_ctl) =
        session.query::<CursorCaptureVtbl>(GUID::from_u128(0x2c39ae40_7d2e_5044_804e_8b6799d4cf9e))
    {
        // SAFETY: Disable OS cursor overlay best-effort (Win10 2004+).
        let _ = unsafe { (cursor_ctl.vtbl().set_enabled)(cursor_ctl.0, false) };
    }

    let handles = WgcHandles {
        session,
        pool,
        context,
        device,
    };
    let barrier = qpc_barrier_100ns()?;
    check_hr(
        unsafe { (handles.session.vtbl().start)(handles.session.0) },
        "StartCapture",
    )?;

    let deadline = Instant::now() + WGC_FRAME_WAIT_TIMEOUT;
    let checked = wait_for_fresh_frame(&handles, barrier, deadline)?;
    readback_wgc_frame(&handles, &checked, size, width, height, deadline)
}

fn wait_for_fresh_frame(
    handles: &WgcHandles,
    barrier: i64,
    deadline: Instant,
) -> Result<CheckedOutFrame, WgcError> {
    loop {
        let mut raw_frame = null_mut();
        check_hr(
            unsafe { (handles.pool.vtbl().next)(handles.pool.0, &mut raw_frame) },
            "TryGetNextFrame",
        )?;
        if !raw_frame.is_null() {
            // SAFETY: `TryGetNextFrame` returned an owned `IDirect3D11CaptureFrame`.
            let frame = CheckedOutFrame(unsafe { Com::<FrameVtbl>::from_raw(raw_frame) });
            let mut ts = 0i64;
            check_hr(
                unsafe { (frame.0.vtbl().time)(frame.0 .0, &mut ts) },
                "SystemRelativeTime",
            )?;
            if ts >= barrier {
                return Ok(frame);
            }
        }
        if Instant::now() >= deadline {
            return Err(WgcError::Failed(
                "WGC delivered no fresh frame before timeout".into(),
            ));
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn readback_wgc_frame(
    handles: &WgcHandles,
    checked: &CheckedOutFrame,
    expected_size: SizeInt32,
    width: u32,
    height: u32,
    deadline: Instant,
) -> Result<Vec<u8>, WgcError> {
    let mut actual_size = expected_size;
    check_hr(
        unsafe { (checked.0.vtbl().size)(checked.0 .0, &mut actual_size) },
        "ContentSize",
    )?;
    if actual_size != expected_size {
        return Err(WgcError::Failed(
            "monitor dimensions changed during WGC capture".into(),
        ));
    }
    let surface = Com::<IInspectable_Vtbl>::new("Surface", |out| unsafe {
        (checked.0.vtbl().surface)(checked.0 .0, out)
    })?;
    let dxgi_access =
        surface.query::<DxgiAccessVtbl>(GUID::from_u128(0xa9b3d012_3df2_4ee3_b8d1_8695f457d3c1))?;
    let tex_iid = GUID::from_u128(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);
    let src_tex = Com::<TextureVtbl>::new("GetInterface", |out| unsafe {
        (dxgi_access.vtbl().get_interface)(dxgi_access.0, &tex_iid, out)
    })?;
    let mut desc = TextureDesc::default();
    unsafe {
        (src_tex.vtbl().get_desc)(src_tex.0, &mut desc);
    }
    if desc.misc & D3D11_RESOURCE_MISC_PROTECTED_MASK != 0 {
        return Err(WgcError::Protected);
    }
    if desc.width != width || desc.height != height || desc.format != BGRA8 {
        return Err(WgcError::Failed("unexpected WGC texture format".into()));
    }

    let staging_desc = TextureDesc {
        width,
        height,
        _mip_levels: 1,
        _array_size: 1,
        format: BGRA8,
        _sample: [1, 0],
        _usage: 3, // D3D11_USAGE_STAGING
        _bind: 0,
        _cpu_access: 0x20000, // D3D11_CPU_ACCESS_READ
        misc: 0,
    };
    let staging = Com::<TextureVtbl>::new("CreateTexture2D", |out| unsafe {
        (handles.device.vtbl().create_texture_2d)(handles.device.0, &staging_desc, null_mut(), out)
    })?;
    let region = [0u32, 0, 0, width, height, 1];
    unsafe {
        (handles.context.vtbl().copy_subresource_region)(
            handles.context.0,
            staging.0,
            0,
            0,
            0,
            0,
            src_tex.0,
            0,
            &region,
        );
        (handles.context.vtbl().flush)(handles.context.0);
    }

    let mut mapped = MappedSubresource::default();
    loop {
        // D3D11_MAP_READ = 1, D3D11_MAP_FLAG_DO_NOT_WAIT = 0x100000
        let hr = unsafe {
            (handles.context.vtbl().map)(handles.context.0, staging.0, 0, 1, 0x100000, &mut mapped)
        };
        if hr as u32 == DXGI_ERROR_WAS_STILL_DRAWING {
            if Instant::now() >= deadline {
                return Err(WgcError::Failed("WGC staging map timed out".into()));
            }
            thread::sleep(Duration::from_millis(1));
            continue;
        }
        check_hr(hr, "Map")?;
        break;
    }

    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| WgcError::Failed("WGC row byte overflow".into()))?;
    let total_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| WgcError::Failed("WGC frame byte overflow".into()))?;
    let pitch = mapped.row_pitch as usize;
    let copy_result = if mapped.data.is_null() || pitch < row_bytes {
        Err(WgcError::Failed(
            "invalid D3D11 mapped staging pitch".into(),
        ))
    } else {
        let mut rgba = vec![0u8; total_bytes];
        for row in 0..height as usize {
            // SAFETY: Mapped staging surface holds at least `height * pitch` readable bytes.
            let src_row =
                unsafe { std::slice::from_raw_parts(mapped.data.add(row * pitch), row_bytes) };
            let dst_row = &mut rgba[row * row_bytes..(row + 1) * row_bytes];
            for (dst_px, src_px) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = 255;
            }
        }
        Ok(rgba)
    };
    // SAFETY: Balances the successful `Map` call above on every exit path.
    unsafe {
        (handles.context.vtbl().unmap)(handles.context.0, staging.0, 0);
    }
    copy_result
}
