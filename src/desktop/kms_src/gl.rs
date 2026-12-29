use std::ffi::{CString, c_void};
use std::os::fd::{AsRawFd, RawFd};

use gst_gl::prelude::*;
use gstreamer as gst;
use gstreamer_gl as gst_gl;

use crate::desktop::hdr::{
    DesktopHdr, HDR_LUT_SIZE, HdrCalibrationUniforms, fill_bt2446a_lut, fill_headset_input_lut,
};
use crate::desktop::kms_wire::{Frame, Plane};

use super::gl_api::{
    DMA_BUF_IOCTL_SYNC, DMA_BUF_SYNC_END, DMA_BUF_SYNC_READ, DRM_FORMAT_MOD_INVALID,
    DRM_FORMAT_MOD_LINEAR, EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
    EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE0_OFFSET_EXT,
    EGL_DMA_BUF_PLANE0_PITCH_EXT, EGL_HEIGHT, EGL_LINUX_DMA_BUF_EXT, EGL_LINUX_DRM_FOURCC_EXT,
    EGL_NONE, EGL_WIDTH, EglImage, GL_BLEND, GL_CLAMP_TO_EDGE, GL_COLOR_ATTACHMENT0,
    GL_COLOR_BUFFER_BIT, GL_COMPILE_STATUS, GL_FLOAT, GL_FRAGMENT_SHADER, GL_FRAMEBUFFER,
    GL_FRAMEBUFFER_COMPLETE, GL_LINEAR, GL_LINK_STATUS, GL_NEAREST, GL_R32F, GL_RED, GL_RGBA,
    GL_SCISSOR_TEST, GL_TEXTURE_2D, GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER,
    GL_TEXTURE_MIN_FILTER, GL_TEXTURE_WRAP_S, GL_TEXTURE_WRAP_T, GL_TEXTURE0, GL_TEXTURE1,
    GL_TEXTURE2, GL_TEXTURE3, GL_TRIANGLES, GL_UNPACK_ALIGNMENT, GL_UNPACK_ROW_LENGTH,
    GL_VERTEX_SHADER, Gl, upload_format,
};
use super::helper::FrameFds;
use super::{CAT, RenderSettings};

struct Uniforms {
    src: i32,
    cursor: i32,
    bt2446a_lut: i32,
    headset_lut: i32,
    src_bgr: i32,
    cursor_bgr: i32,
    src_rect: i32,
    has_cursor: i32,
    cursor_rect: i32,
    cursor_src: i32,
    cursor_premult: i32,
    map: i32,
    sdr: i32,
    use_lut: i32,
    lo: i32,
    hi: i32,
    inv_span: i32,
    phdr: i32,
    psdr: i32,
    inv_log_phdr: i32,
    w: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UploadSpec {
    internal: i32,
    width: i32,
    height: i32,
}

/// Small bounded cache of `(texture_id, width, height)` targets already verified complete on
/// `self.fbo`, eliminating per-frame `glCheckFramebufferStatus` GL pipeline stalls.
pub(super) struct ValidatedTargetCache {
    entries: Vec<(u32, i32, i32)>,
    cap: usize,
}

impl ValidatedTargetCache {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            cap: cap.max(1),
        }
    }

    pub(super) fn contains(&self, target: u32, width: i32, height: i32) -> bool {
        self.entries.contains(&(target, width, height))
    }

    pub(super) fn insert(&mut self, target: u32, width: i32, height: i32) {
        if let Some(idx) = self.entries.iter().position(|&(t, _, _)| t == target) {
            self.entries.remove(idx);
        } else if self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((target, width, height));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PrimaryKey {
    pub(super) fb_id: u32,
    pub(super) inode: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    pub(super) pitch: u32,
    pub(super) offset: u32,
    pub(super) modifier: u64,
    pub(super) external: bool,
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

pub(super) struct PrimaryImageCache<T: Copy> {
    entries: Vec<(PrimaryKey, T)>,
    cap: usize,
}

impl<T: Copy> PrimaryImageCache<T> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            cap: cap.max(1),
        }
    }

    pub(super) fn get(&mut self, key: PrimaryKey) -> Option<T> {
        let idx = self.entries.iter().position(|(k, _)| *k == key)?;
        let item = self.entries.remove(idx);
        let val = item.1;
        self.entries.push(item);
        Some(val)
    }

    pub(super) fn insert(&mut self, key: PrimaryKey, val: T) -> Option<T> {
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

    pub(super) fn drain(&mut self) -> Vec<T> {
        self.entries.drain(..).map(|(_, v)| v).collect()
    }
}

