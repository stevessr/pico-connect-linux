# 桌面串流与输入

[English](DESKTOP.md)

## 头显指针操作

| 头显上的操作 | 电脑上的效果 |
| :--- | :--- |
| 射线指向屏幕 | 鼠标光标跟随（niri 上需设置 `PICO_POINTER_HOVER=1`，见下文） |
| 快速点按 / 捏合 | 左键单击 |
| 按住并移动 | 左键拖动 |
| 按住不动再松开 | 右键单击（默认按住 450 毫秒） |
| 手柄摇杆 | 滚动指针所在的窗口 |
| 头显键盘 | 在电脑上输入（完整键位映射） |

键鼠共享（PCH）结束时，头显端仍处于按下状态的按键与按钮会自动释放。

## 音频

串流期间，电脑音频仅输出到头显，头显麦克风设为默认输入设备
（设备名 “PICO Headset” / “PICO Headset Microphone”）。停止串流后恢复原默认设备。
如需保留电脑扬声器或麦克风，使用 `--keep-pc-audio` / `--keep-pc-mic`，或在图形界面「串流」页的「音频」中开启。

## 选项（环境变量）

| 变量 | 作用 |
| :--- | :--- |
| `PICO_LONG_PRESS_MS=600` | 长按右键的按住时长（毫秒） |
| `PICO_JOYSTICK_SCROLL=0` | 关闭摇杆滚动 |
| `PICO_JOYSTICK_SCROLL_SPEED=1.5` | 摇杆滚动速度 |
| `PICO_JOYSTICK_SCROLL_ACCEL=5.0` | 摇杆持续推动的最大加速倍率（默认 `5.0`，设为 `1.0` 关闭加速） |
| `PICO_JOYSTICK_SCROLL_INVERT=…` / `PICO_JOYSTICK_SWAP_AXES=…` | 反转 / 交换摇杆方向 |
| `PICO_POINTER_HOVER=1` | niri：射线悬停时同步移动主机指针 |
| `PICO_VAAPI_LOW_POWER=0` | niri 屏幕采集：禁用 Intel VA-API 的 `low_power` 模式 |
| `PICO_PW_NODE=<id>` | 采集指定的 PipeWire 节点，而非自动检测的显示器 |

## niri

- 显示器、位置与缩放直接从 niri 读取；头显端调整的布局会同步至 niri。
- 指针使用 niri 虚拟指针，在混合缩放与旋转屏幕下仍可准确定位到目标显示器。
- 可通过 `--touch`（或 `--touch-output <OUTPUT>` / `PICO_TOUCH_OUTPUT=<OUTPUT>`）在 niri 下启用原生单指触摸输入
  替代鼠标点击与拖动（未指定输出时默认为主显示器；`--no-touch` 可强制改回鼠标模式）。请在 niri 中将
  `PICO Connect Touchscreen` 通过 `input.touch.map-to-output` 映射到同一输出。
- 可通过 `--back-button-key <KEY>` 配置桌面模式下手柄返回键（`XRShellInputButtonEvent` 的 `button_id = 10001`）
  映射的按键，默认映射到 `esc`（支持 `esc`、`backspace`、`back`、`enter`、`f1`-`f12` 等键名、`1..=248` 的 Linux evdev 键码，或 `none` 禁用）。
- `Auto` 采集模式下使用 `wf-recorder` 采集 niri 显示器（优先硬件编码），失败时回退至 PipeWire。
  若 `/tmp` 不是 tmpfs，请安装 `bubblewrap`，避免录制缓冲区阻塞合成器。
