//! Wayland + EGL + OpenGL ES 2.0 touchscreen backend for the shared [`crate::top_screen`] worker.
//!
//! Runs exclusively on the worker thread (never on the app's main loop). Uses `crate::dynlib` for
//! bundled glibc 2.36 preloading and permanent `dlopen` of `libwayland-client.so.0`,
//! `libwayland-ivi-client.so.0`, `libEGL.so.1`, and `libGLESv2.so.2`.
//!
//! Keeps one `wl_display` + `EGLDisplay` + `EGLContext` + `GlesSurfaceRenderer` alive across
//! `Hidden` / `Full` transitions (destroying only `wl_surface` + `wl_ivi` + `wl_egl_window` +
//! `EGLSurface` when hidden), because Vivante `libEGL.so` refuses `eglGetDisplay` after
//! `eglTerminate` in the same process. If the compositor restarts and the display breaks, the
//! session drops and any failed Vivante re-initialization returns an unrecoverable error so the
//! worker stops cleanly for systemd restart.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::mem::ManuallyDrop;
use std::os::unix::net::UnixStream;
use std::os::unix::prelude::IntoRawFd;
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::canvas::Canvas;
use crate::dynlib::{dlopen_permanent, dlsym_req, preload_bundled_glibc};
use crate::gles2::GlesSurfaceRenderer;
use crate::nv12::{Nv12Frame, SubmitTiming};
use crate::top_screen::{ScreenFrame, ScreenTouch, TopBackend, TopScreenError, TopView};

const EGL_TRUE: c_uint = 1;
const EGL_NO_DISPLAY: *mut c_void = ptr::null_mut();
const EGL_NO_SURFACE: *mut c_void = ptr::null_mut();
const EGL_NO_CONTEXT: *mut c_void = ptr::null_mut();

const EGL_SURFACE_TYPE: c_int = 0x3033;
const EGL_WINDOW_BIT: c_int = 0x0004;
const EGL_RED_SIZE: c_int = 0x3024;
const EGL_GREEN_SIZE: c_int = 0x3023;
const EGL_BLUE_SIZE: c_int = 0x3022;
const EGL_ALPHA_SIZE: c_int = 0x3021;
const EGL_RENDERABLE_TYPE: c_int = 0x3040;
const EGL_OPENGL_ES2_BIT: c_int = 0x0004;
const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
const EGL_NONE: c_int = 0x3038;

const WL_COMPOSITOR_CREATE_SURFACE: u32 = 0;
const WL_DISPLAY_GET_REGISTRY: u32 = 1;
const WL_REGISTRY_BIND: u32 = 0;
const WL_SEAT_GET_TOUCH: u32 = 2;
const WL_SURFACE_DESTROY: u32 = 0;
const WL_SURFACE_FRAME: u32 = 3;
const WL_TOUCH_RELEASE: u32 = 0;
const WL_IVI_CREATE_SURFACE: u32 = 0;

const WL_SEAT_CAPABILITY_TOUCH: u32 = 4;

/// Tracks whether `eglTerminate` has already run once in this process. Vivante `libEGL.so` cannot
/// re-initialize `eglGetDisplay` after `eglTerminate`, so a second open attempt fails cleanly as
/// unrecoverable instead of looping.
static EGL_TERMINATED_ONCE: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct WlMessage {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const WlInterface,
}

#[repr(C)]
struct WlInterface {
    name: *const c_char,
    version: c_int,
    method_count: c_int,
    methods: *const WlMessage,
    event_count: c_int,
    events: *const WlMessage,
}

#[repr(C)]
union WlArgument {
    i: i32,
    u: u32,
    f: i32,
    s: *const c_char,
    o: *mut c_void,
    n: u32,
    a: *mut c_void,
    h: i32,
}

type FnWlDisplayConnectToFd = unsafe extern "C" fn(c_int) -> *mut c_void;
type FnWlDisplayDisconnect = unsafe extern "C" fn(*mut c_void);
type FnWlDisplayGetFd = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWlDisplayRoundtrip = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWlDisplayDispatchPending = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWlDisplayPrepareRead = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWlDisplayReadEvents = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnWlDisplayCancelRead = unsafe extern "C" fn(*mut c_void);
type FnWlDisplayFlush = unsafe extern "C" fn(*mut c_void) -> c_int;

type FnWlProxyMarshalArray = unsafe extern "C" fn(*mut c_void, u32, *mut WlArgument);
type FnWlProxyMarshalArrayConstructor =
    unsafe extern "C" fn(*mut c_void, u32, *mut WlArgument, *const WlInterface) -> *mut c_void;
type FnWlProxyAddListener =
    unsafe extern "C" fn(*mut c_void, *const *const c_void, *mut c_void) -> c_int;
type FnWlProxyDestroy = unsafe extern "C" fn(*mut c_void);

type FnWlEglWindowCreate = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *mut c_void;
type FnWlEglWindowDestroy = unsafe extern "C" fn(*mut c_void);

type FnEglGetDisplay = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnEglInitialize = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint;
type FnEglTerminate = unsafe extern "C" fn(*mut c_void) -> c_uint;
type FnEglChooseConfig =
    unsafe extern "C" fn(*mut c_void, *const c_int, *mut *mut c_void, c_int, *mut c_int) -> c_uint;
