//! OpenGL ES 2.0 renderer backed by `femtovg`.
//!
//! Kept crate-private: applications on the unit draw through [`crate::top_screen::TopScreen`],
//! while internal tests instantiate `GlesRenderer` directly to compare CPU and GLES2 output.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_uint, c_void};

const GL_FRAMEBUFFER: c_uint = 0x8d40;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8cd5;

type FnGlCheckFramebufferStatus = unsafe extern "system" fn(c_uint) -> c_uint;

use femtovg::imgref::ImgRef;
use femtovg::renderer::OpenGl;
use femtovg::rgb::RGBA8;
use femtovg::{
    Canvas as VgCanvas, Color as VgColor, ImageFlags, ImageId, LineCap, LineJoin, Paint as VgPaint,
    Path as VgPath, PixelFormat, RenderTarget,
};

use crate::canvas::{Canvas, Command};
use crate::font;
use crate::image::{Frame, Image};
use crate::shape::{self, PathVerb};
use crate::types::{Color, DrawError};

/// Maximum number of GPU textures cached simultaneously to bound GPU memory usage.
const MAX_CACHED_IMAGES: usize = 64;

/// Hardware-accelerated 2D renderer powered by `femtovg` on OpenGL ES 2.0.
pub(crate) struct GlesRenderer {
    vg: VgCanvas<OpenGl>,
    check_fbo_status: FnGlCheckFramebufferStatus,
    images: HashMap<u64, ImageId>,
    stills: HashMap<(usize, u32, u32), ImageId>,
    /// Offscreen render target (with guaranteed 8-bit stencil buffer) blitted to Screen.
    /// Needed because `WM_EGLCreateBGSurface` creates a 0-stencil default framebuffer.
    target_fbo: Option<(u32, u32, ImageId)>,
}

impl GlesRenderer {
    /// Creates a new `femtovg` OpenGL ES 2.0 renderer bound to the current EGL/GL context.
    ///
    /// # Safety
    /// A valid OpenGL ES 2.0 context must be current on the calling thread and remain current
    /// whenever this renderer is used or dropped.
    pub(crate) unsafe fn new<F>(mut load_fn: F) -> Result<Self, DrawError>
    where
        F: FnMut(&CStr) -> *const c_void,
    {
        let check_ptr = load_fn(c"glCheckFramebufferStatus");
        if check_ptr.is_null() {
            return Err(DrawError::Renderer(
                "missing OpenGL ES 2.0 symbol glCheckFramebufferStatus".into(),
            ));
        }
        // SAFETY: `glCheckFramebufferStatus` has the standard OpenGL ES 2.0 signature
        // `GLenum glCheckFramebufferStatus(GLenum target)`.
        let check_fbo_status =
            unsafe { std::mem::transmute::<*const c_void, FnGlCheckFramebufferStatus>(check_ptr) };
        // SAFETY: Caller guarantees a valid current OpenGL ES 2.0 context on this thread.
        let renderer = unsafe { OpenGl::new_from_function_cstr(load_fn) }
            .map_err(|e| DrawError::Renderer(e.to_string()))?;
        let vg = VgCanvas::new(renderer).map_err(|e| DrawError::Renderer(e.to_string()))?;
        Ok(Self {
            vg,
            check_fbo_status,
            images: HashMap::new(),
            stills: HashMap::new(),
            target_fbo: None,
        })
    }

