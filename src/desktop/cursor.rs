//! Desktop mouse cursor style mapping (Wayland `cursor-shape-v1` + XCursor) -> PICO Connect
//! `MouseCursorStyle`.

use std::ffi::{CStr, c_char, c_int, c_ulong, c_void};

use crate::proto::ps_rpc::pico_connect::MouseCursorStyle;

/// Map a Wayland `wp_cursor_shape_device_v1::shape` enum value (1..=35, `cursor-shape-v1` spec)
/// to PICO Connect's `MouseCursorStyle`.
pub fn wayland_cursor_shape_to_pico_style(shape: u32) -> MouseCursorStyle {
    match shape {
        // 1=default, 2=context_menu, 3=help, 5=progress, 6=wait, 11=alias, 12=copy, 33=zoom_in, 34=zoom_out
        1 | 2 | 3 | 5 | 6 | 11 | 12 | 33 | 34 => MouseCursorStyle::KMouseCursorStyleDefault,
        // 4=pointer
        4 => MouseCursorStyle::KMouseCursorStyleHand,
        // 7=cell, 8=crosshair
        7 | 8 => MouseCursorStyle::KMouseCursorStyleCrosshair,
        // 9=text, 10=vertical_text
        9 | 10 => MouseCursorStyle::KMouseCursorStyleText,
        // 13=move, 16=grab, 32=all_scroll, 35=all_resize
        13 | 16 | 32 | 35 => MouseCursorStyle::KMouseCursorStyleGrab,
        // 17=grabbing
        17 => MouseCursorStyle::KMouseCursorStyleGrabbing,
        // 14=no_drop, 15=not_allowed
        14 | 15 => MouseCursorStyle::KMouseCursorStyleNotAllowed,
        // 18=e_resize, 25=w_resize, 26=ew_resize, 30=col_resize
        18 | 25 | 26 | 30 => MouseCursorStyle::KMouseCursorStyleResizeHorizontal,
        // 19=n_resize, 22=s_resize, 27=ns_resize, 31=row_resize
        19 | 22 | 27 | 31 => MouseCursorStyle::KMouseCursorStyleResizeVertical,
        // 21=nw_resize, 23=se_resize, 29=nwse_resize
        21 | 23 | 29 => MouseCursorStyle::KMouseCursorStyleResizeDiagonalNwse,
        // 20=ne_resize, 24=sw_resize, 28=nesw_resize
        20 | 24 | 28 => MouseCursorStyle::KMouseCursorStyleResizeDiagonalNesw,
        _ => MouseCursorStyle::KMouseCursorStyleUnknown,
    }
}

/// Map a Wayland `cursor-shape-v1` shape name (e.g. `"pointer"`, `"ew-resize"`, `"ew_resize"`)
/// or legacy XCursor theme name (e.g. `"left_ptr"`, `"xterm"`, `"hand2"`, `"sb_h_double_arrow"`)
/// to PICO Connect's `MouseCursorStyle`.
pub fn cursor_name_to_pico_style(name: &str) -> MouseCursorStyle {
    let norm = name.trim().to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "" => MouseCursorStyle::KMouseCursorStyleUnknown,
        "default" | "left-ptr" | "arrow" | "top-left-arrow" | "context-menu" | "help"
        | "question-arrow" | "progress" | "left-ptr-watch" | "half-busy" | "wait" | "watch"
        | "alias" | "link" | "copy" | "dnd-copy" | "dnd-link" | "zoom-in" | "zoom-out" => {
            MouseCursorStyle::KMouseCursorStyleDefault
        }
        "text" | "xterm" | "ibeam" | "vertical-text" => MouseCursorStyle::KMouseCursorStyleText,
        "crosshair" | "cross" | "tcross" | "plus" | "cell" => {
            MouseCursorStyle::KMouseCursorStyleCrosshair
        }
        "pointer" | "hand" | "hand1" | "hand2" | "pointing-hand" => {
            MouseCursorStyle::KMouseCursorStyleHand
        }
        "e-resize" | "w-resize" | "ew-resize" | "col-resize" | "sb-h-double-arrow"
        | "h-double-arrow" | "size-hor" | "split-h" | "left-side" | "right-side" => {
            MouseCursorStyle::KMouseCursorStyleResizeHorizontal
        }
        "n-resize" | "s-resize" | "ns-resize" | "row-resize" | "sb-v-double-arrow"
        | "v-double-arrow" | "size-ver" | "split-v" | "top-side" | "bottom-side" => {
            MouseCursorStyle::KMouseCursorStyleResizeVertical
        }
        "nw-resize" | "se-resize" | "nwse-resize" | "size-fdiag" | "top-left-corner"
        | "bottom-right-corner" | "bd-double-arrow" => {
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNwse
        }
        "ne-resize" | "sw-resize" | "nesw-resize" | "size-bdiag" | "top-right-corner"
        | "bottom-left-corner" | "fd-double-arrow" => {
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNesw
        }
        "grab" | "openhand" | "move" | "fleur" | "size-all" | "all-scroll" | "all-resize" => {
            MouseCursorStyle::KMouseCursorStyleGrab
        }
        "grabbing" | "closedhand" | "dnd-move" | "dnd-none" => {
            MouseCursorStyle::KMouseCursorStyleGrabbing
        }
        "not-allowed" | "no-drop" | "forbidden" | "crossed-circle" | "pirate" => {
            MouseCursorStyle::KMouseCursorStyleNotAllowed
        }
        _ => MouseCursorStyle::KMouseCursorStyleDefault,
    }
}