type FnEglCreateWindowSurface =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void;
type FnEglDestroySurface = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type FnEglCreateContext =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_int) -> *mut c_void;
type FnEglDestroyContext = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type FnEglMakeCurrent =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint;
type FnEglSwapBuffers = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_uint;
type FnEglSwapInterval = unsafe extern "C" fn(*mut c_void, c_int) -> c_uint;
type FnEglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnEglGetError = unsafe extern "C" fn() -> c_int;

struct LoadedWlEgl {
    gles_handle: usize,
    wl_registry_iface: usize,
    wl_compositor_iface: usize,
    wl_surface_iface: usize,
    wl_callback_iface: usize,
    wl_seat_iface: usize,
    wl_touch_iface: usize,
    wl_ivi_iface: usize,

    wl_display_connect_to_fd: FnWlDisplayConnectToFd,
    wl_display_disconnect: FnWlDisplayDisconnect,
    wl_display_get_fd: FnWlDisplayGetFd,
    wl_display_roundtrip: FnWlDisplayRoundtrip,
    wl_display_dispatch_pending: FnWlDisplayDispatchPending,
    wl_display_prepare_read: FnWlDisplayPrepareRead,
    wl_display_read_events: FnWlDisplayReadEvents,
    wl_display_cancel_read: FnWlDisplayCancelRead,
    wl_display_flush: FnWlDisplayFlush,
    wl_proxy_marshal_array: FnWlProxyMarshalArray,
    wl_proxy_marshal_array_constructor: FnWlProxyMarshalArrayConstructor,
    wl_proxy_add_listener: FnWlProxyAddListener,
    wl_proxy_destroy: FnWlProxyDestroy,

    wl_egl_window_create: FnWlEglWindowCreate,
    wl_egl_window_destroy: FnWlEglWindowDestroy,

    egl_get_display: FnEglGetDisplay,
    egl_initialize: FnEglInitialize,
    egl_terminate: FnEglTerminate,
    egl_choose_config: FnEglChooseConfig,
    egl_create_window_surface: FnEglCreateWindowSurface,
    egl_destroy_surface: FnEglDestroySurface,
    egl_create_context: FnEglCreateContext,
    egl_destroy_context: FnEglDestroyContext,
    egl_make_current: FnEglMakeCurrent,
    egl_swap_buffers: FnEglSwapBuffers,
    egl_swap_interval: FnEglSwapInterval,
    egl_get_proc_address: FnEglGetProcAddress,
    egl_get_error: FnEglGetError,
}

static WL_EGL_LIBS: OnceLock<Result<LoadedWlEgl, TopScreenError>> = OnceLock::new();

fn loaded_wl_egl() -> Result<&'static LoadedWlEgl, TopScreenError> {
    WL_EGL_LIBS.get_or_init(load_wl_egl_once).as_ref().map_err(Clone::clone)
}

fn load_wl_egl_once() -> Result<LoadedWlEgl, TopScreenError> {
    preload_bundled_glibc();

    let wl = dlopen_permanent(c"libwayland-client.so.0", true)?;
    let ivi = dlopen_permanent(c"libwayland-ivi-client.so.0", false)?;
    let egl = dlopen_permanent(c"libEGL.so.1", true)?;
    let gles = dlopen_permanent(c"libGLESv2.so.2", true)?;

    // SAFETY: Each symbol is resolved from the library that exports it with its verified C ABI.
    unsafe {
        let iface = |h: *mut c_void,
                     lib: &'static str,
                     sym: &'static CStr|
         -> Result<usize, TopScreenError> {
            let p: *const WlInterface = dlsym_req(h, lib, sym)?;
            Ok(p as usize)
        };
        Ok(LoadedWlEgl {
            gles_handle: gles as usize,
            wl_registry_iface: iface(wl, "libwayland-client.so.0", c"wl_registry_interface")?,
            wl_compositor_iface: iface(wl, "libwayland-client.so.0", c"wl_compositor_interface")?,
            wl_surface_iface: iface(wl, "libwayland-client.so.0", c"wl_surface_interface")?,
            wl_callback_iface: iface(wl, "libwayland-client.so.0", c"wl_callback_interface")?,
            wl_seat_iface: iface(wl, "libwayland-client.so.0", c"wl_seat_interface")?,
            wl_touch_iface: iface(wl, "libwayland-client.so.0", c"wl_touch_interface")?,
            wl_ivi_iface: iface(ivi, "libwayland-ivi-client.so.0", c"wl_ivi_interface")?,

            wl_display_connect_to_fd: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_connect_to_fd",
            )?,
            wl_display_disconnect: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_disconnect",
            )?,
            wl_display_get_fd: dlsym_req(wl, "libwayland-client.so.0", c"wl_display_get_fd")?,
            wl_display_roundtrip: dlsym_req(wl, "libwayland-client.so.0", c"wl_display_roundtrip")?,
            wl_display_dispatch_pending: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_dispatch_pending",
            )?,
            wl_display_prepare_read: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_prepare_read",
            )?,
            wl_display_read_events: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_read_events",
            )?,
            wl_display_cancel_read: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_display_cancel_read",
            )?,
            wl_display_flush: dlsym_req(wl, "libwayland-client.so.0", c"wl_display_flush")?,
            wl_proxy_marshal_array: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_proxy_marshal_array",
            )?,
            wl_proxy_marshal_array_constructor: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_proxy_marshal_array_constructor",
            )?,
            wl_proxy_add_listener: dlsym_req(
                wl,
                "libwayland-client.so.0",
                c"wl_proxy_add_listener",
            )?,
            wl_proxy_destroy: dlsym_req(wl, "libwayland-client.so.0", c"wl_proxy_destroy")?,

            wl_egl_window_create: dlsym_req(egl, "libEGL.so.1", c"wl_egl_window_create")?,
            wl_egl_window_destroy: dlsym_req(egl, "libEGL.so.1", c"wl_egl_window_destroy")?,

            egl_get_display: dlsym_req(egl, "libEGL.so.1", c"eglGetDisplay")?,
            egl_initialize: dlsym_req(egl, "libEGL.so.1", c"eglInitialize")?,
            egl_terminate: dlsym_req(egl, "libEGL.so.1", c"eglTerminate")?,
            egl_choose_config: dlsym_req(egl, "libEGL.so.1", c"eglChooseConfig")?,
            egl_create_window_surface: dlsym_req(egl, "libEGL.so.1", c"eglCreateWindowSurface")?,
            egl_destroy_surface: dlsym_req(egl, "libEGL.so.1", c"eglDestroySurface")?,
            egl_create_context: dlsym_req(egl, "libEGL.so.1", c"eglCreateContext")?,
            egl_destroy_context: dlsym_req(egl, "libEGL.so.1", c"eglDestroyContext")?,
            egl_make_current: dlsym_req(egl, "libEGL.so.1", c"eglMakeCurrent")?,
            egl_swap_buffers: dlsym_req(egl, "libEGL.so.1", c"eglSwapBuffers")?,
            egl_swap_interval: dlsym_req(egl, "libEGL.so.1", c"eglSwapInterval")?,
            egl_get_proc_address: dlsym_req(egl, "libEGL.so.1", c"eglGetProcAddress")?,
            egl_get_error: dlsym_req(egl, "libEGL.so.1", c"eglGetError")?,
        })
    }
}