    /// Renders `canvas` into the currently bound framebuffer of `surface_size` pixels.
    pub(crate) fn render(
        &mut self,
        canvas: &Canvas,
        surface_size: (u32, u32),
    ) -> Result<(), DrawError> {
        let (surf_w, surf_h) = surface_size;
        let (cw, ch) = canvas.pixel_size();
        if surf_w == 0 || surf_h == 0 || cw == 0 || ch == 0 {
            return Err(DrawError::InvalidSize { width: cw, height: ch });
        }

        // Pre-populate any `still(fn)` textures before beginning the screen pass so we never
        // switch render targets mid-frame.
        for cmd in canvas.commands() {
            if let Command::Still(still_fn) = *cmd {
                self.ensure_still(still_fn.key(), cw, ch, still_fn.0)?;
            }
        }

        // Render into a cached FBO of `(cw, ch)` so concave fills and outlined glyphs always have
        // a stencil buffer (even when the EGL default framebuffer has 0 stencil bits).
        let fbo_id = self.ensure_target_fbo(cw, ch)?;
        self.vg.set_size(cw, ch, 1.0);
        self.vg.set_render_target(RenderTarget::Image(fbo_id));
        self.vg.reset_transform();
        self.vg.reset_scissor();
        self.vg.clear_rect(0, 0, cw, ch, VgColor::rgb(0, 0, 0));
        self.replay_commands(canvas, (cw, ch))?;
        self.vg.flush();

        // Blit the finished picture to the screen framebuffer with antialiasing off (exact 1:1
        // pixel copy with no fringe blending).
        self.vg.set_size(surf_w, surf_h, 1.0);
        self.vg.set_render_target(RenderTarget::Screen);
        self.vg.reset_transform();
        self.vg.reset_scissor();
        self.vg.clear_rect(0, 0, surf_w, surf_h, VgColor::rgb(0, 0, 0));
        let mut quad = VgPath::new();
        quad.rect(0.0, 0.0, cw as f32, ch as f32);
        let mut paint = VgPaint::image(fbo_id, 0.0, 0.0, cw as f32, ch as f32, 0.0, 1.0);
        paint.set_anti_alias(false);
        self.vg.fill_path(&quad, &paint);
        self.vg.flush();
        Ok(())
    }

    /// Reads back the current framebuffer into a [`Frame`] for visual comparison tests.
    #[cfg(any(test, feature = "cpu"))]
    #[allow(dead_code)]
    pub(crate) fn screenshot(&mut self) -> Result<Frame, DrawError> {
        let img = self.vg.screenshot().map_err(|e| DrawError::Renderer(e.to_string()))?;
        let mut pixels = Vec::with_capacity(img.buf().len() * 4);
        for px in img.buf() {
            pixels.extend_from_slice(&[px.r, px.g, px.b, px.a]);
        }
        Frame::new(img.width() as u32, img.height() as u32, pixels)
    }

    fn replay_commands(&mut self, canvas: &Canvas, canvas_px: (u32, u32)) -> Result<(), DrawError> {
        for cmd in canvas.commands() {
            match *cmd {
                Command::PushTransform { dx, dy, degrees } => {
                    self.vg.save();
                    self.vg.translate(dx, dy);
                    self.vg.rotate(degrees.to_radians());
                }
                Command::PopTransform => {
                    self.vg.restore();
                }
                Command::Fill { shape: stored, color } => {
                    let mut vg_path = VgPath::new();
                    shape::emit_shape(stored, canvas.points(), true, |v| {
                        push_verb(&mut vg_path, v)
                    });
                    self.vg.fill_path(&vg_path, &VgPaint::color(to_vg_color(color)));
                }
                Command::Stroke { shape: stored, width, color } => {
                    let mut vg_path = VgPath::new();
                    shape::emit_shape(stored, canvas.points(), false, |v| {
                        push_verb(&mut vg_path, v)
                    });
                    let mut paint = VgPaint::color(to_vg_color(color));
                    paint.set_line_width(width);
                    paint.set_line_cap(LineCap::Round);
                    paint.set_line_join(LineJoin::Round);
                    self.vg.stroke_path(&vg_path, &paint);
                }
                Command::Text { text_start, text_len, at, style } => {
                    let text = canvas.text_slice(text_start, text_len);
                    let mut vg_path = VgPath::new();
                    font::emit_text(text, at, style, |v| push_verb(&mut vg_path, v));
                    self.vg.fill_path(&vg_path, &VgPaint::color(to_vg_color(style.color)));
                }
                Command::Image { ref image, at, size } => {
                    let img_id = self.ensure_image(image, canvas)?;
                    let mut vg_path = VgPath::new();
                    vg_path.rect(at.0, at.1, size.0, size.1);
                    let paint = VgPaint::image(img_id, at.0, at.1, size.0, size.1, 0.0, 1.0);
                    self.vg.fill_path(&vg_path, &paint);
                }
                Command::Still(still_fn) => {
                    if let Some(&img_id) =
                        self.stills.get(&(still_fn.key(), canvas_px.0, canvas_px.1))
                    {
                        let w = canvas_px.0 as f32;
                        let h = canvas_px.1 as f32;
                        self.vg.save();
                        self.vg.reset_transform();
                        let mut vg_path = VgPath::new();
                        vg_path.rect(0.0, 0.0, w, h);
                        let mut paint = VgPaint::image(img_id, 0.0, 0.0, w, h, 0.0, 1.0);
                        paint.set_anti_alias(false);
                        self.vg.fill_path(&vg_path, &paint);
                        self.vg.restore();
                    }
                }
            }
        }
        Ok(())
    }

