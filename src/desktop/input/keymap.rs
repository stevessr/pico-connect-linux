use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};

/// Default Linux evdev keycode for the controller/HMD Back button (`KEY_ESC`).
pub const DEFAULT_BACK_BUTTON_KEYCODE: u16 = 1;

/// `XRShellInputButtonEvent.button_id` for the controller/HMD Back button
/// (`ButtonController::getName()` in `libxrshell.so`: 10000=confirm, 10001=back,
/// 10002=menu, 10003=joystick, 10004=trigger, 10005=grip).
pub const XR_SHELL_BUTTON_BACK: i32 = 10001;

/// Linux evdev KEY_F13 through KEY_F24.
pub const EXTENDED_FUNCTION_KEYS: [(u16, &str); 12] = [
    (183, "F13"), (184, "F14"), (185, "F15"), (186, "F16"),
    (187, "F17"), (188, "F18"), (189, "F19"), (190, "F20"),
    (191, "F21"), (192, "F22"), (193, "F23"), (194, "F24"),
];

/// Parse a user-supplied key name or Linux evdev keycode for the controller Back button mapping.
///
/// Accepts `"esc"`/`"escape"` (default), `"none"`/`"off"`/`"disabled"` to disable, common key
/// names (with or without a `KEY_` prefix, case-insensitive), or a numeric evdev keycode
/// (`1..=248`).
pub fn parse_back_button_key(raw: &str) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("key name cannot be empty (use 'esc' or 'none')".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let norm = lower.strip_prefix("key_").unwrap_or(lower.as_str());
    if let Some(&(code, _)) = EXTENDED_FUNCTION_KEYS.iter()
        .find(|(_, label)| label.eq_ignore_ascii_case(norm))
    {
        return Ok(Some(code));
    }
    match norm {
        "none" | "off" | "disable" | "disabled" => return Ok(None),
        "esc" | "escape" => return Ok(Some(1)),
        "backspace" => return Ok(Some(14)),
        "tab" => return Ok(Some(15)),
        "enter" | "return" => return Ok(Some(28)),
        "space" => return Ok(Some(57)),
        "capslock" => return Ok(Some(58)),
        "back" | "browser_back" => return Ok(Some(158)),
        "forward" => return Ok(Some(159)),
        "home" => return Ok(Some(102)),
        "end" => return Ok(Some(107)),
        "pageup" | "pgup" => return Ok(Some(104)),
        "pagedown" | "pgdn" => return Ok(Some(109)),
        "insert" | "ins" => return Ok(Some(110)),
        "delete" | "del" => return Ok(Some(111)),
        "left" => return Ok(Some(105)),
        "right" => return Ok(Some(106)),
        "up" => return Ok(Some(103)),
        "down" => return Ok(Some(108)),
        "leftctrl" | "lctrl" | "ctrl" => return Ok(Some(29)),
        "rightctrl" | "rctrl" => return Ok(Some(97)),
        "leftshift" | "lshift" | "shift" => return Ok(Some(42)),
        "rightshift" | "rshift" => return Ok(Some(54)),
        "leftalt" | "lalt" | "alt" => return Ok(Some(56)),
        "rightalt" | "ralt" => return Ok(Some(100)),
        "leftmeta" | "lmeta" | "meta" | "super" | "win" => return Ok(Some(125)),
        "rightmeta" | "rmeta" => return Ok(Some(126)),
        "minus" | "-" => return Ok(Some(12)),
        "equal" | "=" => return Ok(Some(13)),
        "leftbrace" | "[" => return Ok(Some(26)),
        "rightbrace" | "]" => return Ok(Some(27)),
        "semicolon" | ";" => return Ok(Some(39)),
        "apostrophe" | "'" => return Ok(Some(40)),
        "grave" | "`" => return Ok(Some(41)),
        "backslash" | "\\" => return Ok(Some(43)),
        "comma" | "," => return Ok(Some(51)),
        "dot" | "." => return Ok(Some(52)),
        "slash" | "/" => return Ok(Some(53)),
        "pause" => return Ok(Some(119)),
        "sysrq" | "printscreen" => return Ok(Some(99)),
        "scrolllock" => return Ok(Some(70)),
        "f1" => return Ok(Some(59)),
        "f2" => return Ok(Some(60)),
        "f3" => return Ok(Some(61)),
        "f4" => return Ok(Some(62)),
        "f5" => return Ok(Some(63)),
        "f6" => return Ok(Some(64)),
        "f7" => return Ok(Some(65)),
        "f8" => return Ok(Some(66)),
        "f9" => return Ok(Some(67)),
        "f10" => return Ok(Some(68)),
        "f11" => return Ok(Some(87)),
        "f12" => return Ok(Some(88)),
        "a" => return Ok(Some(30)),
        "b" => return Ok(Some(48)),
        "c" => return Ok(Some(46)),
        "d" => return Ok(Some(32)),
        "e" => return Ok(Some(18)),
        "f" => return Ok(Some(33)),
        "g" => return Ok(Some(34)),
        "h" => return Ok(Some(35)),
        "i" => return Ok(Some(23)),
        "j" => return Ok(Some(36)),
        "k" => return Ok(Some(37)),
        "l" => return Ok(Some(38)),
        "m" => return Ok(Some(50)),
        "n" => return Ok(Some(49)),
        "o" => return Ok(Some(24)),
        "p" => return Ok(Some(25)),
        "q" => return Ok(Some(16)),
        "r" => return Ok(Some(19)),
        "s" => return Ok(Some(31)),
        "t" => return Ok(Some(20)),
        "u" => return Ok(Some(22)),
        "v" => return Ok(Some(47)),
        "w" => return Ok(Some(17)),
        "x" => return Ok(Some(45)),
        "y" => return Ok(Some(21)),
        "z" => return Ok(Some(44)),
        // Note: numeric "0".."9" are handled as evdev keycodes below if someone passes raw
        // evdev numbers, so only "KEY_0".."KEY_9" map to digit keys here.
        _ => {}
    }
    if let Some(digit) = lower.strip_prefix("key_") {
        match digit {
            "0" => return Ok(Some(11)),
            "1" => return Ok(Some(2)),
            "2" => return Ok(Some(3)),
            "3" => return Ok(Some(4)),
            "4" => return Ok(Some(5)),
            "5" => return Ok(Some(6)),
            "6" => return Ok(Some(7)),
            "7" => return Ok(Some(8)),
            "8" => return Ok(Some(9)),
            "9" => return Ok(Some(10)),
            _ => {}
        }
    }
    if let Ok(code) = trimmed.parse::<u16>()
        && (1..=248).contains(&code)
    {
        return Ok(Some(code));
    }
    Err(format!(
        "unsupported back-button key '{trimmed}' (expected e.g. esc, backspace, back, enter, space, tab, f1-f24, a-z, KEY_0-KEY_9, evdev keycode 1..=248, or none)"
    ))
}