struct CallbackState {
    libs: &'static LoadedWlEgl,
    compositor: *mut c_void,
    ivi: *mut c_void,
    /// All bound `wl_seat` globals: the unit's `libwayland-client` drops events from seats
    /// outside `WL_SEAT_FILTER`, so binding only the first global misses touch whenever a
    /// filtered seat is advertised before the allowed one (`on_seat_caps` still binds at most
    /// one `wl_touch`).
    seats: Vec<*mut c_void>,
    touch: *mut c_void,
    frame_cb: *mut c_void,
    frame_pending: bool,
    touches: Vec<ScreenTouch>,
}

#[repr(C)]
struct RegistryListener {
    global: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_char, u32),
    global_remove: unsafe extern "C" fn(*mut c_void, *mut c_void, u32),
}

#[repr(C)]
struct SeatListener {
    capabilities: unsafe extern "C" fn(*mut c_void, *mut c_void, u32),
    name: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char),
}

#[repr(C)]
struct TouchListener {
    down: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, *mut c_void, i32, i32, i32),
    up: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, i32),
    motion: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, i32, i32),
    frame: unsafe extern "C" fn(*mut c_void, *mut c_void),
    cancel: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

#[repr(C)]
struct FrameListener {
    done: unsafe extern "C" fn(*mut c_void, *mut c_void, u32),
}

static REGISTRY_LISTENER: RegistryListener =
    RegistryListener { global: on_registry_global, global_remove: on_registry_remove };
static SEAT_LISTENER: SeatListener =
    SeatListener { capabilities: on_seat_caps, name: on_seat_name };
static TOUCH_LISTENER: TouchListener = TouchListener {
    down: on_touch_down,
    up: on_touch_up,
    motion: on_touch_motion,
    frame: on_touch_frame,
    cancel: on_touch_cancel,
};
static FRAME_LISTENER: FrameListener = FrameListener { done: on_frame_done };

unsafe extern "C" fn on_registry_global(
    data: *mut c_void,
    registry: *mut c_void,
    name: u32,
    iface: *const c_char,
    version: u32,
) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    if iface.is_null() {
        return;
    }
    // SAFETY: Wayland guarantees `iface` is a valid NUL-terminated C string.
    let iface_str = unsafe { CStr::from_ptr(iface) }.to_str().unwrap_or("");
    let (target_iface, bind_ver): (*const WlInterface, u32) = match iface_str {
        "wl_compositor" if st.compositor.is_null() => {
            (st.libs.wl_compositor_iface as *const WlInterface, version.min(3))
        }
        "wl_ivi" if st.ivi.is_null() => {
            (st.libs.wl_ivi_iface as *const WlInterface, version.min(1))
        }
        "wl_seat" => (st.libs.wl_seat_iface as *const WlInterface, version.min(1)),
        _ => return,
    };
    let mut args = [
        WlArgument { u: name },
        WlArgument { s: iface },
        WlArgument { u: bind_ver },
        WlArgument { n: 0 },
    ];
    // SAFETY: `wl_registry::bind` signature is `usun` returning the bound proxy.
    let proxy = unsafe {
        (st.libs.wl_proxy_marshal_array_constructor)(
            registry,
            WL_REGISTRY_BIND,
            args.as_mut_ptr(),
            target_iface,
        )
    };
    if proxy.is_null() {
        return;
    }
    match iface_str {
        "wl_compositor" => st.compositor = proxy,
        "wl_ivi" => st.ivi = proxy,
        "wl_seat" => {
            st.seats.push(proxy);
            // SAFETY: `SEAT_LISTENER` is `'static` and `data` stays pinned for the session.
            unsafe {
                (st.libs.wl_proxy_add_listener)(
                    proxy,
                    (&raw const SEAT_LISTENER).cast::<*const c_void>(),
                    data,
                );
            }
        }
        _ => {}
    }
}