/// GL objects; made and freed on the GL thread.
pub(super) struct GlState {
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
    bt2446a_lut_tex: u32,
    headset_lut_tex: u32,
    lut_cal: Option<(f32, f32)>,
    lut_buf: Box<[f32; HDR_LUT_SIZE]>,
    validated_targets: ValidatedTargetCache,
    bound_img_2d: Option<EglImage>,
    bound_img_ext: Option<EglImage>,
    src_upload_spec: Option<UploadSpec>,
    cursor_upload_spec: Option<UploadSpec>,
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
    pub(super) fn new(ctx: &gst_gl::GLContext) -> Result<GlState, String> {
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
            let vs = compile(
                &gl,
                GL_VERTEX_SHADER,
                &format!("{header}{}", crate::desktop::hdr::VERTEX_SHADER),
            )?;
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
                        bt2446a_lut: loc(c"u_bt2446a_lut"),
                        headset_lut: loc(c"u_headset_lut"),
                        src_bgr: loc(c"u_src_bgr"),
                        cursor_bgr: loc(c"u_cursor_bgr"),
                        src_rect: loc(c"u_src_rect"),
                        has_cursor: loc(c"u_has_cursor"),
                        cursor_rect: loc(c"u_cursor_rect"),
                        cursor_src: loc(c"u_cursor_src"),
                        cursor_premult: loc(c"u_cursor_premult"),
                        map: loc(c"u_map"),
                        sdr: loc(c"u_sdr"),
                        use_lut: loc(c"u_use_lut"),
                        lo: loc(c"u_lo"),
                        hi: loc(c"u_hi"),
                        inv_span: loc(c"u_inv_span"),
                        phdr: loc(c"u_phdr"),
                        psdr: loc(c"u_psdr"),
                        inv_log_phdr: loc(c"u_inv_log_phdr"),
                        w: loc(c"u_w"),
                    },
                ))
            }
        };
        let (program, u) = link_prog(&format!(
            "{header}{}",
            crate::desktop::hdr::fragment_shader()
        ))?;
        let program_ext = link_prog(&format!(
            "{header}{}",
            crate::desktop::hdr::fragment_shader_external(!is_desktop_gl)
        ))
        .ok();
        // SAFETY: GL calls on the current context with valid pointers.
        unsafe {
            let (mut vao, mut fbo) = (0, 0);
            let mut tex = [0u32; 5];
            (gl.gen_vertex_arrays)(1, &mut vao);
            (gl.gen_framebuffers)(1, &mut fbo);
            (gl.gen_textures)(5, tex.as_mut_ptr());
            for t in [tex[0], tex[1]] {
                (gl.bind_texture)(GL_TEXTURE_2D, t);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }
            let mut lut_buf = Box::new([0.0f32; HDR_LUT_SIZE]);
            let default_hdr = DesktopHdr::default();
            let default_cal =
                HdrCalibrationUniforms::from_nits(default_hdr.min_nits, default_hdr.max_nits);
            (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);

            fill_bt2446a_lut(default_cal.lo, default_cal.hi, &mut lut_buf);
            (gl.bind_texture)(GL_TEXTURE_2D, tex[3]);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_R32F,
                HDR_LUT_SIZE as i32,
                1,
                0,
                GL_RED,
                GL_FLOAT,
                lut_buf.as_ptr() as *const c_void,
            );

            fill_headset_input_lut(&mut lut_buf);
            (gl.bind_texture)(GL_TEXTURE_2D, tex[4]);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (gl.tex_image_2d)(
                GL_TEXTURE_2D,
                0,
                GL_R32F,
                HDR_LUT_SIZE as i32,
                1,
                0,
                GL_RED,
                GL_FLOAT,
                lut_buf.as_ptr() as *const c_void,
            );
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
                bt2446a_lut_tex: tex[3],
                headset_lut_tex: tex[4],
                lut_cal: Some((default_cal.lo, default_cal.hi)),
                lut_buf,
                validated_targets: ValidatedTargetCache::new(16),
                bound_img_2d: None,
                bound_img_ext: None,
                src_upload_spec: None,
                cursor_upload_spec: None,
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
                crate::desktop::kms_wire::fourcc_name(p.fourcc),
                p.modifier
            ));
        }
        Ok(img)
    }

    /// Rebuild and upload `bt2446a_lut_tex` only when `(lo, hi)` changes.
    fn sync_bt2446a_lut(&mut self, cal: HdrCalibrationUniforms) {
        if self.lut_cal == Some((cal.lo, cal.hi)) {
            return;
        }
        fill_bt2446a_lut(cal.lo, cal.hi, &mut self.lut_buf);
        let gl = &self.gl;
        // SAFETY: GL calls on the current context; `bt2446a_lut_tex` was allocated as HDR_LUT_SIZE x 1 R32F.
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, self.bt2446a_lut_tex);
            (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
            (gl.tex_sub_image_2d)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                HDR_LUT_SIZE as i32,
                1,
                GL_RED,
                GL_FLOAT,
                self.lut_buf.as_ptr() as *const c_void,
            );
            (gl.bind_texture)(GL_TEXTURE_2D, 0);
        }
        self.lut_cal = Some((cal.lo, cal.hi));
    }

    /// Copy linear plane `p` into texture `tex` through a CPU mapping. NVIDIA imports linear
    /// buffers only as external textures, which its desktop GL cannot sample; cursor buffers
    /// are small, and linear scanout is rare. Returns the BGR flag.
    fn upload(&mut self, p: &Plane, fd: RawFd, is_cursor: bool) -> Result<bool, String> {
        let (internal, kind, bpp, bgr) = upload_format(p.fourcc).ok_or_else(|| {
            format!("cannot upload {}", crate::desktop::kms_wire::fourcc_name(p.fourcc))
        })?;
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
        let tex = if is_cursor {
            self.cursor_tex
        } else {
            self.bound_img_2d = None;
            self.src_tex
        };
        let spec_slot = if is_cursor {
            &mut self.cursor_upload_spec
        } else {
            &mut self.src_upload_spec
        };
        let wanted = UploadSpec {
            internal,
            width: p.width as i32,
            height: p.height as i32,
        };
        let gl = &self.gl;
        // SAFETY: GL calls on the current context; the mapping covers every row read.
        unsafe {
            (gl.bind_texture)(GL_TEXTURE_2D, tex);
            (gl.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (gl.pixel_storei)(GL_UNPACK_ROW_LENGTH, (p.pitch / bpp) as i32);
            let pixels = (map as *const u8).add(p.offset as usize) as *const c_void;
            if *spec_slot == Some(wanted) {
                (gl.tex_sub_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    0,
                    0,
                    wanted.width,
                    wanted.height,
                    GL_RGBA,
                    kind,
                    pixels,
                );
            } else {
                (gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    internal,
                    wanted.width,
                    wanted.height,
                    0,
                    GL_RGBA,
                    kind,
                    pixels,
                );
                *spec_slot = Some(wanted);
            }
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
            if self.bound_img_2d == Some(evicted) {
                self.bound_img_2d = None;
            }
            if self.bound_img_ext == Some(evicted) {
                self.bound_img_ext = None;
            }
            unsafe { (self.gl.egl_destroy_image)(self.display, evicted) };
        }
        Ok(img)
    }

    /// Draw `frame` into `target` (a texture of `w` x `h`).
    pub(super) fn draw(
        &mut self,
        frame: &Frame,
        fds: &FrameFds,
        target: u32,
        (w, h): (i32, i32),
        settings: &RenderSettings,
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
                        let bgr = self.upload(&p, fd.as_raw_fd(), false)?;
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
                    None => match self.upload(&c, fd.as_raw_fd(), true) {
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
        let cal = HdrCalibrationUniforms::from_nits(settings.min_nits, settings.max_nits);
        if primary.is_some() && (settings.map || settings.sdr) {
            self.sync_bt2446a_lut(cal);
        }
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
            if !self.validated_targets.contains(target, w, h) {
                let status = (gl.check_framebuffer_status)(GL_FRAMEBUFFER);
                if status != GL_FRAMEBUFFER_COMPLETE {
                    (gl.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                    return Err(format!("framebuffer incomplete: 0x{status:x}"));
                }
                self.validated_targets.insert(target, w, h);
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
                    let tex_target = if is_ext {
                        GL_TEXTURE_EXTERNAL_OES
                    } else {
                        GL_TEXTURE_2D
                    };
                    let tex_id = if is_ext {
                        self.src_ext_tex
                    } else {
                        self.src_tex
                    };
                    (gl.use_program)(prog);
                    (gl.active_texture)(GL_TEXTURE0);
                    (gl.bind_texture)(tex_target, tex_id);
                    if let Some((img, _)) = img_opt {
                        let bound = if is_ext {
                            &mut self.bound_img_ext
                        } else {
                            &mut self.bound_img_2d
                        };
                        if *bound != Some(img) {
                            (gl.image_target_texture)(tex_target, img);
                            *bound = Some(img);
                            if !is_ext {
                                self.src_upload_spec = None;
                            }
                        }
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
                    (gl.active_texture)(GL_TEXTURE2);
                    (gl.bind_texture)(GL_TEXTURE_2D, self.bt2446a_lut_tex);
                    (gl.uniform1i)(u.bt2446a_lut, 2);
                    (gl.active_texture)(GL_TEXTURE3);
                    (gl.bind_texture)(GL_TEXTURE_2D, self.headset_lut_tex);
                    (gl.uniform1i)(u.headset_lut, 3);
                    (gl.active_texture)(GL_TEXTURE0);
                    (gl.uniform1i)(u.map, i32::from(settings.map));
                    (gl.uniform1i)(u.sdr, i32::from(settings.sdr));
                    (gl.uniform1i)(u.use_lut, 1);
                    (gl.uniform1f)(u.lo, cal.lo);
                    (gl.uniform1f)(u.hi, cal.hi);
                    (gl.uniform1f)(u.inv_span, cal.inv_span);
                    (gl.uniform1f)(u.phdr, cal.phdr);
                    (gl.uniform1f)(u.psdr, cal.psdr);
                    (gl.uniform1f)(u.inv_log_phdr, cal.inv_log_phdr);
                    (gl.uniform1f)(u.w, cal.w);
                    (gl.bind_vertex_array)(self.vao);
                    (gl.draw_arrays)(GL_TRIANGLES, 0, 3);
                    (gl.bind_vertex_array)(0);
                    (gl.active_texture)(GL_TEXTURE3);
                    (gl.bind_texture)(GL_TEXTURE_2D, 0);
                    (gl.active_texture)(GL_TEXTURE2);
                    (gl.bind_texture)(GL_TEXTURE_2D, 0);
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

    pub(super) fn free(mut self) {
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
            let tex = [
                self.src_tex,
                self.cursor_tex,
                self.src_ext_tex,
                self.bt2446a_lut_tex,
                self.headset_lut_tex,
            ];
            (gl.delete_textures)(5, tex.as_ptr());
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
