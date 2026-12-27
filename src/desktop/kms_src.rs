//! `picokmssrc`: a GStreamer GL source with the HDR desktop of one physical monitor.
//!
//! Each frame it asks `pico-kms-fd` (the only privileged part, `src/bin/pico-kms-fd.rs`) for
//! the DMA-BUFs the monitor is scanning out, imports them as EGL images and draws one pass into
//! a 10-bit RGB texture at the stream's size: the primary plane (PQ / BT.2020 signal, FP16 or
//! 10-bit), the hardware cursor blended the way the display blends it, and the headset mapping
//! from `super::hdr` with the live `min-nits` / `max-nits`. With `sdr` (the default output) the
//! result is sRGB / BT.709 for an ordinary SDR stream, else it stays a PQ / BT.2020 signal for
//! HDR10. CUDA converts it for NVENC.
//!
//! Runs inside the `--gst-pipeline` helper process, which registers it.

use std::ffi::{CString, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, Stdio};
use std::sync::{LazyLock, Mutex};

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use gst_base::subclass::prelude::*;
use gst_gl::prelude::*;
use gst_gl::subclass::prelude::*;
use gstreamer as gst;
use gstreamer_base as gst_base;
use gstreamer_gl as gst_gl;

use super::kms_wire::{FRAME_LEN, Frame, Plane, REQUEST_FRAME};

pub const ELEMENT: &str = "picokmssrc";

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        ELEMENT,
        gst::DebugColorFlags::empty(),
        Some("HDR desktop from the KMS scanout buffer"),
    )
});

/// Register `picokmssrc` in this process.
pub fn register() -> Result<(), glib::BoolError> {
    gst::Element::register(None, ELEMENT, gst::Rank::NONE, KmsSrc::static_type())
}