unsafe extern "C" fn on_registry_remove(_: *mut c_void, _: *mut c_void, _: u32) {}

unsafe extern "C" fn on_seat_caps(data: *mut c_void, seat: *mut c_void, caps: u32) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    if (caps & WL_SEAT_CAPABILITY_TOUCH) != 0 && st.touch.is_null() {
        let mut args = [WlArgument { n: 0 }];
        // SAFETY: `wl_seat::get_touch` signature is `n` returning a `wl_touch` proxy.
        let touch = unsafe {
            (st.libs.wl_proxy_marshal_array_constructor)(
                seat,
                WL_SEAT_GET_TOUCH,
                args.as_mut_ptr(),
                st.libs.wl_touch_iface as *const WlInterface,
            )
        };
        if !touch.is_null() {
            st.touch = touch;
            // SAFETY: `TOUCH_LISTENER` is `'static` and `data` stays pinned for the session.
            unsafe {
                (st.libs.wl_proxy_add_listener)(
                    touch,
                    (&raw const TOUCH_LISTENER).cast::<*const c_void>(),
                    data,
                );
            }
        }
    }
}

unsafe extern "C" fn on_seat_name(_: *mut c_void, _: *mut c_void, _: *const c_char) {}

unsafe extern "C" fn on_touch_down(
    data: *mut c_void,
    _: *mut c_void,
    _: u32,
    _: u32,
    _: *mut c_void,
    id: i32,
    x: i32,
    y: i32,
) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    st.touches.push(ScreenTouch::Down { id, x: x as f32 / 256.0, y: y as f32 / 256.0 });
}

unsafe extern "C" fn on_touch_up(data: *mut c_void, _: *mut c_void, _: u32, _: u32, id: i32) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    st.touches.push(ScreenTouch::Up { id });
}

unsafe extern "C" fn on_touch_motion(
    data: *mut c_void,
    _: *mut c_void,
    _: u32,
    id: i32,
    x: i32,
    y: i32,
) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    st.touches.push(ScreenTouch::Motion { id, x: x as f32 / 256.0, y: y as f32 / 256.0 });
}

unsafe extern "C" fn on_touch_frame(_: *mut c_void, _: *mut c_void) {}

unsafe extern "C" fn on_touch_cancel(data: *mut c_void, _: *mut c_void) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    st.touches.push(ScreenTouch::Cancel);
}

unsafe extern "C" fn on_frame_done(data: *mut c_void, cb: *mut c_void, _: u32) {
    // SAFETY: `data` points to `Box<CallbackState>` owned by `WaylandEglBackend`.
    let st = unsafe { &mut *(data as *mut CallbackState) };
    if st.frame_cb == cb {
        st.frame_cb = ptr::null_mut();
    }
    st.frame_pending = false;
    // SAFETY: `cb` is a completed `wl_callback` proxy.
    unsafe { (st.libs.wl_proxy_destroy)(cb) };
}

fn wayland_socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_else(|| "/tmp".into());
    PathBuf::from(dir).join("wayland-0")
}

/// Real unit Wayland + EGL + GLES2 touchscreen backend owned exclusively by the worker thread.
pub(crate) struct WaylandEglBackend {
    libs: &'static LoadedWlEgl,
    surface_name: CString,
    width: i32,
    height: i32,
    wl_display: *mut c_void,
    wl_registry: *mut c_void,
    cb_state: Box<CallbackState>,

    egl_display: *mut c_void,
    egl_config: *mut c_void,
    egl_context: *mut c_void,

    wl_surface: *mut c_void,
    wl_egl_window: *mut c_void,
    egl_surface: *mut c_void,

    /// Wrapped in `ManuallyDrop` so GL destructors never run without a current EGL context;
    /// `eglDestroyContext` frees all GL objects when the session closes.
    renderer: Option<ManuallyDrop<GlesSurfaceRenderer>>,
    surface_open: bool,
    last_presented_had_video: bool,
    epoch: u64,
}

