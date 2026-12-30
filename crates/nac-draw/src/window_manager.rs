//! Thin `unsafe` FFI wrapper for the unit's `libWindowManagerLib.so`, `libEGL.so.1`, and
//! `libGLESv2.so.2`.
//!
//! All unit libraries are opened via `dlopen` once per process and never unloaded (`dlclose` would
//! unmap code still executed by `libWindowManagerLib.so`'s background threads). All safe state
//! management and thread orchestration live in [`crate::top_screen`].

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use log::{debug, warn};

use crate::canvas::Canvas;
use crate::gles2::GlesRenderer;
use crate::top_screen::{TOP_SURFACE_SIZE, TopBackend, TopScreenError, TopView};

// WindowManagerService return codes (observed in libWindowManagerLib.so).
const WM_STATUS_INITIALIZED: c_int = 2;
const WM_STATUS_REGISTERED: c_int = 2;
const WM_OK: c_int = 1;

// WindowManagerService graphics mode codes stamped via ioctl(/dev/fb2, 0xFF50).
const WM_MODE_IDLE: c_int = 0;
const WM_MODE_FULLSCREEN: c_int = 2;
const WM_MODE_WINDOW: c_int = 3;

const EGL_TRUE: c_uint = 1;

/// Process-wide guard: `libWindowManagerLib.so` holds single-client global state per process.
static WM_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Latest `RenderingAllowed` flag delivered by `libWindowManagerLib.so`'s FIFO reader thread.
static RENDERING_ALLOWED: AtomicBool = AtomicBool::new(false);
/// Monotonic counter incremented on every `RenderingAllowed` callback so `TopScreen` drops stale
/// pictures whenever the screen is taken away and given back.
static RENDERING_EPOCH: AtomicU64 = AtomicU64::new(0);

extern "C" fn rendering_allowed_cb(allowed: c_int) {
    RENDERING_ALLOWED.store(allowed != 0, Ordering::Release);
    RENDERING_EPOCH.fetch_add(1, Ordering::Release);
}

#[repr(C)]
struct WmEglInfo {
    display: *mut c_void,
    surface: *mut c_void,
    context: *mut c_void,
}

type FnWmClientInit = unsafe extern "C" fn() -> c_int;
type FnWmRegisterNewClient = unsafe extern "C" fn(*const c_char) -> c_int;
type FnWmUnRegisterClient = unsafe extern "C" fn() -> c_int;
type FnWmRegisterCallback = unsafe extern "C" fn(Option<extern "C" fn(c_int)>) -> c_int;
type FnWmEglCreateBgSurface = unsafe extern "C" fn(*mut WmEglInfo) -> c_int;
type FnWmRemoveSurface = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWmSetGraphicsMode = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnWmSetVisibility = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnDeinitClient = unsafe extern "C" fn();

type FnEglMakeCurrent =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint;
type FnEglSwapBuffers = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type FnEglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnEglGetError = unsafe extern "C" fn() -> c_int;

/// Process-lifetime handles and resolved function pointers (loaded once, never `dlclose`d).
struct LoadedLibs {
    gles_handle: usize,

    wm_client_init: FnWmClientInit,
    wm_register_new_client: FnWmRegisterNewClient,
    wm_unregister_client: FnWmUnRegisterClient,
    wm_register_callback: FnWmRegisterCallback,
    wm_egl_create_bg_surface: FnWmEglCreateBgSurface,
    wm_remove_surface: FnWmRemoveSurface,
    wm_set_graphics_mode: FnWmSetGraphicsMode,
    wm_set_visibility: FnWmSetVisibility,
    deinit_client: Option<FnDeinitClient>,
    /// Address of `libWindowManagerLib.so`'s 1-byte `gRunStreamHandler` flag (0 if absent).
    g_run_stream_handler: usize,

    egl_make_current: FnEglMakeCurrent,
    egl_swap_buffers: FnEglSwapBuffers,
    egl_get_proc_address: FnEglGetProcAddress,
    egl_get_error: FnEglGetError,
}

static LIBS: OnceLock<Result<LoadedLibs, TopScreenError>> = OnceLock::new();

fn loaded_libs() -> Result<&'static LoadedLibs, TopScreenError> {
    match LIBS.get_or_init(load_libs_once) {
        Ok(libs) => Ok(libs),
        Err(e) => Err(e.clone()),
    }
}

