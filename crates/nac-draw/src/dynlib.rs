//! Shared `dlopen` / `dlsym` and bundled glibc 2.36 preload helper for unit shared libraries.
//!
//! Used by both `window_manager.rs` (top screen) and `wayland_egl.rs` (touchscreen) so library
//! preloading and symbol lookup live in one place.

use std::ffi::{CStr, c_void};
use std::sync::Once;

use crate::top_screen::TopScreenError;

static GLIBC_PRELOADED: Once = Once::new();

/// Preloads our bundled glibc 2.36 sub-libraries via the executable's `DT_RPATH` with
/// `RTLD_GLOBAL` so unit libraries opened afterwards (e.g. `libWindowManagerLib.so`,
/// `libEGL.so.1`, `libwayland-client.so.0`) reuse our bundled glibc instead of falling back to
/// `/lib/libdl.so.2` or `/lib/libpthread.so.0` from glibc 2.11.
pub(crate) fn preload_bundled_glibc() {
    GLIBC_PRELOADED.call_once(|| {
        for preload in [c"libpthread.so.0", c"librt.so.1", c"libdl.so.2", c"libresolv.so.2"] {
            // SAFETY: `preload` is a static NUL-terminated library name; `dlopen` is thread-safe
            // and intentionally never closed so the preloaded symbols stay live for process life.
            let _ = unsafe { libc::dlopen(preload.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        }
    });
}

/// Loads `cname` permanently (`RTLD_NOW`, with `RTLD_GLOBAL` when `global` is `true`, otherwise
/// `RTLD_LOCAL`). Handles are intentionally never `dlclose`d.
pub(crate) fn dlopen_permanent(
    cname: &'static CStr,
    global: bool,
) -> Result<*mut c_void, TopScreenError> {
    let name = cname.to_str().unwrap_or("<non-utf8>");
    let flags = libc::RTLD_NOW | if global { libc::RTLD_GLOBAL } else { libc::RTLD_LOCAL };
    // SAFETY: `cname` is a valid NUL-terminated static string; handle is kept for process lifetime.
    let handle = unsafe { libc::dlopen(cname.as_ptr(), flags) };
    if handle.is_null() {
        // SAFETY: `dlerror()` returns either null or a NUL-terminated diagnostic string.
        let err_ptr = unsafe { libc::dlerror() };
        let detail = if err_ptr.is_null() {
            "unknown dlopen error".to_owned()
        } else {
            // SAFETY: Non-null pointer returned by `dlerror()` is a valid C string.
            unsafe { CStr::from_ptr(err_ptr) }.to_string_lossy().into_owned()
        };
        return Err(TopScreenError::Library { name, detail });
    }
    Ok(handle)
}

/// Resolves a required C symbol `csym` from `handle`.
///
/// # Safety
/// `T` must be a C function pointer matching the exact ABI of `csym`.
pub(crate) unsafe fn dlsym_req<T: Copy>(
    handle: *mut c_void,
    library: &'static str,
    csym: &'static CStr,
) -> Result<T, TopScreenError> {
    let symbol = csym.to_str().unwrap_or("<non-utf8>");
    // SAFETY: Caller guarantees `T` matches the exact C ABI of `csym` in `handle`.
    unsafe { dlsym_opt(handle, csym) }.ok_or(TopScreenError::Symbol { library, symbol })
}

/// Resolves an optional C symbol `csym` from `handle`.
///
/// # Safety
/// `T` must be a C function pointer matching the exact ABI of `csym`.
pub(crate) unsafe fn dlsym_opt<T: Copy>(handle: *mut c_void, csym: &'static CStr) -> Option<T> {
    // SAFETY: `handle` is a valid open `dlopen` handle and `csym` is NUL-terminated.
    let ptr = unsafe { libc::dlsym(handle, csym.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: Non-null function pointer from `dlsym` has the same size as `T`.
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}
