use pico_connect_linux::desktop::virtual_display::VirtualDisplayManager;
use pico_connect_linux::i18n::Locale;
use pico_connect_linux::vr::steamvr_install::{
    inspect_steamvr_status, install_and_register_steamvr, unregister_steamvr,
    write_driver_full_config,
};

use super::args::{Args, Commands, VirtualDisplayCmd};
use super::help::{build_command, generate_completions};

pub(super) fn parse_resolution_arg(spec: &str, locale: Locale) -> anyhow::Result<(u32, u32)> {
    let trimmed = spec.trim();
    let (w_str, h_str) = trimmed.split_once(['x', 'X']).ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid resolution '{spec}'; expected WxH (e.g. 1920x1080)"),
                Locale::ZhCn => format!("无效分辨率 '{spec}'；应为 宽x高 格式（例如 1920x1080）"),
            }
        )
    })?;
    let w: u32 = w_str.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid width in resolution '{spec}'"),
                Locale::ZhCn => format!("分辨率 '{spec}' 中的宽度无效"),
            }
        )
    })?;
    let h: u32 = h_str.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "{}",
            match locale {
                Locale::En => format!("invalid height in resolution '{spec}'"),
                Locale::ZhCn => format!("分辨率 '{spec}' 中的高度无效"),
            }
        )
    })?;
    anyhow::ensure!(
        (320..=4096).contains(&w) && (240..=4096).contains(&h),
        "{}",
        match locale {
            Locale::En => {
                format!("resolution {w}x{h} out of supported range (320..=4096 x 240..=4096)")
            }
            Locale::ZhCn => {
                format!("分辨率 {w}x{h} 超出支持范围 (320..=4096 x 240..=4096)")
            }
        }
    );
    Ok((w & !1, h & !1))
}

fn handle_install_steamvr(args: &Args, locale: Locale) -> anyhow::Result<()> {
    let dp_mode = if args.dpvr {
        args.dpvr_clarity.clamp(1, 3)
    } else {
        0
    };
    let (eff_w, eff_h) = match dp_mode {
        1 => (2800, 2588),
        2 => (4200, 3882),
        3 => (5600, 5176),
        _ => (
            args.vr_width.clamp(320, 8192) & !1,
            args.vr_height.clamp(320, 8192) & !1,
        ),
    };
    let eff_fps = if dp_mode > 0 {
        90
    } else {
        args.vr_fps.clamp(30, 144)
    };
    let _ = write_driver_full_config(eff_w, eff_h, eff_fps, dp_mode, args.dpvr_rotation);
    let msg = install_and_register_steamvr(args.with_vk_layer)?;
    match locale {
        Locale::En => println!("{msg}"),
        Locale::ZhCn => {
            if msg.contains("Vulkan") {
                println!("SteamVR 驱动已安装并注册（同时安装了可选的回退 Vulkan 捕获层）");
            } else {
                println!("SteamVR 驱动已安装并注册（内置原生直连模式 API）");
            }
        }
    }
    let st = inspect_steamvr_status();
    match locale {
        Locale::En => {
            println!("Driver dir: {}", st.driver_dir.display());
            println!("Registered: {}", st.driver_registered);
        }
        Locale::ZhCn => {
            println!("驱动目录: {}", st.driver_dir.display());
            println!("已注册: {}", if st.driver_registered { "是" } else { "否" });
        }
    }
    Ok(())
}

fn handle_unregister_steamvr(locale: Locale) -> anyhow::Result<()> {
    let msg = unregister_steamvr()?;
    match locale {
        Locale::En => println!("{msg}"),
        Locale::ZhCn => println!("已注销 SteamVR 驱动及 Vulkan 捕获层"),
    }
    Ok(())
}

