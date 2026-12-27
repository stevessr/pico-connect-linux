//! Minimal dynamic `libgbm.so.1` wrapper for zero-copy Wayland DMA-BUF allocation.

use std::ffi::{CStr, CString, c_int, c_void};
use std::fs::OpenOptions;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
pub const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
pub const I915_FORMAT_MOD_Y_TILED: u64 = 0x0100_0000_0000_0002;
pub const I915_FORMAT_MOD_4_TILED: u64 = 0x0100_0000_0000_0009;

const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;

struct GbmApi {
    create_device: unsafe extern "C" fn(c_int) -> *mut c_void,
    device_destroy: unsafe extern "C" fn(*mut c_void),
    bo_create: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void,
    bo_create_with_modifiers:
        Option<unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32) -> *mut c_void>,
    bo_destroy: unsafe extern "C" fn(*mut c_void),
    bo_get_fd: unsafe extern "C" fn(*mut c_void) -> c_int,
    bo_get_stride: unsafe extern "C" fn(*mut c_void) -> u32,
    bo_get_modifier: Option<unsafe extern "C" fn(*mut c_void) -> u64>,
    bo_get_plane_count: unsafe extern "C" fn(*mut c_void) -> c_int,
    bo_get_offset: unsafe extern "C" fn(*mut c_void, c_int) -> u32,
}

// SAFETY: `libgbm` function pointers are process-global immutable symbols.
unsafe impl Send for GbmApi {}
unsafe impl Sync for GbmApi {}

fn gbm_api() -> Result<&'static GbmApi> {
    static API: OnceLock<std::result::Result<GbmApi, String>> = OnceLock::new();
    let res = API.get_or_init(|| unsafe {
        let lib = load_lib(&[c"libgbm.so.1", c"libgbm.so"])
            .ok_or_else(|| crate::i18n::tr("libgbm.so.1 unavailable", "libgbm.so.1 不可用").to_string())?;
        let sym = |name: &CStr| -> std::result::Result<*mut c_void, String> {
            let p = libc::dlsym(lib, name.as_ptr());
            if p.is_null() {
                Err(crate::tr_fmt!("missing symbol {}", "缺少符号 {}", name.to_string_lossy()))
            } else {
                Ok(p)
            }
        };
        let opt_sym = |name: &CStr| -> *mut c_void { libc::dlsym(lib, name.as_ptr()) };

        let create_device = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(c_int) -> *mut c_void,
        >(sym(c"gbm_create_device")?);
        let device_destroy = std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(
            sym(c"gbm_device_destroy")?,
        );
        let bo_create = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void,
        >(sym(c"gbm_bo_create")?);
        let p_mod = opt_sym(c"gbm_bo_create_with_modifiers");
        let bo_create_with_modifiers = if p_mod.is_null() {
            None
        } else {
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32) -> *mut c_void,
            >(p_mod))
        };
        let bo_destroy = std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(
            sym(c"gbm_bo_destroy")?,
        );
        let bo_get_fd = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(*mut c_void) -> c_int,
        >(sym(c"gbm_bo_get_fd")?);
        let bo_get_stride = std::mem::transmute::<
            *mut c_void,
            unsafe extern "C" fn(*mut c_void) -> u32,
        >(sym(c"gbm_bo_get_stride")?);
        let p_get_mod = opt_sym(c"gbm_bo_get_modifier");
        let bo_get_modifier = if p_get_mod.is_null() {
            None
        } else {
            Some(std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void) -> u64,
            >(p_get_mod))
        };

        Ok(GbmApi {
            create_device,
            device_destroy,
            bo_create,
            bo_create_with_modifiers,
            bo_destroy,
            bo_get_fd,
            bo_get_stride,
            bo_get_modifier,
            bo_get_plane_count: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void) -> c_int,
            >(sym(c"gbm_bo_get_plane_count")?),
            bo_get_offset: std::mem::transmute::<
                *mut c_void,
                unsafe extern "C" fn(*mut c_void, c_int) -> u32,
            >(sym(c"gbm_bo_get_offset")?),
        })
    });
    res.as_ref().map_err(|e| anyhow::anyhow!("{e}"))
}

unsafe fn load_lib(names: &[&CStr]) -> Option<*mut c_void> {
    for &name in names {
        let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if !h.is_null() {
            return Some(h);
        }
    }
    None
}

/// Resolve a DRM `dev_t` (e.g. from `zwp_linux_dmabuf_feedback_v1` or `ext_image_copy_capture_session_v1`)
/// to its `/dev/dri/renderD*` or `/dev/dri/card*` path.
pub fn drm_path_from_dev_t(dev: u64) -> Option<PathBuf> {
    let maj = libc::major(dev);
    let min = libc::minor(dev);
    if min >= 128 {
        let p = PathBuf::from(format!("/dev/dri/renderD{min}"));
        if p.exists() {
            return Some(p);
        }
    }
    let sys_drm = PathBuf::from(format!("/sys/dev/char/{maj}:{min}/device/drm"));
    if let Ok(entries) = std::fs::read_dir(&sys_drm) {
        let mut fallback = None;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("renderD") {
                let p = PathBuf::from(format!("/dev/dri/{name}"));
                if p.exists() {
                    return Some(p);
                }
            } else if name.starts_with("card") && fallback.is_none() {
                let p = PathBuf::from(format!("/dev/dri/{name}"));
                if p.exists() {
                    fallback = Some(p);
                }
            }
        }
        if fallback.is_some() {
            return fallback;
        }
    }
    let card = PathBuf::from(format!("/dev/dri/card{min}"));
    card.exists().then_some(card)
}

