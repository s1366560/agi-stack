//! Dynamic Media Foundation (`mfplat.dll` / `mfreadwrite.dll`) COM vtable ABI,
//! RAII guards, and attribute helpers for Windows native H.264 `.mp4` recording.

use std::ffi::c_void;
use std::ptr::NonNull;

use windows_sys::core::{IUnknown_Vtbl, GUID, HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::Com::CoUninitialize;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::native_recording::RECORDING_ENCODER_UNAVAILABLE;

pub(super) const MF_VERSION: u32 = 0x0002_0070;
pub(super) const MFSTARTUP_NOSOCKET: u32 = 1;
pub(super) const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;
pub(super) const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106_u32 as i32;

pub(super) const MF_MT_MAJOR_TYPE: GUID = GUID::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
pub(super) const MF_MT_SUBTYPE: GUID = GUID::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
pub(super) const MF_MT_AVG_BITRATE: GUID = GUID::from_u128(0x20332624_fb0d_4d9e_bd0d_cbf6786c102e);
pub(super) const MF_MT_INTERLACE_MODE: GUID =
    GUID::from_u128(0xe2724bb8_e676_4806_b4b2_a8d6efb44ccd);
pub(super) const MF_MT_FRAME_SIZE: GUID = GUID::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
pub(super) const MF_MT_FRAME_RATE: GUID = GUID::from_u128(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0);
pub(super) const MF_MT_PIXEL_ASPECT_RATIO: GUID =
    GUID::from_u128(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6);
pub(super) const MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS: GUID =
    GUID::from_u128(0xa634a91c_822b_41b9_a494_4de4643612b0);
pub(super) const MF_MEDIA_TYPE_VIDEO: GUID =
    GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
pub(super) const MF_VIDEO_FORMAT_H264: GUID =
    GUID::from_u128(0x34363248_0000_0010_8000_00aa00389b71);
pub(super) const MF_VIDEO_FORMAT_RGB32: GUID =
    GUID::from_u128(0x00000016_0000_0010_8000_00aa00389b71);

pub(super) type FnMfStartup = unsafe extern "system" fn(u32, u32) -> HRESULT;
pub(super) type FnMfShutdown = unsafe extern "system" fn() -> HRESULT;
pub(super) type FnMfCreateMediaType = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
pub(super) type FnMfCreateAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
pub(super) type FnMfCreateMemoryBuffer =
    unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
pub(super) type FnMfCreateSample = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
pub(super) type FnMfCreateSinkWriterFromUrl =
    unsafe extern "system" fn(PCWSTR, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;

type FnAttrSetUint32 = unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> HRESULT;
type FnAttrSetUint64 = unsafe extern "system" fn(*mut c_void, *const GUID, u64) -> HRESULT;
type FnAttrSetGuid = unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> HRESULT;

pub(super) type FnBufLock =
    unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> HRESULT;
pub(super) type FnBufUnlock = unsafe extern "system" fn(*mut c_void) -> HRESULT;
pub(super) type FnBufSetCurrentLength = unsafe extern "system" fn(*mut c_void, u32) -> HRESULT;
pub(super) type FnSampleSetTime = unsafe extern "system" fn(*mut c_void, i64) -> HRESULT;
pub(super) type FnSampleSetDuration = unsafe extern "system" fn(*mut c_void, i64) -> HRESULT;
pub(super) type FnSampleAddBuffer = unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT;
pub(super) type FnWriterAddStream =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT;
pub(super) type FnWriterSetInputMediaType =
    unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> HRESULT;
pub(super) type FnWriterBeginWriting = unsafe extern "system" fn(*mut c_void) -> HRESULT;
pub(super) type FnWriterWriteSample =
    unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> HRESULT;
pub(super) type FnWriterFinalize = unsafe extern "system" fn(*mut c_void) -> HRESULT;

pub(super) struct ComPtr(NonNull<c_void>);

impl ComPtr {
    pub(super) unsafe fn from_raw(ptr: *mut c_void) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    pub(super) fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    pub(super) unsafe fn vtbl_slot(&self, index: usize) -> *const c_void {
        let vtbl = *(self.0.as_ptr() as *const *const *const c_void);
        *vtbl.add(index)
    }
}

impl Drop for ComPtr {
    fn drop(&mut self) {
        // SAFETY: Every Media Foundation interface inherits `IUnknown`, whose
        // vtable starts with `IUnknown_Vtbl` (`Release` at slot 2).
        unsafe {
            let vtbl = *(self.0.as_ptr() as *const *const IUnknown_Vtbl);
            ((*vtbl).Release)(self.0.as_ptr());
        }
    }
}

struct LoadedDll(HMODULE);

impl Drop for LoadedDll {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was obtained from `LoadLibraryW`.
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

pub(super) struct MfApi {
    _mfplat: LoadedDll,
    _mfreadwrite: LoadedDll,
    pub(super) mf_startup: FnMfStartup,
    pub(super) mf_shutdown: FnMfShutdown,
    pub(super) mf_create_media_type: FnMfCreateMediaType,
    pub(super) mf_create_attributes: FnMfCreateAttributes,
    pub(super) mf_create_memory_buffer: FnMfCreateMemoryBuffer,
    pub(super) mf_create_sample: FnMfCreateSample,
    pub(super) mf_create_sink_writer_from_url: FnMfCreateSinkWriterFromUrl,
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn load_dll(name: &str) -> Result<LoadedDll, String> {
    let wide = to_wide_nul(name);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    if module.is_null() {
        return Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: Windows Media Foundation library '{name}' unavailable"
        ));
    }
    Ok(LoadedDll(module))
}

unsafe fn load_proc(
    module: HMODULE,
    symbol: &[u8],
) -> Result<unsafe extern "system" fn() -> isize, String> {
    GetProcAddress(module, symbol.as_ptr()).ok_or_else(|| {
        let name = String::from_utf8_lossy(symbol);
        format!("{RECORDING_ENCODER_UNAVAILABLE}: missing Media Foundation export '{name}'")
    })
}

pub(super) fn load_mf_api() -> Result<MfApi, String> {
    let mfplat = load_dll("mfplat.dll")?;
    let mfreadwrite = load_dll("mfreadwrite.dll")?;
    macro_rules! load_export {
        ($mod_h:expr, $sym:literal, $ty:ty) => {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(load_proc(
                $mod_h, $sym,
            )?)
        };
    }
    // SAFETY: Each symbol is a documented Media Foundation DLL export matching
    // its exact `extern "system"` function pointer signature.
    unsafe {
        Ok(MfApi {
            mf_startup: load_export!(mfplat.0, b"MFStartup\0", FnMfStartup),
            mf_shutdown: load_export!(mfplat.0, b"MFShutdown\0", FnMfShutdown),
            mf_create_media_type: load_export!(
                mfplat.0,
                b"MFCreateMediaType\0",
                FnMfCreateMediaType
            ),
            mf_create_attributes: load_export!(
                mfplat.0,
                b"MFCreateAttributes\0",
                FnMfCreateAttributes
            ),
            mf_create_memory_buffer: load_export!(
                mfplat.0,
                b"MFCreateMemoryBuffer\0",
                FnMfCreateMemoryBuffer
            ),
            mf_create_sample: load_export!(mfplat.0, b"MFCreateSample\0", FnMfCreateSample),
            mf_create_sink_writer_from_url: load_export!(
                mfreadwrite.0,
                b"MFCreateSinkWriterFromURL\0",
                FnMfCreateSinkWriterFromUrl
            ),
            _mfplat: mfplat,
            _mfreadwrite: mfreadwrite,
        })
    }
}

pub(super) fn check_hr(hr: HRESULT, step: &str) -> Result<(), String> {
    if hr < 0 {
        Err(format!(
            "{RECORDING_ENCODER_UNAVAILABLE}: Windows Media Foundation {step} failed (0x{:08x})",
            hr as u32
        ))
    } else {
        Ok(())
    }
}

pub(super) fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

pub(super) unsafe fn attr_set_guid(obj: &ComPtr, key: &GUID, val: &GUID) -> Result<(), String> {
    let f: FnAttrSetGuid = std::mem::transmute::<*const c_void, FnAttrSetGuid>(obj.vtbl_slot(24));
    check_hr(f(obj.as_ptr(), key, val), "IMFAttributes::SetGUID")
}

pub(super) unsafe fn attr_set_u32(obj: &ComPtr, key: &GUID, val: u32) -> Result<(), String> {
    let f: FnAttrSetUint32 =
        std::mem::transmute::<*const c_void, FnAttrSetUint32>(obj.vtbl_slot(21));
    check_hr(f(obj.as_ptr(), key, val), "IMFAttributes::SetUINT32")
}

pub(super) unsafe fn attr_set_u64(obj: &ComPtr, key: &GUID, val: u64) -> Result<(), String> {
    let f: FnAttrSetUint64 =
        std::mem::transmute::<*const c_void, FnAttrSetUint64>(obj.vtbl_slot(22));
    check_hr(f(obj.as_ptr(), key, val), "IMFAttributes::SetUINT64")
}

pub(super) struct ComGuard {
    pub(super) should_uninit: bool,
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Matches successful `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(super) struct MfGuard {
    pub(super) shutdown: FnMfShutdown,
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Matches successful `MFStartup` on this thread.
        unsafe {
            let _ = (self.shutdown)();
        }
    }
}