glib::wrapper! {
    pub struct KmsSrc(ObjectSubclass<imp::KmsSrc>)
        @extends gst_gl::GLBaseSrc, gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

// ---- GL / EGL entry points ---------------------------------------------------------------------

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_TEXTURE1: u32 = 0x84C1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_TRIANGLES: u32 = 4;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_BLEND: u32 = 0x0BE2;
const GL_SCISSOR_TEST: u32 = 0x0C11;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_RGBA: u32 = 0x1908;
const GL_RGBA8: i32 = 0x8058;
const GL_RGB10_A2: i32 = 0x8059;
const GL_RGBA16F: i32 = 0x881A;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNSIGNED_INT_2_10_10_10_REV: u32 = 0x8368;
const GL_HALF_FLOAT: u32 = 0x140B;
const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;

const EGL_NONE: i32 = 0x3038;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DMA_BUF_IOCTL_SYNC` and its flags.
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_END: u64 = 4;

/// How a linear plane of `fourcc` is uploaded: (internal format, type, bytes per pixel, BGR
/// channel order).
fn upload_format(fourcc: u32) -> Option<(i32, u32, u32, bool)> {
    Some(match &fourcc.to_le_bytes() {
        b"AB24" | b"XB24" => (GL_RGBA8, GL_UNSIGNED_BYTE, 4, false),
        b"AR24" | b"XR24" => (GL_RGBA8, GL_UNSIGNED_BYTE, 4, true),
        b"AB30" | b"XB30" => (GL_RGB10_A2, GL_UNSIGNED_INT_2_10_10_10_REV, 4, false),
        b"AR30" | b"XR30" => (GL_RGB10_A2, GL_UNSIGNED_INT_2_10_10_10_REV, 4, true),
        b"AB4H" | b"XB4H" => (GL_RGBA16F, GL_HALF_FLOAT, 8, false),
        b"AR4H" | b"XR4H" => (GL_RGBA16F, GL_HALF_FLOAT, 8, true),
        _ => return None,
    })
}

type EglImage = *mut c_void;

macro_rules! gl_api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)? = $sym:literal;)*) => {
        #[allow(non_snake_case)]
        struct Gl { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Gl {
            fn load(ctx: &gst_gl::GLContext) -> Result<Gl, String> {
                Ok(Gl { $($name: {
                    let p = lookup(ctx, $sym);
                    if p.is_null() { return Err(format!("{} not available", $sym)); }
                    // SAFETY: the symbol has this C signature.
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                },)* })
            }
        }
    };
}

gl_api! {
    gen_textures: fn(i32, *mut u32) = "glGenTextures";
    delete_textures: fn(i32, *const u32) = "glDeleteTextures";
    bind_texture: fn(u32, u32) = "glBindTexture";
    tex_parameteri: fn(u32, u32, i32) = "glTexParameteri";
    tex_image_2d: fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void) = "glTexImage2D";
    pixel_storei: fn(u32, i32) = "glPixelStorei";
    active_texture: fn(u32) = "glActiveTexture";
    image_target_texture: fn(u32, EglImage) = "glEGLImageTargetTexture2DOES";
    gen_framebuffers: fn(i32, *mut u32) = "glGenFramebuffers";
    delete_framebuffers: fn(i32, *const u32) = "glDeleteFramebuffers";
    bind_framebuffer: fn(u32, u32) = "glBindFramebuffer";
    framebuffer_texture_2d: fn(u32, u32, u32, u32, i32) = "glFramebufferTexture2D";
    check_framebuffer_status: fn(u32) -> u32 = "glCheckFramebufferStatus";
    gen_vertex_arrays: fn(i32, *mut u32) = "glGenVertexArrays";
    delete_vertex_arrays: fn(i32, *const u32) = "glDeleteVertexArrays";
    bind_vertex_array: fn(u32) = "glBindVertexArray";
    viewport: fn(i32, i32, i32, i32) = "glViewport";
    disable: fn(u32) = "glDisable";
    clear_color: fn(f32, f32, f32, f32) = "glClearColor";
    clear: fn(u32) = "glClear";
    draw_arrays: fn(u32, i32, i32) = "glDrawArrays";
    create_shader: fn(u32) -> u32 = "glCreateShader";
    shader_source: fn(u32, i32, *const *const i8, *const i32) = "glShaderSource";
    compile_shader: fn(u32) = "glCompileShader";
    get_shaderiv: fn(u32, u32, *mut i32) = "glGetShaderiv";
    get_shader_info_log: fn(u32, i32, *mut i32, *mut i8) = "glGetShaderInfoLog";
    delete_shader: fn(u32) = "glDeleteShader";
    create_program: fn() -> u32 = "glCreateProgram";
    attach_shader: fn(u32, u32) = "glAttachShader";
    link_program: fn(u32) = "glLinkProgram";
    get_programiv: fn(u32, u32, *mut i32) = "glGetProgramiv";
    get_program_info_log: fn(u32, i32, *mut i32, *mut i8) = "glGetProgramInfoLog";
    delete_program: fn(u32) = "glDeleteProgram";
    use_program: fn(u32) = "glUseProgram";
    get_uniform_location: fn(u32, *const i8) -> i32 = "glGetUniformLocation";
    uniform1i: fn(i32, i32) = "glUniform1i";
    uniform1f: fn(i32, f32) = "glUniform1f";
    uniform4f: fn(i32, f32, f32, f32, f32) = "glUniform4f";
    egl_get_current_display: fn() -> *mut c_void = "eglGetCurrentDisplay";
    egl_create_image: fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> EglImage = "eglCreateImageKHR";
    egl_destroy_image: fn(*mut c_void, EglImage) -> u32 = "eglDestroyImageKHR";
    egl_get_error: fn() -> i32 = "eglGetError";
}

/// `name` from the GL context, else from libEGL / the process.
fn lookup(ctx: &gst_gl::GLContext, name: &str) -> *mut c_void {
    let p = ctx.proc_address(name) as *mut c_void;
    if !p.is_null() {
        return p;
    }
    let Ok(c) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY: dlopen / dlsym with valid C strings.
    unsafe {
        let p = libc::dlsym(libc::RTLD_DEFAULT, c.as_ptr());
        if !p.is_null() {
            return p;
        }
        let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
        if lib.is_null() {
            return std::ptr::null_mut();
        }
        libc::dlsym(lib, c.as_ptr())
    }
}

struct Uniforms {
    src: i32,
    cursor: i32,
    src_bgr: i32,
    cursor_bgr: i32,
    src_rect: i32,
    has_cursor: i32,
    cursor_rect: i32,
    cursor_src: i32,
    cursor_premult: i32,
    map: i32,
    sdr: i32,
    min_nits: i32,
    max_nits: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimaryKey {
    fb_id: u32,
    inode: u64,
    width: u32,
    height: u32,
    fourcc: u32,
    pitch: u32,
    offset: u32,
    modifier: u64,
    external: bool,
}

impl PrimaryKey {
    fn from_plane(p: &Plane, external: bool) -> Self {
        Self {
            fb_id: p.fb_id,
            inode: p.inode,
            width: p.width,
            height: p.height,
            fourcc: p.fourcc,
            pitch: p.pitch,
            offset: p.offset,
            modifier: p.modifier,
            external,
        }
    }
}

struct PrimaryImageCache<T: Copy> {
    entries: Vec<(PrimaryKey, T)>,
    cap: usize,
}

impl<T: Copy> PrimaryImageCache<T> {
    fn new(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            cap: cap.max(1),
        }
    }

    fn get(&mut self, key: PrimaryKey) -> Option<T> {
        let idx = self.entries.iter().position(|(k, _)| *k == key)?;
        let item = self.entries.remove(idx);
        let val = item.1;
        self.entries.push(item);
        Some(val)
    }

    fn insert(&mut self, key: PrimaryKey, val: T) -> Option<T> {
        if let Some(idx) = self.entries.iter().position(|(k, _)| *k == key) {
            let (_, old) = self.entries.remove(idx);
            self.entries.push((key, val));
            return Some(old);
        }
        let evicted = if self.entries.len() >= self.cap {
            Some(self.entries.remove(0).1)
        } else {
            None
        };
        self.entries.push((key, val));
        evicted
    }

    fn drain(&mut self) -> Vec<T> {
        self.entries.drain(..).map(|(_, v)| v).collect()
    }
}

/// GL objects; made and freed on the GL thread.
struct GlState {
    gl: Gl,
    display: *mut c_void,
    program: u32,
    u: Uniforms,
    program_ext: Option<(u32, Uniforms)>,
    vao: u32,
    fbo: u32,
    src_tex: u32,
    src_ext_tex: u32,
    cursor_tex: u32,
    primary_cache: PrimaryImageCache<EglImage>,
    /// The cursor buffer in `cursor_tex` (FB id, inode) and its channel order. A new cursor
    /// shape is always drawn into another buffer, so a change of buffer means a new upload.
    cursor_loaded: Option<(u32, u64, bool)>,
}

// SAFETY: only used on the GL thread; the Mutex only moves it between calls.
unsafe impl Send for GlState {}

fn compile(gl: &Gl, kind: u32, src: &str) -> Result<u32, String> {
    let c = CString::new(src).map_err(|e| e.to_string())?;
    // SAFETY: GL calls on the current context with valid pointers.
    unsafe {
        let s = (gl.create_shader)(kind);
        let ptr = c.as_ptr();
        (gl.shader_source)(s, 1, &ptr, std::ptr::null());
        (gl.compile_shader)(s);
        let mut ok = 0;
        (gl.get_shaderiv)(s, GL_COMPILE_STATUS, &mut ok);
        if ok == 0 {
            let mut log = vec![0i8; 4096];
            let mut n = 0;
            (gl.get_shader_info_log)(s, log.len() as i32, &mut n, log.as_mut_ptr());
            (gl.delete_shader)(s);
            let log: Vec<u8> = log[..n.max(0) as usize].iter().map(|&b| b as u8).collect();
            return Err(String::from_utf8_lossy(&log).into_owned());
        }
        Ok(s)
    }
}

impl GlState {
    fn new(ctx: &gst_gl::GLContext) -> Result<GlState, String> {
        let gl = Gl::load(ctx)?;
        // SAFETY: GL calls on the current context.
        let display = unsafe { (gl.egl_get_current_display)() };
        if display.is_null() {
            return Err("the GL context is not EGL (set GST_GL_PLATFORM=egl)".into());
        }
        let is_desktop_gl = ctx.gl_api().contains(gst_gl::GLAPI::OPENGL3);
        let header = if is_desktop_gl {
            "#version 330 core\n"
        } else if ctx.gl_version().0 >= 3 {
            "#version 300 es\nprecision highp float;\n"
        } else {
            return Err("needs OpenGL 3.3 or OpenGL ES 3".into());
        };
        let link_prog = |frag_src: &str| -> Result<(u32, Uniforms), String> {
            let vs = compile(&gl, GL_VERTEX_SHADER, &format!("{header}{}", super::hdr::VERTEX_SHADER))?;
            let fs = match compile(&gl, GL_FRAGMENT_SHADER, frag_src) {
                Ok(s) => s,
                Err(e) => {
                    unsafe { (gl.delete_shader)(vs) };
                    return Err(e);
                }
            };
            unsafe {
                let program = (gl.create_program)();
                (gl.attach_shader)(program, vs);
                (gl.attach_shader)(program, fs);
                (gl.link_program)(program);
                (gl.delete_shader)(vs);
                (gl.delete_shader)(fs);
                let mut ok = 0;
                (gl.get_programiv)(program, GL_LINK_STATUS, &mut ok);
                if ok == 0 {
                    let mut log = vec![0i8; 4096];
                    let mut n = 0;
                    (gl.get_program_info_log)(program, log.len() as i32, &mut n, log.as_mut_ptr());
                    (gl.delete_program)(program);
                    let log: Vec<u8> = log[..n.max(0) as usize].iter().map(|&b| b as u8).collect();
                    return Err(format!("link: {}", String::from_utf8_lossy(&log)));
                }
                let loc = |name: &std::ffi::CStr| (gl.get_uniform_location)(program, name.as_ptr());
                Ok((
                    program,
                    Uniforms {
                        src: loc(c"u_src"),
                        cursor: loc(c"u_cursor"),
                        src_bgr: loc(c"u_src_bgr"),
                        cursor_bgr: loc(c"u_cursor_bgr"),
                        src_rect: loc(c"u_src_rect"),
                        has_cursor: loc(c"u_has_cursor"),
                        cursor_rect: loc(c"u_cursor_rect"),
                        cursor_src: loc(c"u_cursor_src"),
                        cursor_premult: loc(c"u_cursor_premult"),
                        map: loc(c"u_map"),
                        sdr: loc(c"u_sdr"),
                        min_nits: loc(c"u_min_nits"),
                        max_nits: loc(c"u_max_nits"),
                    },
                ))
            }
        };
        let (program, u) = link_prog(&format!("{header}{}", super::hdr::fragment_shader()))?;
        let program_ext = link_prog(&format!(
            "{header}{}",
            super::hdr::fragment_shader_external(!is_desktop_gl)
        ))
        .ok();
        // SAFETY: GL calls on the current context with valid pointers.
        unsafe {
            let (mut vao, mut fbo) = (0, 0);
            let mut tex = [0u32; 3];
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.gen_framebuffers)(1, &mut fbo);
            (gl.gen_textures)(3, tex.as_mut_ptr());
            for t in [tex[0], tex[1]] {
                (gl.bind_texture)(GL_TEXTURE_2D, t);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }
            (gl.bind_texture)(GL_TEXTURE_2D, 0);
            (gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, tex[2]);
            (gl.tex_parameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (gl.tex_parameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, 0);
            Ok(GlState {
                gl,
                display,
                program,
                u,
                program_ext,
                vao,
                fbo,
                src_tex: tex[0],
                src_ext_tex: tex[2],
                cursor_tex: tex[1],
                primary_cache: PrimaryImageCache::new(4),
                cursor_loaded: None,
            })
        }
    }

    fn import(&self, p: &Plane, fd: RawFd) -> Result<EglImage, String> {
        let mut attrs = vec![
            EGL_WIDTH,
            p.width as i32,
            EGL_HEIGHT,
            p.height as i32,
            EGL_LINUX_DRM_FOURCC_EXT,
            p.fourcc as i32,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            p.offset as i32,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            p.pitch as i32,
        ];
        if p.modifier != DRM_FORMAT_MOD_INVALID {
            attrs.extend([
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                (p.modifier & 0xffff_ffff) as u32 as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                (p.modifier >> 32) as u32 as i32,
            ]);
        }
        attrs.push(EGL_NONE);
        // SAFETY: valid display and attribute list; EGL dups the fd.
        let img = unsafe {
            (self.gl.egl_create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        if img.is_null() {
            // SAFETY: plain EGL call.
            let err = unsafe { (self.gl.egl_get_error)() };
            return Err(format!(
                "eglCreateImage {}x{} {} modifier 0x{:x}: 0x{err:x}",
                p.width,
                p.height,
                super::kms_wire::fourcc_name(p.fourcc),
                p.modifier
            ));
        }
        Ok(img)
    }

    /// Copy linear plane `p` into texture `tex` through a CPU mapping. NVIDIA imports linear
    /// buffers only as external textures, which its desktop GL cannot sample; cursor buffers
    /// are small, and linear scanout is rare. Returns the BGR flag.
    fn upload(&self, p: &Plane, fd: RawFd, tex: u32) -> Result<bool, String> {
        let (internal, kind, bpp, bgr) = upload_format(p.fourcc)
            .ok_or_else(|| format!("cannot upload {}", super::kms_wire::fourcc_name(p.fourcc)))?;
        if p.pitch % bpp != 0 || p.pitch < p.width * bpp {
            return Err(format!("odd pitch {} for width {}", p.pitch, p.width));
        }
        let len = p.offset as usize + p.pitch as usize * p.height as usize;
        // SAFETY: a read-only shared mapping of `len` bytes of the DMA-BUF, unmapped below.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        let sync = |flags: u64| {
            // SAFETY: DMA_BUF_IOCTL_SYNC takes a u64 of flags.
            unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &flags) };
        };
        sync(DMA_BUF_SYNC_READ);
        let gl = &self.gl;
        // SAFETY: GL calls on the current context; the mapping covers every row read.
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, tex);
            (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, (p.pitch / bpp) as i32);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                internal,
                p.width as i32,
                p.height as i32,
                0,
                GL_RGBA,
                kind,
                (map as *const u8).add(p.offset as usize) as *const c_void,
            );
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
            (gl.bind_texture)(GL_TEXTURE_2D, 0);
        }
        sync(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END);
        // SAFETY: unmapping what was mapped above.
        unsafe { libc::munmap(map, len) };
        Ok(bgr)
    }

    fn import_cached(&mut self, p: &Plane, fd: RawFd, external: bool) -> Result<EglImage, String> {
        let key = PrimaryKey::from_plane(p, external);
        if let Some(img) = self.primary_cache.get(key) {
            return Ok(img);
        }
        let img = self.import(p, fd)?;
        if let Some(evicted) = self.primary_cache.insert(key, img) {
            unsafe { (self.gl.egl_destroy_image)(self.display, evicted) };
        }
        Ok(img)
    }

    /// Draw `frame` into `target` (a texture of `w` x `h`).
    fn draw(
        &mut self,
        frame: &Frame,
        fds: &[OwnedFd],
        target: u32,
        (w, h): (i32, i32),
        settings: &Settings,
    ) -> Result<(), String> {
        let mut fd_iter = fds.iter();
        // Primary plane: zero-copy via cached EGLImage (including external OES for linear),
        // falling back to CPU upload only if external import is unavailable or rejected.
        let primary = match frame.primary {
            Some(p) => {
                let fd = fd_iter.next().ok_or("primary plane without a buffer")?;
                if p.modifier == DRM_FORMAT_MOD_LINEAR {
                    if self.program_ext.is_some()
                        && let Ok(img) = self.import_cached(&p, fd.as_raw_fd(), true)
                    {
                        Some((p, Some((img, true)), false))
                    } else {
                        let bgr = self.upload(&p, fd.as_raw_fd(), self.src_tex)?;
                        Some((p, None, bgr))
                    }
                } else {
                    let img = self.import_cached(&p, fd.as_raw_fd(), false)?;
                    Some((p, Some((img, false)), false))
                }
            }
            None => None,
        };
        let cursor = match (frame.cursor, fd_iter.next()) {
            (Some(c), Some(fd)) if c.crtc[2] > 0 && c.crtc[3] > 0 => {
                let loaded = self
                    .cursor_loaded
                    .filter(|&(id, ino, _)| (id, ino) == (c.fb_id, c.inode))
                    .map(|(_, _, bgr)| bgr);
                match loaded {
                    Some(bgr) => Some((c, bgr)),
                    None => match self.upload(&c, fd.as_raw_fd(), self.cursor_tex) {
                        Ok(bgr) => {
                            self.cursor_loaded = Some((c.fb_id, c.inode, bgr));
                            Some((c, bgr))
                        }
                        Err(e) => {
                            gst::warning!(CAT, "cursor not uploaded: {e}");
                            self.cursor_loaded = None;
                            None
                        }
                    },
                }
            }
            _ => None,
        };
        let gl = &self.gl;
        // SAFETY: GL calls on the current context; cached images remain owned by `primary_cache`.
        unsafe {
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, self.fbo);
            (gl.framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                target,
                0,
            );
            let status = (gl.check_framebuffer_status)(GL_FRAMEBUFFER);
            if status != GL_FRAMEBUFFER_COMPLETE {
                (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                return Err(format!("framebuffer incomplete: 0x{status:x}"));
            }
            (gl.viewport)(0, 0, w, h);
            (gl.disable)(GL_BLEND);
            (gl.disable)(GL_SCISSOR_TEST);
            match primary {
                None => {
                    // Monitor off: black.
                    (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
                    (gl.clear)(GL_COLOR_BUFFER_BIT);
                }
                Some((p, img_opt, bgr)) => {
                    let is_ext = matches!(img_opt, Some((_, true)));
                    let (prog, u) = if is_ext {
                        let (ep, eu) = self.program_ext.as_ref().unwrap();
                        (*ep, eu)
                    } else {
                        (self.program, &self.u)
                    };
                    let tex_target = if is_ext { GL_TEXTURE_EXTERNAL_OES } else { GL_TEXTURE_2D };
                    let tex_id = if is_ext { self.src_ext_tex } else { self.src_tex };
                    (gl.use_program)(prog);
                    (gl.active_texture)(GL_TEXTURE0);
                    (gl.bind_texture)(tex_target, tex_id);
                    if let Some((img, _)) = img_opt {
                        (gl.image_target_texture)(tex_target, img);
                    }
                    (gl.uniform1i)(u.src, 0);
                    (gl.uniform1i)(u.src_bgr, i32::from(bgr));
                    let [sx, sy, sw, sh] = rect_in_buffer(&p);
                    (gl.uniform4f)(u.src_rect, sx, sy, sw, sh);
                    (gl.uniform1i)(u.cursor, 1);
                    match cursor {
                        Some((c, bgr)) => {
                            (gl.active_texture)(GL_TEXTURE1);
                            (gl.bind_texture)(GL_TEXTURE_2D, self.cursor_tex);
                            (gl.active_texture)(GL_TEXTURE0);
                            (gl.uniform1i)(u.cursor_bgr, i32::from(bgr));
                            let (mw, mh) = (frame.mode_w.max(1) as f32, frame.mode_h.max(1) as f32);
                            (gl.uniform1i)(u.has_cursor, 1);
                            (gl.uniform4f)(
                                u.cursor_rect,
                                c.crtc[0] as f32 / mw,
                                c.crtc[1] as f32 / mh,
                                c.crtc[2] as f32 / mw,
                                c.crtc[3] as f32 / mh,
                            );
                            let [cx, cy, cw, ch] = rect_in_buffer(&c);
                            (gl.uniform4f)(u.cursor_src, cx, cy, cw, ch);
                            // "pixel blend mode" 1 = coverage (straight alpha).
                            (gl.uniform1i)(u.cursor_premult, i32::from(c.blend != 1));
                        }
                        None => (gl.uniform1i)(u.has_cursor, 0),
                    }
                    (gl.uniform1i)(u.map, i32::from(settings.map));
                    (gl.uniform1i)(u.sdr, i32::from(settings.sdr));
                    (gl.uniform1f)(u.min_nits, settings.min_nits);
                    (gl.uniform1f)(u.max_nits, settings.max_nits);
                    (gl.bind_vertex_array)(self.vao);
                    (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
                    (gl.bind_vertex_array)(0);
                    (gl.active_texture)(GL_TEXTURE1);
                    (gl.bind_texture)(GL_TEXTURE_2D, 0);
                    (gl.active_texture)(GL_TEXTURE0);
                    (gl.bind_texture)(tex_target, 0);
                    (gl.use_program)(0);
                }
            }
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        }
        Ok(())
    }

    fn free(mut self) {
        let gl = &self.gl;
        // SAFETY: GL calls on the current context.
        unsafe {
            for img in self.primary_cache.drain() {
                (gl.egl_destroy_image)(self.display, img);
            }
            (gl.delete_program)(self.program);
            if let Some((ep, _)) = self.program_ext.take() {
                (gl.delete_program)(ep);
            }
            (gl.delete_vertex_arrays)(1, &self.vao);
            (gl.delete_framebuffers)(1, &self.fbo);
            let tex = [self.src_tex, self.cursor_tex, self.src_ext_tex];
            (gl.delete_textures)(3, tex.as_ptr());
        }
    }
}

/// A plane's source rectangle in its buffer, normalized.
fn rect_in_buffer(p: &Plane) -> [f32; 4] {
    let (bw, bh) = (p.width.max(1) as f32, p.height.max(1) as f32);
    let fx = |v: u32| v as f32 / 65536.0;
    if p.src[2] == 0 || p.src[3] == 0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    [
        fx(p.src[0]) / bw,
        fx(p.src[1]) / bh,
        fx(p.src[2]) / bw,
        fx(p.src[3]) / bh,
    ]
}

// ---- The privileged helper ---------------------------------------------------------------------

struct Helper {
    child: Child,
    sock: OwnedFd,
}

impl Helper {
    fn spawn(path: &str, connector: &str) -> Result<Helper, String> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: socketpair writes two descriptors.
        if unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        } != 0
        {
            return Err(format!("socketpair: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: both descriptors are new and owned here.
        let (ours, theirs) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let theirs_raw = theirs.as_raw_fd();
        let mut cmd = Command::new(path);
        cmd.args(["--connector", connector])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                if libc::dup2(theirs_raw, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| format!("{path}: {e}"))?;
        drop(theirs);
        Ok(Helper { child, sock: ours })
    }

    /// The current planes and their DMA-BUFs.
    fn frame(&self) -> Result<(Frame, Vec<OwnedFd>), String> {
        let sock = self.sock.as_raw_fd();
        // SAFETY: one byte from a live buffer.
        if unsafe {
            libc::send(
                sock,
                [REQUEST_FRAME].as_ptr() as *const c_void,
                1,
                libc::MSG_NOSIGNAL,
            )
        } != 1
        {
            return Err(format!("pico-kms-fd: {}", std::io::Error::last_os_error()));
        }
        let mut buf = vec![0u8; FRAME_LEN + 16];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut c_void,
            iov_len: buf.len(),
        };
        // SAFETY: CMSG_SPACE only computes a size.
        let space = unsafe { libc::CMSG_SPACE((2 * std::mem::size_of::<RawFd>()) as u32) } as usize;
        let mut control = vec![0u8; space];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut c_void;
        msg.msg_controllen = space as _;
        // SAFETY: `msg` points at live buffers.
        let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n <= 0 {
            return Err("pico-kms-fd ended (is it allowed to read scanout buffers?)".into());
        }
        let mut fds = Vec::new();
        // SAFETY: walking the control messages the kernel wrote.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let data = libc::CMSG_DATA(cmsg) as *const RawFd;
                    for i in 0..len / std::mem::size_of::<RawFd>() {
                        fds.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(i))));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        let frame = Frame::decode(&buf[..n as usize]).ok_or("bad message from pico-kms-fd")?;
        if fds.len() != frame.fd_count() {
            return Err(format!(
                "pico-kms-fd sent {} buffers for {}",
                fds.len(),
                frame.fd_count()
            ));
        }
        Ok((frame, fds))
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---- The element -------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Settings {
    connector: String,
    helper: String,
    map: bool,
    sdr: bool,
    min_nits: f32,
    max_nits: f32,
}

impl Default for Settings {
    fn default() -> Self {
        let d = super::hdr::DesktopHdr::default();
        Self {
            connector: String::new(),
            helper: "pico-kms-fd".into(),
            map: true,
            sdr: !d.hdr10,
            min_nits: d.min_nits,
            max_nits: d.max_nits,
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct KmsSrc {
        settings: Mutex<Settings>,
        helper: Mutex<Option<Helper>>,
        gl: Mutex<Option<GlState>>,
        frames: Mutex<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for KmsSrc {
        const NAME: &'static str = "PicoKmsSrc";
        type Type = super::KmsSrc;
        type ParentType = gst_gl::GLBaseSrc;
    }

    impl ObjectImpl for KmsSrc {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
                    glib::ParamSpecString::builder("connector")
                        .nick("Connector")
                        .blurb("Monitor to capture (HDMI-A-1, DP-2, ...)")
                        .build(),
                    glib::ParamSpecString::builder("helper")
                        .nick("Helper")
                        .blurb("Path of pico-kms-fd")
                        .default_value(Some("pico-kms-fd"))
                        .build(),
                    glib::ParamSpecBoolean::builder("map")
                        .nick("Map")
                        .blurb("Map the signal for the headset (else pass the PQ signal on)")
                        .default_value(true)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecBoolean::builder("sdr")
                        .nick("SDR")
                        .blurb("Output the mapped picture as sRGB / BT.709 (else PQ / BT.2020 for HDR10)")
                        .default_value(Settings::default().sdr)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecFloat::builder("min-nits")
                        .nick("Black")
                        .blurb("Signal level shown as black, nits")
                        .minimum(0.0)
                        .maximum(1000.0)
                        .default_value(Settings::default().min_nits)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecFloat::builder("max-nits")
                        .nick("White")
                        .blurb("Signal level shown as full panel white, nits")
                        .minimum(0.0)
                        .maximum(1000.0)
                        .default_value(Settings::default().max_nits)
                        .mutable_playing()
                        .build(),
                ]
            });
            PROPS.as_ref()
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            let mut s = self.settings.lock().unwrap();
            match pspec.name() {
                "connector" => {
                    s.connector = value.get::<Option<String>>().unwrap().unwrap_or_default()
                }
                "helper" => {
                    s.helper = value
                        .get::<Option<String>>()
                        .unwrap()
                        .unwrap_or_else(|| "pico-kms-fd".into())
                }
                "map" => s.map = value.get().unwrap(),
                "sdr" => s.sdr = value.get().unwrap(),
                "min-nits" => s.min_nits = value.get().unwrap(),
                "max-nits" => s.max_nits = value.get().unwrap(),
                _ => unreachable!(),
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let s = self.settings.lock().unwrap();
            match pspec.name() {
                "connector" => s.connector.to_value(),
                "helper" => s.helper.to_value(),
                "map" => s.map.to_value(),
                "sdr" => s.sdr.to_value(),
                "min-nits" => s.min_nits.to_value(),
                "max-nits" => s.max_nits.to_value(),
                _ => unreachable!(),
            }
        }

        fn constructed(&self) {
            self.parent_constructed();
            // Paced by the clock at the negotiated frame rate.
            self.obj().set_live(true);
        }
    }

    impl GstObjectImpl for KmsSrc {}

    impl ElementImpl for KmsSrc {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "PICO KMS HDR source",
                    "Source/Video",
                    "HDR desktop of a monitor, read from its scanout buffer",
                    "pico-connect-linux",
                )
            });
            Some(&*META)
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                let caps = gst::Caps::builder("video/x-raw")
                    .features([gst_gl::CAPS_FEATURE_MEMORY_GL_MEMORY])
                    .field("format", "RGB10A2_LE")
                    .field("width", gst::IntRange::new(16, i32::MAX))
                    .field("height", gst::IntRange::new(16, i32::MAX))
                    .field(
                        "framerate",
                        gst::FractionRange::new(
                            gst::Fraction::new(1, 1),
                            gst::Fraction::new(1000, 1),
                        ),
                    )
                    .field("texture-target", "2D")
                    .build();
                vec![
                    gst::PadTemplate::new(
                        "src",
                        gst::PadDirection::Src,
                        gst::PadPresence::Always,
                        &caps,
                    )
                    .unwrap(),
                ]
            });
            TEMPLATES.as_ref()
        }
    }

    impl BaseSrcImpl for KmsSrc {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            let s = self.settings.lock().unwrap().clone();
            if s.connector.is_empty() {
                return Err(gst::error_msg!(
                    gst::ResourceError::Settings,
                    ["no connector set"]
                ));
            }
            let helper = Helper::spawn(&s.helper, &s.connector)
                .map_err(|e| gst::error_msg!(gst::ResourceError::OpenRead, ["{}", e]))?;
            *self.helper.lock().unwrap() = Some(helper);
            *self.frames.lock().unwrap() = 0;
            self.parent_start()
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
            let r = self.parent_stop();
            self.helper.lock().unwrap().take();
            r
        }
    }

    // gstreamer-rs routes PushSrc's alloc / create / fill to Rust and GLBaseSrc only has
    // `fill`: take buffers from the GL pool BaseSrc negotiated and let GLBaseSrc fill them.
    impl PushSrcImpl for KmsSrc {
        fn alloc(&self) -> Result<gst::Buffer, gst::FlowError> {
            // BaseSrc's own alloc goes back through PushSrc's: use the negotiated pool.
            let pool = self
                .obj()
                .buffer_pool()
                .ok_or(gst::FlowError::NotNegotiated)?;
            pool.acquire_buffer(None)
        }

        fn create(
            &self,
            buffer: Option<&mut gst::BufferRef>,
        ) -> Result<gst_base::subclass::base_src::CreateSuccess, gst::FlowError> {
            use gst_base::subclass::base_src::CreateSuccess;
            match buffer {
                Some(buf) => {
                    PushSrcImplExt::parent_fill(self, buf)?;
                    Ok(CreateSuccess::FilledBuffer)
                }
                None => {
                    let mut buf = PushSrcImpl::alloc(self)?;
                    PushSrcImplExt::parent_fill(self, buf.get_mut().ok_or(gst::FlowError::Error)?)?;
                    Ok(CreateSuccess::NewBuffer(buf))
                }
            }
        }
    }

    impl GLBaseSrcImpl for KmsSrc {
        const SUPPORTED_GL_API: gst_gl::GLAPI = gst_gl::GLAPI::OPENGL3.union(gst_gl::GLAPI::GLES2);

        fn gl_stop(&self) {
            if let Some(state) = self.gl.lock().unwrap().take() {
                state.free();
            }
            self.parent_gl_stop()
        }

        fn fill_gl_memory(&self, memory: &gst_gl::GLMemory) -> Result<(), gst::LoggableError> {
            let mut gl = self.gl.lock().unwrap();
            if gl.is_none() {
                let state = GlState::new(memory.context())
                    .map_err(|e| gst::loggable_error!(CAT, "GL setup: {}", e))?;
                *gl = Some(state);
            }
            let state = gl.as_mut().unwrap();
            let (frame, fds) = {
                let helper = self.helper.lock().unwrap();
                let helper = helper
                    .as_ref()
                    .ok_or_else(|| gst::loggable_error!(CAT, "not started"))?;
                helper
                    .frame()
                    .map_err(|e| gst::loggable_error!(CAT, "{}", e))?
            };
            let settings = self.settings.lock().unwrap().clone();
            let size = (memory.texture_width(), memory.texture_height());
            state
                .draw(&frame, &fds, memory.texture_id(), size, &settings)
                .map_err(|e| gst::loggable_error!(CAT, "{}", e))?;
            let mut n = self.frames.lock().unwrap();
            if *n == 0 {
                gst::info!(
                    CAT,
                    imp = self,
                    "first frame: mode {}x{}, primary {:?}, cursor {}",
                    frame.mode_w,
                    frame.mode_h,
                    frame
                        .primary
                        .map(|p| super::super::kms_wire::fourcc_name(p.fourcc)),
                    frame.cursor.is_some()
                );
            }
            *n += 1;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u32, ext: bool) -> PrimaryKey {
        PrimaryKey {
            fb_id: id,
            inode: u64::from(id) + 100,
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5258,
            pitch: 7680,
            offset: 0,
            modifier: if ext { DRM_FORMAT_MOD_LINEAR } else { 1 },
            external: ext,
        }
    }

    #[test]
    fn primary_image_cache_reuses_and_evicts_lru() {
        let mut cache = PrimaryImageCache::new(4);
        for i in 1..=4 {
            assert!(cache.insert(key(i, false), i).is_none());
        }
        assert_eq!(cache.get(key(1, false)), Some(1));
        assert_eq!(cache.insert(key(5, false), 5), Some(2));
        assert!(cache.get(key(2, false)).is_none());
        assert_eq!(cache.get(key(1, false)), Some(1));
        assert_eq!(cache.get(key(1, true)), None);
        assert_eq!(cache.drain().len(), 4);
    }
}
