//! Composição do fundo embaçado na GPU integrada (OpenGL 3.3 sem janela, via EGL).
//!
//! O dispositivo é escolhido pelo driver do kernel: a NVIDIA nunca é usada, para
//! não acordá-la. Só YUY2 (o formato padrão da saída); o resto fica na CPU.
//! Trabalha direto nos valores YUV, sem conversão de cor.

use anyhow::{anyhow, bail, ensure, Context, Result};
use glow::HasContext;
use gst_video::{VideoFormat, VideoFrameRef, VideoInfo};
use khronos_egl as egl;
use std::ffi::{c_char, c_void, CStr};
use std::sync::Arc;

const PLATFORM_DEVICE_EXT: egl::Enum = 0x313F;
const DRM_DEVICE_FILE_EXT: i32 = 0x3233;

type Egl = egl::DynamicInstance<egl::EGL1_5>;

const VERTEX: &str = "#version 330 core
void main() { gl_Position = vec4(vec2((gl_VertexID << 1) & 2, gl_VertexID & 2) * 2.0 - 1.0, 0.0, 1.0); }";

/// Reduz para a grade: (YUV * peso, peso). Só o fundo tem peso, para a pessoa não criar halo.
const DOWN: &str = "#version 330 core
uniform sampler2D src, mask;
uniform ivec2 size, grid;
out vec4 o;
vec3 yuv(int x, int y) {
    vec4 t = texelFetch(src, ivec2(x >> 1, y), 0);
    return vec3((x & 1) == 0 ? t.r : t.b, t.g, t.a);
}
void main() {
    ivec2 c = ivec2(gl_FragCoord.xy);
    ivec2 a = c * size / grid, b = max((c + 1) * size / grid, a + 1);
    vec3 sum = vec3(0.0);
    for (int y = a.y; y < b.y; y++)
        for (int x = a.x; x < b.x; x++) sum += yuv(x, y);
    float w = 1.001 - texture(mask, gl_FragCoord.xy / vec2(grid)).r;
    o = vec4(sum / float((b.x - a.x) * (b.y - a.y)) * w, w);
}";

const BLUR: &str = "#version 330 core
uniform sampler2D src;
uniform ivec2 dir;
uniform int radius;
out vec4 o;
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy), top = textureSize(src, 0) - 1;
    vec4 sum = vec4(0.0);
    for (int i = -radius; i <= radius; i++) sum += texelFetch(src, clamp(p + dir * i, ivec2(0), top), 0);
    o = sum / float(2 * radius + 1);
}";

/// Mistura original e fundo; cada texel são dois pixels (Y0 U Y1 V).
const COMPOSE: &str = "#version 330 core
uniform sampler2D src, mask, blurred;
uniform ivec2 size;
out vec4 o;
vec3 bg(vec2 uv) { vec4 g = texture(blurred, uv); return g.rgb / g.a; }
void main() {
    ivec2 p = ivec2(gl_FragCoord.xy);
    vec4 t = texelFetch(src, p, 0);
    float y = (float(p.y) + 0.5) / float(size.y);
    vec2 a = vec2((float(2 * p.x) + 0.5) / float(size.x), y);
    vec2 b = vec2((float(2 * p.x) + 1.5) / float(size.x), y);
    vec2 c = vec2((float(2 * p.x) + 1.0) / float(size.x), y);
    float mc = texture(mask, c).r;
    vec3 chroma = bg(c);
    o = vec4(mix(bg(a).r, t.r, texture(mask, a).r),
             mix(chroma.g, t.g, mc),
             mix(bg(b).r, t.b, texture(mask, b).r),
             mix(chroma.b, t.a, mc));
}";

struct Target {
    tex: glow::Texture,
    fbo: glow::Framebuffer,
}

struct Frame {
    size: (i32, i32),
    grid: (i32, i32),
    src: glow::Texture,
    a: Target,
    b: Target,
    out: Target,
}

pub(crate) struct GpuBlur {
    egl: Egl,
    display: egl::Display,
    ctx: egl::Context,
    gl: glow::Context,
    down: glow::Program,
    blur: glow::Program,
    compose: glow::Program,
    mask_tex: glow::Texture,
    /// Máscara já enviada (evita reenviar quando não mudou).
    mask: Option<Arc<Vec<u8>>>,
    mask_size: (i32, i32),
    frame: Option<Frame>,
    pub renderer: String,
}

// SAFETY: o contexto GL só é usado entre make_current/release, com acesso exclusivo (&mut).
unsafe impl Send for GpuBlur {}

