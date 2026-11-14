//! The GPU renderer: the same cell paint as the CPU [`super::Surface`], emitted
//! as instanced quads and blended by OpenGL ES.
//!
//! One draw call carries the whole frame. Every primitive - a solid rectangle, a
//! mono glyph (alpha from the atlas, tinted with the cell foreground), a colour
//! glyph (its own RGBA) - is an instance with the same shape, so their order is
//! the paint order the CPU renderer uses: the run of instances is drawn once,
//! front to back in submission order. Clipping is resolved on the CPU before an
//! instance is emitted, so the shader only samples and blends.
//!
//! EGL is loaded at runtime (`khronos-egl`'s `dynamic` feature) and GL is reached
//! through `glow`. A machine without a usable driver fails in
//! [`GpuRenderer::new_x11`] and the backend keeps the CPU path; nothing here is
//! linked against a specific window system.
//!
//! Glyphs live in one sheaf-packed RGBA atlas keyed by the stable [`Glyph::id`]
//! the rasterizer assigns. A cached glyph therefore keeps its atlas entry across
//! frames; when the atlas fills mid-frame the accumulated instances are drawn and
//! the atlas is reused from the start, so paint order is never disturbed.
//!
//! Kitty graphics are not composited here. A frame with a visible placement is
//! painted by the CPU path instead (see `Backend::present`); the text renderer
//! stays GPU-only, and images keep their existing alpha behaviour.

use std::collections::HashMap;
use std::ffi::c_void;

use glow::HasContext;
use khronos_egl as egl;

use super::{CellPaint, RowPainter};
use crate::font::{CellMetrics, Glyph};
use crate::region::BoxI;

/// Width and height of the glyph atlas, in pixels. A terminal working set of a
/// few thousand glyphs at ordinary sizes fits comfortably; when it does not, the
/// renderer draws what it has and starts over.
const ATLAS: i32 = 2048;
/// Blank pixels between atlas entries, so the nearest filter never picks up a
/// neighbour on a glyph edge.
const ATLAS_PAD: i32 = 1;
/// Floats per instance: rect (4), atlas uv (4), colour (4), mode (1).
const INSTANCE_FLOATS: usize = 13;
/// Bytes per instance.
const INSTANCE_STRIDE: i32 = (INSTANCE_FLOATS * 4) as i32;
/// Instance modes the fragment shader switches on.
const MODE_SOLID: f32 = 0.0;
const MODE_MONO: f32 = 1.0;
const MODE_COLOR: f32 = 2.0;
/// `EGL_PLATFORM_XCB_KHR`, not re-exported by `khronos-egl`.
const EGL_PLATFORM_XCB_KHR: egl::Enum = 0x31DC;

type Egl = egl::DynamicInstance<egl::EGL1_5>;

const VERTEX_SHADER: &str = "\
#version 300 es
layout(location = 0) in vec2 a_corner;
layout(location = 1) in vec4 a_rect;
layout(location = 2) in vec4 a_uv;
layout(location = 3) in vec4 a_color;
layout(location = 4) in float a_mode;
uniform vec2 u_view;
out vec2 v_uv;
out vec4 v_color;
flat out int v_mode;
void main() {
    vec2 p = a_rect.xy + a_corner * a_rect.zw;
    // Pixel coordinates with the origin at the top left, as the cell paint uses.
    gl_Position = vec4(p.x / u_view.x * 2.0 - 1.0, 1.0 - p.y / u_view.y * 2.0, 0.0, 1.0);
    v_uv = a_uv.xy + a_corner * (a_uv.zw - a_uv.xy);
    v_color = a_color;
    v_mode = int(a_mode + 0.5);
}
";

const FRAGMENT_SHADER: &str = "\
#version 300 es
precision mediump float;
in vec2 v_uv;
in vec4 v_color;
flat in int v_mode;
uniform sampler2D u_atlas;
out vec4 o_color;
void main() {
    if (v_mode == 0) {
        o_color = v_color;
    } else if (v_mode == 1) {
        // 8-bit coverage in the red channel, tinted with the cell foreground.
        o_color = vec4(v_color.rgb, v_color.a * texture(u_atlas, v_uv).r);
    } else {
        // A colour bitmap carries its own RGB and straight alpha.
        o_color = texture(u_atlas, v_uv);
    }
}
";