#[repr(C)]
struct XFixesCursorImage {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    xhot: u16,
    yhot: u16,
    cursor_serial: c_ulong,
    pixels: *mut c_ulong,
    atom: c_ulong,
    name: *const c_char,
}

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXFixesGetCursorImage = unsafe extern "C" fn(*mut c_void) -> *mut XFixesCursorImage;
type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;

/// Optional runtime cursor-shape observer via XWayland/X11 `libXfixes.so.3` (`dlopen`, no
/// link-time X11 dependency). Returns `None` when `DISPLAY` is unset or XFixes is unavailable.
pub struct CursorStyleObserver {
    x11_lib: *mut c_void,
    xfixes_lib: *mut c_void,
    display: *mut c_void,
    x_close_display: FnXCloseDisplay,
    xfixes_get_cursor_image: FnXFixesGetCursorImage,
    x_free: FnXFree,
    last_serial: c_ulong,
    last_style: MouseCursorStyle,
}

// SAFETY: Only accessed from the single polling task that owns it (`&mut self`).
unsafe impl Send for CursorStyleObserver {}
unsafe impl Sync for CursorStyleObserver {}

impl CursorStyleObserver {
    pub fn try_open() -> Option<Self> {
        if std::env::var_os("DISPLAY").is_none() {
            return None;
        }
        unsafe {
            let x11_lib = libc::dlopen(c"libX11.so.6".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if x11_lib.is_null() {
                return None;
            }
            let xfixes_lib =
                libc::dlopen(c"libXfixes.so.3".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if xfixes_lib.is_null() {
                libc::dlclose(x11_lib);
                return None;
            }
            let sym_open = libc::dlsym(x11_lib, c"XOpenDisplay".as_ptr());
            let sym_close = libc::dlsym(x11_lib, c"XCloseDisplay".as_ptr());
            let sym_free = libc::dlsym(x11_lib, c"XFree".as_ptr());
            let sym_img = libc::dlsym(xfixes_lib, c"XFixesGetCursorImage".as_ptr());
            if sym_open.is_null() || sym_close.is_null() || sym_free.is_null() || sym_img.is_null()
            {
                libc::dlclose(xfixes_lib);
                libc::dlclose(x11_lib);
                return None;
            }
            let x_open = std::mem::transmute::<*mut c_void, FnXOpenDisplay>(sym_open);
            let x_close_display = std::mem::transmute::<*mut c_void, FnXCloseDisplay>(sym_close);
            let x_free = std::mem::transmute::<*mut c_void, FnXFree>(sym_free);
            let xfixes_get_cursor_image =
                std::mem::transmute::<*mut c_void, FnXFixesGetCursorImage>(sym_img);

            let display = x_open(std::ptr::null());
            if display.is_null() {
                libc::dlclose(xfixes_lib);
                libc::dlclose(x11_lib);
                return None;
            }
            Some(Self {
                x11_lib,
                xfixes_lib,
                display,
                x_close_display,
                xfixes_get_cursor_image,
                x_free,
                last_serial: 0,
                last_style: MouseCursorStyle::KMouseCursorStyleUnknown,
            })
        }
    }

    /// Poll current cursor style; returns `Some(style)` only when the style changed.
    pub fn poll_changed(&mut self) -> Option<MouseCursorStyle> {
        unsafe {
            let img = (self.xfixes_get_cursor_image)(self.display);
            if img.is_null() {
                return None;
            }
            let serial = (*img).cursor_serial;
            let style = if serial == self.last_serial {
                (self.x_free)(img.cast());
                return None;
            } else {
                self.last_serial = serial;
                if (*img).name.is_null() {
                    MouseCursorStyle::KMouseCursorStyleDefault
                } else {
                    let s = CStr::from_ptr((*img).name).to_string_lossy();
                    cursor_name_to_pico_style(&s)
                }
            };
            (self.x_free)(img.cast());
            if style != self.last_style {
                self.last_style = style;
                Some(style)
            } else {
                None
            }
        }
    }
}

impl Drop for CursorStyleObserver {
    fn drop(&mut self) {
        unsafe {
            if !self.display.is_null() {
                (self.x_close_display)(self.display);
            }
            if !self.xfixes_lib.is_null() {
                libc::dlclose(self.xfixes_lib);
            }
            if !self.x11_lib.is_null() {
                libc::dlclose(self.x11_lib);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_cursor_shape_v1_maps_all_standard_shapes() {
        assert_eq!(
            wayland_cursor_shape_to_pico_style(1),
            MouseCursorStyle::KMouseCursorStyleDefault
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(4),
            MouseCursorStyle::KMouseCursorStyleHand
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(8),
            MouseCursorStyle::KMouseCursorStyleCrosshair
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(9),
            MouseCursorStyle::KMouseCursorStyleText
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(15),
            MouseCursorStyle::KMouseCursorStyleNotAllowed
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(16),
            MouseCursorStyle::KMouseCursorStyleGrab
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(17),
            MouseCursorStyle::KMouseCursorStyleGrabbing
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(26),
            MouseCursorStyle::KMouseCursorStyleResizeHorizontal
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(27),
            MouseCursorStyle::KMouseCursorStyleResizeVertical
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(28),
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNesw
        );
        assert_eq!(
            wayland_cursor_shape_to_pico_style(29),
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNwse
        );
    }

    #[test]
    fn wayland_and_xcursor_names_map_to_pico_styles() {
        assert_eq!(
            cursor_name_to_pico_style("left_ptr"),
            MouseCursorStyle::KMouseCursorStyleDefault
        );
        assert_eq!(
            cursor_name_to_pico_style("xterm"),
            MouseCursorStyle::KMouseCursorStyleText
        );
        assert_eq!(
            cursor_name_to_pico_style("pointing_hand"),
            MouseCursorStyle::KMouseCursorStyleHand
        );
        assert_eq!(
            cursor_name_to_pico_style("ew-resize"),
            MouseCursorStyle::KMouseCursorStyleResizeHorizontal
        );
        assert_eq!(
            cursor_name_to_pico_style("ns_resize"),
            MouseCursorStyle::KMouseCursorStyleResizeVertical
        );
        assert_eq!(
            cursor_name_to_pico_style("nwse-resize"),
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNwse
        );
        assert_eq!(
            cursor_name_to_pico_style("nesw-resize"),
            MouseCursorStyle::KMouseCursorStyleResizeDiagonalNesw
        );
        assert_eq!(
            cursor_name_to_pico_style("grabbing"),
            MouseCursorStyle::KMouseCursorStyleGrabbing
        );
        assert_eq!(
            cursor_name_to_pico_style("not_allowed"),
            MouseCursorStyle::KMouseCursorStyleNotAllowed
        );
    }
}
