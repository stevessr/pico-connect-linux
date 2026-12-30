use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    build_desktop_shader()?;
    validate_ada_ptx()?;
    println!("cargo:rustc-check-cfg=cfg(native_qsv)");
    println!("cargo:rustc-check-cfg=cfg(native_vpl)");
    println!("cargo:rustc-check-cfg=cfg(native_vaapi)");
    println!("cargo:rustc-check-cfg=cfg(native_vulkan_video)");
    println!("cargo:rustc-check-cfg=cfg(native_svt_hevc)");
    build_encoder_probe()?;
    build_svt_hevc()?;
    build_native_desktop()?;
    let proto_root = PathBuf::from("proto");
    let protos = [
        "proto/service_detector/broadcast_message.proto",
        "proto/ps_rpc/common.proto",
        "proto/ps_rpc/request_base.proto",
        "proto/ps_rpc/event/event.proto",
        "proto/ps_rpc/client.proto",
        "proto/ps_rpc/session.proto",
        "proto/ps_rpc/service.proto",
        "proto/ps_rpc/streaming/common.proto",
        "proto/ps_rpc/streaming/body_tracking.proto",
        "proto/ps_rpc/streaming/eye_tracking.proto",
        "proto/ps_rpc/streaming/face_tracking.proto",
        "proto/ps_rpc/streaming/hand_tracking.proto",
        "proto/ps_rpc/streaming/motion_tracking.proto",
        "proto/ps_rpc/streaming/streaming.proto",
        "proto/ps_rpc/streaming/mr/mr.proto",
        "proto/ps_rpc/streaming/mr/pico_scene_capture.proto",
        "proto/ps_rpc/streaming/mr/pico_spatial_anchor.proto",
        "proto/ps_rpc/streaming/mr/pico_spatial_mesh.proto",
        "proto/ps_rpc/streaming/mr/pico_spatial_sensing.proto",
        "proto/ps_rpc/streaming/passthrough/fb_passthrough.proto",
        "proto/ps_rpc/pico_connect/desktop.proto",
        "proto/ps_rpc/pico_connect/steamvr.proto",
        "proto/ps_rpc/pico_connect/pico_connect.proto",
        "proto/ps_rpc/openxr_runtime/openxr_runtime.proto",
        "proto/ps_rpc/pdc/hub_service.proto",
        "proto/ps_rpc/pdc/pdc.proto",
    ];

    for p in &protos {
        println!("cargo:rerun-if-changed={p}");
    }

    let mut config = prost_build::Config::new();
    config.compile_protos(&protos, &[&proto_root])?;
    Ok(())
}

fn extra_flags(var: &str) -> Vec<String> {
    println!("cargo:rerun-if-env-changed={var}");
    std::env::var(var)
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn native_opt_flags() -> &'static [&'static str] {
    println!("cargo:rerun-if-env-changed=OPT_LEVEL");
    if std::env::var("OPT_LEVEL").as_deref() != Ok("0") {
        &[
            "-O3",
            "-fPIC",
            "-fvisibility=hidden",
            "-fno-semantic-interposition",
            "-fno-math-errno",
            "-ffunction-sections",
            "-fdata-sections",
        ]
    } else {
        &["-O2", "-fPIC"]
    }
}

