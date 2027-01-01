//! Thin `unsafe` FFI bindings for the i.MX6 `libvpu.so.4` C library.
//!
//! Every struct size and field offset is checked at compile time against the head unit's
//! `libvpu.so.4` ABI. All `unsafe` code for VPU decoding is confined to this module; the
//! decoder state machine in [`super`] is 100% safe Rust talking through [`VpuOps`].

use std::ffi::c_int;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::sync::Arc;

pub const STD_AVC: i32 = 2;
pub const BS_MODE_PIC_END: i32 = 1;
pub const PS_SLICE_SAVE_SIZE: i32 = 0x0017_e800;

pub const RETCODE_SUCCESS: i32 = 0;
/// `vpu_DecClose` during a decode of the same instance.
pub const RETCODE_FRAME_NOT_COMPLETE: i32 = -6;

/// Opaque decoder instance handle returned by `vpu_DecOpen`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct DecHandle(pub usize);

impl DecHandle {
    pub const NULL: Self = Self(0);
    pub fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// DMA memory descriptor (`vpu_mem_desc`, 16 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VpuMemDesc {
    pub size: i32,
    pub phy_addr: u32,
    pub cpu_addr: u32,
    pub virt_uaddr: u32,
}

/// Parameters for `vpu_DecOpen` (`DecOpenParam`, 88 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DecOpenParam {
    pub bitstream_format: i32,
    pub bitstream_buffer: u32,
    pub _pad08: u32,
    pub bitstream_buffer_size: i32,
    pub qp_report: i32,
    pub mp4_deblk_enable: i32,
    pub reorder_enable: i32,
    pub chroma_interleave: i32,
    pub file_play_enable: i32,
    pub pic_width: i32,
    pub pic_height: i32,
    pub avc_extension: i32,
    pub dynamic_alloc_enable: i32,
    pub stream_start_byte_offset: i32,
    pub mjpg_thumbnail_dec_enable: i32,
    pub ps_save_buffer: u32,
    pub ps_save_buffer_size: i32,
    pub mp4_class: i32,
    pub map_type: i32,
    pub tiled2_linear_enable: i32,
    pub bitstream_mode: i32,
    pub jpg_line_buffer_mode: i32,
}

/// Stream header info returned by `vpu_DecGetInitialInfo` (`DecInitialInfo`, 208 bytes).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct DecInitialInfo {
    pub pic_width: i32,
    pub pic_height: i32,
    pub _pad08: u32,
    pub frame_rate_res: u32,
    pub frame_rate_div: u32,
    pub pic_crop_rect: [u32; 4],
    pub _pad24: [u32; 4],
    pub min_frame_buffer_count: i32,
    pub frame_buf_delay: i32,
    pub _pad3c: [u32; 8],
    pub interlace: i32,
    pub _pad60: [u32; 7],
    pub errorcode: i32,
    pub _tail: [u8; 208 - 0x80],
}

impl Default for DecInitialInfo {
    fn default() -> Self {
        Self {
            pic_width: 0,
            pic_height: 0,
            _pad08: 0,
            frame_rate_res: 0,
            frame_rate_div: 0,
            pic_crop_rect: [0; 4],
            _pad24: [0; 4],
            min_frame_buffer_count: 0,
            frame_buf_delay: 0,
            _pad3c: [0; 8],
            interlace: 0,
            _pad60: [0; 7],
            errorcode: 0,
            _tail: [0; 208 - 0x80],
        }
    }
}

/// Framebuffer descriptor passed to `vpu_DecRegisterFrameBuffer` (`FrameBuffer`, 28 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct FrameBuffer {
    pub stride_y: i32,
    pub stride_c: i32,
    pub my_index: i32,
    pub buf_y: u32,
    pub buf_cb: u32,
    pub buf_cr: u32,
    pub buf_mv_col: u32,
}