async fn handle_virtual_display(
    action: &VirtualDisplayCmd,
    max_virtual_displays: usize,
    virtual_display_fps: u32,
    locale: Locale,
) -> anyhow::Result<()> {
    match action {
        VirtualDisplayCmd::List => {
            let items = VirtualDisplayManager::list_niri_virtual_displays()?;
            if items.is_empty() {
                println!(
                    "{}",
                    locale.text("No virtual displays found in niri", "niri 中未找到虚拟显示器")
                );
            } else {
                for (name, active) in items {
                    match active {
                        Some((w, h, mhz, x, y)) => {
                            let hz = mhz as f64 / 1000.0;
                            let state = locale.text("enabled", "已启用");
                            println!("{name}\t{state}\t{w}x{h}@{hz:.3}Hz\tpos=({x},{y})");
                        }
                        None => {
                            let state = locale.text("disabled", "已禁用");
                            println!("{name}\t{state}");
                        }
                    }
                }
            }
        }
        VirtualDisplayCmd::Create { resolution } => {
            let (w, h) = parse_resolution_arg(resolution, locale)?;
            let fps = virtual_display_fps.clamp(60, 165);
            let info = VirtualDisplayManager::create_niri_virtual_display_standalone(
                w,
                h,
                fps,
                max_virtual_displays,
            )
            .await?;
            match locale {
                Locale::En => {
                    println!("Created virtual display: {} ({w}x{h}@{fps}Hz)", info.display_name)
                }
                Locale::ZhCn => {
                    println!("已创建虚拟显示器: {} ({w}x{h}@{fps}Hz)", info.display_name)
                }
            }
        }
        VirtualDisplayCmd::Disable { output } => {
            let disabled =
                VirtualDisplayManager::disable_niri_virtual_displays(output.as_deref())?;
            if disabled.is_empty() {
                println!(
                    "{}",
                    locale.text(
                        "No active virtual displays to disable",
                        "没有可禁用的活动虚拟显示器"
                    )
                );
            } else {
                match locale {
                    Locale::En => println!("Disabled virtual display(s): {}", disabled.join(", ")),
                    Locale::ZhCn => println!("已禁用虚拟显示器: {}", disabled.join(", ")),
                }
            }
        }
        VirtualDisplayCmd::Delete { output, unload } => {
            let removed =
                VirtualDisplayManager::delete_niri_virtual_displays(output.as_deref(), *unload)?;
            if removed.is_empty() {
                println!(
                    "{}",
                    locale.text(
                        "No active virtual displays to delete",
                        "没有可删除的活动虚拟显示器"
                    )
                );
            } else {
                match locale {
                    Locale::En => println!("Deleted virtual display(s): {}", removed.join(", ")),
                    Locale::ZhCn => println!("已删除虚拟显示器: {}", removed.join(", ")),
                }
            }
        }
        VirtualDisplayCmd::VkmsInit {
            connectors,
            connect_first,
            uid,
            group,
            if_supported,
        } => {
            VirtualDisplayManager::vkms_init(
                *connectors,
                *connect_first,
                *uid,
                group.as_deref(),
                *if_supported,
            )?;
        }
        VirtualDisplayCmd::VkmsSet { index, state, uid } => {
            VirtualDisplayManager::vkms_set_connector(*index, state == "on", *uid)?;
        }
        VirtualDisplayCmd::VkmsDisconnectAll => {
            VirtualDisplayManager::vkms_disconnect_all()?;
        }
        VirtualDisplayCmd::VkmsTeardown => {
            VirtualDisplayManager::vkms_teardown()?;
        }
        VirtualDisplayCmd::VkmsRestart {
            connectors,
            uid,
            group,
            if_supported,
        } => {
            VirtualDisplayManager::vkms_restart(
                *connectors,
                *uid,
                group.as_deref(),
                *if_supported,
            )?;
        }
    }
    Ok(())
}

pub(super) async fn handle_oneshot_command(args: &Args, locale: Locale) -> anyhow::Result<bool> {
    if let Some(shell) = args.completions {
        let mut cmd = build_command(locale);
        generate_completions(shell, &mut cmd, &mut std::io::stdout());
        return Ok(true);
    }

    if args.install_steamvr {
        handle_install_steamvr(args, locale)?;
        return Ok(true);
    }

    if args.unregister_steamvr {
        handle_unregister_steamvr(locale)?;
        return Ok(true);
    }

    if let Some(Commands::VirtualDisplay { action }) = &args.command {
        handle_virtual_display(
            action,
            args.max_virtual_displays,
            args.virtual_display_fps.clamp(60, 165),
            locale,
        )
        .await?;
        return Ok(true);
    }

    Ok(false)
}