    fn ensure_target_fbo(&mut self, width: u32, height: u32) -> Result<ImageId, DrawError> {
        if let Some((w, h, id)) = self.target_fbo {
            if w == width && h == height {
                return Ok(id);
            }
            self.vg.delete_image(id);
            self.target_fbo = None;
        }
        let id = self
            .vg
            .create_image_empty(
                width as usize,
                height as usize,
                PixelFormat::Rgba8,
                ImageFlags::PREMULTIPLIED | ImageFlags::FLIP_Y,
            )
            .map_err(|e| DrawError::Renderer(e.to_string()))?;
        // Bind once and verify FBO completeness so an unsupported driver format fails loudly
        // instead of silently rendering blank frames (`femtovg` ignores incomplete FBOs).
        self.vg.set_size(width, height, 1.0);
        self.vg.set_render_target(RenderTarget::Image(id));
        self.vg.flush();
        // SAFETY: Valid GLES2 context is current and `RenderTarget::Image(id)` is bound.
        let status = unsafe { (self.check_fbo_status)(GL_FRAMEBUFFER) };
        self.vg.set_render_target(RenderTarget::Screen);
        if status != GL_FRAMEBUFFER_COMPLETE {
            self.vg.delete_image(id);
            return Err(DrawError::Renderer(format!(
                "offscreen render target {width}x{height} incomplete (GL status 0x{status:04x})"
            )));
        }
        self.target_fbo = Some((width, height, id));
        Ok(id)
    }

    fn ensure_still(
        &mut self,
        key: usize,
        width: u32,
        height: u32,
        draw: fn(&mut Canvas),
    ) -> Result<ImageId, DrawError> {
        let cache_key = (key, width, height);
        if let Some(&id) = self.stills.get(&cache_key) {
            return Ok(id);
        }

        // Drop cached stills from other canvas sizes; the number of `fn`s at one size is bounded
        // by the program itself.
        let other_sizes: Vec<_> =
            self.stills.keys().copied().filter(|&(_, w, h)| w != width || h != height).collect();
        for k in other_sizes {
            if let Some(id) = self.stills.remove(&k) {
                self.vg.delete_image(id);
            }
        }

        let mut sub = Canvas::new(width, height);
        draw(&mut sub);
        // Pre-populate any nested `still(fn)` textures before binding this still's render target.
        for cmd in sub.commands() {
            if let Command::Still(nested) = *cmd {
                self.ensure_still(nested.key(), width, height, nested.0)?;
            }
        }

        let img_id = self
            .vg
            .create_image_empty(
                width as usize,
                height as usize,
                PixelFormat::Rgba8,
                ImageFlags::PREMULTIPLIED | ImageFlags::FLIP_Y,
            )
            .map_err(|e| DrawError::Renderer(e.to_string()))?;

        self.vg.set_size(width, height, 1.0);
        self.vg.set_render_target(RenderTarget::Image(img_id));
        self.vg.reset_transform();
        self.vg.clear_rect(0, 0, width, height, VgColor::rgba(0, 0, 0, 0));
        self.replay_commands(&sub, (width, height))?;
        self.vg.flush();
        self.vg.set_render_target(RenderTarget::Screen);

        self.stills.insert(cache_key, img_id);
        Ok(img_id)
    }

