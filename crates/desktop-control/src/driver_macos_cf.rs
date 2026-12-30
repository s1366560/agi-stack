//! Shared macOS CoreFoundation / CoreGraphics RAII and FFI primitives
//! (`#[cfg(target_os = "macos")]` only; zero OS keychain dependencies).

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;

pub(crate) type CFRef = *const c_void;
pub(crate) type CFMutRef = *mut c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT32: isize = 3;
const K_CF_NUMBER_FLOAT64: isize = 6;
const MAX_CF_STRING_UTF8_BYTES: usize = 16_384;

#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    location: isize,
    length: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CGPoint {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CGSize {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct CGRect {
    pub(crate) origin: CGPoint,
    pub(crate) size: CGSize,
}

extern "C" {
    pub(crate) fn CFRetain(value: CFRef) -> CFRef;
    pub(crate) fn CFRelease(value: CFRef);
    pub(crate) fn CFEqual(a: CFRef, b: CFRef) -> u8;
    pub(crate) fn CFGetTypeID(value: CFRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    pub(crate) fn CFBooleanGetTypeID() -> usize;
    pub(crate) fn CFArrayGetTypeID() -> usize;

    fn CFStringCreateWithCString(alloc: CFRef, c_str: *const c_char, encoding: u32) -> CFRef;
    fn CFStringGetCString(value: CFRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFStringGetLength(value: CFRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetBytes(
        value: CFRef,
        range: CFRange,
        encoding: u32,
        loss_byte: u8,
        is_external_representation: u8,
        buffer: *mut u8,
        max_buf_len: isize,
        used_buf_len: *mut isize,
    ) -> isize;
    fn CFNumberGetValue(num: CFRef, ty: isize, out: *mut c_void) -> u8;
    pub(crate) fn CFBooleanGetValue(b: CFRef) -> u8;
    pub(crate) fn CFArrayCreate(
        alloc: CFRef,
        values: *const CFRef,
        count: isize,
        callbacks: CFRef,
    ) -> CFRef;
    pub(crate) fn CFArrayGetCount(array: CFRef) -> isize;
    pub(crate) fn CFArrayGetValueAtIndex(array: CFRef, idx: isize) -> CFRef;
    pub(crate) fn CFDictionaryGetValue(dict: CFRef, key: CFRef) -> CFRef;
}

/// Owned immutable CoreFoundation / CoreGraphics reference released via `CFRelease`.
pub(crate) struct OwnedCF(pub(crate) CFRef);

impl OwnedCF {
    pub(crate) fn from_raw(raw: CFRef) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }

    pub(crate) fn cf_str(text: &str) -> Option<Self> {
        let cstr = CString::new(text).ok()?;
        let raw = unsafe {
            CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        Self::from_raw(raw)
    }

    pub(crate) fn to_rust_string(&self) -> Option<String> {
        cf_ref_to_string(self.0)
    }
}

impl Drop for OwnedCF {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Owned mutable CoreFoundation / CoreGraphics reference released via `CFRelease`.
pub(crate) struct OwnedCFMut(pub(crate) CFMutRef);

impl OwnedCFMut {
    pub(crate) fn from_raw(raw: CFMutRef) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }
}

impl Drop for OwnedCFMut {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0.cast()) };
        }
    }
}

pub(crate) fn cf_ref_to_string(val: CFRef) -> Option<String> {
    if val.is_null() || unsafe { CFGetTypeID(val) != CFStringGetTypeID() } {
        return None;
    }
    let mut buf = [0u8; 512];
    let ok = unsafe {
        CFStringGetCString(
            val,
            buf.as_mut_ptr().cast::<c_char>(),
            buf.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if ok != 0 {
        return unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
            .to_str()
            .ok()
            .map(str::to_owned);
    }

    let utf16_len = unsafe { CFStringGetLength(val) };
    if utf16_len <= 0 {
        return None;
    }
    let max_utf8 =
        unsafe { CFStringGetMaximumSizeForEncoding(utf16_len, K_CF_STRING_ENCODING_UTF8) };
    if let Ok(max_bytes) = usize::try_from(max_utf8) {
        let need = max_bytes.saturating_add(1);
        if max_bytes > 0 && need <= MAX_CF_STRING_UTF8_BYTES {
            let mut heap = vec![0u8; need];
            let heap_ok = unsafe {
                CFStringGetCString(
                    val,
                    heap.as_mut_ptr().cast::<c_char>(),
                    heap.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                )
            };
            if heap_ok != 0 {
                return unsafe { CStr::from_ptr(heap.as_ptr().cast::<c_char>()) }
                    .to_str()
                    .ok()
                    .map(str::to_owned);
            }
        }
    }

    // Bounded valid UTF-8 prefix extraction for oversized CFStrings (> 16 KiB).
    let mut out = vec![0u8; MAX_CF_STRING_UTF8_BYTES];
    let mut used: isize = 0;
    let converted = unsafe {
        CFStringGetBytes(
            val,
            CFRange {
                location: 0,
                length: utf16_len,
            },
            K_CF_STRING_ENCODING_UTF8,
            0,
            0,
            out.as_mut_ptr(),
            out.len() as isize,
            &mut used,
        )
    };
    if converted <= 0 || used <= 0 {
        return None;
    }
    let used_len = usize::try_from(used).ok()?.min(out.len());
    out.truncate(used_len);
    String::from_utf8(out).ok()
}

pub(crate) fn dict_i32(dict: CFRef, key: CFRef) -> Option<i32> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out = 0i32;
    (unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT32, ptr::addr_of_mut!(out).cast()) } != 0)
        .then_some(out)
}

pub(crate) fn dict_f64(dict: CFRef, key: CFRef) -> Option<f64> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut out = 0.0f64;
    (unsafe { CFNumberGetValue(val, K_CF_NUMBER_FLOAT64, ptr::addr_of_mut!(out).cast()) } != 0)
        .then_some(out)
}

pub(crate) fn dict_bool(dict: CFRef, key: CFRef) -> Option<bool> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() || unsafe { CFGetTypeID(val) != CFBooleanGetTypeID() } {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(val) } != 0)
}

pub(crate) fn dict_string(dict: CFRef, key: CFRef) -> Option<String> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    cf_ref_to_string(val)
}
