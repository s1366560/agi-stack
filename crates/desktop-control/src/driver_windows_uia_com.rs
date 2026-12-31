//! COM MTA RAII guards, verified `UIAutomationClient.h` vtable definitions,
//! and strict password-property inspection helpers for the out-of-process UIA
//! worker.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::{null, null_mut};

use windows_sys::core::{IUnknown_Vtbl, BOOL, BSTR, GUID, HRESULT};
use windows_sys::Win32::Foundation::{
    SysAllocStringLen, SysFreeString, SysStringLen, HWND, RECT, VARIANT_TRUE,
};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    SAFEARRAY,
};
use windows_sys::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows_sys::Win32::System::Variant::{VariantClear, VARIANT, VT_BOOL};
use windows_sys::Win32::UI::Accessibility::{CUIAutomation, UIA_IsPasswordPropertyId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowLongW, ES_PASSWORD, GWL_STYLE,
};

use super::is_win32_edit_class_name;

pub(crate) type Raw = *mut c_void;

pub(crate) const IID_IUI_AUTOMATION: GUID = GUID::from_u128(0x30cbe57d_d9d0_452a_ab13_7ac5ac4825ee);
pub(crate) const IID_IUI_INVOKE_PATTERN: GUID =
    GUID::from_u128(0xfb377fbe_8ea6_46d5_9c73_6499642d3059);
pub(crate) const IID_IUI_VALUE_PATTERN: GUID =
    GUID::from_u128(0xa94cd8b1_0844_4cd6_9d2d_640537ab39e9);

pub(crate) struct ComMtaGuard(bool);

impl ComMtaGuard {
    pub(crate) fn init() -> Result<Self, String> {
        // SAFETY: Initializes COM Multi-Threaded Apartment on the UIA worker thread.
        let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
        if hr < 0 {
            return Err(format!("CoInitializeEx(MTA) failed ({hr:#010x})"));
        }
        Ok(Self(true))
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Paired with successful `CoInitializeEx` on this worker thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(crate) struct ComPtr<V>(pub(crate) Raw, PhantomData<V>);

impl<V> ComPtr<V> {
    // SAFETY: `ptr` must be a non-null owned COM interface pointer matching `V`.
    pub(crate) unsafe fn from_raw(ptr: Raw) -> Self {
        Self(ptr, PhantomData)
    }

    pub(crate) fn vtbl(&self) -> &V {
        // SAFETY: Every COM interface begins with a pointer to its vtable `V`.
        unsafe { &**self.0.cast::<*const V>() }
    }
}

impl<V> Drop for ComPtr<V> {
    fn drop(&mut self) {
        // SAFETY: Releases owned COM reference exactly once.
        unsafe {
            ((**self.0.cast::<*const IUnknown_Vtbl>()).Release)(self.0);
        }
    }
}

#[repr(C)]
pub(crate) struct IUIAutomationVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) _compare_and_root: [usize; 3], // 3..=5
    pub(crate) element_from_handle: unsafe extern "system" fn(Raw, HWND, *mut Raw) -> HRESULT, // 6
    pub(crate) _element_from_point: usize,    // 7
    pub(crate) get_focused_element: unsafe extern "system" fn(Raw, *mut Raw) -> HRESULT, // 8
    pub(crate) _build_cache_and_create: [usize; 5], // 9..=13
    pub(crate) _get_control_view_walker: usize, // 14
    pub(crate) _get_content_view_walker: usize, // 15
    pub(crate) get_raw_view_walker: unsafe extern "system" fn(Raw, *mut Raw) -> HRESULT, // 16
}

#[repr(C)]
pub(crate) struct IUIAutomationElementVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) set_focus: unsafe extern "system" fn(Raw) -> HRESULT, // 3
    pub(crate) get_runtime_id: unsafe extern "system" fn(Raw, *mut *mut SAFEARRAY) -> HRESULT, // 4
    pub(crate) _find_and_cache: [usize; 5],                          // 5..=9
    pub(crate) _get_current_property_value: usize,                   // 10
    pub(crate) get_current_property_value_ex:
        unsafe extern "system" fn(Raw, i32, BOOL, *mut VARIANT) -> HRESULT, // 11
    pub(crate) _cached_prop: [usize; 2],                             // 12..=13
    pub(crate) get_current_pattern_as:
        unsafe extern "system" fn(Raw, i32, *const GUID, *mut Raw) -> HRESULT, // 14
    pub(crate) _patterns_and_cached_tree: [usize; 5],                // 15..=19
    pub(crate) _get_current_process_id: usize,                       // 20
    pub(crate) get_current_control_type: unsafe extern "system" fn(Raw, *mut i32) -> HRESULT, // 21
    pub(crate) _get_current_localized_control_type: usize,           // 22
    pub(crate) get_current_name: unsafe extern "system" fn(Raw, *mut BSTR) -> HRESULT, // 23
    pub(crate) _accel_and_access: [usize; 2],                        // 24..=25
    pub(crate) get_current_has_keyboard_focus: unsafe extern "system" fn(Raw, *mut BOOL) -> HRESULT, // 26
    pub(crate) _get_current_is_keyboard_focusable: usize, // 27
    pub(crate) get_current_is_enabled: unsafe extern "system" fn(Raw, *mut BOOL) -> HRESULT, // 28
    pub(crate) _get_current_automation_id: usize,         // 29
    pub(crate) _get_current_class_name: usize,            // 30
    pub(crate) _help_culture_flags: [usize; 4],           // 31..=34
    pub(crate) get_current_is_password: unsafe extern "system" fn(Raw, *mut BOOL) -> HRESULT, // 35
    pub(crate) get_current_native_window_handle:
        unsafe extern "system" fn(Raw, *mut HWND) -> HRESULT, // 36
    pub(crate) _item_through_status: [usize; 6],          // 37..=42
    pub(crate) get_current_bounding_rectangle: unsafe extern "system" fn(Raw, *mut RECT) -> HRESULT, // 43
}