impl WaylandEglBackend {
    pub(crate) fn open(
        surface_name: &str,
        width: i32,
        height: i32,
    ) -> Result<Self, TopScreenError> {
        if EGL_TERMINATED_ONCE.load(Ordering::Acquire) {
            return Err(TopScreenError::CannotReinit);
        }
        let libs = loaded_wl_egl()?;
        let surface_name_c = CString::new(surface_name).map_err(|_| TopScreenError::Library {
            name: "wayland-ivi",
            detail: "surface name contains NUL byte".into(),
        })?;

        let sock_path = wayland_socket_path();
        let stream = UnixStream::connect(&sock_path).map_err(|e| TopScreenError::Egl {
            call: "connect(wayland-0)",
            error: e.raw_os_error().unwrap_or(-1),
        })?;
        let raw_fd = stream.into_raw_fd();

        // SAFETY: `raw_fd` is a valid connected Unix socket handed over to libwayland-client.
        let wl_display = unsafe { (libs.wl_display_connect_to_fd)(raw_fd) };
        if wl_display.is_null() {
            // SAFETY: close `raw_fd` if libwayland failed to adopt it.
            unsafe { libc::close(raw_fd) };
            return Err(TopScreenError::Egl { call: "wl_display_connect_to_fd", error: -1 });
        }

        let mut cb_state = Box::new(CallbackState {
            libs,
            compositor: ptr::null_mut(),
            ivi: ptr::null_mut(),
            seats: Vec::new(),
            touch: ptr::null_mut(),
            frame_cb: ptr::null_mut(),
            frame_pending: false,
            touches: Vec::new(),
        });

        let mut args = [WlArgument { n: 0 }];
        // SAFETY: `wl_display::get_registry` signature is `n`.
        let wl_registry = unsafe {
            (libs.wl_proxy_marshal_array_constructor)(
                wl_display,
                WL_DISPLAY_GET_REGISTRY,
                args.as_mut_ptr(),
                libs.wl_registry_iface as *const WlInterface,
            )
        };
        if wl_registry.is_null() {
            // SAFETY: `wl_display` is valid.
            unsafe { (libs.wl_display_disconnect)(wl_display) };
            return Err(TopScreenError::Egl { call: "wl_display_get_registry", error: -1 });
        }

        // SAFETY: `cb_state` is heap-pinned in `Box` and outlives all Wayland proxy dispatches.
        unsafe {
            (libs.wl_proxy_add_listener)(
                wl_registry,
                (&raw const REGISTRY_LISTENER).cast::<*const c_void>(),
                (&raw mut *cb_state).cast::<c_void>(),
            );
        }

        let mut backend = Self {
            libs,
            surface_name: surface_name_c,
            width,
            height,
            wl_display,
            wl_registry,
            cb_state,
            egl_display: EGL_NO_DISPLAY,
            egl_config: ptr::null_mut(),
            egl_context: EGL_NO_CONTEXT,
            wl_surface: ptr::null_mut(),
            wl_egl_window: ptr::null_mut(),
            egl_surface: EGL_NO_SURFACE,
            renderer: None,
            surface_open: false,
            last_presented_had_video: false,
            epoch: 1,
        };

        // Two roundtrips bind globals (`wl_compositor`, `wl_ivi`, `wl_seat`) and seat touch.
        for _ in 0..2 {
            // SAFETY: `wl_display` is valid; running on worker thread (never main loop).
            if unsafe { (libs.wl_display_roundtrip)(backend.wl_display) } < 0 {
                return Err(TopScreenError::Egl { call: "wl_display_roundtrip", error: -1 });
            }
        }
        if backend.cb_state.compositor.is_null() || backend.cb_state.ivi.is_null() {
            return Err(TopScreenError::Egl { call: "wl_registry(compositor/ivi)", error: -1 });
        }

        // SAFETY: `wl_display` is a valid Wayland native display for EGL.
        let egl_display = unsafe { (libs.egl_get_display)(backend.wl_display) };
        if egl_display == EGL_NO_DISPLAY {
            return Err(TopScreenError::Egl { call: "eglGetDisplay", error: backend.egl_err() });
        }
        backend.egl_display = egl_display;

        let mut major: c_int = 0;
        let mut minor: c_int = 0;
        // SAFETY: `egl_display` is valid.
        if unsafe { (libs.egl_initialize)(egl_display, &mut major, &mut minor) } != EGL_TRUE {
            return Err(TopScreenError::Egl { call: "eglInitialize", error: backend.egl_err() });
        }

        let cfg_attrs = [
            EGL_SURFACE_TYPE,
            EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE,
            8,
            EGL_GREEN_SIZE,
            8,
            EGL_BLUE_SIZE,
            8,
            EGL_ALPHA_SIZE,
            8,
            EGL_NONE,
        ];
        let mut egl_config = ptr::null_mut();
        let mut num_cfg: c_int = 0;
        // SAFETY: `egl_display` is initialized and `cfg_attrs` is `EGL_NONE`-terminated.
        if unsafe {
            (libs.egl_choose_config)(
                egl_display,
                cfg_attrs.as_ptr(),
                &mut egl_config,
                1,
                &mut num_cfg,
            )
        } != EGL_TRUE
            || num_cfg < 1
        {
            return Err(TopScreenError::Egl { call: "eglChooseConfig", error: backend.egl_err() });
        }
        backend.egl_config = egl_config;

        let ctx_attrs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        // SAFETY: `egl_display` and `egl_config` are valid.
        let egl_context = unsafe {
            (libs.egl_create_context)(egl_display, egl_config, EGL_NO_CONTEXT, ctx_attrs.as_ptr())
        };
        if egl_context == EGL_NO_CONTEXT {
            return Err(TopScreenError::Egl { call: "eglCreateContext", error: backend.egl_err() });
        }
        backend.egl_context = egl_context;

        Ok(backend)
    }