pub struct GbmDevice {
    api: &'static GbmApi,
    _drm_file: std::fs::File,
    raw: *mut c_void,
}

unsafe impl Send for GbmDevice {}

impl GbmDevice {
    pub fn open_for_dev(dev: Option<u64>) -> Result<Self> {
        let api = gbm_api()?;
        let path = match dev {
            Some(dev) => drm_path_from_dev_t(dev).context(crate::i18n::tr("compositor DRM render node not found", "未找到合成器的 DRM 渲染节点"))?,
            None => PathBuf::from("/dev/dri/renderD128"),
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| crate::tr_fmt!("opening DRM device {}", "正在打开 DRM 设备 {}", path.display()))?;
        let raw = unsafe { (api.create_device)(file.as_raw_fd()) };
        if raw.is_null() {
            bail!("{}", crate::tr_fmt!("gbm_create_device({}) failed", "gbm_create_device({}) 调用失败", path.display()));
        }
        Ok(Self {
            api,
            _drm_file: file,
            raw,
        })
    }

    pub fn open_path(path: &str) -> Result<Self> {
        let api = gbm_api()?;
        let cpath = CString::new(path)?;
        let _ = cpath;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| crate::tr_fmt!("opening DRM device {path}", "正在打开 DRM 设备 {path}"))?;
        let raw = unsafe { (api.create_device)(file.as_raw_fd()) };
        if raw.is_null() {
            bail!("{}", crate::tr_fmt!("gbm_create_device({path}) failed", "gbm_create_device({path}) 调用失败"));
        }
        Ok(Self {
            api,
            _drm_file: file,
            raw,
        })
    }

    fn wrap_bo(&self, raw: *mut c_void) -> Result<GbmBo> {
        let fd = unsafe { (self.api.bo_get_fd)(raw) };
        if fd < 0 {
            unsafe { (self.api.bo_destroy)(raw) };
            bail!("{}", crate::i18n::tr("gbm_bo_get_fd failed", "gbm_bo_get_fd 调用失败"));
        }
        let stride = unsafe { (self.api.bo_get_stride)(raw) };
        let modifier = self
            .api
            .bo_get_modifier
            .map(|f| unsafe { f(raw) })
            .unwrap_or(DRM_FORMAT_MOD_LINEAR);
        Ok(GbmBo {
            api: self.api,
            raw,
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            stride,
            modifier,
            planes: unsafe { (self.api.bo_get_plane_count)(raw) },
            offset: unsafe { (self.api.bo_get_offset)(raw, 0) },
        })
    }

    /// Allocate a DMA-BUF-exportable GBM buffer object using one of the preferred DRM modifiers.
    pub fn alloc_with_modifiers(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Result<GbmBo> {
        let create_mod = self
            .api
            .bo_create_with_modifiers
            .context("gbm_bo_create_with_modifiers unavailable")?;
        if self.api.bo_get_modifier.is_none() || modifiers.is_empty() {
            bail!("gbm modifier query unavailable");
        }
        let raw = unsafe {
            create_mod(
                self.raw,
                width,
                height,
                fourcc,
                modifiers.as_ptr(),
                modifiers.len() as u32,
            )
        };
        if raw.is_null() {
            bail!(
                "{}",
                crate::tr_fmt!(
                    "gbm_bo_create_with_modifiers({width}x{height}, fourcc=0x{fourcc:08x}) failed",
                    "gbm_bo_create_with_modifiers({width}x{height}, fourcc=0x{fourcc:08x}) 调用失败"
                )
            );
        }
        self.wrap_bo(raw)
    }

    /// Allocate a linear DMA-BUF-exportable GBM buffer object.
    pub fn alloc_linear(&self, width: u32, height: u32, fourcc: u32) -> Result<GbmBo> {
        let linear = DRM_FORMAT_MOD_LINEAR;
        let raw = if let Some(create_mod) = self.api.bo_create_with_modifiers {
            let bo = unsafe { create_mod(self.raw, width, height, fourcc, &linear, 1) };
            if !bo.is_null() {
                bo
            } else {
                unsafe {
                    (self.api.bo_create)(
                        self.raw,
                        width,
                        height,
                        fourcc,
                        GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
                    )
                }
            }
        } else {
            unsafe {
                (self.api.bo_create)(
                    self.raw,
                    width,
                    height,
                    fourcc,
                    GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
                )
            }
        };
        if raw.is_null() {
            bail!(
                "{}", crate::tr_fmt!("gbm_bo_create({width}x{height}, fourcc=0x{fourcc:08x}) failed", "gbm_bo_create({width}x{height}, fourcc=0x{fourcc:08x}) 调用失败")
            );
        }
        self.wrap_bo(raw)
    }
}

impl Drop for GbmDevice {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.api.device_destroy)(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

pub struct GbmBo {
    api: &'static GbmApi,
    raw: *mut c_void,
    pub fd: OwnedFd,
    pub stride: u32,
    pub modifier: u64,
    pub planes: c_int,
    pub offset: u32,
}

unsafe impl Send for GbmBo {}

impl Drop for GbmBo {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.api.bo_destroy)(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