/// EGL's own handles. Kept apart from the GL objects so the two can be released
/// in the right order by [`GpuRenderer::drop`].
struct EglState {
    lib: Egl,
    display: egl::Display,
    surface: egl::Surface,
    context: egl::Context,
}

/// The glyph atlas: one texture plus a shelf packer keyed by [`Glyph::id`].
struct Atlas {
    texture: glow::Texture,
    entries: HashMap<u64, (i32, i32, i32, i32)>,
    x: i32,
    y: i32,
    shelf: i32,
}

/// A live EGL/GLES surface for the X11 window. Constructing one is the only
/// place GPU support is decided: `None`-like failure means the caller keeps the
/// CPU renderer.
pub struct GpuRenderer {
    egl: EglState,
    gl: glow::Context,
    program: glow::Program,
    view_uniform: Option<glow::UniformLocation>,
    vao: glow::VertexArray,
    quad: glow::Buffer,
    instances_buffer: glow::Buffer,
    atlas: Atlas,

    instances: Vec<f32>,
    /// Alpha-packed RGBA used to hand mono coverage to the atlas upload.
    mono: Vec<u8>,

    width: i32,
    height: i32,
    /// Clip of the row currently being painted; [`RowPainter`] narrows it per
    /// cell and [`RowPainter::clear_clip`] restores it.
    row_clip: BoxI,
    clip: BoxI,
    origin_y: i32,
    metrics: CellMetrics,
}

impl GpuRenderer {
    /// A GLES 3 context over the existing XCB connection and window. `xcb` is
    /// `xcb_connection_t*` (from `x11rb`'s raw-connection accessor) and `window`
    /// the X11 window id.
    pub(crate) fn new_x11(
        xcb: *mut c_void,
        window: u32,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        // SAFETY: the XCB connection stays alive in the backend for as long as
        // this renderer does, and the library handle is a real EGL.
        let lib = unsafe { Egl::load_required_from_filename("libEGL.so.1") }
            .map_err(|e| format!("loading libEGL: {e:?}"))?;
        let display =
            unsafe { lib.get_platform_display(EGL_PLATFORM_XCB_KHR, xcb, &[egl::ATTRIB_NONE]) }
                .map_err(|e| format!("EGL platform display: {e}"))?;
        lib.initialize(display)
            .map_err(|e| format!("eglInitialize: {e}"))?;
        if let Err(e) = lib.bind_api(egl::OPENGL_ES_API) {
            let _ = lib.terminate(display);
            return Err(format!("eglBindAPI: {e}"));
        }
        let config = match lib.choose_first_config(
            display,
            &[
                egl::SURFACE_TYPE,
                egl::WINDOW_BIT,
                egl::RENDERABLE_TYPE,
                egl::OPENGL_ES3_BIT,
                egl::RED_SIZE,
                8,
                egl::GREEN_SIZE,
                8,
                egl::BLUE_SIZE,
                8,
                egl::NONE,
            ],
        ) {
            Ok(Some(config)) => config,
            Ok(None) => {
                let _ = lib.terminate(display);
                return Err("no EGL config for a GLES 3 window".into());
            }
            Err(e) => {
                let _ = lib.terminate(display);
                return Err(format!("eglChooseConfig: {e}"));
            }
        };
        // SAFETY: `window` is a live X11 window on `xcb`'s connection.
        let surface = match unsafe {
            lib.create_window_surface(display, config, window as egl::NativeWindowType, None)
        } {
            Ok(surface) => surface,
            Err(e) => {
                let _ = lib.terminate(display);
                return Err(format!("eglCreateWindowSurface: {e}"));
            }
        };
        let context = match lib.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        ) {
            Ok(context) => context,
            Err(e) => {
                let _ = lib.destroy_surface(display, surface);
                let _ = lib.terminate(display);
                return Err(format!("eglCreateContext: {e}"));
            }
        };
        if let Err(e) = lib.make_current(display, Some(surface), Some(surface), Some(context)) {
            let _ = lib.destroy_context(display, context);
            let _ = lib.destroy_surface(display, surface);
            let _ = lib.terminate(display);
            return Err(format!("eglMakeCurrent: {e}"));
        }
        // A terminal is not an animation: mail the swap to the refresh. The
        // interval is advisory, and a compositor that ignores it only costs a
        // little latency.
        let _ = lib.swap_interval(display, 1);