#[repr(C)]
pub(crate) struct IUIAutomationTreeWalkerVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) _get_parent_element: usize, // 3
    pub(crate) get_first_child_element: unsafe extern "system" fn(Raw, Raw, *mut Raw) -> HRESULT, // 4
    pub(crate) _get_last_child_element: usize, // 5
    pub(crate) get_next_sibling_element: unsafe extern "system" fn(Raw, Raw, *mut Raw) -> HRESULT, // 6
}

#[repr(C)]
pub(crate) struct IUIAutomationInvokePatternVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) invoke: unsafe extern "system" fn(Raw) -> HRESULT, // 3
}

#[repr(C)]
pub(crate) struct IUIAutomationValuePatternVtbl {
    pub(crate) _base: IUnknown_Vtbl,
    pub(crate) set_value: unsafe extern "system" fn(Raw, BSTR) -> HRESULT, // 3
    pub(crate) _get_current_value: usize,                                  // 4
    pub(crate) _get_current_is_read_only: usize,                           // 5
}

pub(crate) fn create_uia() -> Result<ComPtr<IUIAutomationVtbl>, String> {
    let mut raw: Raw = null_mut();
    // SAFETY: Standard in-proc COM creation of `CUIAutomation`.
    let hr = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IUI_AUTOMATION,
            &mut raw,
        )
    };
    if hr < 0 || raw.is_null() {
        return Err(format!(
            "CoCreateInstance(CUIAutomation) failed ({hr:#010x})"
        ));
    }
    // SAFETY: `CoCreateInstance` returned an owned `IUIAutomation` interface.
    Ok(unsafe { ComPtr::from_raw(raw) })
}

pub(crate) fn take_bstr(bstr: BSTR) -> String {
    if bstr.is_null() {
        return String::new();
    }
    // SAFETY: `bstr` is a valid COM BSTR freed via `SysFreeString` before returning.
    unsafe {
        let len = SysStringLen(bstr) as usize;
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(bstr, len));
        SysFreeString(bstr);
        text
    }
}

pub(crate) struct OwnedBstr(pub(crate) BSTR);

impl OwnedBstr {
    pub(crate) fn from_str(s: &str) -> Result<Self, String> {
        let wide: Vec<u16> = s.encode_utf16().collect();
        // SAFETY: Allocates a BSTR copying `wide.len()` UTF-16 code units.
        let bstr = unsafe { SysAllocStringLen(wide.as_ptr(), wide.len() as u32) };
        if bstr.is_null() {
            return Err("SysAllocStringLen failed".into());
        }
        Ok(Self(bstr))
    }
}

impl Drop for OwnedBstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Paired with `SysAllocStringLen`.
            unsafe {
                SysFreeString(self.0);
            }
        }
    }
}

pub(crate) fn read_runtime_id(el: &ComPtr<IUIAutomationElementVtbl>) -> Vec<i32> {
    let mut arr: *mut SAFEARRAY = null_mut();
    // SAFETY: Valid COM call writing an owned `SAFEARRAY` of `i32` runtime ID segments.
    let hr = unsafe { (el.vtbl().get_runtime_id)(el.0, &mut arr) };
    if hr < 0 || arr.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: Reads 1D `i32` elements between `lbound..=ubound` and always destroys `arr`.
    unsafe {
        let (mut lb, mut ub) = (0i32, -1i32);
        if SafeArrayGetLBound(arr, 1, &mut lb) >= 0 && SafeArrayGetUBound(arr, 1, &mut ub) >= 0 {
            let count = (ub - lb + 1).clamp(0, 16);
            for offset in 0..count {
                let idx = lb + offset;
                let mut val = 0i32;
                if SafeArrayGetElement(arr, &idx, std::ptr::from_mut(&mut val).cast()) >= 0 {
                    out.push(val);
                }
            }
        }
        let _ = SafeArrayDestroy(arr);
    }
    out
}

