//! OpenGL ES 2.0 renderer backed by `femtovg` and `glow`.
//!
//! Kept crate-private: applications on the unit draw through [`crate::top_screen::TopScreen`] and
//! [`crate::top_screen::TouchScreen`], while internal tests instantiate `GlesRenderer` directly to
//! compare CPU and GLES2 output.

#![cfg_attr(not(all(target_os = "linux", feature = "top-screen")), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_uint, c_void};
use std::time::Instant;

use glow::HasContext;

use crate::nv12::{Nv12Frame, SubmitTiming};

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
    /// Last overlay [`Canvas`] rendered into `target_fbo` so unchanged UI overlays during video
    /// playback only blit the cached FBO instead of replaying every command each frame.
    cached_overlay: Option<Canvas>,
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
            cached_overlay: None,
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
        self.cached_overlay = None;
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

    /// Renders `canvas` as a transparent overlay composited over an already-drawn framebuffer
    /// (such as the NV12 video quad), skipping all work if `canvas` has no drawing commands and
    /// reusing the cached offscreen FBO whenever the overlay commands have not changed.
    pub(crate) fn render_overlay(
        &mut self,
        canvas: &Canvas,
        surface_size: (u32, u32),
    ) -> Result<(), DrawError> {
        if canvas.commands().is_empty() {
            return Ok(());
        }
        let (surf_w, surf_h) = surface_size;
        let (cw, ch) = canvas.pixel_size();
        if surf_w == 0 || surf_h == 0 || cw == 0 || ch == 0 {
            return Err(DrawError::InvalidSize { width: cw, height: ch });
        }

        let size_changed = self.target_fbo.is_none_or(|(w, h, _)| w != cw || h != ch);
        let fbo_id = self.ensure_target_fbo(cw, ch)?;

        if size_changed || self.cached_overlay.as_ref() != Some(canvas) {
            for cmd in canvas.commands() {
                if let Command::Still(still_fn) = *cmd {
                    self.ensure_still(still_fn.key(), cw, ch, still_fn.0)?;
                }
            }
            self.vg.set_size(cw, ch, 1.0);
            self.vg.set_render_target(RenderTarget::Image(fbo_id));
            self.vg.reset_transform();
            self.vg.reset_scissor();
            self.vg.clear_rect(0, 0, cw, ch, VgColor::rgba(0, 0, 0, 0));
            self.replay_commands(canvas, (cw, ch))?;
            self.vg.flush();
            self.cached_overlay = Some(canvas.clone());
        }

        // Composite onto Screen without clearing so the NV12 video underneath stays intact.
        self.vg.set_size(surf_w, surf_h, 1.0);
        self.vg.set_render_target(RenderTarget::Screen);
        self.vg.reset_transform();
        self.vg.reset_scissor();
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

/// Hardware-accelerated OpenGL ES 2.0 renderer for a screen surface: draws an optional NV12 video
/// frame via a 2-texture BT.601/BT.709 shader and composites the `femtovg` UI [`Canvas`] on top.
pub(crate) struct GlesSurfaceRenderer {
    ui: GlesRenderer,
    /// Compiled with the first video frame, so that a screen without video neither waits for it nor
    /// depends on it.
    nv12: Option<Nv12Shader>,
    load_fn: Box<dyn FnMut(&CStr) -> *const c_void>,
}

impl GlesSurfaceRenderer {
    /// Creates a new GLES2 surface renderer bound to the current EGL/GLES2 context.
    ///
    /// # Safety
    /// A valid OpenGL ES 2.0 context must be current on the calling thread and remain current
    /// whenever this renderer is used or dropped. Callers tearing down an EGL context without making it
    /// current must wrap this struct in `ManuallyDrop` so GL destructors are not run without a
    /// current context (destroying the EGL context frees all GL objects).
    pub(crate) unsafe fn new<F>(mut load_fn: F) -> Result<Self, DrawError>
    where
        F: FnMut(&CStr) -> *const c_void + 'static,
    {
        // SAFETY: caller guarantees a valid current GLES2 context.
        let ui = unsafe { GlesRenderer::new(&mut load_fn)? };
        Ok(Self { ui, nv12: None, load_fn: Box::new(load_fn) })
    }

    /// Renders optional NV12 `video` and UI `canvas` onto the current framebuffer of
    /// `surface_size` pixels, returning CPU-side handover timings (`upload_us`, `submit_us`).
    ///
    /// A damaged or out-of-bounds video frame is skipped (screen cleared to black with the UI
    /// overlay still drawn) rather than failing the EGL session.
    pub(crate) fn render(
        &mut self,
        video: Option<&Nv12Frame>,
        canvas: &Canvas,
        surface_size: (u32, u32),
    ) -> Result<SubmitTiming, DrawError> {
        if let Some(frame) = video {
            let shader = match self.nv12.take() {
                Some(shader) => shader,
                // SAFETY: `new` requires the context to be current whenever `self` is used.
                None => unsafe { Nv12Shader::new(&mut self.load_fn)? },
            };
            let nv12 = self.nv12.insert(shader);
            let mut timing = if frame.validate(nv12.max_tex_size).is_ok() {
                nv12.draw(frame, surface_size)
            } else {
                nv12.clear_black(surface_size);
                SubmitTiming::default()
            };
            let t_ui = Instant::now();
            self.ui.render_overlay(canvas, surface_size)?;
            timing.submit_us = timing.submit_us.saturating_add(t_ui.elapsed().as_micros() as u64);
            Ok(timing)
        } else {
            if let Some(nv12) = &mut self.nv12 {
                nv12.last_frame_id = None;
            }
            let t_draw = Instant::now();
            self.ui.render(canvas, surface_size)?;
            Ok(SubmitTiming { upload_us: 0, submit_us: t_draw.elapsed().as_micros() as u64 })
        }
    }

    /// Reads back the picture of the last [`Self::render`] without video for visual comparison
    /// tests.
    #[cfg(any(test, feature = "cpu"))]
    #[allow(dead_code)]
    pub(crate) fn screenshot(&mut self) -> Result<Frame, DrawError> {
        self.ui.screenshot()
    }

    /// Reads back the current default framebuffer (`width × height`, top-down RGBA8) via
    /// `glReadPixels` for visual comparison tests, after a video frame was rendered.
    #[cfg(any(test, feature = "cpu"))]
    #[allow(dead_code)]
    pub(crate) fn read_framebuffer(&self, width: u32, height: u32) -> Result<Frame, DrawError> {
        match &self.nv12 {
            Some(nv12) => nv12.read_pixels(width, height),
            None => Err(DrawError::Renderer("no video frame was rendered".into())),
        }
    }
}

/// 2-texture (`GL_LUMINANCE` Y + `GL_LUMINANCE_ALPHA` UV) OpenGL ES 2.0 NV12 shader backed by
/// `glow`.
struct Nv12Shader {
    gl: glow::Context,
    program: glow::Program,
    vbo: glow::Buffer,
    tex_y: glow::Texture,
    tex_uv: glow::Texture,
    u_tex_y: Option<glow::UniformLocation>,
    u_tex_uv: Option<glow::UniformLocation>,
    u_yuv_mat: Option<glow::UniformLocation>,
    u_y_bounds: Option<glow::UniformLocation>,
    u_uv_bounds: Option<glow::UniformLocation>,
    max_tex_size: u32,
    allocated_dims: Option<(u32, u32)>,
    last_frame_id: Option<u64>,
}

const NV12_VERT_SRC: &str = "\
attribute vec2 a_pos;
attribute vec2 a_uv;
varying vec2 v_uv;
void main() {
    gl_Position = vec4(a_pos, 0.0, 1.0);
    v_uv = a_uv;
}
";

const NV12_FRAG_SRC: &str = "\
precision mediump float;
varying vec2 v_uv;
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_uv;
uniform mat3 u_yuv_mat;
uniform vec4 u_y_bounds;
uniform vec4 u_uv_bounds;
void main() {
    vec2 y_uv = clamp(v_uv, u_y_bounds.xy, u_y_bounds.zw);
    vec2 c_uv = clamp(v_uv, u_uv_bounds.xy, u_uv_bounds.zw);
    float y = texture2D(u_tex_y, y_uv).r - 0.0627451;
    vec4 uv_sample = texture2D(u_tex_uv, c_uv);
    vec3 yuv = vec3(y, uv_sample.r - 0.5, uv_sample.a - 0.5);
    gl_FragColor = vec4(clamp(u_yuv_mat * yuv, 0.0, 1.0), 1.0);
}
";

impl Nv12Shader {
    unsafe fn new<F>(load_fn: &mut F) -> Result<Self, DrawError>
    where
        F: FnMut(&CStr) -> *const c_void,
    {
        // SAFETY: caller guarantees a valid active GLES2 context on this thread.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                CString::new(name).map_or(std::ptr::null(), |c| load_fn(&c))
            })
        };

        // SAFETY: valid active GLES2 context guaranteed by caller.
        unsafe {
            let max_tex = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE);
            let max_tex_size = u32::try_from(max_tex).unwrap_or(2048).max(256);

            let vs = compile_shader(&gl, glow::VERTEX_SHADER, NV12_VERT_SRC)?;
            let fs = match compile_shader(&gl, glow::FRAGMENT_SHADER, NV12_FRAG_SRC) {
                Ok(s) => s,
                Err(e) => {
                    gl.delete_shader(vs);
                    return Err(e);
                }
            };
            let program = gl.create_program().map_err(DrawError::Renderer)?;
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.bind_attrib_location(program, 0, "a_pos");
            gl.bind_attrib_location(program, 1, "a_uv");
            gl.link_program(program);
            gl.delete_shader(vs);
            gl.delete_shader(fs);

            if !gl.get_program_link_status(program) {
                let log = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(DrawError::Renderer(format!("NV12 shader link failed: {log}")));
            }

            let u_tex_y = gl.get_uniform_location(program, "u_tex_y");
            let u_tex_uv = gl.get_uniform_location(program, "u_tex_uv");
            let u_yuv_mat = gl.get_uniform_location(program, "u_yuv_mat");
            let u_y_bounds = gl.get_uniform_location(program, "u_y_bounds");
            let u_uv_bounds = gl.get_uniform_location(program, "u_uv_bounds");

            let vbo = gl.create_buffer().map_err(DrawError::Renderer)?;
            let tex_y = gl.create_texture().map_err(DrawError::Renderer)?;
            let tex_uv = gl.create_texture().map_err(DrawError::Renderer)?;

            for tex in [tex_y, tex_uv] {
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
            }
            gl.bind_texture(glow::TEXTURE_2D, None);

            Ok(Self {
                gl,
                program,
                vbo,
                tex_y,
                tex_uv,
                u_tex_y,
                u_tex_uv,
                u_yuv_mat,
                u_y_bounds,
                u_uv_bounds,
                max_tex_size,
                allocated_dims: None,
                last_frame_id: None,
            })
        }
    }

    #[cfg(any(test, feature = "cpu"))]
    #[allow(dead_code)]
    fn read_pixels(&self, width: u32, height: u32) -> Result<Frame, DrawError> {
        let row_bytes = (width as usize) * 4;
        let mut raw = vec![0u8; row_bytes * (height as usize)];
        // SAFETY: active GLES2 context guaranteed; `raw` is sized for `width * height * 4` RGBA8.
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            self.gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut raw)),
            );
        }
        // Flip bottom-up OpenGL coordinates to top-down `Frame` coordinates.
        let mut flipped = vec![0u8; raw.len()];
        for y in 0..height as usize {
            let src_y = height as usize - 1 - y;
            flipped[y * row_bytes..(y + 1) * row_bytes]
                .copy_from_slice(&raw[src_y * row_bytes..(src_y + 1) * row_bytes]);
        }
        Frame::new(width, height, flipped)
    }

    fn clear_black(&mut self, surface_size: (u32, u32)) {
        self.last_frame_id = None;
        let (surf_w, surf_h) = surface_size;
        // SAFETY: active GLES2 context guaranteed while `render` is called.
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, surf_w as i32, surf_h as i32);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.stencil_mask(0xff);
            self.gl.clear_stencil(0);
            self.gl.clear(glow::COLOR_BUFFER_BIT | glow::STENCIL_BUFFER_BIT);
        }
    }

    fn draw(&mut self, frame: &Nv12Frame, surface_size: (u32, u32)) -> SubmitTiming {
        let (surf_w, surf_h) = surface_size;
        let (crop_x, crop_y, crop_w, crop_h) = frame.crop;
        let upload_h = ((crop_y + crop_h).min(frame.coded_height) + 1) & !1;
        let upload_h = upload_h.min(frame.coded_height);
        let uv_h = upload_h / 2;
        let uv_w = frame.stride / 2;

        let t_upload = Instant::now();
        // SAFETY: active GLES2 context guaranteed; plane lengths validated by `frame.validate()`.
        unsafe {
            if self.last_frame_id != Some(frame.id) {
                self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                let reallocate = self.allocated_dims != Some((frame.stride, upload_h));
                let y_bytes = &frame.y[..(frame.stride as usize) * (upload_h as usize)];
                let uv_bytes = &frame.uv[..(frame.stride as usize) * (uv_h as usize)];

                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_y));
                if reallocate {
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::LUMINANCE as i32,
                        frame.stride as i32,
                        upload_h as i32,
                        0,
                        glow::LUMINANCE,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(y_bytes)),
                    );
                } else {
                    self.gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        frame.stride as i32,
                        upload_h as i32,
                        glow::LUMINANCE,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(y_bytes)),
                    );
                }

                self.gl.active_texture(glow::TEXTURE1);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_uv));
                if reallocate {
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::LUMINANCE_ALPHA as i32,
                        uv_w as i32,
                        uv_h as i32,
                        0,
                        glow::LUMINANCE_ALPHA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(uv_bytes)),
                    );
                    self.allocated_dims = Some((frame.stride, upload_h));
                } else {
                    self.gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        0,
                        uv_w as i32,
                        uv_h as i32,
                        glow::LUMINANCE_ALPHA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(uv_bytes)),
                    );
                }
                self.last_frame_id = Some(frame.id);
            }
        }
        let upload_us = t_upload.elapsed().as_micros() as u64;

        let t_draw = Instant::now();
        let (dx, dy, dw, dh) = frame.dest;
        let sw = surf_w.max(1) as f32;
        let sh = surf_h.max(1) as f32;
        let x0 = (dx as f32 / sw) * 2.0 - 1.0;
        let x1 = ((dx + dw) as f32 / sw) * 2.0 - 1.0;
        let y0 = 1.0 - (dy as f32 / sh) * 2.0;
        let y1 = 1.0 - ((dy + dh) as f32 / sh) * 2.0;

        // Exact crop edges so 1:1 pixels sample exact texel centers with zero blur.
        let tex_w = frame.stride as f32;
        let tex_h = upload_h as f32;
        let u0 = crop_x as f32 / tex_w;
        let u1 = (crop_x + crop_w) as f32 / tex_w;
        let v0 = crop_y as f32 / tex_h;
        let v1 = (crop_y + crop_h) as f32 / tex_h;

        // Per-plane texel-center clamp bounds so GL_LINEAR never bleeds stride padding or
        // out-of-crop pixels into either the Y or UV plane.
        let y_min_u = (crop_x as f32 + 0.5) / tex_w;
        let y_min_v = (crop_y as f32 + 0.5) / tex_h;
        let y_max_u = ((crop_x + crop_w) as f32 - 0.5) / tex_w;
        let y_max_v = ((crop_y + crop_h) as f32 - 0.5) / tex_h;

        let c_tex_w = uv_w as f32;
        let c_tex_h = uv_h as f32;
        let uv_min_u = ((crop_x / 2) as f32 + 0.5) / c_tex_w;
        let uv_min_v = ((crop_y / 2) as f32 + 0.5) / c_tex_h;
        let uv_max_u = ((crop_x + crop_w).div_ceil(2) as f32 - 0.5) / c_tex_w;
        let uv_max_v = ((crop_y + crop_h).div_ceil(2) as f32 - 0.5) / c_tex_h;

        let verts: [f32; 16] = [
            x0, y0, u0, v0, // top-left
            x1, y0, u1, v0, // top-right
            x0, y1, u0, v1, // bottom-left
            x1, y1, u1, v1, // bottom-right
        ];
        // SAFETY: `verts` is a contiguous array of `f32` with no padding.
        let vert_bytes = unsafe {
            std::slice::from_raw_parts(verts.as_ptr().cast::<u8>(), std::mem::size_of_val(&verts))
        };

        // SAFETY: active GLES2 context guaranteed; VBO and shader were created in `new`.
        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.viewport(0, 0, surf_w as i32, surf_h as i32);
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl.disable(glow::BLEND);
            self.gl.disable(glow::DEPTH_TEST);
            self.gl.disable(glow::STENCIL_TEST);
            self.gl.disable(glow::CULL_FACE);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.stencil_mask(0xff);
            self.gl.clear_stencil(0);
            self.gl.clear(glow::COLOR_BUFFER_BIT | glow::STENCIL_BUFFER_BIT);

            self.gl.use_program(Some(self.program));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_y));
            self.gl.uniform_1_i32(self.u_tex_y.as_ref(), 0);
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.tex_uv));
            self.gl.uniform_1_i32(self.u_tex_uv.as_ref(), 1);
            let mat = frame.color_space.yuv_to_rgb_mat3();
            self.gl.uniform_matrix_3_f32_slice(self.u_yuv_mat.as_ref(), false, &mat);
            self.gl.uniform_4_f32(self.u_y_bounds.as_ref(), y_min_u, y_min_v, y_max_u, y_max_v);
            self.gl.uniform_4_f32(
                self.u_uv_bounds.as_ref(),
                uv_min_u,
                uv_min_v,
                uv_max_u,
                uv_max_v,
            );

            self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            self.gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, vert_bytes, glow::DYNAMIC_DRAW);
            let stride = (4 * std::mem::size_of::<f32>()) as i32;
            self.gl.enable_vertex_attrib_array(0);
            self.gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            self.gl.enable_vertex_attrib_array(1);
            self.gl.vertex_attrib_pointer_f32(
                1,
                2,
                glow::FLOAT,
                false,
                stride,
                (2 * std::mem::size_of::<f32>()) as i32,
            );
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Leave GL state clean for femtovg overlay pass.
            self.gl.disable_vertex_attrib_array(0);
            self.gl.disable_vertex_attrib_array(1);
            self.gl.bind_buffer(glow::ARRAY_BUFFER, None);
            self.gl.use_program(None);
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }

        let submit_us = t_draw.elapsed().as_micros() as u64;
        SubmitTiming { upload_us, submit_us }
    }
}

