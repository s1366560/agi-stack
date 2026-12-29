//! COM/WinRT wrapper primitives, dynamic system DLL loader, and WGC/D3D11
//! vtable declarations shared by [`super::wgc_native`].

use std::ffi::{c_void, CStr};
use std::io;
use std::marker::PhantomData;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows_sys::core::{w, IInspectable_Vtbl, IUnknown_Vtbl, GUID};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::Graphics::Gdi::HMONITOR;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleExW, GetProcAddress, LoadLibraryExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use super::is_wgc_unsupported_hresult;

pub(crate) type Raw = *mut c_void;
pub(crate) type Out = *mut Raw;
pub(crate) type Key = *const GUID;
pub(crate) type Action = unsafe extern "system" fn(Raw) -> i32;
pub(crate) type Get = unsafe extern "system" fn(Raw, Out) -> i32;

#[derive(Debug)]
pub(crate) enum WgcError {
    Unsupported(String),
    Protected,
    Failed(String),
}

impl WgcError {
    pub(crate) fn from_hr(op: &'static str, hr: i32) -> Self {
        if is_wgc_unsupported_hresult(hr) {
            Self::Unsupported(format!("{op} unsupported ({hr:#010x})"))
        } else {
            Self::Failed(format!("{op} failed ({hr:#010x})"))
        }
    }
}

pub(crate) fn check_hr(hr: i32, op: &'static str) -> Result<(), WgcError> {
    if hr < 0 {
        Err(WgcError::from_hr(op, hr))
    } else {
        Ok(())
    }
}

pub(crate) struct Library(pub(crate) HMODULE);

impl Library {
    pub(crate) fn load(name: *const u16) -> Result<Self, WgcError> {
        // SAFETY: `name` is a static NUL-terminated UTF-16 system DLL name.
        let handle = unsafe { LoadLibraryExW(name, null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if handle.is_null() {
            let err = io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(126 | 1157) => WgcError::Unsupported(err.to_string()),
                _ => WgcError::Failed(format!("LoadLibraryExW failed: {err}")),
            });
        }
        Ok(Self(handle))
    }

    // SAFETY: Caller supplies the exact `extern "system"` signature matching the export.
    pub(crate) unsafe fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, WgcError> {
        let addr = GetProcAddress(self.0, name.as_ptr().cast()).ok_or_else(|| {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(127) => WgcError::Unsupported(format!(
                    "missing Windows export {}",
                    name.to_string_lossy()
                )),
                _ => WgcError::Failed(format!("GetProcAddress failed: {err}")),
            }
        })?;
        Ok(std::mem::transmute_copy(&addr))
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was loaded by `LoadLibraryExW`.
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

/// Retains one process-lifetime loader reference for WinRT/D3D capture DLLs so
/// asynchronous driver callbacks never unmap after COM Release.
pub(crate) fn retain_capture_module(
    once: &OnceLock<()>,
    address: *const u16,
) -> Result<(), WgcError> {
    if once.get().is_none() {
        let mut module: HMODULE = null_mut();
        // SAFETY: `GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS` interprets `address` as a code pointer.
        if unsafe {
            GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, address, &mut module)
        } == 0
        {
            return Err(WgcError::Failed(
                "failed to retain Windows capture module".into(),
            ));
        }
        let guard = Library(module);
        if once.set(()).is_ok() {
            std::mem::forget(guard);
        }
    }
    Ok(())
}

pub(crate) struct Com<V>(pub(crate) Raw, PhantomData<V>);

impl<V> Com<V> {
    // SAFETY: `ptr` must be a non-null owned COM interface reference implementing `V`.
    pub(crate) unsafe fn from_raw(ptr: Raw) -> Self {
        Self(ptr, PhantomData)
    }

    pub(crate) fn new(op: &'static str, get: impl FnOnce(Out) -> i32) -> Result<Self, WgcError> {
        let mut ptr = null_mut();
        check_hr(get(&mut ptr), op)?;
        if ptr.is_null() {
            return Err(WgcError::Failed(format!("{op} returned null interface")));
        }
        Ok(Self(ptr, PhantomData))
    }

    pub(crate) fn vtbl(&self) -> &V {
        // SAFETY: Valid COM pointer whose first word is a pointer to `V`.
        unsafe { &**self.0.cast::<*const V>() }
    }

    pub(crate) fn query<T>(&self, iid: GUID) -> Result<Com<T>, WgcError> {
        // SAFETY: Every COM interface starts with `IUnknown_Vtbl`.
        let base = unsafe { &**self.0.cast::<*const IUnknown_Vtbl>() };
        Com::new("QueryInterface", |out| unsafe {
            (base.QueryInterface)(self.0, &iid, out)
        })
    }
}

impl<V> Drop for Com<V> {
    fn drop(&mut self) {
        // SAFETY: Owned COM reference released exactly once via `IUnknown::Release`.
        unsafe {
            ((**self.0.cast::<*const IUnknown_Vtbl>()).Release)(self.0);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SizeInt32 {
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[repr(C)]
pub(crate) struct ItemFactoryVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) _for_window: usize,
    pub(crate) for_monitor: unsafe extern "system" fn(Raw, HMONITOR, Key, Out) -> i32,
}

#[repr(C)]
pub(crate) struct PoolFactoryVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) free_threaded: unsafe extern "system" fn(Raw, Raw, i32, i32, SizeInt32, Out) -> i32,
}