/// Nome do driver do kernel de um nó DRM (i915, xe, amdgpu, nvidia...).
fn driver_of(node: &str) -> Option<String> {
    let name = node.rsplit('/').next()?;
    let link = std::fs::read_link(format!("/sys/class/drm/{name}/device/driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// Restringe o EGL ao Mesa em máquinas com GPU integrada: só de carregar o driver
/// EGL da NVIDIA o processo já abre a placa, o que pode impedi-la de dormir.
/// Chamar no início do processo, antes de criar threads. Respeita a variável já definida.
pub fn prefer_integrated_egl() {
    const VAR: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
    const MESA: &str = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
    let integrated = std::fs::read_dir("/sys/class/drm").is_ok_and(|d| {
        d.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            matches!(driver_of(&name).as_deref(), Some("i915" | "xe" | "amdgpu"))
        })
    });
    if integrated && std::env::var_os(VAR).is_none() && std::path::Path::new(MESA).is_file() {
        std::env::set_var(VAR, MESA);
    }
}

fn open_display(egl: &Egl) -> Result<egl::Display> {
    type QueryDevices = unsafe extern "system" fn(i32, *mut *mut c_void, *mut i32) -> u32;
    type QueryString = unsafe extern "system" fn(*mut c_void, i32) -> *const c_char;
    let proc = |n: &str| egl.get_proc_address(n).with_context(|| format!("EGL sem {n}"));
    // SAFETY: assinaturas definidas por EGL_EXT_device_enumeration / device_query.
    let (query, string) = unsafe {
        (
            std::mem::transmute::<extern "system" fn(), QueryDevices>(proc("eglQueryDevicesEXT")?),
            std::mem::transmute::<extern "system" fn(), QueryString>(proc("eglQueryDeviceStringEXT")?),
        )
    };
    let mut devices = [std::ptr::null_mut::<c_void>(); 16];
    let mut n = 0;
    // SAFETY: o vetor tem o tamanho informado.
    ensure!(unsafe { query(16, devices.as_mut_ptr(), &mut n) } != 0, "eglQueryDevicesEXT falhou");
    for &dev in &devices[..n.max(0) as usize] {
        // SAFETY: dispositivo devolvido acima; a string (ou nulo) pertence ao EGL.
        let file = unsafe { string(dev, DRM_DEVICE_FILE_EXT) };
        if file.is_null() {
            continue;
        }
        let file = unsafe { CStr::from_ptr(file) }.to_string_lossy().into_owned();
        if !matches!(driver_of(&file).as_deref(), Some("i915" | "xe" | "amdgpu")) {
            continue;
        }
        // SAFETY: handle de dispositivo válido para a plataforma DEVICE_EXT.
        if let Ok(d) = unsafe { egl.get_platform_display(PLATFORM_DEVICE_EXT, dev, &[egl::ATTRIB_NONE]) } {
            if egl.initialize(d).is_ok() {
                return Ok(d);
            }
        }
    }
    bail!("nenhuma GPU integrada com EGL")
}

unsafe fn program(gl: &glow::Context, fragment: &str, samplers: &[&str]) -> Result<glow::Program> {
    let p = gl.create_program().map_err(|e| anyhow!(e))?;
    for (kind, src) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, fragment)] {
        let s = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
        gl.shader_source(s, src);
        gl.compile_shader(s);
        ensure!(gl.get_shader_compile_status(s), "shader: {}", gl.get_shader_info_log(s));
        gl.attach_shader(p, s);
        gl.delete_shader(s);
    }
    gl.link_program(p);
    ensure!(gl.get_program_link_status(p), "programa: {}", gl.get_program_info_log(p));
    gl.use_program(Some(p));
    for (unit, name) in samplers.iter().enumerate() {
        gl.uniform_1_i32(gl.get_uniform_location(p, name).as_ref(), unit as i32);
    }
    Ok(p)
}

unsafe fn texture(gl: &glow::Context, internal: u32, format: u32, ty: u32, (w, h): (i32, i32), filter: u32) -> Result<glow::Texture> {
    let t = gl.create_texture().map_err(|e| anyhow!(e))?;
    gl.bind_texture(glow::TEXTURE_2D, Some(t));
    gl.tex_image_2d(glow::TEXTURE_2D, 0, internal as i32, w, h, 0, format, ty, None);
    for p in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
        gl.tex_parameter_i32(glow::TEXTURE_2D, p, filter as i32);
    }
    for p in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
        gl.tex_parameter_i32(glow::TEXTURE_2D, p, glow::CLAMP_TO_EDGE as i32);
    }
    Ok(t)
}