        // SAFETY: the context is current, so the loader can resolve the GLES
        // entry points through EGL.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                lib.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const c_void)
            })
        };

        let egl = EglState {
            lib,
            display,
            surface,
            context,
        };
        // SAFETY: every handle below is created on the current context and
        // released in `drop` before that context is destroyed.
        unsafe { Self::new_gl(egl, gl, width, height) }
    }

    #[allow(unsafe_op_in_unsafe_fn)]
    unsafe fn new_gl(
        egl: EglState,
        gl: glow::Context,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        let shader = |kind, source: &str| -> Result<glow::Shader, String> {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                let log = gl.get_shader_info_log(shader);
                gl.delete_shader(shader);
                return Err(format!("shader compilation: {log}"));
            }
            Ok(shader)
        };
        let vs = shader(glow::VERTEX_SHADER, VERTEX_SHADER)?;
        let fs = shader(glow::FRAGMENT_SHADER, FRAGMENT_SHADER)?;
        let program = gl.create_program()?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.detach_shader(program, vs);
        gl.detach_shader(program, fs);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("program link: {log}"));
        }
        gl.use_program(Some(program));
        let view_uniform = gl.get_uniform_location(program, "u_view");
        let atlas = gl.get_uniform_location(program, "u_atlas");
        gl.uniform_1_i32(atlas.as_ref(), 0);

        let vao = gl.create_vertex_array()?;
        gl.bind_vertex_array(Some(vao));

        // A unit quad; the instance's rect stretches it over the target pixels.
        let quad = gl.create_buffer()?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(quad));
        let corners: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            std::slice::from_raw_parts(corners.as_ptr().cast::<u8>(), corners.len() * 4),
            glow::STATIC_DRAW,
        );
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        gl.vertex_attrib_divisor(0, 0);

        let instances_buffer = gl.create_buffer()?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(instances_buffer));
        for (index, size, offset) in [(1, 4, 0), (2, 4, 16), (3, 4, 32), (4, 1, 48)] {
            gl.enable_vertex_attrib_array(index);
            gl.vertex_attrib_pointer_f32(index, size, glow::FLOAT, false, INSTANCE_STRIDE, offset);
            gl.vertex_attrib_divisor(index, 1);
        }
        gl.bind_vertex_array(None);

        let texture = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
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
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        let blank = vec![0u8; (ATLAS as usize) * (ATLAS as usize) * 4];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            ATLAS,
            ATLAS,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&blank)),
        );

        gl.enable(glow::BLEND);
        gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
        gl.disable(glow::DEPTH_TEST);
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::CULL_FACE);

        Ok(Self {
            egl,
            gl,
            program,
            view_uniform,
            vao,
            quad,
            instances_buffer,
            atlas: Atlas {
                texture,
                entries: HashMap::new(),
                x: 0,
                y: 0,
                shelf: 0,
            },
            instances: Vec::new(),
            mono: Vec::new(),
            width,
            height,
            row_clip: BoxI::from_xywh(0, 0, width, height),
            clip: BoxI::from_xywh(0, 0, width, height),
            origin_y: 0,
            metrics: CellMetrics {
                cell_width: 1,
                cell_height: 1,
                baseline: 1,
                ascent: 1,
                descent: 0,
                font_x_ofs: 0,
            },
        })
    }

    /// Start a frame: size the viewport, clear to the terminal background (the
    /// foreground under reverse video, as the CPU path does), and bind the GL
    /// state the instances expect.
    pub(crate) fn begin_frame(&mut self, width: i32, height: i32, bg: u32) {
        self.width = width;
        self.height = height;
        self.instances.clear();
        let (r, g, b) = rgb(bg);
        unsafe {
            self.gl.viewport(0, 0, width, height);
            self.gl.clear_color(r, g, b, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.use_program(Some(self.program));
            self.gl
                .uniform_2_f32(self.view_uniform.as_ref(), width as f32, height as f32);
            self.gl.bind_vertex_array(Some(self.vao));
            self.gl
                .bind_buffer(glow::ARRAY_BUFFER, Some(self.instances_buffer));
            self.gl.active_texture(glow::TEXTURE0);
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.atlas.texture));
        }
        self.row_clip = BoxI::from_xywh(0, 0, width, height);
        self.clip = self.row_clip;
    }

    /// A translucent full-viewport rectangle over the finished frame - foot's
    /// flash / bell overlay, which the CPU path blends pixel by pixel.
    pub(crate) fn flash(&mut self, color: u32, alpha: u8) {
        let (r, g, b) = rgb(color);
        self.push(
            BoxI::from_xywh(0, 0, self.width, self.height),
            [0.0; 4],
            [r, g, b, f32::from(alpha) / 255.0],
            MODE_SOLID,
        );
    }

    /// Draw the batch and present it. The swap hands the frame to the server;
    /// only full frames are ever rendered here, so there is no damage to track.
    pub(crate) fn end_frame(&mut self) {
        self.flush();
        let _ = self
            .egl
            .lib
            .swap_buffers(self.egl.display, self.egl.surface);
    }

    /// Draw every instance accumulated so far, then empty the batch. Paint order
    /// is preserved because a flush only ever happens while the batch is the
    /// newest suffix of the frame.
    fn flush(&mut self) {
        if self.instances.is_empty() {
            return;
        }
        unsafe {
            self.gl
                .bind_buffer(glow::ARRAY_BUFFER, Some(self.instances_buffer));
            self.gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                std::slice::from_raw_parts(
                    self.instances.as_ptr().cast::<u8>(),
                    self.instances.len() * 4,
                ),
                glow::STREAM_DRAW,
            );
            self.gl.draw_arrays_instanced(
                glow::TRIANGLE_STRIP,
                0,
                4,
                (self.instances.len() / INSTANCE_FLOATS) as i32,
            );
        }
        self.instances.clear();
    }

    fn push(&mut self, rect: BoxI, uv: [f32; 4], color: [f32; 4], mode: f32) {
        if rect.is_empty() {
            return;
        }
        self.instances.extend_from_slice(&[
            rect.x1 as f32,
            rect.y1 as f32,
            (rect.x2 - rect.x1) as f32,
            (rect.y2 - rect.y1) as f32,
            uv[0],
            uv[1],
            uv[2],
            uv[3],
            color[0],
            color[1],
            color[2],
            color[3],
            mode,
        ]);
    }

    fn clipped(&self, rect: BoxI) -> Option<BoxI> {
        let r = self.clip.intersect(rect);
        (!r.is_empty()).then_some(r)
    }

    /// The atlas slot for a glyph, uploading it on first use. `None` for a glyph
    /// with no bitmap, or one too large for the atlas (drawn by no backend rather
    /// than partially).
    fn atlas_entry(&mut self, glyph: &Glyph) -> Option<(i32, i32)> {
        if let Some(&(x, y, _, _)) = self.atlas.entries.get(&glyph.id) {
            return Some((x, y));
        }
        let (w, h) = (glyph.width as i32, glyph.height as i32);
        if w <= 0 || h <= 0 || w > ATLAS || h > ATLAS {
            return None;
        }
        if self.atlas.x + w + ATLAS_PAD > ATLAS {
            self.atlas.x = 0;
            self.atlas.y += self.atlas.shelf + ATLAS_PAD;
            self.atlas.shelf = 0;
        }
        if self.atlas.y + h + ATLAS_PAD > ATLAS {
            // Draw what is already queued before the atlas is reused, so the
            // instances written earlier keep sampling the pixels they were
            // uploaded with. No entry survives: the next frame asks again.
            self.flush();
            self.atlas.entries.clear();
            self.atlas.x = 0;
            self.atlas.y = 0;
            self.atlas.shelf = 0;
        }
        let (x, y) = (self.atlas.x, self.atlas.y);
        // SAFETY: the context is current for the whole life of this renderer.
        unsafe {
            if glyph.color {
                self.gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x,
                    y,
                    w,
                    h,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&glyph.data)),
                );
            } else {
                self.mono.clear();
                self.mono.reserve(glyph.data.len() * 4);
                for &a in &glyph.data {
                    self.mono.extend_from_slice(&[a, a, a, a]);
                }
                self.gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    x,
                    y,
                    w,
                    h,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&self.mono)),
                );
            }
        }
        self.atlas.entries.insert(glyph.id, (x, y, w, h));
        self.atlas.x += w + ATLAS_PAD;
        self.atlas.shelf = self.atlas.shelf.max(h);
        Some((x, y))
    }

    fn emit_glyph(&mut self, glyph: &Glyph, cell: CellPaint, pen_x: i32) {
        let m = self.metrics;
        let gx = cell.x + pen_x + glyph.left;
        let gy = self.origin_y + m.baseline - glyph.top;
        let (gw, gh) = (glyph.width as i32, glyph.height as i32);
        let Some(r) = self.clipped(BoxI::from_xywh(gx, gy, gw, gh)) else {
            return;
        };
        // A blink-off colour cell shows no glyph at all.
        if cell.hide_if_color && glyph.color {
            return;
        }
        let Some((ax, ay)) = self.atlas_entry(glyph) else {
            return;
        };
        // The clipped sub-rectangle selects the matching sub-image of the atlas
        // slot; nearest sampling then reproduces the CPU blit pixel for pixel.
        let scale = ATLAS as f32;
        let u0 = (ax + (r.x1 - gx)) as f32 / scale;
        let v0 = (ay + (r.y1 - gy)) as f32 / scale;
        let u1 = (ax + (r.x2 - gx)) as f32 / scale;
        let v1 = (ay + (r.y2 - gy)) as f32 / scale;
        let (mode, color) = if glyph.color {
            (MODE_COLOR, [1.0, 1.0, 1.0, 1.0])
        } else {
            let (r, g, b) = rgb(cell.fg);
            (MODE_MONO, [r, g, b, 1.0])
        };
        self.push(r, [u0, v0, u1, v1], color, mode);
    }
}

