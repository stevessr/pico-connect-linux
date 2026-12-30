use clap::{Parser, ValueEnum};

use pico_connect_linux::desktop::input::CursorPolicy;
use pico_connect_linux::i18n::Locale;
use pico_connect_linux::media::encoder::EncoderBackend;
use pico_connect_linux::media::gpu::EncoderSelection;

use super::args::{Args, Commands, CompletionShellArg, EncoderRoutingArg, VirtualDisplayCmd};
use super::commands::parse_resolution_arg;
use super::help::{build_command, generate_completions};

#[test]
fn cli_vr_auto_bitrate_defaults_on_and_accepts_legacy_flag_and_opt_out() {
    assert!(Args::try_parse_from(["pico-connect-linux"]).unwrap().auto_bitrate);
    assert!(Args::try_parse_from(["pico-connect-linux", "--auto-bitrate"]).unwrap().auto_bitrate);
    assert!(!Args::try_parse_from(["pico-connect-linux", "--auto-bitrate=false"]).unwrap().auto_bitrate);
}

#[test]
fn cli_virtual_display_args_and_default_limit() {
    let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
    assert_eq!(def.max_virtual_displays, 3);
    assert_eq!(def.virtual_display_fps, 90);
    assert!(def.command.is_none());

    let list = Args::try_parse_from(["pico-connect-linux", "vd", "ls"]).unwrap();
    assert!(matches!(
        list.command,
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::List
        })
    ));

    let dis_all =
        Args::try_parse_from(["pico-connect-linux", "vd", "disable"]).unwrap();
    assert!(matches!(
        dis_all.command,
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Disable { output: None }
        })
    ));

    let dis_one =
        Args::try_parse_from(["pico-connect-linux", "vd", "off", "Virtual-1"]).unwrap();
    match dis_one.command {
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Disable { output },
        }) => assert_eq!(output.as_deref(), Some("Virtual-1")),
        other => panic!("unexpected command: {other:?}"),
    }

    let del_all =
        Args::try_parse_from(["pico-connect-linux", "virtual-display", "delete"]).unwrap();
    assert!(matches!(
        del_all.command,
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Delete {
                output: None,
                unload: false,
            }
        })
    ));

    let del_unload = Args::try_parse_from([
        "pico-connect-linux",
        "virtual-display",
        "delete",
        "--unload",
    ])
    .unwrap();
    assert!(matches!(
        del_unload.command,
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Delete {
                output: None,
                unload: true,
            }
        })
    ));

    let del_one =
        Args::try_parse_from(["pico-connect-linux", "vd", "rm", "Virtual-2"]).unwrap();
    match del_one.command {
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Delete { output, unload },
        }) => {
            assert_eq!(output.as_deref(), Some("Virtual-2"));
            assert!(!unload);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let vkms_init = Args::try_parse_from([
        "pico-connect-linux",
        "virtual-display",
        "vkms-init",
        "--connectors",
        "8",
        "--group",
        "video",
        "--if-supported",
    ])
    .unwrap();
    match vkms_init.command {
        Some(Commands::VirtualDisplay {
            action:
                VirtualDisplayCmd::VkmsInit {
                    connectors,
                    connect_first,
                    uid,
                    group,
                    if_supported,
                },
        }) => {
            assert_eq!(connectors, 8);
            assert!(!connect_first);
            assert_eq!(uid, None);
            assert_eq!(group.as_deref(), Some("video"));
            assert!(if_supported);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let vkms_set =
        Args::try_parse_from(["pico-connect-linux", "virtual-display", "vkms-set", "1", "on"])
            .unwrap();
    match vkms_set.command {
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::VkmsSet { index, state, uid },
        }) => {
            assert_eq!(index, 1);
            assert_eq!(state, "on");
            assert_eq!(uid, None);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let vkms_restart = Args::try_parse_from([
        "pico-connect-linux",
        "virtual-display",
        "vkms-restart",
        "--connectors",
        "8",
        "--uid",
        "1000",
    ])
    .unwrap();
    match vkms_restart.command {
        Some(Commands::VirtualDisplay {
            action:
                VirtualDisplayCmd::VkmsRestart {
                    connectors,
                    uid,
                    group,
                    if_supported,
                },
        }) => {
            assert_eq!(connectors, 8);
            assert_eq!(uid, Some(1000));
            assert_eq!(group, None);
            assert!(!if_supported);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let create_def = Args::try_parse_from([
        "pico-connect-linux",
        "vd",
        "create",
        "--max-virtual-displays",
        "6",
        "--virtual-display-fps",
        "120",
    ])
    .unwrap();
    assert_eq!(create_def.max_virtual_displays, 6);
    assert_eq!(create_def.virtual_display_fps, 120);
    match create_def.command {
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Create { resolution },
        }) => assert_eq!(resolution, "1920x1080"),
        other => panic!("unexpected command: {other:?}"),
    }

    let create_custom =
        Args::try_parse_from(["pico-connect-linux", "virtual-display", "create", "2560x1440"])
            .unwrap();
    match create_custom.command {
        Some(Commands::VirtualDisplay {
            action: VirtualDisplayCmd::Create { resolution },
        }) => assert_eq!(resolution, "2560x1440"),
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn clipboard_is_opt_in() {
    assert!(
        !Args::try_parse_from(["pico-connect-linux"])
            .unwrap()
            .desktop_clipboard
    );
    assert!(
        Args::try_parse_from(["pico-connect-linux", "--desktop-clipboard"])
            .unwrap()
            .desktop_clipboard
    );
}

#[test]
fn completions_generate_for_every_shell() {
    let nu = Args::try_parse_from(["pico-connect-linux", "--completions", "nu"]).unwrap();
    assert_eq!(nu.completions, Some(CompletionShellArg::Nushell));
    for shell in CompletionShellArg::value_variants() {
        let mut cmd = build_command(Locale::En);
        let mut buf = Vec::new();
        generate_completions(*shell, &mut cmd, &mut buf);
        let script = String::from_utf8(buf).unwrap();
        assert!(script.contains("pico-connect-linux"), "{shell:?}");
    }
}

#[test]
fn parse_resolution_arg_validates_and_aligns() {
    assert_eq!(parse_resolution_arg("1920x1080", Locale::En).unwrap(), (1920, 1080));
    assert_eq!(parse_resolution_arg("2561X1441", Locale::ZhCn).unwrap(), (2560, 1440));
    assert!(parse_resolution_arg("100x100", Locale::En).is_err());
    let zh_err = parse_resolution_arg("invalid", Locale::ZhCn)
        .unwrap_err()
        .to_string();
    assert!(zh_err.contains("无效分辨率"));
}

#[test]
fn cli_help_is_localized_for_zh_cn() {
    let mut zh_cmd = build_command(Locale::ZhCn);
    let zh_help = zh_cmd.render_help().to_string();
    assert!(zh_help.contains("Linux 端 PICO 互联"));
    assert!(zh_help.contains("用法:"));
    assert!(zh_help.contains("选项:"));
    assert!(zh_help.contains("打印帮助信息"));
    assert!(zh_help.contains("绑定的 TCP 服务端口"));

    let mut en_cmd = build_command(Locale::En);
    let en_help = en_cmd.render_help().to_string();
    assert!(en_help.contains("Linux PICO Connect"));
    assert!(en_help.contains("Usage:"));
    assert!(en_help.contains("Options:"));
}

#[test]
fn cli_zh_cn_help_covers_all_args_and_subcommands() {
    let has_cjk = |s: &str| s.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    let cmd = build_command(Locale::ZhCn);
    for arg in cmd.get_arguments() {
        let id = arg.get_id().as_str();
        if arg.is_hide_set() {
            continue;
        }
        let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
        assert!(
            has_cjk(&help),
            "CLI arg '{id}' missing Chinese help text: {help:?}"
        );
    }
    let vd = cmd
        .find_subcommand("virtual-display")
        .expect("virtual-display subcommand missing");
    let vd_about = vd.get_about().map(ToString::to_string).unwrap_or_default();
    assert!(has_cjk(&vd_about), "virtual-display about missing CJK: {vd_about:?}");
    for (sub_name, expected_arg) in [
        ("list", None),
        ("create", Some("resolution")),
        ("disable", Some("output")),
        ("delete", Some("output")),
    ] {
        let sub = vd
            .find_subcommand(sub_name)
            .unwrap_or_else(|| panic!("missing virtual-display subcommand {sub_name}"));
        let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
        assert!(has_cjk(&about), "{sub_name} about missing CJK: {about:?}");
        if let Some(arg_id) = expected_arg {
            let help = sub
                .get_arguments()
                .find(|a| a.get_id().as_str() == arg_id)
                .and_then(|a| a.get_help())
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(has_cjk(&help), "{sub_name} arg '{arg_id}' help missing CJK: {help:?}");
        }
    }
}

#[test]
fn cli_touch_flags_and_conflicts() {
    let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
    assert!(!def.touch);
    assert!(!def.no_touch);
    assert!(def.touch_output.is_none());

    let on = Args::try_parse_from(["pico-connect-linux", "--touch"]).unwrap();
    assert!(on.touch);
    assert!(!on.no_touch);

    let out = Args::try_parse_from(["pico-connect-linux", "--touch-output", "DP-1"]).unwrap();
    assert_eq!(out.touch_output.as_deref(), Some("DP-1"));

    let off = Args::try_parse_from(["pico-connect-linux", "--no-touch"]).unwrap();
    assert!(off.no_touch);
    assert!(!off.touch);

    assert!(Args::try_parse_from(["pico-connect-linux", "--touch", "--no-touch"]).is_err());
    assert!(
        Args::try_parse_from([
            "pico-connect-linux",
            "--no-touch",
            "--touch-output",
            "DP-1"
        ])
        .is_err()
    );
}

#[test]
fn cli_cursor_policy_accepts_both_modes_and_preserves_implicit_defaults() {
    assert_eq!(Args::try_parse_from(["pico-connect-linux"]).unwrap().cursor_policy, None);
    for (id, policy) in [("always", CursorPolicy::Always), ("on-input", CursorPolicy::OnInput)] {
        let args = Args::try_parse_from(["pico-connect-linux", "--cursor-policy", id]).unwrap();
        assert_eq!(args.cursor_policy, Some(policy));
    }
    assert!(Args::try_parse_from(["pico-connect-linux", "--cursor-policy", "bogus"]).is_err());
}

#[test]
fn cli_back_button_key_defaults_to_esc_and_accepts_overrides() {
    let def = Args::try_parse_from(["pico-connect-linux"]).unwrap();
    assert_eq!(def.back_button_key.0, Some(1));

    let off = Args::try_parse_from(["pico-connect-linux", "--back-button-key", "none"]).unwrap();
    assert_eq!(off.back_button_key.0, None);

    let back = Args::try_parse_from(["pico-connect-linux", "--back-button-key", "KEY_BACK"])
        .unwrap();
    assert_eq!(back.back_button_key.0, Some(158));

    assert!(
        Args::try_parse_from(["pico-connect-linux", "--back-button-key", "not_a_key"]).is_err()
    );
}

#[test]
fn shell_completions_generate_for_all_supported_shells() {
    let nsh = Args::try_parse_from(["pico-connect-linux", "--completions", "nsh"]).unwrap();
    assert_eq!(nsh.completions, Some(CompletionShellArg::Nushell));

    let nu = Args::try_parse_from(["pico-connect-linux", "--completions", "nu"]).unwrap();
    assert_eq!(nu.completions, Some(CompletionShellArg::Nushell));

    for shell in [
        CompletionShellArg::Bash,
        CompletionShellArg::Zsh,
        CompletionShellArg::Fish,
        CompletionShellArg::Nushell,
        CompletionShellArg::Powershell,
        CompletionShellArg::Elvish,
    ] {
        let mut cmd = build_command(Locale::ZhCn);
        let mut buf = Vec::new();
        generate_completions(shell, &mut cmd, &mut buf);
        let script = String::from_utf8(buf).expect("completions should be valid UTF-8");
        assert!(
            script.contains("pico-connect-linux"),
            "completion script for {shell:?} missing binary name"
        );
    }
}

#[test]
fn cli_encoder_routing_and_overrides_parse_correctly() {
    let args = Args::try_parse_from([
        "pico-connect-linux",
        "--encoder-routing",
        "nearest",
        "--display-encoder",
        "HDMI-A-1=nvenc",
        "--display-encoder",
        "eDP-1=qsv:0000:00:02.0",
        "--vr-encoder",
        "nvenc:/dev/dri/renderD129",
    ])
    .unwrap();
    assert!(matches!(args.encoder_routing, EncoderRoutingArg::Nearest));
    assert_eq!(args.display_encoder.len(), 2);
    assert_eq!(args.display_encoder[0].0, "HDMI-A-1");
    assert_eq!(
        args.display_encoder[0].1,
        EncoderSelection::new(EncoderBackend::Nvenc, None)
    );
    assert_eq!(args.display_encoder[1].0, "eDP-1");
    assert_eq!(
        args.display_encoder[1].1,
        EncoderSelection::new(EncoderBackend::Qsv, Some("0000:00:02.0".into()))
    );
    assert_eq!(
        args.vr_encoder,
        Some(EncoderSelection::new(
            EncoderBackend::Nvenc,
            Some("/dev/dri/renderD129".into())
        ))
    );

    assert!(Args::try_parse_from(["pico-connect-linux", "--display-encoder", "HDMI-A-1"]).is_err());
    assert!(Args::try_parse_from(["pico-connect-linux", "--display-encoder", "=nvenc"]).is_err());
    assert!(Args::try_parse_from(["pico-connect-linux", "--vr-encoder", "qsv:"]).is_err());
    assert!(Args::try_parse_from(["pico-connect-linux", "--vr-encoder", "bogus"]).is_err());
}
