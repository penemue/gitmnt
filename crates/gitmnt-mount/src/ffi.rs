//! macOS FFI boundary for CoreFoundation and NetFS.
//!
//! This is the ONLY module in `gitmnt-mount` permitted to use `unsafe`. Every
//! `unsafe` block and `unsafe extern` declaration documents its FFI contract.

use core::ffi::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};

use crate::{MountError, Value};

/// `CFStringEncodingUTF8` from `CFString.h`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCFNumberSInt32Type` from `CFNumber.h` (also used by NetFS's nfs plugin).
const CF_NUMBER_SINT32_TYPE: isize = 3;

#[link(name = "CoreFoundation", kind = "framework")]
// SAFETY: C symbols exported by the macOS CoreFoundation system framework.
// All pointer parameters use CoreFoundation reference types (opaque pointers);
// `CFIndex` and `CFStringEncoding` are `isize` and `u32` respectively on 64-bit macOS.
unsafe extern "C" {
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        cstr: *const c_char,
        encoding: u32,
    ) -> *mut c_void;
    fn CFURLCreateWithString(
        alloc: *const c_void,
        str: *const c_void,
        base: *const c_void,
    ) -> *mut c_void;
    fn CFURLCreateFromFileSystemRepresentation(
        alloc: *const c_void,
        buffer: *const u8,
        buf_len: isize,
        is_dir: u8,
    ) -> *mut c_void;
    fn CFNumberCreate(
        alloc: *const c_void,
        number_type: isize,
        value_ptr: *const c_void,
    ) -> *mut c_void;
    fn CFDictionaryCreateMutable(
        alloc: *const c_void,
        capacity: isize,
        key_cbs: *const c_void,
        val_cbs: *const c_void,
    ) -> *mut c_void;
    fn CFDictionarySetValue(dict: *mut c_void, key: *const c_void, value: *const c_void);
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    fn CFStringGetLength(str: *const c_void) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        str: *const c_void,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);

    static kCFBooleanTrue: *mut c_void;
    static kCFBooleanFalse: *mut c_void;
    static kCFTypeDictionaryKeyCallBacks: u8;
    static kCFTypeDictionaryValueCallBacks: u8;
}

#[link(name = "NetFS", kind = "framework")]
// SAFETY: C function exported by the macOS NetFS system framework, matching
// `int NetFSMountURLSync(CFURLRef, CFURLRef, CFStringRef, CFStringRef, CFMutableDictionaryRef, CFMutableDictionaryRef, CFArrayRef *)` in <NetFS/NetFS.h>.
unsafe extern "C" {
    fn NetFSMountURLSync(
        url: *const c_void,
        mountpath: *const c_void,
        user: *const c_void,
        passwd: *const c_void,
        open_options: *mut c_void,
        mount_options: *mut c_void,
        mountpoints: *mut *mut c_void,
    ) -> c_int;
}

/// RAII wrapper around an owned CoreFoundation reference (`Create`/`Copy` rule,
/// or a `+1`-retained out-parameter from NetFS).
struct CfGuard(*mut c_void);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a non-null CoreFoundation object owned by this
            // guard (+1 reference); released exactly once here.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cfstring(s: &str) -> Result<CfGuard, MountError> {
    let c = std::ffi::CString::new(s).map_err(|_| MountError::InvalidUrl)?;
    // SAFETY: `c` is a NUL-terminated C string valid for the duration of the
    // call; NULL allocator uses `kCFAllocatorDefault`. Ownership of +1 reference returned.
    let raw = unsafe {
        CFStringCreateWithCString(core::ptr::null(), c.as_ptr(), CF_STRING_ENCODING_UTF8)
    };
    if raw.is_null() {
        Err(MountError::InvalidUrl)
    } else {
        Ok(CfGuard(raw))
    }
}

fn cfurl_from_string(s: &str) -> Result<CfGuard, MountError> {
    let string = cfstring(s)?;
    // SAFETY: `string.0` is a live CFStringRef; NULL allocator and NULL base URL
    // are allowed by CFURLCreateWithString. Returns +1 reference on success.
    let raw = unsafe { CFURLCreateWithString(core::ptr::null(), string.0, core::ptr::null()) };
    if raw.is_null() {
        Err(MountError::InvalidUrl)
    } else {
        Ok(CfGuard(raw))
    }
}