impl Drop for GpuRenderer {
    fn drop(&mut self) {
        unsafe {
            self.gl.delete_program(self.program);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_buffer(self.quad);
            self.gl.delete_buffer(self.instances_buffer);
            self.gl.delete_texture(self.atlas.texture);
        }
        let egl = &self.egl;
        let _ = egl.lib.make_current(egl.display, None, None, None);
        let _ = egl.lib.destroy_context(egl.display, egl.context);
        let _ = egl.lib.destroy_surface(egl.display, egl.surface);
        let _ = egl.lib.terminate(egl.display);
    }
}

impl RowPainter for GpuRenderer {
    fn set_cell_clip(&mut self, cell: CellPaint, glyph_width: i32) -> i32 {
        let m = self.metrics;
        let paint_w = cell.width(m);
        let render_width = if cell.has_right_neighbor {
            glyph_width.clamp(paint_w, paint_w + m.cell_width)
        } else {
            paint_w
        };
        self.clip = self.row_clip.intersect(BoxI::from_xywh(
            cell.x,
            self.origin_y,
            render_width,
            m.cell_height,
        ));
        render_width
    }

    fn clear_clip(&mut self) {
        self.clip = self.row_clip;
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let Some(rect) = self.clipped(BoxI::from_xywh(x, y, w, h)) else {
            return;
        };
        let (r, g, b) = rgb(color);
        self.push(rect, [0.0; 4], [r, g, b, 1.0], MODE_SOLID);
    }