    fn ensure_image(&mut self, image: &Image, canvas: &Canvas) -> Result<ImageId, DrawError> {
        if let Some(&id) = self.images.get(&image.id()) {
            return Ok(id);
        }
        if self.images.len() >= MAX_CACHED_IMAGES {
            // Evict only images not referenced by the current picture.
            let used_images: HashSet<u64> = canvas
                .commands()
                .iter()
                .filter_map(|c| match c {
                    Command::Image { image, .. } => Some(image.id()),
                    _ => None,
                })
                .collect();
            let stale: Vec<_> =
                self.images.keys().copied().filter(|k| !used_images.contains(k)).collect();
            for k in stale {
                if let Some(id) = self.images.remove(&k) {
                    self.vg.delete_image(id);
                }
            }
        }
        let (width, height) = image.size();
        let pixels: Vec<RGBA8> = image
            .premul_rgba()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| RGBA8::new(c[0], c[1], c[2], c[3]))
            .collect();
        let src = ImgRef::new(&pixels, width as usize, height as usize);
        let id = self
            .vg
            .create_image(src, ImageFlags::PREMULTIPLIED)
            .map_err(|e| DrawError::Renderer(e.to_string()))?;
        self.images.insert(image.id(), id);
        Ok(id)
    }
}

impl Drop for GlesRenderer {
    fn drop(&mut self) {
        for (_, id) in self.images.drain() {
            self.vg.delete_image(id);
        }
        for (_, id) in self.stills.drain() {
            self.vg.delete_image(id);
        }
        if let Some((_, _, id)) = self.target_fbo.take() {
            self.vg.delete_image(id);
        }
    }
}

fn to_vg_color(c: Color) -> VgColor {
    VgColor::rgba(c.r, c.g, c.b, c.a)
}

fn push_verb(vg: &mut VgPath, verb: PathVerb) {
    match verb {
        PathVerb::MoveTo(x, y) => vg.move_to(x, y),
        PathVerb::LineTo(x, y) => vg.line_to(x, y),
        PathVerb::QuadTo(cx, cy, x, y) => vg.quad_to(cx, cy, x, y),
        PathVerb::CubicTo(c1x, c1y, c2x, c2y, x, y) => vg.bezier_to(c1x, c1y, c2x, c2y, x, y),
        PathVerb::Close => vg.close(),
    }
}

#[cfg(all(test, feature = "cpu", windows))]
mod angle_tests {
    use std::ffi::{CString, c_char, c_int, c_uint, c_void};
    use std::path::PathBuf;

    use super::GlesRenderer;
    use crate::{Align, Canvas, Color, CpuRenderer, Image, Picture, Shape, TextStyle};

    const WHITE: Color = Color::rgb(0xff_ff_ff);

    fn static_dial(c: &mut Canvas) {
        let (w, h) = c.size();
        c.fill(Shape::rectangle((0.0, 0.0), (w, h), 0.0), Color::rgb(0x12161e));
        c.fill(Shape::rectangle((20.0, 20.0), (190.0, 100.0), 16.0), Color::rgb(0x1e3252));
        c.stroke(Shape::arc((300.0, 125.0), 62.0, 135.0, 270.0), 12.0, Color::rgb(0x2c3648));
    }