#[repr(C)]
pub(crate) struct PoolVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) _recreate: usize,
    pub(crate) next: Get,
    pub(crate) _events: [usize; 2],
    pub(crate) session: unsafe extern "system" fn(Raw, Raw, Out) -> i32,
}

#[repr(C)]
pub(crate) struct FrameVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) surface: Get,
    pub(crate) time: unsafe extern "system" fn(Raw, *mut i64) -> i32,
    pub(crate) size: unsafe extern "system" fn(Raw, *mut SizeInt32) -> i32,
}

#[repr(C)]
pub(crate) struct CaptureSessionVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) start: Action,
}

#[repr(C)]
pub(crate) struct CursorCaptureVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) _enabled: usize,
    pub(crate) set_enabled: unsafe extern "system" fn(Raw, bool) -> i32,
}

#[repr(C)]
pub(crate) struct ClosableVtbl {
    pub(crate) _base: IInspectable_Vtbl,
    pub(crate) close: Action,
}

#[repr(C)]
pub(crate) struct DxgiAccessVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) get_interface: unsafe extern "system" fn(Raw, Key, Out) -> i32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct TextureDesc {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) _mip_levels: u32,
    pub(crate) _array_size: u32,
    pub(crate) format: u32,
    pub(crate) _sample: [u32; 2],
    pub(crate) _usage: u32,
    pub(crate) _bind: u32,
    pub(crate) _cpu_access: u32,
    pub(crate) misc: u32,
}

#[repr(C)]
pub(crate) struct TextureVtbl {
    pub(crate) _resource: [usize; 10],
    pub(crate) get_desc: unsafe extern "system" fn(Raw, *mut TextureDesc),
}

#[repr(C)]
pub(crate) struct DeviceVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) _buffer_and_texture_1d: [usize; 2],
    pub(crate) create_texture_2d:
        unsafe extern "system" fn(Raw, *const TextureDesc, Raw, Out) -> i32,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct MappedSubresource {
    pub(crate) data: *const u8,
    pub(crate) row_pitch: u32,
    pub(crate) _depth_pitch: u32,
}

#[repr(C)]
pub(crate) struct ContextVtbl {
    pub(crate) _device_child: [usize; 7],
    pub(crate) _setters_and_draw: [usize; 7],
    pub(crate) map:
        unsafe extern "system" fn(Raw, Raw, u32, i32, u32, *mut MappedSubresource) -> i32,
    pub(crate) unmap: unsafe extern "system" fn(Raw, Raw, u32),
    pub(crate) _through_scissor_rects: [usize; 30],
    pub(crate) copy_subresource_region:
        unsafe extern "system" fn(Raw, Raw, u32, u32, u32, u32, Raw, u32, *const [u32; 6]),
    pub(crate) _copy_resource: unsafe extern "system" fn(Raw, Raw, Raw),
    pub(crate) _through_clear_state: [usize; 63],
    pub(crate) flush: unsafe extern "system" fn(Raw),
}

pub(crate) fn close_com<V>(obj: &Com<V>) {
    let closable_iid = GUID::from_u128(0x30d5a829_7fa4_4026_83bb_d75bae4ea99e);
    if let Ok(closable) = obj.query::<ClosableVtbl>(closable_iid) {
        // SAFETY: Valid `IClosable` obtained from `QueryInterface`.
        unsafe {
            let _ = (closable.vtbl().close)(closable.0);
        }
    }
}

pub(crate) struct WinRt {
    base: Library,
    uninit: unsafe extern "system" fn(),
}

impl WinRt {
    pub(crate) fn new() -> Result<Self, WgcError> {
        let base = Library::load(w!("combase.dll"))?;
        // SAFETY: Standard WinRT exports from `combase.dll`.
        unsafe {
            let init: unsafe extern "system" fn(u32) -> i32 = base.symbol(c"RoInitialize")?;
            let uninit = base.symbol(c"RoUninitialize")?;
            // RO_INIT_MULTITHREADED = 1; S_FALSE (1) is also success.
            check_hr(init(1), "RoInitialize")?;
            Ok(Self { base, uninit })
        }
    }

    pub(crate) fn factory<T>(
        &self,
        class_name: &'static str,
        iid: GUID,
    ) -> Result<Com<T>, WgcError> {
        type CreateString = unsafe extern "system" fn(*const u16, u32, Out) -> i32;
        type Activate = unsafe extern "system" fn(Raw, Key, Out) -> i32;
        let wide: Vec<u16> = class_name.encode_utf16().collect();
        let mut hstr = null_mut();
        // SAFETY: Standard WinRT HSTRING and activation factory exports.
        unsafe {
            let create: CreateString = self.base.symbol(c"WindowsCreateString")?;
            let delete: Action = self.base.symbol(c"WindowsDeleteString")?;
            let activate: Activate = self.base.symbol(c"RoGetActivationFactory")?;
            check_hr(
                create(wide.as_ptr(), wide.len() as u32, &mut hstr),
                "WindowsCreateString",
            )?;
            let factory = Com::new(class_name, |out| activate(hstr, &iid, out));
            let _ = delete(hstr);
            factory
        }
    }
}

impl Drop for WinRt {
    fn drop(&mut self) {
        // SAFETY: Matches successful `RoInitialize` in `WinRt::new`.
        unsafe {
            (self.uninit)();
        }
    }
}