    fn egl_err(&self) -> i32 {
        // SAFETY: `eglGetError` has no preconditions.
        unsafe { (self.libs.egl_get_error)() }
    }

    fn create_surface(&mut self) -> Result<(), TopScreenError> {
        if self.surface_open {
            return Ok(());
        }
        let mut args = [WlArgument { n: 0 }];
        // SAFETY: `wl_compositor::create_surface` signature is `n`.
        let wl_surface = unsafe {
            (self.libs.wl_proxy_marshal_array_constructor)(
                self.cb_state.compositor,
                WL_COMPOSITOR_CREATE_SURFACE,
                args.as_mut_ptr(),
                self.libs.wl_surface_iface as *const WlInterface,
            )
        };
        if wl_surface.is_null() {
            return Err(TopScreenError::Egl { call: "wl_compositor_create_surface", error: -1 });
        }
        self.wl_surface = wl_surface;

        let mut ivi_args =
            [WlArgument { o: wl_surface }, WlArgument { s: self.surface_name.as_ptr() }];
        // SAFETY: `wl_ivi::register_surface` signature is `os` (`wl_surface`, `name`).
        unsafe {
            (self.libs.wl_proxy_marshal_array)(
                self.cb_state.ivi,
                WL_IVI_CREATE_SURFACE,
                ivi_args.as_mut_ptr(),
            );
        }

        // SAFETY: `wl_surface` is valid and `width`/`height` are positive touchscreen dimensions.
        let wl_egl_window =
            unsafe { (self.libs.wl_egl_window_create)(wl_surface, self.width, self.height) };
        if wl_egl_window.is_null() {
            self.destroy_surface();
            return Err(TopScreenError::Egl { call: "wl_egl_window_create", error: -1 });
        }
        self.wl_egl_window = wl_egl_window;

        // SAFETY: `egl_display`, `egl_config`, and `wl_egl_window` are valid.
        let egl_surface = unsafe {
            (self.libs.egl_create_window_surface)(
                self.egl_display,
                self.egl_config,
                wl_egl_window,
                ptr::null(),
            )
        };
        if egl_surface == EGL_NO_SURFACE {
            let err = self.egl_err();
            self.destroy_surface();
            return Err(TopScreenError::Egl { call: "eglCreateWindowSurface", error: err });
        }
        self.egl_surface = egl_surface;

        // SAFETY: `egl_display`, `egl_surface`, and `egl_context` are valid.
        if unsafe {
            (self.libs.egl_make_current)(
                self.egl_display,
                egl_surface,
                egl_surface,
                self.egl_context,
            )
        } != EGL_TRUE
        {
            let err = self.egl_err();
            self.destroy_surface();
            return Err(TopScreenError::Egl { call: "eglMakeCurrent", error: err });
        }

        // Non-blocking swap interval 0; frame pacing is handled by `wl_surface::frame` callbacks.
        // SAFETY: context is current on `egl_display`.
        unsafe {
            let _ = (self.libs.egl_swap_interval)(self.egl_display, 0);
        }

        if self.renderer.is_none() {
            let egl_proc = self.libs.egl_get_proc_address;
            let gles_handle = self.libs.gles_handle as *mut c_void;
            // SAFETY: valid OpenGL ES 2.0 context is current on this worker thread; wrapped in
            // `ManuallyDrop` so GL destructors never run without a current context.
            let renderer = match unsafe {
                GlesSurfaceRenderer::new(|name| {
                    let p = egl_proc(name.as_ptr());
                    if !p.is_null() {
                        p
                    } else {
                        libc::dlsym(gles_handle, name.as_ptr()) as *const c_void
                    }
                })
            } {
                Ok(r) => r,
                Err(e) => {
                    self.destroy_surface();
                    return Err(e.into());
                }
            };
            self.renderer = Some(ManuallyDrop::new(renderer));
        }

        self.cb_state.frame_pending = false;
        self.last_presented_had_video = false;
        self.surface_open = true;
        self.epoch = self.epoch.saturating_add(1);
        Ok(())
    }