unsafe fn target(gl: &glow::Context, internal: u32, ty: u32, size: (i32, i32)) -> Result<Target> {
    let tex = texture(gl, internal, glow::RGBA, ty, size, glow::LINEAR)?;
    let fbo = gl.create_framebuffer().map_err(|e| anyhow!(e))?;
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
    gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
    ensure!(gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE, "framebuffer incompleto");
    Ok(Target { tex, fbo })
}

unsafe fn draw(gl: &glow::Context, to: &Target, (w, h): (i32, i32), textures: &[glow::Texture]) {
    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(to.fbo));
    gl.viewport(0, 0, w, h);
    for (unit, &t) in textures.iter().enumerate() {
        gl.active_texture(glow::TEXTURE0 + unit as u32);
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
    }
    gl.draw_arrays(glow::TRIANGLES, 0, 3);
    gl.active_texture(glow::TEXTURE0);
}

impl GpuBlur {
    pub fn new(mask_w: usize, mask_h: usize) -> Result<Self> {
        // SAFETY: carrega a libEGL do sistema.
        let egl = unsafe { Egl::load_required() }.map_err(|e| anyhow!("libEGL: {e}"))?;
        let display = open_display(&egl)?;
        egl.bind_api(egl::OPENGL_API)?;
        let config = egl
            .choose_first_config(display, &[egl::RENDERABLE_TYPE, egl::OPENGL_BIT, egl::SURFACE_TYPE, 0, egl::NONE])?
            .context("sem configuração EGL")?;
        let ctx = egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_MAJOR_VERSION, 3, egl::CONTEXT_MINOR_VERSION, 3, egl::CONTEXT_OPENGL_PROFILE_MASK, egl::CONTEXT_OPENGL_CORE_PROFILE_BIT, egl::NONE],
        )?;
        egl.make_current(display, None, None, Some(ctx))?;
        // SAFETY: contexto corrente nesta thread; ponteiros vindos do próprio EGL.
        let built = unsafe {
            let gl = glow::Context::from_loader_function(|n| egl.get_proc_address(n).map_or(std::ptr::null(), |f| f as *const c_void));
            (|| -> Result<_> {
                let renderer = gl.get_parameter_string(glow::RENDERER);
                ensure!(!renderer.to_lowercase().contains("llvmpipe"), "OpenGL por software ({renderer})");
                let down = program(&gl, DOWN, &["src", "mask"])?;
                let blur = program(&gl, BLUR, &["src"])?;
                let compose = program(&gl, COMPOSE, &["src", "mask", "blurred"])?;
                let mask_size = (mask_w as i32, mask_h as i32);
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                let mask_tex = texture(&gl, glow::R8, glow::RED, glow::UNSIGNED_BYTE, mask_size, glow::LINEAR)?;
                let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
                gl.bind_vertex_array(Some(vao));
                Ok((renderer, down, blur, compose, mask_tex, mask_size))
            })()
            .map(|v| (gl, v))
        };
        egl.make_current(display, None, None, None)?;
        let (gl, (renderer, down, blur, compose, mask_tex, mask_size)) = built?;
        Ok(Self { egl, display, ctx, gl, down, blur, compose, mask_tex, mask: None, mask_size, frame: None, renderer })
    }

    pub fn supports(info: &VideoInfo) -> bool {
        info.format() == VideoFormat::Yuy2 && info.width() % 2 == 0
    }

    /// Devolve um frame novo com o fundo embaçado; `input` não é alterado.
    pub fn composite(&mut self, input: &gst::Buffer, info: &VideoInfo, mask: Option<&Arc<Vec<u8>>>, strength: f32) -> Result<gst::Buffer> {
        ensure!(Self::supports(info), "formato não suportado na GPU");
        let src = VideoFrameRef::from_buffer_ref_readable(input, info).map_err(|_| anyhow!("frame ilegível"))?;
        let mut output = gst::Buffer::with_size(info.size())?;
        input.copy_into(output.make_mut(), gst::BufferCopyFlags::FLAGS | gst::BufferCopyFlags::TIMESTAMPS, ..)?;
        // A API corrente é por thread, e a thread de efeitos muda quando a cadeia é recriada.
        self.egl.bind_api(egl::OPENGL_API)?;
        self.egl.make_current(self.display, None, None, Some(self.ctx))?;
        let r = {
            let mut dst = VideoFrameRef::from_buffer_ref_writable(output.make_mut(), info).map_err(|_| anyhow!("frame sem escrita"))?;
            let stride = info.comp_stride(0) as usize;
            // SAFETY: contexto corrente; os planos têm stride * altura bytes.
            unsafe { self.render(src.plane_data(0)?, dst.plane_data_mut(0)?, stride, (info.width() as i32, info.height() as i32), mask, strength) }
        };
        self.egl.make_current(self.display, None, None, None)?;
        r?;
        Ok(output)
    }

    unsafe fn render(&mut self, src: &[u8], dst: &mut [u8], stride: usize, size: (i32, i32), mask: Option<&Arc<Vec<u8>>>, strength: f32) -> Result<()> {
        let gl = &self.gl;
        let (w, h) = size;
        ensure!(stride % 4 == 0 && src.len() >= stride * h as usize && dst.len() >= stride * h as usize, "layout de frame inesperado");
        if self.frame.as_ref().map(|f| f.size) != Some(size) {
            if let Some(f) = self.frame.take() {
                gl.delete_texture(f.src);
                for t in [f.a, f.b, f.out] {
                    gl.delete_framebuffer(t.fbo);
                    gl.delete_texture(t.tex);
                }
            }
            let grid = ((w / 4).max(1), (h / 4).max(1));
            self.frame = Some(Frame {
                size,
                grid,
                src: texture(gl, glow::RGBA8, glow::RGBA, glow::UNSIGNED_BYTE, (w / 2, h), glow::NEAREST)?,
                a: target(gl, glow::RGBA32F, glow::FLOAT, grid)?,
                b: target(gl, glow::RGBA32F, glow::FLOAT, grid)?,
                out: target(gl, glow::RGBA8, glow::UNSIGNED_BYTE, (w / 2, h))?,
            });
        }
        let f = self.frame.as_ref().context("sem texturas")?;

        // Máscara: sem ela, tudo é fundo.
        let changed = match (mask, &self.mask) {
            (Some(new), Some(old)) => !Arc::ptr_eq(new, old),
            _ => true,
        };
        if changed {
            let empty;
            let data: &[u8] = match mask {
                Some(m) => m,
                None => {
                    empty = vec![0; (self.mask_size.0 * self.mask_size.1) as usize];
                    &empty
                }
            };
            gl.bind_texture(glow::TEXTURE_2D, Some(self.mask_tex));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, self.mask_size.0, self.mask_size.1, glow::RED, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(data));
            self.mask = mask.cloned();
        }

        gl.bind_texture(glow::TEXTURE_2D, Some(f.src));
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (stride / 4) as i32);
        gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, w / 2, h, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(src));

        let loc = |p, n| gl.get_uniform_location(p, n);
        gl.use_program(Some(self.down));
        gl.uniform_2_i32(loc(self.down, "size").as_ref(), w, h);
        gl.uniform_2_i32(loc(self.down, "grid").as_ref(), f.grid.0, f.grid.1);
        draw(gl, &f.a, f.grid, &[f.src, self.mask_tex]);

        gl.use_program(Some(self.blur));
        gl.uniform_1_i32(loc(self.blur, "radius").as_ref(), 1 + (strength * 7.0).round() as i32);
        let dir = loc(self.blur, "dir");
        for _ in 0..2 {
            gl.uniform_2_i32(dir.as_ref(), 1, 0);
            draw(gl, &f.b, f.grid, &[f.a.tex]);
            gl.uniform_2_i32(dir.as_ref(), 0, 1);
            draw(gl, &f.a, f.grid, &[f.b.tex]);
        }

        gl.use_program(Some(self.compose));
        gl.uniform_2_i32(loc(self.compose, "size").as_ref(), w, h);
        draw(gl, &f.out, (w / 2, h), &[f.src, self.mask_tex, f.a.tex]);

        gl.pixel_store_i32(glow::PACK_ROW_LENGTH, (stride / 4) as i32);
        gl.read_pixels(0, 0, w / 2, h, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(dst));
        let e = gl.get_error();
        ensure!(e == glow::NO_ERROR, "erro OpenGL 0x{e:x}");
        Ok(())
    }
}

impl Drop for GpuBlur {
    fn drop(&mut self) {
        // O contexto leva junto texturas e programas. O display é compartilhado: não é encerrado.
        let _ = self.egl.destroy_context(self.display, self.ctx);
    }
}