    #[test]
    #[ignore = "requires NAC_DRAW_TEST_EGL_DIR with ANGLE libEGL.dll and libGLESv2.dll"]
    fn cpu_and_gles2_renderers_match_via_angle() {
        let dir = std::env::var_os("NAC_DRAW_TEST_EGL_DIR")
            .expect("set NAC_DRAW_TEST_EGL_DIR to the folder containing libEGL.dll/libGLESv2.dll");
        let dir = PathBuf::from(dir);
        let dir_c = CString::new(dir.to_string_lossy().as_ref()).expect("dir");
        let egl_path =
            CString::new(dir.join("libEGL.dll").to_string_lossy().as_ref()).expect("path");
        let gles_path =
            CString::new(dir.join("libGLESv2.dll").to_string_lossy().as_ref()).expect("path");

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetDllDirectoryA(path: *const c_char) -> c_int;
            fn LoadLibraryA(name: *const c_char) -> *mut c_void;
            fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *const c_void;
            fn FreeLibrary(module: *mut c_void) -> c_int;
        }

        const EGL_SURFACE_TYPE: c_int = 0x3033;
        const EGL_PBUFFER_BIT: c_int = 0x0001;
        const EGL_RED_SIZE: c_int = 0x3024;
        const EGL_GREEN_SIZE: c_int = 0x3023;
        const EGL_BLUE_SIZE: c_int = 0x3022;
        const EGL_ALPHA_SIZE: c_int = 0x3021;
        const EGL_RENDERABLE_TYPE: c_int = 0x3040;
        const EGL_OPENGL_ES2_BIT: c_int = 0x0004;
        const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
        const EGL_WIDTH: c_int = 0x3057;
        const EGL_HEIGHT: c_int = 0x3056;
        const EGL_NONE: c_int = 0x3038;

        // SAFETY: Test-only Win32 ANGLE pbuffer setup.
        unsafe {
            SetDllDirectoryA(dir_c.as_ptr());
            let egl_mod = LoadLibraryA(egl_path.as_ptr());
            assert!(!egl_mod.is_null(), "failed to load libEGL.dll");
            let gles_mod = LoadLibraryA(gles_path.as_ptr());
            assert!(!gles_mod.is_null(), "failed to load libGLESv2.dll");

            macro_rules! load_egl {
                ($name:literal, $ty:ty) => {{
                    let p = GetProcAddress(egl_mod, $name.as_ptr() as *const c_char);
                    assert!(!p.is_null(), "missing EGL symbol {}", $name);
                    std::mem::transmute::<*const c_void, $ty>(p)
                }};
            }

            let egl_get_display =
                load_egl!("eglGetDisplay\0", extern "system" fn(*mut c_void) -> *mut c_void);
            let egl_initialize = load_egl!(
                "eglInitialize\0",
                extern "system" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint
            );
            let egl_choose_config = load_egl!(
                "eglChooseConfig\0",
                extern "system" fn(
                    *mut c_void,
                    *const c_int,
                    *mut *mut c_void,
                    c_int,
                    *mut c_int,
                ) -> c_uint
            );
            let egl_create_pbuffer = load_egl!(
                "eglCreatePbufferSurface\0",
                extern "system" fn(*mut c_void, *mut c_void, *const c_int) -> *mut c_void
            );
            let egl_create_context = load_egl!(
                "eglCreateContext\0",
                extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    *mut c_void,
                    *const c_int,
                ) -> *mut c_void
            );
            let egl_make_current = load_egl!(
                "eglMakeCurrent\0",
                extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_uint
            );
            let egl_get_proc = load_egl!(
                "eglGetProcAddress\0",
                extern "system" fn(*const c_char) -> *const c_void
            );
            let egl_terminate =
                load_egl!("eglTerminate\0", extern "system" fn(*mut c_void) -> c_uint);

            let (w, h) = (400u32, 260u32);
            let display = egl_get_display(std::ptr::null_mut());
            let mut major = 0;
            let mut minor = 0;
            assert_eq!(egl_initialize(display, &mut major, &mut minor), 1);