fn has_spirv_opt() -> bool {
    std::process::Command::new("spirv-opt")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// Independent of capture: the picker is useful even without PipeWire headers.
fn build_encoder_probe() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rustc-check-cfg=cfg(native_encoder_probe)");
    println!("cargo:rerun-if-changed=src/media/native_probe.cpp");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") { return Ok(()); }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let obj = out.join("native_probe.o");
    let mut compile = Command::new(std::env::var("CXX").unwrap_or_else(|_| "c++".into()));
    for package in ["libva", "vpl", "libmfx", "vulkan"] {
        if let Ok(flags) = Command::new("pkg-config").args(["--cflags", package]).output()
            && flags.status.success() {
            compile.args(String::from_utf8(flags.stdout)?.split_whitespace());
        }
    }
    let result = compile.arg("-std=c++17")
        .args(native_opt_flags())
        .args(extra_flags("PICO_NATIVE_CXXFLAGS"))
        .args(["-c", "src/media/native_probe.cpp", "-o"])
        .arg(&obj).status();
    if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        println!("cargo:warning=native encoder detection disabled: install a C++17 compiler");
        return Ok(());
    }
    if !result?.success() { return Err("native encoder probe build failed".into()); }
    if !Command::new(std::env::var("AR").unwrap_or_else(|_| "ar".into()))
        .arg("crs").arg(out.join("libpico_probe.a")).arg(obj).status()?.success() {
        return Err("native encoder probe archive failed".into());
    }
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=pico_probe");
    println!("cargo:rustc-link-lib=stdc++");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-cfg=native_encoder_probe");
    Ok(())
}