impl Drop for Nv12Shader {
    fn drop(&mut self) {
        // SAFETY: `GlesSurfaceRenderer::new` requires the context to be current here, too. All
        // objects were created in `new` and are deleted once.
        unsafe {
            self.gl.delete_texture(self.tex_y);
            self.gl.delete_texture(self.tex_uv);
            self.gl.delete_buffer(self.vbo);
            self.gl.delete_program(self.program);
        }
    }
}

unsafe fn compile_shader(
    gl: &glow::Context,
    kind: u32,
    src: &str,
) -> Result<glow::Shader, DrawError> {
    // SAFETY: active GLES2 context guaranteed by caller.
    unsafe {
        let sh = gl.create_shader(kind).map_err(DrawError::Renderer)?;
        gl.shader_source(sh, src);
        gl.compile_shader(sh);
        if !gl.get_shader_compile_status(sh) {
            let log = gl.get_shader_info_log(sh);
            gl.delete_shader(sh);
            return Err(DrawError::Renderer(format!("NV12 shader compile failed: {log}")));
        }
        Ok(sh)
    }
}

#[cfg(all(test, feature = "cpu", windows))]
mod angle_tests {
    use std::ffi::{CString, c_char, c_int, c_uint, c_void};
    use std::path::PathBuf;

    use super::{GlesRenderer, GlesSurfaceRenderer};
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

