use std::ffi::{CString, c_void};

use gst_gl::prelude::*;
use gstreamer_gl as gst_gl;

// ---- GL / EGL entry points ---------------------------------------------------------------------

pub(super) const GL_TEXTURE_2D: u32 = 0x0DE1;
pub(super) const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub(super) const GL_TEXTURE0: u32 = 0x84C0;
pub(super) const GL_TEXTURE1: u32 = 0x84C1;
pub(super) const GL_TEXTURE2: u32 = 0x84C2;
pub(super) const GL_TEXTURE3: u32 = 0x84C3;
pub(super) const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub(super) const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub(super) const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub(super) const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub(super) const GL_NEAREST: i32 = 0x2600;
pub(super) const GL_LINEAR: i32 = 0x2601;
pub(super) const GL_CLAMP_TO_EDGE: i32 = 0x812F;
pub(super) const GL_FRAMEBUFFER: u32 = 0x8D40;
pub(super) const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
pub(super) const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
pub(super) const GL_TRIANGLES: u32 = 4;
pub(super) const GL_VERTEX_SHADER: u32 = 0x8B31;
pub(super) const GL_FRAGMENT_SHADER: u32 = 0x8B30;
pub(super) const GL_COMPILE_STATUS: u32 = 0x8B81;
pub(super) const GL_LINK_STATUS: u32 = 0x8B82;
pub(super) const GL_BLEND: u32 = 0x0BE2;
pub(super) const GL_SCISSOR_TEST: u32 = 0x0C11;
pub(super) const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
pub(super) const GL_RED: u32 = 0x1903;
pub(super) const GL_RGBA: u32 = 0x1908;
pub(super) const GL_R32F: i32 = 0x822E;
const GL_RGBA8: i32 = 0x8058;
const GL_RGB10_A2: i32 = 0x8059;
const GL_RGBA16F: i32 = 0x881A;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNSIGNED_INT_2_10_10_10_REV: u32 = 0x8368;
const GL_HALF_FLOAT: u32 = 0x140B;
pub(super) const GL_FLOAT: u32 = 0x1406;
pub(super) const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
pub(super) const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;

pub(super) const EGL_NONE: i32 = 0x3038;
pub(super) const EGL_WIDTH: i32 = 0x3057;
pub(super) const EGL_HEIGHT: i32 = 0x3056;
pub(super) const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
pub(super) const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
pub(super) const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
pub(super) const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
pub(super) const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
pub(super) const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
pub(super) const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
pub(super) const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
pub(super) const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// `DMA_BUF_IOCTL_SYNC` and its flags.
pub(super) const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
pub(super) const DMA_BUF_SYNC_READ: u64 = 1;
pub(super) const DMA_BUF_SYNC_END: u64 = 4;

/// How a linear plane of `fourcc` is uploaded: (internal format, type, bytes per pixel, BGR
/// channel order).
pub(super) fn upload_format(fourcc: u32) -> Option<(i32, u32, u32, bool)> {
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

pub(super) type EglImage = *mut c_void;

macro_rules! gl_api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)? = $sym:literal;)*) => {
        #[allow(non_snake_case)]
        pub(super) struct Gl { $(pub(super) $name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Gl {
            pub(super) fn load(ctx: &gst_gl::GLContext) -> Result<Gl, String> {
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
    tex_sub_image_2d: fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void) = "glTexSubImage2D";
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