fn build_native_desktop() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rustc-check-cfg=cfg(native_desktop)");
    for path in [
        "src/desktop/native_pipewire.c",
        "src/media/native_audio.c",
        "src/desktop/native_nvenc.cpp",
        "src/desktop/shaders/ada_nv12_ptx.inc",
        "steamvr-driver/nvenc_direct.h",
        "steamvr-driver/third_party/nvEncodeAPI.h",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    emit_rerun_inc_files("steamvr-driver/nvenc_direct")?;
    println!("cargo:rerun-if-env-changed=PICO_REQUIRE_NATIVE_DESKTOP");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") { return Ok(()); }
    let flags = Command::new("pkg-config").args(["--cflags", "libpipewire-0.3"]).output();
    let Ok(flags) = flags else {
        if std::env::var_os("PICO_REQUIRE_NATIVE_DESKTOP").is_some() { return Err("pkg-config required".into()); }
        return Ok(());
    };
    if !flags.status.success() {
        if std::env::var_os("PICO_REQUIRE_NATIVE_DESKTOP").is_some() { return Err("PipeWire development headers required".into()); }
        println!("cargo:warning=native desktop disabled: install PipeWire development headers");
        return Ok(());
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let c = out.join("native_pipewire.o");
    let audio_c = out.join("native_audio.o");
    let cpp = out.join("native_nvenc.o");
    let lib = out.join("libpico_native_desktop.a");
    let cflags = String::from_utf8(flags.stdout)?;
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let cxx = std::env::var("CXX").unwrap_or_else(|_| "c++".into());
    let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
    // Probe enum availability rather than assuming a PipeWire version. Old
    // SPA headers (including Ubuntu 24.04) omit these HDR transfer IDs.
    let probe = out.join("spa_hdr_probe.c");
    std::fs::write(&probe, "#include <spa/param/video/color.h>\nint a = SPA_VIDEO_TRANSFER_SMPTE2084;\nint b = SPA_VIDEO_TRANSFER_ARIB_STD_B67;\n")?;
    let hdr = Command::new(&cc).args(cflags.split_whitespace()).arg("-fsyntax-only").arg(&probe).output()?.status.success();
    let extra_c = extra_flags("PICO_NATIVE_CFLAGS");
    let extra_cxx = extra_flags("PICO_NATIVE_CXXFLAGS");
    let opt_flags = native_opt_flags();
    let mut compile_c = Command::new(&cc);
    compile_c.arg("-std=gnu11").args(opt_flags).args(&extra_c)
        .args(["-c", "src/desktop/native_pipewire.c", "-o"])
        .arg(&c).args(cflags.split_whitespace());
    if hdr { compile_c.arg("-DPICO_SPA_HDR_TRANSFER=1"); }
    if !compile_c.status()?.success() { return Err("native PipeWire build failed".into()); }
    if !Command::new(&cc).arg("-std=gnu11").args(opt_flags).args(&extra_c)
        .args(["-c", "src/media/native_audio.c", "-o"])
        .arg(&audio_c).args(cflags.split_whitespace()).status()?.success() {
        return Err("native PipeWire audio build failed".into());
    }
    if !Command::new(cxx).arg("-std=c++17").args(opt_flags).args(&extra_cxx)
        .args(["-c", "src/desktop/native_nvenc.cpp", "-o"])
        .arg(&cpp).status()?.success() { return Err("native NVENC build failed".into()); }
    if !Command::new(ar).arg("crs").arg(&lib).arg(&c).arg(&audio_c).arg(&cpp).status()?.success() { return Err("native archive failed".into()); }
    let libs = Command::new("pkg-config").args(["--libs", "libpipewire-0.3"]).output()?;
    if !libs.status.success() { return Err("PipeWire linker flags unavailable".into()); }
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=pico_native_desktop");
    for flag in String::from_utf8(libs.stdout)?.split_whitespace() {
        if let Some(path) = flag.strip_prefix("-L") { println!("cargo:rustc-link-search=native={path}"); }
        if let Some(lib) = flag.strip_prefix("-l") { println!("cargo:rustc-link-lib={lib}"); }
    }
    println!("cargo:rustc-link-lib=stdc++");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-cfg=native_desktop");
    build_qsv(&out, &cc)?;
    build_vpl(&out, &cc)?;
    build_vaapi(&out, &cc)?;
    build_vulkan_video(&out, &cc)?;
    Ok(())
}

fn build_desktop_shader() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let source = "src/desktop/shaders/bgra_to_nv12.comp";
    let baseline = "src/desktop/shaders/bgra_to_nv12.spv";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-changed={baseline}");
    println!("cargo:rerun-if-env-changed=PICO_REQUIRE_OPT_SHADER");
    println!("cargo:rerun-if-env-changed=GLSLANG_VALIDATOR");
    println!("cargo:rustc-check-cfg=cfg(desktop_color_shader)");
    println!("cargo:rustc-check-cfg=cfg(desktop_fp16_shader)");
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let out = out_dir.join("bgra_to_nv12_opt.spv");
    let out_fp16 = out_dir.join("bgra_to_nv12_fp16.spv");
    let compiler = std::env::var_os("GLSLANG_VALIDATOR").unwrap_or_else(|| "glslangValidator".into());
    let use_spirv_opt = has_spirv_opt();
    let run_spirv_opt = |path: &std::path::Path| {
        if !use_spirv_opt {
            return;
        }
        if let Ok(st) = Command::new("spirv-opt")
            .args(["-O", "--target-env=vulkan1.2"])
            .arg(path)
            .arg("-o")
            .arg(path)
            .status()
            && !st.success()
        {
            println!("cargo:warning=spirv-opt failed on {}; keeping glslangValidator output", path.display());
        }
    };
    let mut cmd = Command::new(&compiler);
    cmd.args(["-V", "--target-env", "vulkan1.2"]);
    if !use_spirv_opt {
        cmd.arg("-Os");
    }
    match cmd.arg("-o").arg(&out).arg(source).status() {
        Ok(status) if status.success() => {
            run_spirv_opt(&out);
            println!("cargo:rustc-cfg=desktop_color_shader");
            if let Ok(status) = Command::new("spirv-val").args(["--target-env", "vulkan1.2"]).arg(&out).status()
                && !status.success() { return Err("optimized desktop shader validation failed".into()); }
            let mut fp16_cmd = Command::new(&compiler);
            fp16_cmd.args(["-V", "--target-env", "vulkan1.2"]);
            if !use_spirv_opt {
                fp16_cmd.arg("-Os");
            }
            if fp16_cmd.args(["-DUSE_FP16=1", "-o"])
                .arg(&out_fp16).arg(source).status().is_ok_and(|s| s.success())
            {
                run_spirv_opt(&out_fp16);
                if let Ok(status) = Command::new("spirv-val").args(["--target-env", "vulkan1.2"]).arg(&out_fp16).status()
                    && !status.success() { return Err("FP16 desktop shader validation failed".into()); }
                println!("cargo:rustc-cfg=desktop_fp16_shader");
            } else {
                std::fs::copy(&out, &out_fp16)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
            && std::env::var_os("PICO_REQUIRE_OPT_SHADER").is_none() => {
            std::fs::copy(baseline, &out)?;
            std::fs::copy(baseline, &out_fp16)?;
            println!("cargo:warning=glslangValidator unavailable; using baseline desktop shader");
        }
        _ => return Err("optimized desktop shader compilation failed".into()),
    }
    Ok(())
}


// Optional offline assembly check. No CUDA Toolkit requirement for builds
// or runtime. CI/developers with ptxas can enforce assembly of both kernels.
fn validate_ada_ptx() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let source = "src/desktop/shaders/ada_nv12_ptx.inc";
    println!("cargo:rerun-if-changed={source}");
    println!("cargo:rerun-if-env-changed=PICO_REQUIRE_PTXAS");
    println!("cargo:rerun-if-env-changed=PTXAS");
    let raw = std::fs::read_to_string(source)?;
    let ptx = raw.split_once("R\"ptx(").and_then(|(_, rest)| rest.rsplit_once(")ptx\"")).ok_or("invalid embedded PTX")?.0;
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let ptx_file = out.join("ada_nv12.ptx");
    std::fs::write(&ptx_file, ptx)?;
    let assembler = std::env::var_os("PTXAS").unwrap_or_else(|| "ptxas".into());
    match Command::new(assembler).args(["-arch=sm_89", "-O3", "-v", "-o"])
        .arg(out.join("ada_nv12.cubin")).arg(ptx_file).status() {
        Ok(status) if status.success() => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::env::var_os("PICO_REQUIRE_PTXAS").is_none() => Ok(()),
        _ => Err("Ada PTX assembly validation failed".into()),
    }
}

fn emit_rerun_inc_files(dir: &str) -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed={dir}");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "inc"))
        .collect();
    paths.sort();
    for path in paths {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    Ok(())
}

fn archive_and_link_static(
    out: &std::path::Path,
    lib_name: &str,
    objs: &[PathBuf],
    label: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
    let mut cmd = Command::new(ar);
    cmd.arg("crs").arg(out.join(format!("lib{lib_name}.a")));
    for obj in objs {
        cmd.arg(obj);
    }
    if !cmd.status()?.success() {
        return Err(format!("{label} archive failed").into());
    }
    println!("cargo:rustc-link-lib=static={lib_name}");
    Ok(())
}

fn emit_pkg_config_link_flags(flags: &str) {
    for flag in flags.split_whitespace() {
        if let Some(path) = flag.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={path}");
        }
        if let Some(lib) = flag.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}

fn parse_default_const(src: &str, name: &str) -> Option<String> {
    let prefix = format!("pub const {name}:");
    let line = src.lines().map(str::trim).find(|l| l.starts_with(&prefix))?;
    let rhs = line.split_once('=')?.1.trim().trim_end_matches(';').trim();
    Some(rhs.to_owned())
}

// Forward single-source-of-truth defaults from `src/defaults.rs` to C backends.
fn default_c_defines(names: &[&str]) -> Vec<String> {
    println!("cargo:rerun-if-changed=src/defaults.rs");
    let Ok(src) = std::fs::read_to_string("src/defaults.rs") else {
        return Vec::new();
    };
    let mut defs = Vec::new();
    for &name in names {
        let Some(val) = parse_default_const(&src, name) else {
            continue;
        };
        let c_val = match val.as_str() {
            "true" => "1".to_owned(),
            "false" => "0".to_owned(),
            other => other.to_owned(),
        };
        defs.push(format!("-DPICO_DEFAULT_{name}={c_val}"));
    }
    defs
}

fn build_optional_c_backend(
    out: &std::path::Path,
    cc: &str,
    source: &str,
    obj_name: &str,
    lib_name: &str,
    cfg_name: &str,
    label: &str,
    packages: &[&str],
    default_names: &[&str],
    missing_warning: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rerun-if-changed={source}");
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs"])
        .args(packages)
        .output()?;
    if !flags.status.success() {
        println!("cargo:warning={missing_warning}");
        return Ok(());
    }
    let flags = String::from_utf8(flags.stdout)?;
    let defs = default_c_defines(default_names);
    let obj = out.join(obj_name);
    if !Command::new(cc)
        .arg("-std=gnu11")
        .args(native_opt_flags())
        .args(extra_flags("PICO_NATIVE_CFLAGS"))
        .args(&defs)
        .args(["-c", source, "-o"])
        .arg(&obj)
        .args(flags.split_whitespace().filter(|f| !f.starts_with("-l") && !f.starts_with("-L")))
        .status()?
        .success()
    {
        return Err(format!("{label} build failed").into());
    }
    archive_and_link_static(out, lib_name, &[obj], label)?;
    emit_pkg_config_link_flags(&flags);
    println!("cargo:rustc-cfg={cfg_name}");
    Ok(())
}

// Optional: retain the existing external FFmpeg path on minimal builds.
fn build_qsv(out: &std::path::Path, cc: &str) -> Result<(), Box<dyn std::error::Error>> {
    build_optional_c_backend(
        out,
        cc,
        "src/desktop/native_qsv.c",
        "native_qsv.o",
        "pico_qsv",
        "native_qsv",
        "native QSV",
        &["libavcodec", "libavutil", "libva"],
        &["QSV_RC_MODE", "QSV_ASYNC_DEPTH"],
        "QSV DMA-BUF disabled: install libavcodec, libavutil and libva headers",
    )
}

// Optional direct Intel oneVPL (libvpl.so.2 loaded at runtime) + libva backend.
fn build_vpl(out: &std::path::Path, cc: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rerun-if-changed=src/desktop/native_vpl.c");
    emit_rerun_inc_files("src/desktop/native_vpl_c")?;
    let va_flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "libva", "libva-drm"])
        .output()?;
    if !va_flags.status.success() {
        println!("cargo:warning=native VPL disabled: install libva and libva-drm headers");
        return Ok(());
    }
    let mut cflags: Vec<String> = Vec::new();
    let vpl_cflags = Command::new("pkg-config").args(["--cflags", "vpl"]).output();
    if let Ok(out) = vpl_cflags
        && out.status.success()
    {
        cflags.extend(
            String::from_utf8(out.stdout)?
                .split_whitespace()
                .map(str::to_owned),
        );
    } else if !std::path::Path::new("/usr/include/vpl/mfxvideo.h").exists() {
        println!("cargo:warning=native VPL disabled: install oneVPL development headers");
        return Ok(());
    }
    let va_str = String::from_utf8(va_flags.stdout)?;
    cflags.extend(
        va_str
            .split_whitespace()
            .filter(|f| !f.starts_with("-l") && !f.starts_with("-L"))
            .map(str::to_owned),
    );
    let defs = default_c_defines(&["VPL_RC_MODE"]);
    let obj = out.join("native_vpl.o");
    if !Command::new(cc)
        .arg("-std=gnu11")
        .args(native_opt_flags())
        .args(extra_flags("PICO_NATIVE_CFLAGS"))
        .args(&defs)
        .args(["-c", "src/desktop/native_vpl.c", "-o"])
        .arg(&obj)
        .args(&cflags)
        .status()?
        .success()
    {
        return Err("native VPL build failed".into());
    }
    archive_and_link_static(out, "pico_vpl", &[obj], "native VPL")?;
    emit_pkg_config_link_flags(&va_str);
    println!("cargo:rustc-cfg=native_vpl");
    Ok(())
}