    fn destroy_surface(&mut self) {
        self.surface_open = false;
        self.last_presented_had_video = false;
        self.cb_state.frame_pending = false;
        if !self.cb_state.frame_cb.is_null() {
            // SAFETY: `frame_cb` is a live `wl_callback` proxy.
            unsafe { (self.libs.wl_proxy_destroy)(self.cb_state.frame_cb) };
            self.cb_state.frame_cb = ptr::null_mut();
        }
        if self.egl_display != EGL_NO_DISPLAY {
            // SAFETY: detach context before destroying surface.
            unsafe {
                let _ = (self.libs.egl_make_current)(
                    self.egl_display,
                    EGL_NO_SURFACE,
                    EGL_NO_SURFACE,
                    EGL_NO_CONTEXT,
                );
            }
        }
        if self.egl_surface != EGL_NO_SURFACE {
            // SAFETY: `egl_surface` is owned by `self`.
            unsafe {
                let _ = (self.libs.egl_destroy_surface)(self.egl_display, self.egl_surface);
            }
            self.egl_surface = EGL_NO_SURFACE;
        }
        if !self.wl_egl_window.is_null() {
            // SAFETY: `wl_egl_window` is owned by `self`.
            unsafe { (self.libs.wl_egl_window_destroy)(self.wl_egl_window) };
            self.wl_egl_window = ptr::null_mut();
        }
        if !self.wl_surface.is_null() {
            let mut empty: [WlArgument; 0] = [];
            // SAFETY: `wl_surface::destroy` signature is empty.
            unsafe {
                (self.libs.wl_proxy_marshal_array)(
                    self.wl_surface,
                    WL_SURFACE_DESTROY,
                    empty.as_mut_ptr(),
                );
                (self.libs.wl_proxy_destroy)(self.wl_surface);
            }
            self.wl_surface = ptr::null_mut();
        }
        if !self.wl_display.is_null() {
            // Ensure the compositor sees the surface destruction before handover returns.
            // SAFETY: `wl_display` is valid.
            unsafe {
                let _ = (self.libs.wl_display_roundtrip)(self.wl_display);
            }
        }
        self.epoch = self.epoch.saturating_add(1);
    }

    fn arm_frame_callback(&mut self) {
        if self.wl_surface.is_null() || !self.cb_state.frame_cb.is_null() {
            return;
        }
        let mut args = [WlArgument { n: 0 }];
        // SAFETY: `wl_surface::frame` signature is `n` returning a `wl_callback` proxy.
        let cb = unsafe {
            (self.libs.wl_proxy_marshal_array_constructor)(
                self.wl_surface,
                WL_SURFACE_FRAME,
                args.as_mut_ptr(),
                self.libs.wl_callback_iface as *const WlInterface,
            )
        };
        if !cb.is_null() {
            self.cb_state.frame_cb = cb;
            self.cb_state.frame_pending = true;
            // SAFETY: `FRAME_LISTENER` is `'static` and `cb_state` is pinned in `Box`.
            unsafe {
                (self.libs.wl_proxy_add_listener)(
                    cb,
                    (&raw const FRAME_LISTENER).cast::<*const c_void>(),
                    (&raw mut *self.cb_state).cast::<c_void>(),
                );
            }
        }
    }

    fn pump_wayland(&mut self) -> Result<(), TopScreenError> {
        // SAFETY: `wl_display` is live and owned exclusively by this worker thread.
        unsafe {
            if (self.libs.wl_display_dispatch_pending)(self.wl_display) < 0 {
                return Err(TopScreenError::Egl { call: "wl_display_dispatch_pending", error: -1 });
            }
            if (self.libs.wl_display_flush)(self.wl_display) < 0 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                if err != libc::EAGAIN {
                    return Err(TopScreenError::Egl { call: "wl_display_flush", error: err });
                }
            }
            while (self.libs.wl_display_prepare_read)(self.wl_display) != 0 {
                if (self.libs.wl_display_dispatch_pending)(self.wl_display) < 0 {
                    return Err(TopScreenError::Egl {
                        call: "wl_display_dispatch_pending",
                        error: -1,
                    });
                }
            }
            let fd = (self.libs.wl_display_get_fd)(self.wl_display);
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            let rc = libc::poll(&mut pfd, 1, 0);
            if rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                if (self.libs.wl_display_read_events)(self.wl_display) < 0 {
                    return Err(TopScreenError::Egl { call: "wl_display_read_events", error: -1 });
                }
                if (self.libs.wl_display_dispatch_pending)(self.wl_display) < 0 {
                    return Err(TopScreenError::Egl {
                        call: "wl_display_dispatch_pending",
                        error: -1,
                    });
                }
            } else {
                (self.libs.wl_display_cancel_read)(self.wl_display);
            }
        }
        Ok(())
    }

    #[cfg(feature = "cpu")]
    pub(crate) fn render_nv12_and_readback(
        &mut self,
        frame: &Nv12Frame,
        canvas: &Canvas,
    ) -> Result<crate::Frame, TopScreenError> {
        self.create_surface()?;
        let (w, h) = (self.width as u32, self.height as u32);
        let renderer = self
            .renderer
            .as_mut()
            .ok_or(TopScreenError::Egl { call: "GlesSurfaceRenderer", error: -1 })?;
        renderer.render(Some(frame), canvas, (w, h))?;
        Ok(renderer.read_framebuffer(w, h)?)
    }
}

