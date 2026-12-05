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

键鼠共享（PCH）结束时，头显上仍按着的键和按钮会自动松开。

## 音频

串流期间，电脑声音只在头显播放，头显麦克风成为默认输入设备
（设备名 “PICO Headset” / “PICO Headset Microphone”）。停止串流后恢复原来的默认设备。
想保留电脑扬声器或麦克风，用 `--keep-pc-audio` / `--keep-pc-mic`，或在控制面板的「串流音频」卡片里勾选。

## 选项（环境变量）

| 变量 | 作用 |
| :--- | :--- |
| `PICO_LONG_PRESS_MS=600` | 长按右键的按住时长（毫秒） |
| `PICO_JOYSTICK_SCROLL=0` | 关闭摇杆滚动 |
| `PICO_JOYSTICK_SCROLL_SPEED=1.5` | 摇杆滚动速度 |
| `PICO_JOYSTICK_SCROLL_INVERT=…` / `PICO_JOYSTICK_SWAP_AXES=…` | 反转 / 交换摇杆方向 |
| `PICO_POINTER_HOVER=1` | niri：射线悬停时也移动电脑上的鼠标 |
| `PICO_VAAPI_LOW_POWER=0` | niri 屏幕录制：关闭 Intel 的 `low_power` VA-API 编码 |
| `PICO_PW_NODE=<id>` | 采集指定的 PipeWire 节点，不用自动检测到的显示器 |

## niri

- 显示器、位置和缩放直接从 niri 读取；在头显里调整的布局会同步回 niri。
- 指针使用 niri 的虚拟指针，混合缩放和旋转屏幕下也能准确点到所选显示器。
- `Auto` 采集模式下用 `wf-recorder` 录制 niri 的显示器（尽量用显卡编码），不行时退回 PipeWire。
  如果 `/tmp` 不是 tmpfs，请安装 `bubblewrap`，避免录制缓冲拖慢合成器。
