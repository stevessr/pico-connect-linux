# 桌面串流与输入

[English](DESKTOP.md)

## 头显指针操作

| 头显上的操作 | 电脑上的效果 |
| :--- | :--- |
| 射线指向屏幕 | 鼠标光标跟随（niri 上需设置 `PICO_POINTER_HOVER=1`，见下文） |
| 快速点按 / 捏合 / 扣扳机 | 左键单击（按下期间指针保持不动，扣扳机时的晃动不会变成拖动） |
| 按住并移动 | 左键拖动，从按下的位置开始 |
| 按住不动再松开 | 右键单击（默认按住 450 毫秒） |
| 手柄 A / X 键 | 鼠标右键（按住多久就按多久） |
| 手柄摇杆 | 鼠标滚轮：按格滚动，推得越远滚得越快 |
| 头显键盘 | 在电脑上输入（完整键位映射） |

键鼠共享（PCH）结束时，头显端仍处于按下状态的按键与按钮会自动释放。

## 触屏输入（KDE）

在图形界面「桌面」页打开「触屏输入」（命令行 `--touch-input`）后，扣扳机或捏合会作为触摸发送：
拖动可以滚动网页和列表，松手后带惯性；长按会弹出应用自己的菜单。
射线悬停时不再移动鼠标，头显里有自己的 VR 光标。
A / X（右键）和摇杆（滚轮）仍然走鼠标，触发前会先把鼠标移到射线所指的位置。

每个显示器各有一个虚拟触屏，并在 KWin 里绑定到对应的显示器。KWin 的触屏只能绑定单个显示器，触摸不支持“映射到整个桌面”。旋转过的显示器也能正确处理。

多点触控（用两个手柄做双指缩放）做不到：头显应用发给电脑的始终只有一个指针。

## 选择共享的显示器（KDE）

在 KDE 上，系统的屏幕共享窗口决定头显能串流哪些显示器，头显里只会列出在这个窗口里共享过的显示器。
以后想加上其他显示器，点图形界面「桌面」页的「选择共享的显示器」，系统窗口会重新弹出，选完后头显里的列表会自动更新，不用重新连接。

## Wayfire 虚拟屏

启用 Wayfire 的 `ipc` 和 `ipc-rules` 插件，并安装 `xdg-desktop-portal-wlr` 和
`wlr-randr`。在 Wayfire 会话中启动 PICO Connect，使它能找到合成器的 IPC socket。
使用 systemd 用户服务时，传递该会话的 `WAYFIRE_SOCKET`，或传递
`WAYLAND_DISPLAY` 和 `XDG_RUNTIME_DIR`。

开始串流虚拟屏时，在 Portal 的显示器选择器中选择对应的 `HEADLESS-*` 输出。
xdg-desktop-portal-wlr 需要配置交互式选择器。`chooser_type=none` 会使用固定的
`output_name` 或自动挑选输出，可能选中物理屏。客户端会拒绝与请求不符的输出。Wayfire 创建的这类虚拟屏为 60 Hz。

关闭虚拟屏时，客户端会移除自己创建的输出。若客户端崩溃，在同一个 Wayfire 会话里
再次启动时，会根据 `$XDG_RUNTIME_DIR/pico-connect-linux/` 下的记录清理残留输出。

## Wayfire 键鼠共享

鼠标从电脑屏幕边缘进入头显（PCH）需要两项配套组件。

- [Wayfire PICO InputCapture 插件](https://github.com/xiaohuirong/wayfire-plugins-pico-inputcapture)，在 Wayfire 中的插件名是 `pico-inputcapture`。
- [带配套 Wayfire InputCapture 补丁的 xdg-desktop-portal-wlr](https://github.com/xiaohuirong/lilac/tree/main/archoream/xdg-desktop-portal-wlr-inputcapture)，将它设为
  `org.freedesktop.impl.portal.InputCapture` 的后端。

在 Wayfire 中启用 `pico-inputcapture`，并在支持 PCH 的头显上启用键鼠共享。PICO Connect
使用标准的 InputCapture Portal 和 EIS，定制后端通过 `pico_input_capture_v1` 与 Wayfire 插件通信。
通过 ScreenCast 显示器选择器进行普通桌面和虚拟屏串流时，无需这套键鼠桥。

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
| `PICO_JOYSTICK_SCROLL_INVERT=…` | 反转摇杆的上下滚动方向 |
| `PICO_JOYSTICK_SWAP_AXES=0` | 头显上报的摇杆方向是交换过的，默认已做纠正；设为 `0` 取消纠正 |
| `PICO_POINTER_HOVER=1` | niri：射线悬停时同步移动主机指针 |
| `PICO_NIRI_CONTROLLER_SEAM_HOLD=0` | niri：关闭跨串流画面的拖动处理（扳机按住时的短暂保持、画面外与跨屏按压） |
| `PICO_VAAPI_LOW_POWER=0` | niri 屏幕采集：禁用 Intel VA-API 的 `low_power` 模式 |
| `PICO_PW_NODE=<id>` | 采集指定的 PipeWire 节点，而非自动检测的显示器 |

## niri

- 显示器、位置与缩放直接从 niri 读取；头显端调整的布局会同步至 niri。
- 指针使用 niri 虚拟指针，在混合缩放与旋转屏幕下仍可准确定位到目标显示器。
- `Auto` 采集模式下使用 `wf-recorder` 采集 niri 显示器（优先硬件编码），失败时回退至 PipeWire。
  若 `/tmp` 不是 tmpfs，请安装 `bubblewrap`，避免录制缓冲区阻塞合成器。

### 跨串流屏幕拖动

同时串流两块屏幕，使用默认的虚拟鼠标模式（不是原生触摸屏模式）。
在原版 niri 中，按住浮动窗口的标题栏可将窗口拖到另一屏；这不会让
原版 niri 同时在两屏绘制跨边界的拖动预览。

某些头显版本在射线离开画面时会发送释放事件，即使扳机仍处于按下状态。
如果主机收到同一只控制器的真实扳机报告，会保持原有拖动，直到射线进入
下一屏或扳机松开。若丢失松手报告，离开画面两秒后仍会释放。没有独立
扳机报告时不启用保持。此外在 niri 上，所有按压都会忽略画面外坐标（不再把
指针压在画面边缘），在另一屏松开的按压会变成拖动；设置
`PICO_NIRI_CONTROLLER_SEAM_HOLD=0` 可恢复原来的处理。原生触摸、X11 和 KDE 不受影响。