            // Deliberately request 0 stencil bits to verify our FBO stencil path!
            let cfg_attrs = [
                EGL_SURFACE_TYPE,
                EGL_PBUFFER_BIT,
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
            let mut cfg = std::ptr::null_mut();
            let mut num_cfg = 0;
            assert_eq!(
                egl_choose_config(display, cfg_attrs.as_ptr(), &mut cfg, 1, &mut num_cfg),
                1
            );
            let pb_attrs = [EGL_WIDTH, w as c_int, EGL_HEIGHT, h as c_int, EGL_NONE];
            let surface = egl_create_pbuffer(display, cfg, pb_attrs.as_ptr());
            let ctx_attrs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let ctx = egl_create_context(display, cfg, std::ptr::null_mut(), ctx_attrs.as_ptr());
            assert_eq!(egl_make_current(display, surface, surface, ctx), 1);

            let mut gles = GlesRenderer::new(|sym| {
                let p = egl_get_proc(sym.as_ptr());
                if !p.is_null() { p } else { GetProcAddress(gles_mod, sym.as_ptr()) }
            })
            .expect("create GlesRenderer");

            let mut cpu = CpuRenderer::new();
            let mut icon_pic = Picture::new();
            icon_pic.record(16, 16, |c| {
                c.fill(Shape::circle((8.0, 8.0), 6.0), Color::rgb(0xf0c832));
            });
            let icon_png = cpu.render(&icon_pic).expect("icon").encode_png().expect("png");
            let icon = Image::from_png(&icon_png).expect("decode");

            let draw_scene = |c: &mut Canvas| {
                c.still(static_dial);
                c.fill(Shape::arc((115.0, 70.0), 34.0, -90.0, 135.0), Color::rgb(0x28b482));
                c.stroke(
                    Shape::arc((300.0, 125.0), 62.0, 135.0, 185.0),
                    12.0,
                    Color::rgb(0x28d26e),
                );
                c.place((300.0, 125.0), -35.0, |inner| {
                    inner.fill(
                        Shape::polygon(&[(-4.0, 12.0), (0.0, -54.0), (4.0, 12.0)]),
                        Color::rgb(0xf54b3c),
                    );
                });
                c.text(
                    "128",
                    (300.0, 198.0),
                    &TextStyle::readout(42.0, WHITE).align(Align::Center),
                );
                c.text(
                    "km/h",
                    (300.0, 232.0),
                    &TextStyle::new(16.0, Color::rgb(0x9baac3)).align(Align::Center),
                );
                c.image(&icon, (28.0, 196.0), (32.0, 32.0));
            };

            let mut scene_pic = Picture::new();
            scene_pic.record(w, h, draw_scene);
            let cpu_frame = cpu.render(&scene_pic).expect("cpu");
            gles.render(scene_pic.canvas(), (w, h)).expect("gles");
            let gles_frame = gles.screenshot().expect("screenshot");

            let mut sum: u64 = 0;
            let mut above: u64 = 0;
            let px_count = u64::from(w) * u64::from(h);
            for (a, b) in cpu_frame
                .pixels()
                .as_chunks::<4>()
                .0
                .iter()
                .zip(gles_frame.pixels().as_chunks::<4>().0.iter())
            {
                let pmax = a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2]));
                sum += u64::from(a[0].abs_diff(b[0]))
                    + u64::from(a[1].abs_diff(b[1]))
                    + u64::from(a[2].abs_diff(b[2]));
                if pmax > 16 {
                    above += 1;
                }
            }
            let mean = sum as f32 / (px_count * 3) as f32;
            let frac = above as f32 / px_count as f32;
            println!(
                "ANGLE 0-stencil compare: mean_abs_diff={mean:.3}, frac_gt_16={:.4}%",
                frac * 100.0
            );
            assert!(mean < 2.0, "CPU vs GLES2 mean diff too high: {mean:.3}");
            assert!(frac < 0.02, "CPU vs GLES2 outlier fraction too high: {:.4}%", frac * 100.0);

            drop(gles);
            egl_terminate(display);
            FreeLibrary(gles_mod);
            FreeLibrary(egl_mod);
        }
    }
}