/// Writable auxiliary buffer info passed to `vpu_DecRegisterFrameBuffer` (`DecBufInfo`, 28 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DecBufInfo {
    pub slice_save_buffer: u32,
    pub slice_save_buffer_size: i32,
    pub vp8_mb_data_buf: u32,
    pub vp8_mb_data_buf_size: i32,
    pub max_dec_mb_x: i32,
    pub max_dec_mb_y: i32,
    pub max_dec_mb_num: i32,
}

/// Per-frame decode parameters passed to `vpu_DecStartOneFrame` (`DecParam`, 52 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DecParam {
    pub words: [u32; 13],
}

/// Per-frame output returned by `vpu_DecGetOutputInfo` (`DecOutputInfo`, 384 B >= 364 B ABI).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct DecOutputInfo {
    pub index_frame_display: i32,
    pub index_frame_decoded: i32,
    pub _pad08: u32,
    pub pic_type: i32,
    pub _pad10: [u32; 2],
    pub num_of_err_mbs: i32,
    pub _pad1c: [u32; 7],
    pub decoding_success: i32,
    pub _pad3c: [u32; 8],
    pub dec_pic_height: i32,
    pub dec_pic_width: i32,
    pub dec_pic_crop: [u32; 4],
    pub _tail: [u8; 384 - 0x74],
}

impl Default for DecOutputInfo {
    fn default() -> Self {
        Self {
            index_frame_display: -1,
            index_frame_decoded: -1,
            _pad08: 0,
            pic_type: 0,
            _pad10: [0; 2],
            num_of_err_mbs: 0,
            _pad1c: [0; 7],
            decoding_success: 0,
            _pad3c: [0; 8],
            dec_pic_height: 0,
            dec_pic_width: 0,
            dec_pic_crop: [0; 4],
            _tail: [0; 384 - 0x74],
        }
    }
}

