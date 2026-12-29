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

use super::gl::GlState;
use super::helper::Helper;
use super::{CAT, Settings};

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
        let settings = self.settings.lock().unwrap().render();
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
                    .map(|p| crate::desktop::kms_wire::fourcc_name(p.fourcc)),
                frame.cursor.is_some()
            );
        }
        *n += 1;
        Ok(())
    }
}