// Optional direct in-process VA-API (libavcodec + libva DRM_PRIME_2).
fn build_vaapi(out: &std::path::Path, cc: &str) -> Result<(), Box<dyn std::error::Error>> {
    build_optional_c_backend(
        out,
        cc,
        "src/desktop/native_vaapi.c",
        "native_vaapi.o",
        "pico_vaapi",
        "native_vaapi",
        "native VA-API",
        &["libavcodec", "libavutil", "libva"],
        &[
            "VAAPI_RC_MODE",
            "VAAPI_COMPRESSION_LEVEL",
            "VAAPI_ASYNC_DEPTH",
        ],
        "native VA-API disabled: install libavcodec, libavutil and libva headers",
    )
}

// Optional direct in-process Vulkan Video DMA-BUF (libavcodec + libavfilter + libavutil).
fn build_vulkan_video(out: &std::path::Path, cc: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rerun-if-changed=src/desktop/native_vulkan_video.c");
    emit_rerun_inc_files("src/desktop/native_vulkan_video")?;
    println!("cargo:rerun-if-changed=src/desktop/native_vk_raw.c");
    emit_rerun_inc_files("src/desktop/native_vk_raw")?;
    println!("cargo:rerun-if-changed=src/desktop/shaders/bgra_to_nv12_img.comp");
    println!("cargo:rustc-check-cfg=cfg(native_vk_raw)");
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "libavcodec", "libavfilter", "libavutil"])
        .output()?;
    if !flags.status.success() {
        println!("cargo:warning=native Vulkan Video disabled: install libavcodec, libavfilter and libavutil headers");
        return Ok(());
    }
    let flags = String::from_utf8(flags.stdout)?;

    // Optionally compile direct compute shaders (NV12 & P010 imageStore) into a C header,
    // falling back to prebuilt .spv binaries when glslangValidator is unavailable.
    let mut direct_spv = false;
    let img_src = "src/desktop/shaders/bgra_to_nv12_img.comp";
    let prebuilt_nv12 = std::path::Path::new("src/desktop/shaders/bgra_to_nv12_img.spv");
    let prebuilt_p010 = std::path::Path::new("src/desktop/shaders/bgra_to_p010_img.spv");
    println!("cargo:rerun-if-changed={}", prebuilt_nv12.display());
    println!("cargo:rerun-if-changed={}", prebuilt_p010.display());
    if std::path::Path::new(img_src).exists() {
        let compiler = std::env::var_os("GLSLANG_VALIDATOR").unwrap_or_else(|| "glslangValidator".into());
        let use_spirv_opt = has_spirv_opt();
        let nv12_spv = out.join("bgra_to_nv12_img.spv");
        let p010_spv = out.join("bgra_to_p010_img.spv");
        let compile_img = |define: &str, dst: &std::path::Path| {
            let mut c = Command::new(&compiler);
            c.args(["-V", "--target-env", "vulkan1.2"]);
            if !use_spirv_opt {
                c.arg("-Os");
            }
            c.args([define, "-o"])
                .arg(dst)
                .arg(img_src)
                .status()
                .is_ok_and(|s| s.success())
        };
        let ok_nv12 = compile_img("-DP010=0", &nv12_spv);
        let ok_p010 = ok_nv12 && compile_img("-DP010=1", &p010_spv);
        let (nv12_bytes, p010_bytes) = if ok_nv12 && ok_p010 {
            for spv in [&nv12_spv, &p010_spv] {
                if use_spirv_opt
                    && let Ok(st) = Command::new("spirv-opt")
                        .args(["-O", "--target-env=vulkan1.2"])
                        .arg(spv)
                        .arg("-o")
                        .arg(spv)
                        .status()
                    && !st.success()
                {
                    println!("cargo:warning=spirv-opt failed on {}; keeping glslangValidator output", spv.display());
                }
                if let Ok(st) = Command::new("spirv-val").args(["--target-env", "vulkan1.2"]).arg(spv).status()
                    && !st.success()
                {
                    return Err("Vulkan Video direct compute shader validation failed".into());
                }
            }
            (Some(std::fs::read(&nv12_spv)?), Some(std::fs::read(&p010_spv)?))
        } else if prebuilt_nv12.exists() && prebuilt_p010.exists() {
            (Some(std::fs::read(prebuilt_nv12)?), Some(std::fs::read(prebuilt_p010)?))
        } else {
            (None, None)
        };
        if let (Some(nv12_bytes), Some(p010_bytes)) = (nv12_bytes, p010_bytes) {
            let write_array = |buf: &mut String, name: &str, bytes: &[u8]| {
                use std::fmt::Write;
                writeln!(buf, "static const uint32_t {name}[] = {{").unwrap();
                for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
                    let w = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    if i % 8 == 0 {
                        buf.push_str("    ");
                    }
                    write!(buf, "0x{w:08x}u,").unwrap();
                    if i % 8 == 7 {
                        buf.push('\n');
                    } else {
                        buf.push(' ');
                    }
                }
                writeln!(buf, "\n}};").unwrap();
            };
            let mut header = String::from("#pragma once\n#include <stdint.h>\n");
            write_array(&mut header, "kBgToNv12ImgSpv", &nv12_bytes);
            write_array(&mut header, "kBgToP010ImgSpv", &p010_bytes);
            std::fs::write(out.join("bgra_to_nv12_img_spv.h"), header)?;
            direct_spv = true;
        }
    }

    let vk_defs = default_c_defines(&[
        "VKVIDEO_TUNE",
        "VKVIDEO_ASYNC_DEPTH",
        "VKVIDEO_DIRECT_COMPUTE",
    ]);
    let obj = out.join("native_vulkan_video.o");
    let extra_c = extra_flags("PICO_NATIVE_CFLAGS");
    let opt_flags = native_opt_flags();
    let mut cmd = Command::new(cc);
    cmd.arg("-std=gnu11").args(opt_flags).args(&extra_c).args(&vk_defs)
        .args(["-c", "src/desktop/native_vulkan_video.c", "-o"])
        .arg(&obj);
    if direct_spv {
        cmd.arg(format!("-I{}", out.display()))
            .arg("-DPICO_HAS_VKVIDEO_DIRECT_SPV=1");
    }
    if !cmd
        .args(flags.split_whitespace().filter(|f| !f.starts_with("-l") && !f.starts_with("-L")))
        .status()?
        .success()
    {
        return Err("native Vulkan Video build failed".into());
    }
    let mut objs = vec![obj];
    if direct_spv && std::path::Path::new("src/desktop/native_vk_raw.c").exists() {
        let raw_obj = out.join("native_vk_raw.o");
        let ok = Command::new(cc)
            .arg("-std=gnu11").args(opt_flags).args(&extra_c).args(&vk_defs)
            .args(["-c", "src/desktop/native_vk_raw.c", "-o"])
            .arg(&raw_obj)
            .arg(format!("-I{}", out.display()))
            .status()?
            .success();
        if ok {
            objs.push(raw_obj);
            println!("cargo:rustc-cfg=native_vk_raw");
        } else {
            return Err("native raw Vulkan Video H.264 build failed".into());
        }
    }
    archive_and_link_static(out, "pico_vkvideo", &objs, "native Vulkan Video")?;
    emit_pkg_config_link_flags(&flags);
    println!("cargo:rustc-cfg=native_vulkan_video");
    Ok(())
}

// Optional Intel SVT-HEVC backend (libSvtHevcEnc.so.1 loaded via dlopen at runtime).
fn build_svt_hevc() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    println!("cargo:rerun-if-changed=src/desktop/native_svt_hevc.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return Ok(());
    }
    let flags = Command::new("pkg-config")
        .args(["--cflags", "SvtHevcEnc"])
        .output();
    let Ok(flags) = flags else { return Ok(()); };
    if !flags.status.success() {
        return Ok(());
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR missing")?);
    let obj = out.join("native_svt_hevc.o");
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let cflags = String::from_utf8(flags.stdout)?;
    if !Command::new(&cc)
        .arg("-std=gnu11")
        .args(native_opt_flags())
        .args(extra_flags("PICO_NATIVE_CFLAGS"))
        .args(["-c", "src/desktop/native_svt_hevc.c", "-o"])
        .arg(&obj)
        .args(cflags.split_whitespace())
        .status()?
        .success()
    {
        return Err("native SVT-HEVC build failed".into());
    }
    archive_and_link_static(&out, "pico_svt_hevc", &[obj], "native SVT-HEVC")?;
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-cfg=native_svt_hevc");
    Ok(())
}