fn cfurl_from_path(path: &Path, is_dir: bool) -> Result<CfGuard, MountError> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let len = isize::try_from(bytes.len()).map_err(|_| MountError::InvalidMountpoint)?;
    // SAFETY: `bytes.as_ptr()` points to `len` valid bytes (not required to be NUL-terminated);
    // `Boolean` on Darwin is `u8` (0 or 1). Returns +1 reference on success.
    let raw = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            core::ptr::null(),
            bytes.as_ptr(),
            len,
            u8::from(is_dir),
        )
    };
    if raw.is_null() {
        Err(MountError::InvalidMountpoint)
    } else {
        Ok(CfGuard(raw))
    }
}

fn cfnumber_i32(v: i32) -> Result<CfGuard, MountError> {
    let val: i32 = v;
    // SAFETY: `&val` is a valid pointer to a `i32` for `kCFNumberSInt32Type` (=3),
    // and CFNumberCreate copies the value immediately. Returns +1 reference.
    let raw = unsafe {
        CFNumberCreate(
            core::ptr::null(),
            CF_NUMBER_SINT32_TYPE,
            core::ptr::from_ref(&val).cast::<c_void>(),
        )
    };
    if raw.is_null() {
        Err(MountError::InvalidUrl)
    } else {
        Ok(CfGuard(raw))
    }
}

struct CfDict(CfGuard);