fn load_libs_once() -> Result<LoadedLibs, TopScreenError> {
    // Preload glibc 2.36 sub-libraries via our executable's DT_RPATH so unit libraries opened
    // next (e.g. libWindowManagerLib.so -> libgobject/libgio) reuse our bundled glibc instead of
    // falling back to /lib/libpthread.so.0 or /lib/libresolv.so.2 from glibc 2.11.
    for preload in [c"libpthread.so.0", c"librt.so.1", c"libdl.so.2", c"libresolv.so.2"] {
        // SAFETY: `preload` is a static NUL-terminated library name; `dlopen` is thread-safe and
        // intentionally never closed so the preloaded symbols remain live for process lifetime.
        let _ = unsafe { libc::dlopen(preload.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    }

    let wm = dlopen_permanent(c"libWindowManagerLib.so")?;
    let egl = dlopen_permanent(c"libEGL.so.1")?;
    let gles = dlopen_permanent(c"libGLESv2.so.2")?;

    // SAFETY: `wm` is a valid permanent `dlopen` handle and `c"gRunStreamHandler"` is NUL-terminated.
    let g_run_ptr = unsafe { libc::dlsym(wm, c"gRunStreamHandler".as_ptr()) } as usize;

    // SAFETY: Each symbol is resolved from the library that exports it with its verified C ABI.
    unsafe {
        Ok(LoadedLibs {
            gles_handle: gles as usize,
            wm_client_init: dlsym_req(wm, "libWindowManagerLib.so", c"WM_ClientInit")?,
            wm_register_new_client: dlsym_req(
                wm,
                "libWindowManagerLib.so",
                c"WM_RegisterNewClient",
            )?,
            wm_unregister_client: dlsym_req(wm, "libWindowManagerLib.so", c"WM_UnRegisterClient")?,
            wm_register_callback: dlsym_req(
                wm,
                "libWindowManagerLib.so",
                c"WM_RenderingAllowed_RegisterCallback",
            )?,
            wm_egl_create_bg_surface: dlsym_req(
                wm,
                "libWindowManagerLib.so",
                c"WM_EGLCreateBGSurface",
            )?,
            wm_remove_surface: dlsym_req(wm, "libWindowManagerLib.so", c"WM_RemoveSurface")?,
            wm_set_graphics_mode: dlsym_req(wm, "libWindowManagerLib.so", c"WM_SetGraphicsMode")?,
            wm_set_visibility: dlsym_req(wm, "libWindowManagerLib.so", c"WM_SetVisibility")?,
            deinit_client: dlsym_opt(wm, c"deinitClient"),
            g_run_stream_handler: g_run_ptr,
            egl_make_current: dlsym_req(egl, "libEGL.so.1", c"eglMakeCurrent")?,
            egl_swap_buffers: dlsym_req(egl, "libEGL.so.1", c"eglSwapBuffers")?,
            egl_get_proc_address: dlsym_req(egl, "libEGL.so.1", c"eglGetProcAddress")?,
            egl_get_error: dlsym_req(egl, "libEGL.so.1", c"eglGetError")?,
        })
    }
}

fn dlopen_permanent(cname: &'static CStr) -> Result<*mut c_void, TopScreenError> {
    let name = cname.to_str().unwrap_or("<non-utf8>");
    // SAFETY: `cname` is a valid NUL-terminated static string; handle is kept for process lifetime.
    let handle = unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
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

/// # Safety
/// `T` must be a C function pointer matching the exact ABI of `csym`.
unsafe fn dlsym_req<T: Copy>(
    handle: *mut c_void,
    library: &'static str,
    csym: &'static CStr,
) -> Result<T, TopScreenError> {
    let symbol = csym.to_str().unwrap_or("<non-utf8>");
    // SAFETY: Caller guarantees `T` matches the exact C ABI of `csym` in `handle`.
    unsafe { dlsym_opt(handle, csym) }.ok_or(TopScreenError::Symbol { library, symbol })
}

/// # Safety
/// `T` must be a C function pointer matching the exact ABI of `csym`.
unsafe fn dlsym_opt<T: Copy>(handle: *mut c_void, csym: &'static CStr) -> Option<T> {
    // SAFETY: `handle` is a valid open `dlopen` handle and `csym` is NUL-terminated.
    let ptr = unsafe { libc::dlsym(handle, csym.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    // SAFETY: Non-null function pointer from `dlsym` has the same size as `T`.
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}

fn wm_check(call: &'static str, rc: c_int, expected: c_int) -> Result<(), TopScreenError> {
    if rc == expected { Ok(()) } else { Err(TopScreenError::WindowManager { call, code: rc }) }
}

/// RAII guard for the process-wide `WM_SESSION_ACTIVE` lock.
struct SessionGuard;

impl SessionGuard {
    fn acquire() -> Result<Self, TopScreenError> {
        if WM_SESSION_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(TopScreenError::AlreadyOpen);
        }
        RENDERING_ALLOWED.store(false, Ordering::Release);
        Ok(Self)
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        RENDERING_ALLOWED.store(false, Ordering::Release);
        WM_SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

/// RAII owner of a registered `WindowManagerService` client session and EGL display-2 surface.
struct WmSession {
    libs: &'static LoadedLibs,
    egl: WmEglInfo,
    has_surface: bool,
    context_current: bool,
    _guard: SessionGuard,
}

impl WmSession {
    fn open() -> Result<Self, TopScreenError> {
        let guard = SessionGuard::acquire()?;
        let libs = loaded_libs()?;

        // SAFETY: `WM_ClientInit` takes no arguments and initializes the WM client library state.
        let rc = unsafe { (libs.wm_client_init)() };
        wm_check("WM_ClientInit", rc, WM_STATUS_INITIALIZED)?;

        // SAFETY: `rendering_allowed_cb` is a static `extern "C"` function that only touches atomics.
        let rc = unsafe { (libs.wm_register_callback)(Some(rendering_allowed_cb)) };
        wm_check("WM_RenderingAllowed_RegisterCallback", rc, WM_OK)?;

        // SAFETY: `c"WMDM"` is a valid NUL-terminated static string.
        let rc = unsafe { (libs.wm_register_new_client)(c"WMDM".as_ptr()) };
        if rc != WM_STATUS_REGISTERED {
            // Only call `deinitClient` while `gRunStreamHandler` is non-zero; calling it when the
            // library's threads are already stopped joins already-joined pthread_t handles (UB/hang).
            if let Some(deinit) = libs.deinit_client
                && libs.g_run_stream_handler != 0
            {
                // SAFETY: `gRunStreamHandler` is an exported 1-byte global flag in
                // `libWindowManagerLib.so` (never unloaded).
                let running =
                    unsafe { std::ptr::read_volatile(libs.g_run_stream_handler as *const u8) };
                if running != 0 {
                    // SAFETY: Stream handler threads are still running; `deinitClient` stops them.
                    unsafe { deinit() };
                }
            }
            return Err(TopScreenError::WindowManager {
                call: "WM_RegisterNewClient(WMDM)",
                code: rc,
            });
        }

        let mut session = Self {
            libs,
            egl: WmEglInfo {
                display: std::ptr::null_mut(),
                surface: std::ptr::null_mut(),
                context: std::ptr::null_mut(),
            },
            has_surface: false,
            context_current: false,
            _guard: guard,
        };

        // SAFETY: `&mut session.egl` is a valid aligned `WmEglInfo` out-pointer.
        let rc = unsafe { (libs.wm_egl_create_bg_surface)(&mut session.egl) };
        wm_check("WM_EGLCreateBGSurface", rc, WM_OK)?;
        if session.egl.display.is_null()
            || session.egl.surface.is_null()
            || session.egl.context.is_null()
        {
            return Err(TopScreenError::WindowManager { call: "WM_EGLCreateBGSurface", code: rc });
        }
        session.has_surface = true;

        // SAFETY: All three EGL handles were just created and verified non-null by `WM_EGLCreateBGSurface`.
        let ok = unsafe {
            (libs.egl_make_current)(
                session.egl.display,
                session.egl.surface,
                session.egl.surface,
                session.egl.context,
            )
        };
        if ok != EGL_TRUE {
            // SAFETY: `eglGetError` has no preconditions and returns the last EGL error code.
            let err = unsafe { (libs.egl_get_error)() };
            return Err(TopScreenError::Egl { call: "eglMakeCurrent", error: err });
        }
        session.context_current = true;
        Ok(session)
    }
}

impl Drop for WmSession {
    fn drop(&mut self) {
        RENDERING_ALLOWED.store(false, Ordering::Release);
        if self.context_current {
            // SAFETY: Unbind the current EGL context before removing the surface.
            unsafe {
                let _ = (self.libs.egl_make_current)(
                    self.egl.display,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
        if self.has_surface {
            // SAFETY: `self.egl.surface` is the live surface handle created by `WM_EGLCreateBGSurface`.
            unsafe {
                let rc = (self.libs.wm_remove_surface)(self.egl.surface);
                if rc != WM_OK {
                    warn!("WM_RemoveSurface on close returned {rc}");
                }
            }
        }
        // SAFETY: `WmSession` is only constructed after `WM_RegisterNewClient` succeeded.
        unsafe {
            let _ = (self.libs.wm_unregister_client)();
        }
    }
}

/// Real unit backend combining `WindowManagerService` (`WMDM`), EGL on display 2, and `GlesRenderer`.
pub(crate) struct UnitTopBackend {
    // `renderer` must drop BEFORE `session` so GL resources are released while EGL is current.
    renderer: GlesRenderer,
    session: WmSession,
}

impl UnitTopBackend {
    pub(crate) fn open() -> Result<Self, TopScreenError> {
        let session = WmSession::open()?;
        let egl_proc = session.libs.egl_get_proc_address;
        let gles_handle = session.libs.gles_handle as *mut c_void;

        // SAFETY: `WmSession::open` just made a valid OpenGL ES 2.0 context current on this thread,
        // and `renderer` is declared before `session` so it drops before `eglMakeCurrent(NULL)`.
        let renderer = unsafe {
            GlesRenderer::new(|name| {
                let p = egl_proc(name.as_ptr());
                if !p.is_null() {
                    p
                } else {
                    libc::dlsym(gles_handle, name.as_ptr()) as *const c_void
                }
            })
        }?;

        debug!(
            "UnitTopBackend opened on WMDM (display={:?}, surface={:?})",
            session.egl.display, session.egl.surface
        );
        Ok(Self { renderer, session })
    }

    #[cfg(feature = "cpu")]
    pub(crate) fn render_and_readback(
        &mut self,
        canvas: &Canvas,
    ) -> Result<crate::Frame, TopScreenError> {
        self.renderer.render(canvas, canvas.pixel_size())?;
        Ok(self.renderer.screenshot()?)
    }
}

impl TopBackend for UnitTopBackend {
    fn rendering_state(&self) -> (bool, u64) {
        (RENDERING_ALLOWED.load(Ordering::Acquire), RENDERING_EPOCH.load(Ordering::Acquire))
    }

    fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
        let surface = self.session.egl.surface;
        let libs = self.session.libs;
        match view {
            TopView::Hidden => {
                // The unit's own navigation does it in this order, too: IDLE while still visible,
                // so that our Full or Half mode doesn't stay behind, then visibility off. The
                // window manager ignores the mode if we aren't the active client, so this can't
                // overwrite the navigation's pop-up mode. A refused IDLE does no harm; not hiding
                // would, so the result of the second call alone counts.
                // SAFETY: `surface` is the live EGL surface owned by `self.session`.
                let _ = unsafe { (libs.wm_set_graphics_mode)(surface, WM_MODE_IDLE) };
                // SAFETY: `surface` is the live EGL surface owned by `self.session`.
                let rc = unsafe { (libs.wm_set_visibility)(surface, 0) };
                wm_check("WM_SetVisibility(0)", rc, WM_OK)
            }
            TopView::Full | TopView::Half => {
                let mode = if view == TopView::Full { WM_MODE_FULLSCREEN } else { WM_MODE_WINDOW };
                // SAFETY: `surface` is the live EGL surface owned by `self.session`.
                let rc = unsafe { (libs.wm_set_graphics_mode)(surface, mode) };
                wm_check("WM_SetGraphicsMode", rc, WM_OK)?;
                // SAFETY: `surface` is the live EGL surface owned by `self.session`.
                let rc = unsafe { (libs.wm_set_visibility)(surface, 1) };
                wm_check("WM_SetVisibility(1)", rc, WM_OK)
            }
        }
    }

    fn present(&mut self, canvas: &Canvas) -> Result<(), TopScreenError> {
        self.renderer.render(canvas, TOP_SURFACE_SIZE)?;
        // Re-check rendering permission between render and swap so we never present over the
        // navigation or reversing camera if permission was withdrawn mid-frame.
        if !RENDERING_ALLOWED.load(Ordering::Acquire) {
            return Err(TopScreenError::PermissionLost);
        }
        // SAFETY: `display` and `surface` are live handles owned by `self.session`.
        let ok = unsafe {
            (self.session.libs.egl_swap_buffers)(self.session.egl.display, self.session.egl.surface)
        };
        if ok != EGL_TRUE {
            // SAFETY: `eglGetError` returns the error code of the failed `eglSwapBuffers`.
            let err = unsafe { (self.session.libs.egl_get_error)() };
            return Err(TopScreenError::Egl { call: "eglSwapBuffers", error: err });
        }
        Ok(())
    }
}