// Compile-time ABI verification against the head unit's `libvpu.so.4`.
const _: () = {
    assert!(size_of::<VpuMemDesc>() == 0x10);
    assert!(offset_of!(VpuMemDesc, size) == 0x00);
    assert!(offset_of!(VpuMemDesc, phy_addr) == 0x04);
    assert!(offset_of!(VpuMemDesc, cpu_addr) == 0x08);
    assert!(offset_of!(VpuMemDesc, virt_uaddr) == 0x0c);

    assert!(size_of::<DecOpenParam>() == 0x58);
    assert!(offset_of!(DecOpenParam, bitstream_format) == 0x00);
    assert!(offset_of!(DecOpenParam, bitstream_buffer) == 0x04);
    assert!(offset_of!(DecOpenParam, bitstream_buffer_size) == 0x0c);
    assert!(offset_of!(DecOpenParam, reorder_enable) == 0x18);
    assert!(offset_of!(DecOpenParam, chroma_interleave) == 0x1c);
    assert!(offset_of!(DecOpenParam, pic_width) == 0x24);
    assert!(offset_of!(DecOpenParam, pic_height) == 0x28);
    assert!(offset_of!(DecOpenParam, ps_save_buffer) == 0x3c);
    assert!(offset_of!(DecOpenParam, ps_save_buffer_size) == 0x40);
    assert!(offset_of!(DecOpenParam, map_type) == 0x48);
    assert!(offset_of!(DecOpenParam, tiled2_linear_enable) == 0x4c);
    assert!(offset_of!(DecOpenParam, bitstream_mode) == 0x50);
    assert!(offset_of!(DecOpenParam, jpg_line_buffer_mode) == 0x54);

    assert!(size_of::<DecInitialInfo>() == 0xd0);
    assert!(offset_of!(DecInitialInfo, pic_width) == 0x00);
    assert!(offset_of!(DecInitialInfo, pic_height) == 0x04);
    assert!(offset_of!(DecInitialInfo, frame_rate_res) == 0x0c);
    assert!(offset_of!(DecInitialInfo, frame_rate_div) == 0x10);
    assert!(offset_of!(DecInitialInfo, pic_crop_rect) == 0x14);
    assert!(offset_of!(DecInitialInfo, min_frame_buffer_count) == 0x34);
    assert!(offset_of!(DecInitialInfo, frame_buf_delay) == 0x38);
    assert!(offset_of!(DecInitialInfo, interlace) == 0x5c);
    assert!(offset_of!(DecInitialInfo, errorcode) == 0x7c);

    assert!(size_of::<FrameBuffer>() == 0x1c);
    assert!(offset_of!(FrameBuffer, stride_y) == 0x00);
    assert!(offset_of!(FrameBuffer, stride_c) == 0x04);
    assert!(offset_of!(FrameBuffer, my_index) == 0x08);
    assert!(offset_of!(FrameBuffer, buf_y) == 0x0c);
    assert!(offset_of!(FrameBuffer, buf_cb) == 0x10);
    assert!(offset_of!(FrameBuffer, buf_cr) == 0x14);
    assert!(offset_of!(FrameBuffer, buf_mv_col) == 0x18);

    assert!(size_of::<DecBufInfo>() == 0x1c);
    assert!(offset_of!(DecBufInfo, slice_save_buffer) == 0x00);
    assert!(offset_of!(DecBufInfo, slice_save_buffer_size) == 0x04);
    assert!(offset_of!(DecBufInfo, max_dec_mb_x) == 0x10);
    assert!(offset_of!(DecBufInfo, max_dec_mb_y) == 0x14);
    assert!(offset_of!(DecBufInfo, max_dec_mb_num) == 0x18);

    assert!(size_of::<DecParam>() == 0x34);

    assert!(size_of::<DecOutputInfo>() == 0x180);
    assert!(size_of::<DecOutputInfo>() >= 0x16c);
    assert!(offset_of!(DecOutputInfo, index_frame_display) == 0x00);
    assert!(offset_of!(DecOutputInfo, index_frame_decoded) == 0x04);
    assert!(offset_of!(DecOutputInfo, pic_type) == 0x0c);
    assert!(offset_of!(DecOutputInfo, num_of_err_mbs) == 0x18);
    assert!(offset_of!(DecOutputInfo, decoding_success) == 0x38);
    assert!(offset_of!(DecOutputInfo, dec_pic_height) == 0x5c);
    assert!(offset_of!(DecOutputInfo, dec_pic_width) == 0x60);
    assert!(offset_of!(DecOutputInfo, dec_pic_crop) == 0x64);
};

/// Runs `handler` when the process ends by `exit`, as it does after `main` and after a panic.
/// Returns `false` if that can't be arranged.
pub fn at_exit(handler: extern "C" fn()) -> bool {
    unsafe extern "C" {
        fn atexit(handler: extern "C" fn()) -> c_int;
    }
    // SAFETY: the C library's prototype; `handler` is a function of the program itself, so it is
    // still there at the end of the process.
    unsafe { atexit(handler) == 0 }
}

/// C's `exit`: `std::process::exit` leaves out the exit handlers on Windows.
#[cfg(test)]
pub fn exit_for_test(code: c_int) -> ! {
    unsafe extern "C" {
        fn exit(code: c_int) -> !;
    }
    // SAFETY: the C library's prototype; no other thread ends the process at the same time.
    unsafe { exit(code) }
}

/// Safe abstraction over `libvpu.so.4` so [`super::VpuDecoder`] can be unit-tested on any host.
pub trait VpuOps: Send {
    fn is_device_busy(&self) -> bool;
    fn block_term_signals(&self);

    fn vpu_init(&self) -> i32;
    fn vpu_uninit(&self);
    fn io_get_phy_mem(&self, desc: &mut VpuMemDesc) -> i32;
    fn io_get_virt_mem(&self, desc: &mut VpuMemDesc) -> i32;
    fn io_free_virt_mem(&self, desc: &mut VpuMemDesc) -> i32;
    fn io_free_phy_mem(&self, desc: &mut VpuMemDesc) -> i32;