impl CfDict {
    fn new() -> Result<Self, MountError> {
        // SAFETY: addresses of CoreFoundation constant callback structs (standard
        // CFType retain/release/copy callbacks), NULL allocator. Returns +1 ref.
        let raw = unsafe {
            CFDictionaryCreateMutable(
                core::ptr::null(),
                0,
                core::ptr::addr_of!(kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
                core::ptr::addr_of!(kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
            )
        };
        if raw.is_null() {
            Err(MountError::InvalidUrl)
        } else {
            Ok(Self(CfGuard(raw)))
        }
    }

    /// Inserts a borrowed value. `CFDictionarySetValue` retains key and value via
    /// the standard type callbacks, so caller keeps/relinquishes its own ownership.
    fn set_raw(&mut self, key: &CfGuard, val: *mut c_void) -> Result<(), MountError> {
        if val.is_null() {
            return Err(MountError::InvalidUrl);
        }
        // SAFETY: `self.0.0` is a valid mutable CFMutableDictionaryRef; `key.0` is
        // a live CFStringRef and `val` is a valid non-null CFTypeRef.
        unsafe { CFDictionarySetValue(self.0.0, key.0, val) };
        Ok(())
    }

    fn set(&mut self, key: &str, value: &Value) -> Result<(), MountError> {
        let cf_key = cfstring(key)?;
        match value {
            Value::Bool(b) => {
                // SAFETY: `kCFBooleanTrue` / `kCFBooleanFalse` are exported CoreFoundation
                // global constants holding valid CFBooleanRef values. Reading the static
                // yields the CFBooleanRef pointer; we never release this borrowed singleton.
                let bref = unsafe { if *b { kCFBooleanTrue } else { kCFBooleanFalse } };
                self.set_raw(&cf_key, bref)
            }
            Value::Int(i) => {
                let num = cfnumber_i32(*i)?;
                self.set_raw(&cf_key, num.0)
            }
            Value::Str(s) => {
                let sref = cfstring(s)?;
                self.set_raw(&cf_key, sref.0)
            }
        }
    }
}

/// Converts a live `CFStringRef` into a `PathBuf` using UTF-8 bytes (lossless for
/// any Unix byte sequence produced by CoreFoundation).
fn cfstring_to_pathbuf(s: *const c_void) -> Option<PathBuf> {
    if s.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `s` is a non-null, live CFStringRef (element of
    // a retained CFArrayRef still owned by the caller).
    let len = unsafe { CFStringGetLength(s) };
    if len < 0 {
        return None;
    }
    // SAFETY: `len` is a valid CFIndex string length and encoding is a valid constant.
    let max_size = unsafe { CFStringGetMaximumSizeForEncoding(len, CF_STRING_ENCODING_UTF8) };
    let buf_size = max_size.checked_add(1)?;
    if buf_size <= 0 {
        return None;
    }
    let mut buf = vec![0 as c_char; usize::try_from(buf_size).ok()?];
    // SAFETY: `s` is a live CFStringRef; `buf` has `buf_size` writable bytes
    // (sufficient for UTF-8 plus NUL terminator per CFStringGetMaximumSizeForEncoding).
    let ok = unsafe { CFStringGetCString(s, buf.as_mut_ptr(), buf_size, CF_STRING_ENCODING_UTF8) };
    if ok == 0 {
        return None;
    }
    // SAFETY: `CFStringGetCString` returned true, so `buf` contains a NUL-terminated
    // byte sequence within its allocation; `CStr::from_ptr` stops at that NUL.
    let bytes = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_bytes();
    if bytes.is_empty() {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// Creates a CFString with `s` and immediately releases it: link and runtime check
/// that CoreFoundation symbols resolve, without mounting anything.
#[cfg(test)]
pub(crate) fn check_core_foundation_link() -> Result<(), MountError> {
    let s = cfstring("gitmnt-mount-link-check")?;
    let mut buf = [0 as c_char; 64];
    // SAFETY: `s.0` is a valid CFStringRef and `buf` is a 64-byte writable buffer.
    let ok = unsafe { CFStringGetCString(s.0, buf.as_mut_ptr(), 64, CF_STRING_ENCODING_UTF8) };
    if ok == 0 {
        Err(MountError::InvalidUrl)
    } else {
        Ok(())
    }
}

/// Calls `NetFSMountURLSync` and returns the actual POSIX mountpoint paths from
/// its returned `CFArrayRef` (not URLs).
///
/// If NetFS reports success but returns a NULL or empty array, returns an empty
/// `Vec` — callers never guess a path to unmount in that case.
pub(crate) fn mount_url_sync(
    url: &str,
    mountpoint: &Path,
    open_options: &[(&'static str, Value)],
    mount_options: &[(&'static str, Value)],
) -> Result<Vec<PathBuf>, MountError> {
    let url_ref = cfurl_from_string(url)?;
    let path_ref = cfurl_from_path(mountpoint, true)?;
    let mut open_dict = CfDict::new()?;
    for (k, v) in open_options {
        open_dict.set(k, v)?;
    }
    let mut mount_dict = CfDict::new()?;
    for (k, v) in mount_options {
        mount_dict.set(k, v)?;
    }

    let mut mountpoints: *mut c_void = core::ptr::null_mut();
    // SAFETY: all CF references are live and valid for the call. `user`/`passwd`
    // are NULL: per <NetFS/NetFS.h> NetFS then uses credentials from the URL (our
    // URL carries none), and `open_options` carries `UIOption` = `NoUI` so NetFS
    // cannot show an interactive auth dialog and returns an error instead.
    // On return, NetFS writes a +1-retained CFArrayRef (or NULL) into `mountpoints`.
    let status = unsafe {
        NetFSMountURLSync(
            url_ref.0,
            path_ref.0,
            core::ptr::null(),
            core::ptr::null(),
            open_dict.0.0,
            mount_dict.0.0,
            core::ptr::from_mut(&mut mountpoints),
        )
    };

    // Wrap the +1 array (if non-NULL) in a guard IMMEDIATELY on both success and
    // failure paths so it is released exactly once and never used after release.
    let points_guard = if mountpoints.is_null() {
        None
    } else {
        Some(CfGuard(mountpoints))
    };

    if status != 0 {
        return Err(MountError::NetFs { status });
    }

    let mut paths = Vec::new();
    if let Some(guard) = &points_guard {
        // SAFETY: `guard.0` is a live retained CFArrayRef owned by `points_guard`,
        // which stays alive until the end of this block (after the loop below).
        let count = unsafe { CFArrayGetCount(guard.0) };
        for idx in 0..count.max(0) {
            // SAFETY: `idx` is within `0..count`; element is borrowed from the
            // still-retained array. Per NetFS docs elements are CFStringRef POSIX paths.
            let elem = unsafe { CFArrayGetValueAtIndex(guard.0, idx) };
            if let Some(p) = cfstring_to_pathbuf(elem) {
                paths.push(p);
            }
        }
        // `points_guard` drops (CFRelease) here after all array reads are finished;
        // no array pointer is touched after this point.
    }

    Ok(paths)
}