            // Also verify the 2-texture NV12 shader with crop, stride, UV order, and edges.
            let mut surf = GlesSurfaceRenderer::new(move |sym| {
                let p = egl_get_proc(sym.as_ptr());
                if !p.is_null() { p } else { GetProcAddress(gles_mod, sym.as_ptr()) }
            })
            .expect("create GlesSurfaceRenderer");
            surf.render(None, scene_pic.canvas(), (w, h)).expect("render without video");
            assert!(surf.nv12.is_none(), "a screen without video must not depend on the shader");
            let (nv_stride, nv_h) = (400u32, 272u32);
            let crop = (6u32, 4u32, 378u32, 256u32);
            let mut y_plane = vec![16u8; (nv_stride * nv_h) as usize];
            let mut uv_plane = vec![128u8; (nv_stride * (nv_h / 2)) as usize];
            for row in crop.1..(crop.1 + crop.3) {
                for col in crop.0..(crop.0 + crop.2) {
                    let rx = col - crop.0;
                    let (yv, u, v) = if rx < 126 {
                        (81u8, 90u8, 240u8) // BT.601 red
                    } else if rx < 252 {
                        (145u8, 54u8, 34u8) // BT.601 green
                    } else {
                        (41u8, 240u8, 110u8) // BT.601 blue
                    };
                    y_plane[(row * nv_stride + col) as usize] = yv;
                    let off = ((row / 2) * nv_stride + (col / 2) * 2) as usize;
                    uv_plane[off] = u;
                    uv_plane[off + 1] = v;
                }
            }
            let nv12 = crate::Nv12Frame {
                id: 1,
                y: std::sync::Arc::from(y_plane),
                uv: std::sync::Arc::from(uv_plane),
                stride: nv_stride,
                coded_height: nv_h,
                crop,
                dest: (0, 0, crop.2, crop.3),
                color_space: crate::Nv12ColorSpace::Bt601,
            };
            let ref_nv12 = nv12.to_reference_rgba().expect("ref nv12");
            let empty_canvas = Canvas::new(w, h);
            surf.render(Some(&nv12), &empty_canvas, (w, h)).expect("render nv12");
            let gpu_nv12 = surf.read_framebuffer(w, h).expect("readback nv12");
            let (rw, _) = ref_nv12.size();
            let (gw, _) = gpu_nv12.size();
            for row in [0u32, 10, crop.3 / 2, crop.3 - 1] {
                for col in [0u32, 60, 190, 310, crop.2 - 1] {
                    let r_off = ((row * rw + col) * 4) as usize;
                    let g_off = ((row * gw + col) * 4) as usize;
                    for ch in 0..3 {
                        let d =
                            ref_nv12.pixels()[r_off + ch].abs_diff(gpu_nv12.pixels()[g_off + ch]);
                        assert!(d <= 4, "NV12 pixel ({col},{row}) ch {ch} diff {d}");
                    }
                }
            }

            drop(surf);
            drop(gles);
            egl_terminate(display);
            FreeLibrary(gles_mod);
            FreeLibrary(egl_mod);
        }
    }
}