pub(crate) fn is_headset_keyboard(ev: &InputDeviceEvent) -> bool {
    matches!(InputDeviceType::try_from(ev.r#type),
        Ok(InputDeviceType::KInputDeviceKeyboardApple
            | InputDeviceType::KInputDeviceKeyboardWindows
            | InputDeviceType::KInputDeviceKeyboardUInput
            | InputDeviceType::KInputDeviceKeyboardAndroid))
}

pub(crate) fn is_input_reset(ev: &InputDeviceEvent) -> bool {
    ev.r#type == InputDeviceType::KInputDeviceNone as i32
        || (is_headset_keyboard(ev) && ev.keycode == -1 && !ev.down)
}

/// DesktopActivity selects PicoIME's Windows VK or Apple Carbon table from the
/// advertised OS. Neither is an Android keycode or a raw UInput scan code.
pub(super) fn map_basic_keycode(dev_type: InputDeviceType, kc: i32) -> Option<u16> {
    match dev_type {
        InputDeviceType::KInputDeviceKeyboardAndroid => match kc {
            // AKEYCODE_0..9 (7..16) -> KEY_0..9
            7 => Some(11),
            8..=16 => Some((kc - 6) as u16),
            19 => Some(103), // Up
            20 => Some(108), // Down
            21 => Some(105), // Left
            22 => Some(106), // Right
            55 => Some(51),  // Comma
            56 => Some(52),  // Period
            57 => Some(56),  // Left Alt
            58 => Some(100), // Right Alt
            59 => Some(42),  // Left Shift
            60 => Some(54),  // Right Shift
            68 => Some(41),  // Grave
            69 => Some(12),  // Minus
            70 => Some(13),  // Equals
            71 => Some(26),  // Left bracket
            72 => Some(27),  // Right bracket
            73 => Some(43),  // Backslash
            74 => Some(39),  // Semicolon
            75 => Some(40),  // Apostrophe
            76 => Some(53),  // Slash
            92 => Some(104), // Page Up
            93 => Some(109), // Page Down
            112 => Some(111), // Forward Delete
            113 => Some(29), // Left Ctrl
            114 => Some(97), // Right Ctrl
            115 => Some(58), // Caps Lock
            116 => Some(70), // Scroll Lock
            117 => Some(125), // Left Meta
            118 => Some(126), // Right Meta
            120 => Some(99), // Print Screen
            121 => Some(119), // Pause
            122 => Some(102), // Home
            123 => Some(107), // End
            124 => Some(110), // Insert
            131..=140 => Some((kc - 72) as u16), // F1-F10
            141 => Some(87), // F11
            142 => Some(88), // F12
            143 => Some(69), // Num Lock
            144 => Some(82), // Numpad 0
            145..=147 => Some((kc - 66) as u16),
            148..=150 => Some((kc - 73) as u16),
            151..=153 => Some((kc - 80) as u16),
            154 => Some(98), // Numpad Divide
            155 => Some(55), // Numpad Multiply
            156 => Some(74), // Numpad Subtract
            157 => Some(78), // Numpad Add
            158 => Some(83), // Numpad Dot
            160 => Some(96), // Numpad Enter
            161 => Some(117), // Numpad Equals
            // AKEYCODE_ENTER=66, DEL=67, SPACE=62, ESC=111, TAB=61
            66 => Some(28),
            67 => Some(14),
            62 => Some(57),
            111 => Some(1),
            61 => Some(15),
            // AKEYCODE_A..Z (29..54)
            29 => Some(30),
            30 => Some(48),
            31 => Some(46),
            32 => Some(32),
            33 => Some(18),
            34 => Some(33),
            35 => Some(34),
            36 => Some(35),
            37 => Some(23),
            38 => Some(36),
            39 => Some(37),
            40 => Some(38),
            41 => Some(50),
            42 => Some(49),
            43 => Some(24),
            44 => Some(25),
            45 => Some(16),
            46 => Some(19),
            47 => Some(31),
            48 => Some(20),
            49 => Some(22),
            50 => Some(47),
            51 => Some(17),
            52 => Some(45),
            53 => Some(21),
            54 => Some(44),
            _ => None,
        },
        InputDeviceType::KInputDeviceKeyboardWindows => match kc {
            0x08 => Some(14),  // VK_BACK -> KEY_BACKSPACE
            0x09 => Some(15),  // VK_TAB -> KEY_TAB
            0x0D => Some(28),  // VK_ENTER -> KEY_ENTER
            0x13 => Some(119), // VK_PAUSE BREAK -> KEY_PAUSE
            0x14 => Some(58),  // VK_CAPS LOCK -> KEY_CAPSLOCK
            0x1B => Some(1),   // VK_ESC -> KEY_ESC
            0x20 => Some(57),  // VK_SPACE -> KEY_SPACE
            0x21 => Some(104), // VK_PAGE UP -> KEY_PAGEUP
            0x22 => Some(109), // VK_PAGE DOWN -> KEY_PAGEDOWN
            0x23 => Some(107), // VK_END -> KEY_END
            0x24 => Some(102), // VK_HOME -> KEY_HOME
            0x25 => Some(105), // VK_LEFT -> KEY_LEFT
            0x26 => Some(103), // VK_UP -> KEY_UP
            0x27 => Some(106), // VK_RIGHT -> KEY_RIGHT
            0x28 => Some(108), // VK_DOWN -> KEY_DOWN
            0x2C => Some(99),  // VK_PRT SCRN -> KEY_SYSRQ
            0x2D => Some(110), // VK_INSERT -> KEY_INSERT
            0x2E => Some(111), // VK_DELETE -> KEY_DELETE
            0x30 => Some(11),  // VK_NORMAL -> KEY_0
            0x31 => Some(2),   // VK_TRUE -> KEY_1
            0x32 => Some(3),   // VK_2 -> KEY_2
            0x33 => Some(4),   // VK_3 -> KEY_3
            0x34 => Some(5),   // VK_4 -> KEY_4
            0x35 => Some(6),   // VK_5 -> KEY_5
            0x36 => Some(7),   // VK_6 -> KEY_6
            0x37 => Some(8),   // VK_7 -> KEY_7
            0x38 => Some(9),   // VK_8 -> KEY_8
            0x39 => Some(10),  // VK_9 -> KEY_9
            0x41 => Some(30),  // VK_A -> KEY_A
            0x42 => Some(48),  // VK_B -> KEY_B
            0x43 => Some(46),  // VK_C -> KEY_C
            0x44 => Some(32),  // VK_D -> KEY_D
            0x45 => Some(18),  // VK_E -> KEY_E
            0x46 => Some(33),  // VK_F -> KEY_F
            0x47 => Some(34),  // VK_G -> KEY_G
            0x48 => Some(35),  // VK_H -> KEY_H
            0x49 => Some(23),  // VK_I -> KEY_I
            0x4A => Some(36),  // VK_J -> KEY_J
            0x4B => Some(37),  // VK_K -> KEY_K
            0x4C => Some(38),  // VK_L -> KEY_L
            0x4D => Some(50),  // VK_M -> KEY_M
            0x4E => Some(49),  // VK_N -> KEY_N
            0x4F => Some(24),  // VK_O -> KEY_O
            0x50 => Some(25),  // VK_P -> KEY_P
            0x51 => Some(16),  // VK_Q -> KEY_Q
            0x52 => Some(19),  // VK_R -> KEY_R
            0x53 => Some(31),  // VK_S -> KEY_S
            0x54 => Some(20),  // VK_T -> KEY_T
            0x55 => Some(22),  // VK_U -> KEY_U
            0x56 => Some(47),  // VK_V -> KEY_V
            0x57 => Some(17),  // VK_W -> KEY_W
            0x58 => Some(45),  // VK_X -> KEY_X
            0x59 => Some(21),  // VK_Y -> KEY_Y
            0x5A => Some(44),  // VK_Z -> KEY_Z
            0x5B => Some(125), // VK_L_WIN -> KEY_LEFTMETA
            0x5C => Some(126), // VK_R_WIN -> KEY_RIGHTMETA
            0x70 => Some(59),  // VK_F1 -> KEY_F1
            0x71 => Some(60),  // VK_F2 -> KEY_F2
            0x72 => Some(61),  // VK_F3 -> KEY_F3
            0x73 => Some(62),  // VK_F4 -> KEY_F4
            0x74 => Some(63),  // VK_F5 -> KEY_F5
            0x75 => Some(64),  // VK_F6 -> KEY_F6
            0x76 => Some(65),  // VK_F7 -> KEY_F7
            0x77 => Some(66),  // VK_F8 -> KEY_F8
            0x78 => Some(67),  // VK_F9 -> KEY_F9
            0x79 => Some(68),  // VK_F10 -> KEY_F10
            0x7A => Some(87),  // VK_F11 -> KEY_F11
            0x7B => Some(88),  // VK_F12 -> KEY_F12
            0x91 => Some(70),  // VK_SCROLL LOCK -> KEY_SCROLLLOCK
            0xA0 => Some(42),  // VK_L_SHIFT -> KEY_LEFTSHIFT
            0xA1 => Some(54),  // VK_R_SHIFT -> KEY_RIGHTSHIFT
            0xA2 => Some(29),  // VK_L_CTRL -> KEY_LEFTCTRL
            0xA3 => Some(97),  // VK_R_CTRL -> KEY_RIGHTCTRL
            0xA4 => Some(56),  // VK_L_ALT -> KEY_LEFTALT
            0xA5 => Some(100), // VK_R_ALT -> KEY_RIGHTALT
            0xBA => Some(39),  // VK_; -> KEY_SEMICOLON
            0xBB => Some(13),  // VK_= -> KEY_EQUAL
            0xBC => Some(51),  // VK_, -> KEY_COMMA
            0xBD => Some(12),  // VK_- -> KEY_MINUS
            0xBE => Some(52),  // VK_. -> KEY_DOT
            0xBF => Some(53),  // VK_/ -> KEY_SLASH
            0xC0 => Some(41),  // VK_` -> KEY_GRAVE
            0xDB => Some(26),  // VK_[ -> KEY_LEFTBRACE
            0xDC => Some(43),  // VK_\\ -> KEY_BACKSLASH
            0xDD => Some(27),  // VK_] -> KEY_RIGHTBRACE
            0xDE => Some(40),  // VK_OEM_7 (quote) -> KEY_APOSTROPHE
            _ => None,
        },
        InputDeviceType::KInputDeviceKeyboardApple => match kc {
            0x00 => Some(30),  // kVK_A -> KEY_A
            0x01 => Some(31),  // kVK_S -> KEY_S
            0x02 => Some(32),  // kVK_D -> KEY_D
            0x03 => Some(33),  // kVK_F -> KEY_F
            0x04 => Some(35),  // kVK_H -> KEY_H
            0x05 => Some(34),  // kVK_G -> KEY_G
            0x06 => Some(44),  // kVK_Z -> KEY_Z
            0x07 => Some(45),  // kVK_X -> KEY_X
            0x08 => Some(46),  // kVK_C -> KEY_C
            0x09 => Some(47),  // kVK_V -> KEY_V
            0x0B => Some(48),  // kVK_B -> KEY_B
            0x0C => Some(16),  // kVK_Q -> KEY_Q
            0x0D => Some(17),  // kVK_W -> KEY_W
            0x0E => Some(18),  // kVK_E -> KEY_E
            0x0F => Some(19),  // kVK_R -> KEY_R
            0x10 => Some(21),  // kVK_Y -> KEY_Y
            0x11 => Some(20),  // kVK_T -> KEY_T
            0x12 => Some(2),   // kVK_true -> KEY_1
            0x13 => Some(3),   // kVK_2 -> KEY_2
            0x14 => Some(4),   // kVK_3 -> KEY_3
            0x15 => Some(5),   // kVK_4 -> KEY_4
            0x16 => Some(7),   // kVK_6 -> KEY_6
            0x17 => Some(6),   // kVK_5 -> KEY_5
            0x18 => Some(13),  // kVK_= -> KEY_EQUAL
            0x19 => Some(10),  // kVK_9 -> KEY_9
            0x1A => Some(8),   // kVK_7 -> KEY_7
            0x1B => Some(12),  // kVK_- -> KEY_MINUS
            0x1C => Some(9),   // kVK_8 -> KEY_8
            0x1D => Some(11),  // kVK_normal -> KEY_0
            0x1E => Some(27),  // kVK_] -> KEY_RIGHTBRACE
            0x1F => Some(24),  // kVK_O -> KEY_O
            0x20 => Some(22),  // kVK_U -> KEY_U
            0x21 => Some(26),  // kVK_[ -> KEY_LEFTBRACE
            0x22 => Some(23),  // kVK_I -> KEY_I
            0x23 => Some(25),  // kVK_P -> KEY_P
            0x24 => Some(28),  // kVK_Enter -> KEY_ENTER
            0x25 => Some(38),  // kVK_L -> KEY_L
            0x26 => Some(36),  // kVK_J -> KEY_J
            0x27 => Some(40),  // kVK_‘ -> KEY_APOSTROPHE
            0x28 => Some(37),  // kVK_K -> KEY_K
            0x29 => Some(39),  // kVK_; -> KEY_SEMICOLON
            0x2A => Some(43),  // kVK_\\ -> KEY_BACKSLASH
            0x2B => Some(51),  // kVK_, -> KEY_COMMA
            0x2C => Some(53),  // kVK_/ -> KEY_SLASH
            0x2D => Some(49),  // kVK_N -> KEY_N
            0x2E => Some(50),  // kVK_M -> KEY_M
            0x2F => Some(52),  // kVK_. -> KEY_DOT
            0x30 => Some(15),  // kVK_Tab -> KEY_TAB
            0x31 => Some(57),  // kVK_Space -> KEY_SPACE
            0x32 => Some(41),  // kVK_` -> KEY_GRAVE
            0x33 => Some(111), // kVK_Delete -> KEY_DELETE
            0x35 => Some(1),   // kVK_Esc -> KEY_ESC
            0x36 => Some(126), // kVK_R_Command -> KEY_RIGHTMETA
            0x37 => Some(125), // kVK_L_Command -> KEY_LEFTMETA
            0x38 => Some(42),  // kVK_L_Shift -> KEY_LEFTSHIFT
            0x39 => Some(58),  // kVK_Caps Lock -> KEY_CAPSLOCK
            0x3A => Some(56),  // kVK_L_Option -> KEY_LEFTALT
            0x3B => Some(29),  // kVK_Control -> KEY_LEFTCTRL
            0x3C => Some(54),  // kVK_R_Shift -> KEY_RIGHTSHIFT
            0x3D => Some(100), // kVK_R_Option -> KEY_RIGHTALT
            0x60 => Some(63),  // kVK_F5 -> KEY_F5
            0x61 => Some(64),  // kVK_F6 -> KEY_F6
            0x62 => Some(65),  // kVK_F7 -> KEY_F7
            0x63 => Some(61),  // kVK_F3 -> KEY_F3
            0x64 => Some(66),  // kVK_F8 -> KEY_F8
            0x65 => Some(67),  // kVK_F9 -> KEY_F9
            0x67 => Some(87),  // kVK_F11 -> KEY_F11
            0x6D => Some(68),  // kVK_F10 -> KEY_F10
            0x6F => Some(88),  // kVK_F12 -> KEY_F12
            0x76 => Some(62),  // kVK_F4 -> KEY_F4
            0x78 => Some(60),  // kVK_F2 -> KEY_F2
            0x7A => Some(59),  // kVK_F1 -> KEY_F1
            0x7B => Some(105), // kVK_Left -> KEY_LEFT
            0x7C => Some(106), // kVK_Right -> KEY_RIGHT
            0x7D => Some(108), // kVK_Down -> KEY_DOWN
            0x7E => Some(103), // kVK_Up -> KEY_UP
            // kVK_Function (0x3F): KEY_FN (464) exceeds this uinput device's keybits.
            _ => None,
        },
        _ => None,
    }
}