    fn dec_open(&self, param: &DecOpenParam) -> Result<DecHandle, i32>;
    fn dec_close(&self, handle: DecHandle) -> i32;
    fn dec_set_esc_seq_init(&self, handle: DecHandle, escape: i32) -> i32;
    fn dec_get_initial_info(&self, handle: DecHandle, info: &mut DecInitialInfo) -> i32;
    fn dec_register_frame_buffer(
        &self,
        handle: DecHandle,
        fbs: &mut [FrameBuffer],
        stride: i32,
        buf_info: &mut DecBufInfo,
    ) -> i32;
    fn dec_get_bitstream_buffer(&self, handle: DecHandle) -> Result<(u32, u32, u32), i32>;
    fn dec_update_bitstream_buffer(&self, handle: DecHandle, size: i32) -> i32;
    fn dec_start_one_frame(&self, handle: DecHandle, param: &DecParam) -> i32;
    fn wait_for_int(&self, timeout_ms: i32) -> i32;
    fn is_busy(&self) -> i32;
    fn dec_get_output_info(&self, handle: DecHandle, info: &mut DecOutputInfo) -> i32;
    fn dec_clr_disp_flag(&self, handle: DecHandle, index: i32) -> i32;
    fn dec_bit_buffer_flush(&self, handle: DecHandle) -> i32;
    fn sw_reset(&self, handle: DecHandle, index: i32) -> i32;

    /// Copies `src` into a mapped DMA buffer at `offset` bytes from `desc.virt_uaddr`.
    fn write_dma(&self, desc: &VpuMemDesc, offset: usize, src: &[u8]) -> bool;
    /// Copies `len` bytes out of a mapped DMA buffer starting at `offset`.
    fn read_dma(&self, desc: &VpuMemDesc, offset: usize, len: usize) -> Option<Arc<[u8]>>;
}

/// Real `dlopen("libvpu.so.4")` backend on Linux glibc builds.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub struct LibVpu {
    lib: *mut c_void,
    fn_init: unsafe extern "C" fn(*mut c_void) -> i32,
    fn_uninit: unsafe extern "C" fn(),
    fn_get_phy_mem: unsafe extern "C" fn(*mut VpuMemDesc) -> i32,
    fn_get_virt_mem: unsafe extern "C" fn(*mut VpuMemDesc) -> i32,
    fn_free_virt_mem: unsafe extern "C" fn(*mut VpuMemDesc) -> i32,
    fn_free_phy_mem: unsafe extern "C" fn(*mut VpuMemDesc) -> i32,
    fn_dec_open: unsafe extern "C" fn(*mut *mut c_void, *const DecOpenParam) -> i32,
    fn_dec_close: unsafe extern "C" fn(*mut c_void) -> i32,
    fn_dec_set_esc_seq_init: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    fn_dec_get_initial_info: unsafe extern "C" fn(*mut c_void, *mut DecInitialInfo) -> i32,
    fn_dec_register_fb:
        unsafe extern "C" fn(*mut c_void, *mut FrameBuffer, i32, i32, *mut DecBufInfo) -> i32,
    fn_dec_get_bs: unsafe extern "C" fn(*mut c_void, *mut u32, *mut u32, *mut u32) -> i32,
    fn_dec_update_bs: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    fn_dec_start_one: unsafe extern "C" fn(*mut c_void, *const DecParam) -> i32,
    fn_wait_for_int: unsafe extern "C" fn(i32) -> i32,
    fn_is_busy: unsafe extern "C" fn() -> i32,
    fn_dec_get_out: unsafe extern "C" fn(*mut c_void, *mut DecOutputInfo) -> i32,
    fn_dec_clr_disp: unsafe extern "C" fn(*mut c_void, i32) -> i32,
    fn_dec_flush: unsafe extern "C" fn(*mut c_void) -> i32,
    fn_sw_reset: unsafe extern "C" fn(*mut c_void, i32) -> i32,
}