impl Drop for WaylandEglBackend {
    fn drop(&mut self) {
        self.destroy_surface();
        // `self.renderer` is `ManuallyDrop`: do NOT run GL destructors after unbinding the
        // context; `eglDestroyContext` frees all GPU objects cleanly.
        if self.egl_context != EGL_NO_CONTEXT && self.egl_display != EGL_NO_DISPLAY {
            // SAFETY: `egl_display` and `egl_context` are owned by `self`.
            unsafe {
                let _ = (self.libs.egl_destroy_context)(self.egl_display, self.egl_context);
            }
            self.egl_context = EGL_NO_CONTEXT;
        }
        if self.egl_display != EGL_NO_DISPLAY {
            EGL_TERMINATED_ONCE.store(true, Ordering::Release);
            // SAFETY: `egl_display` is owned by `self`.
            unsafe {
                let _ = (self.libs.egl_terminate)(self.egl_display);
            }
            self.egl_display = EGL_NO_DISPLAY;
        }
        // SAFETY: destroy bound Wayland proxies before disconnecting the display.
        unsafe {
            if !self.cb_state.touch.is_null() {
                let mut empty: [WlArgument; 0] = [];
                (self.libs.wl_proxy_marshal_array)(
                    self.cb_state.touch,
                    WL_TOUCH_RELEASE,
                    empty.as_mut_ptr(),
                );
                (self.libs.wl_proxy_destroy)(self.cb_state.touch);
            }
            for seat in self.cb_state.seats.drain(..) {
                (self.libs.wl_proxy_destroy)(seat);
            }
            if !self.cb_state.ivi.is_null() {
                (self.libs.wl_proxy_destroy)(self.cb_state.ivi);
            }
            if !self.cb_state.compositor.is_null() {
                (self.libs.wl_proxy_destroy)(self.cb_state.compositor);
            }
            if !self.wl_registry.is_null() {
                (self.libs.wl_proxy_destroy)(self.wl_registry);
            }
            if !self.wl_display.is_null() {
                (self.libs.wl_display_disconnect)(self.wl_display);
            }
        }
    }
}

impl TopBackend for WaylandEglBackend {
    fn rendering_state(&self) -> (bool, u64) {
        (self.surface_open, self.epoch)
    }

    fn apply_view(&mut self, view: TopView) -> Result<(), TopScreenError> {
        match view {
            TopView::Hidden => {
                self.destroy_surface();
                Ok(())
            }
            TopView::Full | TopView::Half => self.create_surface(),
        }
    }

    fn present(&mut self, frame: &ScreenFrame<'_>) -> Result<SubmitTiming, TopScreenError> {
        self.pump_wayland()?;
        if !self.surface_open {
            return Err(TopScreenError::PermissionLost);
        }
        // Bypass `FrameBusy` only for the one frame that withdraws video: while covered by another
        // page, the compositor stops sending frame callbacks, yet a brake release must blank the
        // surface immediately so uncovering cannot flash an old film picture.
        if should_drop_for_frame_busy(
            self.cb_state.frame_pending,
            self.last_presented_had_video,
            frame.video.is_some(),
        ) {
            return Err(TopScreenError::FrameBusy);
        }

        let renderer = self
            .renderer
            .as_mut()
            .ok_or(TopScreenError::Egl { call: "GlesSurfaceRenderer", error: -1 })?;
        let mut timing =
            renderer.render(frame.video, frame.canvas, (self.width as u32, self.height as u32))?;

        self.arm_frame_callback();
        let t_swap = Instant::now();
        // SAFETY: `egl_display` and `egl_surface` are valid and current on this worker thread.
        let ok = unsafe { (self.libs.egl_swap_buffers)(self.egl_display, self.egl_surface) };
        if ok != EGL_TRUE {
            let err = self.egl_err();
            return Err(TopScreenError::Egl { call: "eglSwapBuffers", error: err });
        }
        self.last_presented_had_video = frame.video.is_some();
        // `eglSwapBuffers` attaches, damages, and commits the surface itself (including our
        // armed `wl_surface::frame` callback); an extra `wl_surface::commit` here can race with
        // the driver's swap thread and upset pacing.
        timing.submit_us = timing.submit_us.saturating_add(t_swap.elapsed().as_micros() as u64);
        self.pump_wayland()?;
        Ok(timing)
    }

    fn poll_events(&mut self, touches: &mut Vec<ScreenTouch>) -> Result<(), TopScreenError> {
        self.pump_wayland()?;
        if !self.cb_state.touches.is_empty() {
            touches.append(&mut self.cb_state.touches);
        }
        Ok(())
    }
}

/// Returns `true` when `present()` should return `FrameBusy`.
///
/// Only the single transition from video (`last_had_video = true`) to non-video
/// (`next_has_video = false`) bypasses `frame_pending`.
const fn should_drop_for_frame_busy(
    frame_pending: bool,
    last_had_video: bool,
    next_has_video: bool,
) -> bool {
    frame_pending && !(last_had_video && !next_has_video)
}

#[cfg(test)]
mod tests {
    use super::should_drop_for_frame_busy;

    #[test]
    fn frame_busy_bypass_only_applies_to_the_frame_that_withdraws_video() {
        let mut last_had_video = false;
        let frame_pending = true;

        // Normal UI frame while busy is dropped.
        assert!(should_drop_for_frame_busy(frame_pending, last_had_video, false));
        // Video frame while busy is dropped.
        assert!(should_drop_for_frame_busy(frame_pending, last_had_video, true));

        // After presenting video, another video frame while busy is still dropped.
        last_had_video = true;
        assert!(should_drop_for_frame_busy(frame_pending, last_had_video, true));

        // The single non-video frame that withdraws video bypasses `FrameBusy` and clears state.
        assert!(!should_drop_for_frame_busy(frame_pending, last_had_video, false));
        last_had_video = false;

        // Subsequent non-video frames while still covered/busy are dropped again.
        assert!(should_drop_for_frame_busy(frame_pending, last_had_video, false));
        // When no frame callback is pending, nothing is dropped.
        assert!(!should_drop_for_frame_busy(false, last_had_video, false));
    }
}