/// Checks `ES_PASSWORD` window style (strictly on Edit/RichEdit HWND classes)
/// AND `GetCurrentPropertyValueEx(UIA_IsPasswordPropertyId, 1)` BEFORE any
/// name/value property is read. Returns `(is_password, is_unsupported)`.
pub(crate) fn probe_element_password(el: &ComPtr<IUIAutomationElementVtbl>) -> (bool, bool) {
    let mut hwnd: HWND = null_mut();
    // SAFETY: Read-only native window handle, class name, and `ES_PASSWORD` style checks.
    if unsafe { (el.vtbl().get_current_native_window_handle)(el.0, &mut hwnd) } >= 0
        && !hwnd.is_null()
    {
        let mut class_buf = [0u16; 128];
        let class_len =
            unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if is_win32_edit_class_name(&class_name)
                && (unsafe { GetWindowLongW(hwnd, GWL_STYLE) } & ES_PASSWORD != 0)
            {
                return (true, false);
            }
        }
    }
    let mut var = VARIANT::default();
    // SAFETY: `ignoreDefaultValue = 1` prevents defaulting unsupported providers to `false`.
    let hr = unsafe {
        (el.vtbl().get_current_property_value_ex)(el.0, UIA_IsPasswordPropertyId, 1, &mut var)
    };
    if hr < 0 {
        let mut fallback: BOOL = 0;
        let hr2 = unsafe { (el.vtbl().get_current_is_password)(el.0, &mut fallback) };
        return if hr2 >= 0 {
            (fallback != 0, false)
        } else {
            (false, true)
        };
    }
    // SAFETY: Inspects variant tag and releases COM variant unconditionally via `VariantClear`.
    unsafe {
        let vt = var.Anonymous.Anonymous.vt;
        let out = if vt == VT_BOOL {
            (
                var.Anonymous.Anonymous.Anonymous.boolVal == VARIANT_TRUE,
                false,
            )
        } else {
            (false, true)
        };
        let _ = VariantClear(&mut var);
        out
    }
}

pub(crate) fn query_pattern<V>(
    el: &ComPtr<IUIAutomationElementVtbl>,
    pattern_id: i32,
    iid: &GUID,
) -> Option<ComPtr<V>> {
    let mut raw: Raw = null_mut();
    // SAFETY: Queries COM UIA pattern interface matching `(pattern_id, iid)`.
    let hr = unsafe { (el.vtbl().get_current_pattern_as)(el.0, pattern_id, iid, &mut raw) };
    (hr >= 0 && !raw.is_null()).then(|| unsafe { ComPtr::<V>::from_raw(raw) })
}

pub(crate) fn has_pattern(
    el: &ComPtr<IUIAutomationElementVtbl>,
    pattern_id: i32,
    iid: &GUID,
) -> bool {
    query_pattern::<IUnknown_Vtbl>(el, pattern_id, iid).is_some()
}

pub(crate) fn walk_tree<F>(
    walker: &ComPtr<IUIAutomationTreeWalkerVtbl>,
    root: ComPtr<IUIAutomationElementVtbl>,
    max_depth: u32,
    max_nodes: usize,
    deadline: std::time::Instant,
    mut visit: F,
) -> bool
where
    F: FnMut(&ComPtr<IUIAutomationElementVtbl>, usize) -> bool,
{
    let mut stack: Vec<(ComPtr<IUIAutomationElementVtbl>, u32)> = vec![(root, 0)];
    let mut count = 0usize;
    let mut truncated = false;
    while let Some((el, depth)) = stack.pop() {
        if count >= max_nodes || std::time::Instant::now() >= deadline {
            truncated = true;
            break;
        }
        count += 1;
        if !visit(&el, count) {
            break;
        }
        if depth >= max_depth {
            continue;
        }
        let mut child_raw: Raw = null_mut();
        if unsafe { (walker.vtbl().get_first_child_element)(walker.0, el.0, &mut child_raw) } < 0
            || child_raw.is_null()
        {
            continue;
        }
        let mut children = Vec::new();
        let mut cur = unsafe { ComPtr::<IUIAutomationElementVtbl>::from_raw(child_raw) };
        loop {
            let next = if children.len() + 1 >= 128 {
                None
            } else {
                let mut next_raw: Raw = null_mut();
                let next_hr = unsafe {
                    (walker.vtbl().get_next_sibling_element)(walker.0, cur.0, &mut next_raw)
                };
                (next_hr >= 0 && !next_raw.is_null())
                    .then(|| unsafe { ComPtr::<IUIAutomationElementVtbl>::from_raw(next_raw) })
            };
            children.push(cur);
            match next {
                Some(n) => cur = n,
                None => break,
            }
        }
        for child in children.into_iter().rev() {
            stack.push((child, depth + 1));
        }
    }
    truncated
}