// SAFETY: `LibVpu` is moved once to the single playback/decode thread and never shared concurrently.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe impl Send for LibVpu {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl LibVpu {
    pub fn load() -> Result<Self, String> {
        unsafe fn sym<T>(lib: *mut c_void, name: &[u8]) -> Result<T, String> {
            // SAFETY: `lib` is a valid `dlopen` handle and `name` is NUL-terminated.
            let ptr = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
            if ptr.is_null() {
                let s = std::str::from_utf8(&name[..name.len().saturating_sub(1)]).unwrap_or("?");
                return Err(format!("missing symbol {s} in libvpu.so.4"));
            }
            // SAFETY: `T` is a C function pointer matching the resolved `libvpu.so.4` ABI.
            Ok(unsafe { std::mem::transmute_copy(&ptr) })
        }

        // SAFETY: `c"libvpu.so.4"` is a valid NUL-terminated SONAME string.
        let lib =
            unsafe { libc::dlopen(c"libvpu.so.4".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            // SAFETY: `dlerror` returns NULL or a valid NUL-terminated static/thread string.
            let err = unsafe {
                let p = libc::dlerror();
                if p.is_null() {
                    "dlopen returned null".into()
                } else {
                    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            return Err(format!("cannot load libvpu.so.4: {err}"));
        }

        let loaded = (|| -> Result<Self, String> {
            // SAFETY: `lib` is a valid `dlopen` handle; each symbol name matches its `libvpu.so.4`
            // C prototype checked by the compile-time layout assertions above.
            unsafe {
                Ok(Self {
                    lib,
                    fn_init: sym(lib, b"vpu_Init\0")?,
                    fn_uninit: sym(lib, b"vpu_UnInit\0")?,
                    fn_get_phy_mem: sym(lib, b"IOGetPhyMem\0")?,
                    fn_get_virt_mem: sym(lib, b"IOGetVirtMem\0")?,
                    fn_free_virt_mem: sym(lib, b"IOFreeVirtMem\0")?,
                    fn_free_phy_mem: sym(lib, b"IOFreePhyMem\0")?,
                    fn_dec_open: sym(lib, b"vpu_DecOpen\0")?,
                    fn_dec_close: sym(lib, b"vpu_DecClose\0")?,
                    fn_dec_set_esc_seq_init: sym(lib, b"vpu_DecSetEscSeqInit\0")?,
                    fn_dec_get_initial_info: sym(lib, b"vpu_DecGetInitialInfo\0")?,
                    fn_dec_register_fb: sym(lib, b"vpu_DecRegisterFrameBuffer\0")?,
                    fn_dec_get_bs: sym(lib, b"vpu_DecGetBitstreamBuffer\0")?,
                    fn_dec_update_bs: sym(lib, b"vpu_DecUpdateBitstreamBuffer\0")?,
                    fn_dec_start_one: sym(lib, b"vpu_DecStartOneFrame\0")?,
                    fn_wait_for_int: sym(lib, b"vpu_WaitForInt\0")?,
                    fn_is_busy: sym(lib, b"vpu_IsBusy\0")?,
                    fn_dec_get_out: sym(lib, b"vpu_DecGetOutputInfo\0")?,
                    fn_dec_clr_disp: sym(lib, b"vpu_DecClrDispFlag\0")?,
                    fn_dec_flush: sym(lib, b"vpu_DecBitBufferFlush\0")?,
                    fn_sw_reset: sym(lib, b"vpu_SWReset\0")?,
                })
            }
        })();

        if loaded.is_err() {
            // SAFETY: `lib` was opened above and no symbols escaped.
            unsafe { libc::dlclose(lib) };
        }
        loaded
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Drop for LibVpu {
    fn drop(&mut self) {
        if !self.lib.is_null() {
            // SAFETY: `self.lib` is owned by `LibVpu`; `VpuDecoder::drop` runs before field drops.
            unsafe { libc::dlclose(self.lib) };
            self.lib = std::ptr::null_mut();
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl VpuOps for LibVpu {
    fn is_device_busy(&self) -> bool {
        super::is_mxc_vpu_busy_in(
            std::path::Path::new("/dev/mxc_vpu"),
            std::path::Path::new("/proc"),
            std::process::id(),
        )
    }

    fn block_term_signals(&self) {
        // SAFETY: `sigset_t` is initialized via `sigemptyset`/`sigaddset` before `pthread_sigmask`.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigaddset(&mut set, libc::SIGHUP);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
    }

    fn vpu_init(&self) -> i32 {
        // SAFETY: `fn_init` is resolved from `libvpu.so.4`; NULL requests default init params.
        unsafe { (self.fn_init)(std::ptr::null_mut()) }
    }

    fn vpu_uninit(&self) {
        // SAFETY: `fn_uninit` is called only after `vpu_Init` succeeded.
        unsafe { (self.fn_uninit)() }
    }

    fn io_get_phy_mem(&self, desc: &mut VpuMemDesc) -> i32 {
        // SAFETY: `desc` is a valid `#[repr(C)]` `VpuMemDesc` pointer for the call duration.
        unsafe { (self.fn_get_phy_mem)(desc) }
    }

    fn io_get_virt_mem(&self, desc: &mut VpuMemDesc) -> i32 {
        // SAFETY: `desc` holds a physical allocation returned by `IOGetPhyMem`.
        unsafe { (self.fn_get_virt_mem)(desc) }
    }

    fn io_free_virt_mem(&self, desc: &mut VpuMemDesc) -> i32 {
        // SAFETY: `desc` holds a virtual mapping returned by `IOGetVirtMem`.
        unsafe { (self.fn_free_virt_mem)(desc) }
    }

    fn io_free_phy_mem(&self, desc: &mut VpuMemDesc) -> i32 {
        // SAFETY: `desc` holds a physical allocation returned by `IOGetPhyMem`.
        unsafe { (self.fn_free_phy_mem)(desc) }
    }

    fn dec_open(&self, param: &DecOpenParam) -> Result<DecHandle, i32> {
        let mut h: *mut c_void = std::ptr::null_mut();
        // SAFETY: `param` matches the 88-byte `DecOpenParam` ABI and `h` receives the handle.
        let rc = unsafe { (self.fn_dec_open)(&mut h, param) };
        if rc == RETCODE_SUCCESS && !h.is_null() {
            Ok(DecHandle(h as usize))
        } else {
            Err(if rc == RETCODE_SUCCESS { -1 } else { rc })
        }
    }

    fn dec_close(&self, handle: DecHandle) -> i32 {
        // SAFETY: `handle` is an open decoder handle returned by `vpu_DecOpen`.
        unsafe { (self.fn_dec_close)(handle.0 as *mut c_void) }
    }

    fn dec_set_esc_seq_init(&self, handle: DecHandle, escape: i32) -> i32 {
        // SAFETY: `handle` is an open decoder handle returned by `vpu_DecOpen`.
        unsafe { (self.fn_dec_set_esc_seq_init)(handle.0 as *mut c_void, escape) }
    }

    fn dec_get_initial_info(&self, handle: DecHandle, info: &mut DecInitialInfo) -> i32 {
        // SAFETY: `handle` is open and `info` matches the 208-byte `DecInitialInfo` ABI.
        unsafe { (self.fn_dec_get_initial_info)(handle.0 as *mut c_void, info) }
    }

    fn dec_register_frame_buffer(
        &self,
        handle: DecHandle,
        fbs: &mut [FrameBuffer],
        stride: i32,
        buf_info: &mut DecBufInfo,
    ) -> i32 {
        // SAFETY: `handle` is open, `fbs` has `fbs.len()` valid `FrameBuffer`s, and `buf_info`
        // matches the 28-byte `DecBufInfo` ABI.
        unsafe {
            (self.fn_dec_register_fb)(
                handle.0 as *mut c_void,
                fbs.as_mut_ptr(),
                fbs.len() as i32,
                stride,
                buf_info,
            )
        }
    }

    fn dec_get_bitstream_buffer(&self, handle: DecHandle) -> Result<(u32, u32, u32), i32> {
        let (mut rd, mut wr, mut space) = (0u32, 0u32, 0u32);
        // SAFETY: `handle` is open and out-pointers are valid for the call duration.
        let rc =
            unsafe { (self.fn_dec_get_bs)(handle.0 as *mut c_void, &mut rd, &mut wr, &mut space) };
        if rc == RETCODE_SUCCESS { Ok((rd, wr, space)) } else { Err(rc) }
    }

    fn dec_update_bitstream_buffer(&self, handle: DecHandle, size: i32) -> i32 {
        // SAFETY: `handle` is open and `size` is `0` (EOS) or within available bitstream space.
        unsafe { (self.fn_dec_update_bs)(handle.0 as *mut c_void, size) }
    }

    fn dec_start_one_frame(&self, handle: DecHandle, param: &DecParam) -> i32 {
        // SAFETY: `handle` is open and `param` matches the 52-byte `DecParam` ABI.
        unsafe { (self.fn_dec_start_one)(handle.0 as *mut c_void, param) }
    }

    fn wait_for_int(&self, timeout_ms: i32) -> i32 {
        // SAFETY: `fn_wait_for_int` is resolved from `libvpu.so.4` and `vpu_Init` succeeded.
        unsafe { (self.fn_wait_for_int)(timeout_ms) }
    }

    fn is_busy(&self) -> i32 {
        // SAFETY: `fn_is_busy` is resolved from `libvpu.so.4` and `vpu_Init` succeeded.
        unsafe { (self.fn_is_busy)() }
    }

    fn dec_get_output_info(&self, handle: DecHandle, info: &mut DecOutputInfo) -> i32 {
        // SAFETY: `handle` is open and `info` has room for the 364 bytes that the library
        // writes.
        unsafe { (self.fn_dec_get_out)(handle.0 as *mut c_void, info) }
    }

    fn dec_clr_disp_flag(&self, handle: DecHandle, index: i32) -> i32 {
        // SAFETY: `handle` is open and `index` is a valid registered framebuffer slot.
        unsafe { (self.fn_dec_clr_disp)(handle.0 as *mut c_void, index) }
    }

    fn dec_bit_buffer_flush(&self, handle: DecHandle) -> i32 {
        // SAFETY: `handle` is open and idle.
        unsafe { (self.fn_dec_flush)(handle.0 as *mut c_void) }
    }

    fn sw_reset(&self, handle: DecHandle, index: i32) -> i32 {
        // SAFETY: `handle` is open; `vpu_SWReset` resets the hung VPU core.
        unsafe { (self.fn_sw_reset)(handle.0 as *mut c_void, index) }
    }

    fn write_dma(&self, desc: &VpuMemDesc, offset: usize, src: &[u8]) -> bool {
        let cap = desc.size.max(0) as usize;
        let Some(end) = offset.checked_add(src.len()) else { return false };
        if desc.virt_uaddr == 0 || end > cap {
            return false;
        }
        let dst = (desc.virt_uaddr as usize).wrapping_add(offset) as *mut u8;
        // SAFETY: `desc.virt_uaddr` is a mapped DMA buffer of length `cap >= end`, non-overlapping
        // with `src` (Rust slice in heap/stack memory).
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) };
        true
    }

    fn read_dma(&self, desc: &VpuMemDesc, offset: usize, len: usize) -> Option<Arc<[u8]>> {
        let cap = desc.size.max(0) as usize;
        if desc.virt_uaddr == 0 || offset.checked_add(len)? > cap {
            return None;
        }
        let src = (desc.virt_uaddr as usize).wrapping_add(offset) as *const u8;
        // SAFETY: `desc.virt_uaddr` is a mapped DMA buffer of `cap >= offset + len` bytes. The chip
        // doesn't write to it meanwhile: it isn't decoding, and the picture is still on display.
        Some(Arc::from(unsafe { std::slice::from_raw_parts(src, len) }))
    }
}