    fn blit_glyphs(&mut self, glyphs: &[Glyph], cell: CellPaint) {
        let CellMetrics {
            cell_width,
            font_x_ofs,
            ..
        } = self.metrics;
        let single_col = cell.cols == 1;
        let mut pen = 0;
        for (i, glyph) in glyphs.iter().enumerate() {
            let letter_x_ofs = if i == 0 { font_x_ofs } else { 0 };
            let mut pen_x = pen + letter_x_ofs;
            if i > 0 && glyph.left >= 0 && single_col {
                pen_x -= cell_width;
            }
            self.emit_glyph(glyph, cell, pen_x);
            pen += if single_col {
                glyph.advance
            } else {
                cell_width
            };
        }
    }

    fn begin_row(&mut self, y: i32, metrics: CellMetrics) {
        self.origin_y = y;
        self.metrics = metrics;
        self.row_clip = BoxI::from_xywh(0, y, self.width, metrics.cell_height);
        self.clip = self.row_clip;
    }

    fn origin_y(&self) -> i32 {
        self.origin_y
    }

    fn metrics(&self) -> CellMetrics {
        self.metrics
    }
}

/// `0xAARRGGBB` (or the terminal's `0xRRGGBB`) to three unit floats. Shared with
/// the CPU path's `rgb`, which is what makes both blend the same values.
fn rgb(color: u32) -> (f32, f32, f32) {
    (
        ((color >> 16) & 0xff) as f32 / 255.0,
        ((color >> 8) & 0xff) as f32 / 255.0,
        (color & 0xff) as f32 / 255.0,
    )
}
