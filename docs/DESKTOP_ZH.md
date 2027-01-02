# 桌面串流与输入

[English](DESKTOP.md)

## 多屏码率

在「串流 → 桌面」设每屏默认目标，例如 30 Mbps。「多屏码率」里可以为物理接口或虚拟屏 ID 单独开启覆盖。关闭覆盖后恢复默认值，断开屏幕不删除覆盖。桌面总上限默认独立为 1000 Mbps；也可跟随 VR 双眼总上限，不取无线初始值，不更改 VR 码率。修改设置后应用并重启服务。

- 仅在串流的屏幕占用预算。例：两屏目标为 36、18 Mbps，总上限为 36 Mbps，实际分配 24、12 Mbps。新开、关闭或拔掉屏幕会重分配；同一数字 ID 换成另一物理接口时，旧流停止，重新请求后按新接口分配。
- 每屏最低 4 Mbps。若总上限不足以满足新增请求，保留在播画面，拒绝本次新增。其余按目标比例分配、按 kbps 取整，USB 仍受 20 Mbps/屏及头显请求限制。更改编码目标可能短暂停顿，新编码器等待退役任务结束。
- 限制的是桌面视频编码目标之和，不是网卡瞬时流量。编码器自身限制与动态调速仍可降低实际码率；不同屏幕之间不会借用某屏暂时未用的动态带宽。

## 头显指针操作

| 头显上的操作 | 电脑上的效果 |
| :--- | :--- |
| 射线指向屏幕 | 电脑光标是否跟随由「光标策略」决定 |
| 快速点按 / 捏合 / 扣扳机 | 左键单击（按下期间指针保持不动，扣扳机时的晃动不会变成拖动） |
| 按住并移动 | 左键拖动，从按下的位置开始 |
| 按住不动再松开 | 右键单击（默认按住 450 毫秒） |
| 手柄 A / X 键 | 鼠标右键（按住多久就按多久） |
| 手柄摇杆 | 鼠标滚轮：按格滚动，推得越远滚得越快 |
| 头显屏幕键盘 | 将 PICO 输入法发送的键位映射到电脑 |
| 配对到头显的蓝牙键盘 | 官方 10.6.6 桌面未转发普通实体按键；建议直接配对到电脑 |

在「桌面与键鼠 → 手柄与鼠标 → 光标策略」切换，立即生效并自动保存，不必开启「GUI 覆盖输入参数」。

- **始终跟随**（`--cursor-policy always`）：射线悬停时也移动电脑光标。
- **仅操控时**（`--cursor-policy on-input`）：悬停只记住位置，点击、拖动或滚动时才移动电脑光标。可同时使用实体鼠标，不会被空闲射线抢走位置。

未明确选择时优先读取 `PICO_POINTER_HOVER`，否则 niri 和 KDE 触屏输入默认「仅操控时」，其他鼠标模式默认「始终跟随」。
策略只影响头显射线，不改变原生触摸、相对鼠标或键鼠共享（PCH）的交接行为。
键鼠共享（PCH）结束时，头显端仍处于按下状态的按键与按钮会自动释放。

## 多个无线客户端

「概览 → 已发现的头显」按 IP 和端口分行显示。「待连接」表示有 TCP 链路，不代表已经串流。
无线最多同时保留 8 条链路，有线/无线优先级仍然生效。

**桌面和 SteamVR 分别独占**：可以由两个客户端分别使用，也可以由同一个客户端同时使用。
所有桌面窗口共用一个控制权，不能按显示器分配给不同客户端。另一端请求已占用的功能时，
不会挤掉当前串流。请先在原客户端停止相应串流（桌面需停止最后一个窗口）或断开，再重试。

## niri 原生键盘

在单 seat 的 niri 26.12 及以上版本中，头显已转发的键盘事件和手柄快捷键优先使用 `zwp_virtual_keyboard_v1`，沿用当前键盘布局，支持合成器快捷键。按键重复交给桌面应用处理，关闭虚拟键盘时释放仍按住的键。

版本过旧或无法确认、协议不可用、连接异常时回退至 `/dev/uinput`（需写入权限）。启动服务前设置 `PICO_WAYLAND_KEYBOARD=0` 可强制使用 uinput。触摸屏及鼠标回退路径仍可能需要 uinput。此设置不会让头显额外转发原本未发送的按键。

## 头显蓝牙键盘 → 电脑

在核对过的官方 10.6.6 APK 中，桌面只把 PICO 输入法的专用命令转换成按键事件。
开启 PCH 或修改电脑键位映射不能补上缺失的发送端。10.6.7 目前只核对了电脑端 SDK，
不能据此判断头显是否发送。详见[协议证据](PROTOCOL_PROFILES.md#headset-bluetooth-keyboards-106x)。

## 触屏输入（KDE）

在图形界面「桌面」页打开「触屏输入」（命令行 `--touch-input`）后，扣扳机或捏合会作为触摸发送：
拖动可以滚动网页和列表，松手后带惯性；长按会弹出应用自己的菜单。
默认情况下，射线悬停时不移动鼠标，头显里有自己的 VR 光标。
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

### 实验性的 Wayfire VIRTUAL 源

启用此模式时，安装 [`xdg-desktop-portal-wlr-inputcapture`](https://github.com/xiaohuirong/lilac/tree/main/archoream/xdg-desktop-portal-wlr-inputcapture)
作为 `xdg-desktop-portal-wlr` 后端。这个包提供 Wayfire VIRTUAL 源，并将输出名作为
ScreenCast 流 ID 返回。

确认 Wayfire 的 ScreenCast 使用 `wlr` 后端。如果需要手动指定，在
`~/.config/xdg-desktop-portal/wayfire-portals.conf` 的 `[preferred]` 段加入以下设置，
然后重新登录 Wayfire。

```ini
[preferred]
org.freedesktop.impl.portal.ScreenCast=wlr
```

首次授权需要 `wofi`，也可以在 `xdg-desktop-portal-wlr` 中配置兼容 dmenu 的选择器。
启动 PICO Connect 时设置 `PICO_WAYFIRE_EXPERIMENTAL_VIRTUAL=1`，例如运行下面的命令。

```sh
PICO_WAYFIRE_EXPERIMENTAL_VIRTUAL=1 pico-connect-gui
```

在头显里创建虚拟屏并确认授权。如需重新授权，删除 `$XDG_DATA_HOME` 下的
`pico-connect-linux/wayfire_virtual_restore_token`（默认位于 `~/.local/share` 下）。

后端重启后，请关闭受影响的头显窗口，再创建虚拟屏。客户端可以清理它在同一
Wayfire 会话中记录过的输出。授权期间中断所留下的输出需要后端支持恢复清理。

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
| `PICO_JOYSTICK_SCROLL_ACCEL=5.0` | 摇杆持续推动的最大加速倍率（默认 `5.0`，设为 `1.0` 关闭加速） |
| `PICO_JOYSTICK_SCROLL_INVERT=…` | 反转摇杆的上下滚动方向 |
| `PICO_JOYSTICK_SWAP_AXES=0` | 头显上报的摇杆方向是交换过的，默认已做纠正；设为 `0` 取消纠正 |
| `PICO_POINTER_HOVER=1` / `0` | 始终跟随 / 仅操控时；显式 GUI 或命令行选择优先 |
| `PICO_POINTER_HOVER=1` | niri：射线悬停时同步移动主机指针 |
| `PICO_NIRI_CONTROLLER_SEAM_HOLD=0` | niri：关闭跨串流画面的拖动处理（扳机按住时的短暂保持、画面外与跨屏按压） |
| `PICO_VAAPI_LOW_POWER=0` | niri 屏幕采集：禁用 Intel VA-API 的 `low_power` 模式 |
| `PICO_PW_NODE=<id>` | 采集指定的 PipeWire 节点，而非自动检测的显示器 |

## niri

- 显示器、位置与缩放直接从 niri 读取；头显端调整的布局会同步至 niri。
- 指针使用 niri 虚拟指针，在混合缩放与旋转屏幕下仍可准确定位到目标显示器。
- 默认使用鼠标指针模式（niri 下同样如此）。原生单指触摸输入需要主动开启：使用 `--touch`（主显示器）
  或 `--touch-output <OUTPUT>` 将该输出改为原生触摸，替代鼠标点击与拖动。`PICO_TOUCH_OUTPUT=<OUTPUT>`
  仅为已开启的触摸模式指定目标输出，不再自动开启触摸；`--no-touch` 会强制回到鼠标指针模式并忽略该变量。
  请在 niri 中将 `PICO Connect Touchscreen` 通过 `input.touch.map-to-output` 映射到同一输出。
- 可通过 `--back-button-key <KEY>` 配置桌面模式下手柄返回键（`XRShellInputButtonEvent` 的 `button_id = 10001`）
  映射的按键，默认映射到 `esc`（支持 `esc`、`backspace`、`back`、`enter`、`f1`-`f12` 等键名、`1..=248` 的 Linux evdev 键码，或 `none` 禁用）。
- `Auto` 采集模式下使用 `wf-recorder` 采集 niri 显示器（优先硬件编码），失败时回退至 PipeWire。
  若 `/tmp` 不是 tmpfs，请安装 `bubblewrap`，避免录制缓冲区阻塞合成器。

### 多点触摸限制（头显端协议与系统注入层）

尽管 `ps_rpc.pico_connect` 中定义了 `MultiMotionEvent` 与 `MultipleTouchEvent`，但对 PICO 互联 APK
（`DesktopGLSurfaceView`）与系统服务 `XRShell`（`EventDispatcher`）的逆向分析表明，目前无法可靠实现双手同时触发的原生多点触摸：

- **APK 仅发送单点事件**：`DesktopGLSurfaceView` 仅将 `MotionEvent` 封装为单点的 `PssMotionEvent`
  （即 `ps_rpc.pico_connect.MotionEvent`）发送，未使用 `MultiMotionEvent` 或 `MultipleTouchEvent`。
- **`device_id` 可区分左右手，但 `XRShell` 窗口状态未隔离**：`MotionEvent.device_id` 虽能区分输入源
  （`100000` 头显、`100001` 左手柄、`100002` 右手柄、`100003` 左裸手、`100004` 右裸手），但
  `XRShell` 的 `EventDispatcher` 在向窗口注入时固定使用 `pointerCount = 1`，且 `EventWindow` 仅维护
  单个窗口级状态（`mLastAction`、`mDownTime`、`mDownX`/`mDownY`），未按 `deviceId` 隔离；双手同时按在同一桌面窗口上时，状态会在 `XRShell` 注入层互相覆盖。

### niri + NVIDIA 混合显卡低延迟模式

自动采集模式下，NVENC 可用且物理输出未旋转、不需要 HEVC 右侧填充时，优先尝试 PipeWire / DMA-BUF / GL / NVENC；如果无法取得门户节点或 GPU 管线初始化失败，保留 wf-recorder 回退。虚拟 DRM 输出、旋转与填充输出继续使用原路径。若门户或跨 GPU 导入不稳定，可设置 `PICO_NIRI_PIPEWIRE=0` 或显式选择 `--capture screencopy`。建议先以 1920×1080、60 FPS 测试，然后比较 90 FPS；检查日志中的采集路径、实际帧率以及编码器，不能只凭检测到 NVIDIA 设备就认定零拷贝成功。

默认启用桌面极低缓冲模式（`PICO_DESKTOP_LOW_BUFFER=0` 可回退）：NVENC 单帧 VBV、零 lookahead、普通 TCP 视频帧最多一帧等待发送，IDR 后允许额外一帧；普通帧过期阈值约两个刷新周期（60 FPS 为 33 ms，90 FPS 为 22 ms），IDR 保留原 100 ms 上限。拥塞时跳帧并等待 IDR 恢复，可能降低画质或短暂冻结；不会破坏 TCP 报文边界。VR 传输策略不变。

### 原生桌面实验路径与 Wi-Fi 6 ABR

安装 PipeWire 开发头文件后构建（Arch/CachyOS: `pipewire`；Ubuntu: `libpipewire-0.3-dev`）。用 `PICO_NATIVE_DESKTOP=1 pico-connect-linux --capture pipewire --encoder nvenc` 试用。不使用 gst-launch/FFmpeg 子进程；Vulkan 转换为 NV12，CUDA 导入 Vulkan 输出显存，单路 NVENC 同步编码。优先尝试由 NVIDIA Vulkan 查询的可采样单平面 DMA-BUF modifier，使用隐式 DMA-BUF fence 和 Vulkan 外部队列所有权同步；不支持多平面或 SyncTimeline，导入失败重新打开独占门户 FD 并回退原生映射 RGB（一次 CPU 到 GPU 上传），再回退 GStreamer。设置 `PICO_NATIVE_DMABUF=0` 强制原生 SHM。混合显卡下必须实测与已有 GL 路径的性能差异。只支持未旋转、无裁剪的 H.264/HEVC 物理输出；故障回到原路径。原生路径中 Damage 元数据可用时跳过无变化画面，静态画面每秒保留恢复帧；`PICO_DESKTOP_DAMAGE=0` 禁用。Wi-Fi ABR 每 250 ms 结合 TCP RTT、重传、内核未发送字节（SIOCOUTQNSD）、每屏慢写、丢帧和排队时间调节码率；`PICO_DESKTOP_ABR=0` 可单独禁用桌面调速。AX1800 是 PHY 等级，非可用视频吞吐；建议从 1080p90 25–40 Mbps 开始。

原生日志每 5 秒报告转换/编码平均耗时、发送帧数和跳过帧数；这些仅为主机侧指标，不包含头显解码与呈现。
### 多显示器屏幕共享授权

默认在后台一次申请物理显示器多选授权，勾选全部显示器与“记住该选择”，首次点击分享后由门户发放 restore token；之后复用授权。应用不能代替用户确认 GNOME ScreenCast 门户。编码失败只切换采集/编码路径，不重启其他显示器共用的门户会话；只有门户远端连接实际失败时才尝试恢复会话。若只授权部分显示器，记录未映射的显示器，不替用户修改门户的授权范围。

### niri 免门户原生采集（默认 Auto）

原生支持构建且 NVIDIA NVENC 可用时，niri Auto 默认尝试 `ext-image-copy-capture-v1`（含光标） → DMA-BUF/SHM → Vulkan → NVENC，按输出名处理物理及新建 DRM 虚拟显示器，不预先请求 ScreenCast Portal。`ext` 会话遵循 `dmabuf_device`（必要时重新打开对应 GBM 设备，避免跨卡错配挂起），使用单调 `presentation_time` 校准静止等待相位，在 QSV 唤醒后的强制追帧期间保留持久会话，并在连续模式下合包创建会话（3 缓冲环下最多 2 个并发在途会话；若合成器返回 `buffer_constraints` 则自动退回等待 `done` 并启用会话预取）。静止画面等待更新；连续模式通过新会话保证静态画面也能出帧。新协议缺失、格式不兼容、会话停止或采集被拒绝时，若可用则自动回退到 `wlr-screencopy` v3。设置 `PICO_EXT_CAPTURE=0` 可强制旧协议，`PICO_EXT_PIPELINE=0` 禁用合包预提交，`PICO_EXT_CONCURRENT=0` 关闭连续模式双会话并发，均不影响 PipeWire 和外部录屏工具。支持旋转及 HEVC 右填充。DMA-BUF 导入不兼容则重试 SHM，再回退旧 wf-recorder。`PICO_NATIVE_DESKTOP=0` 禁用原生；`PICO_NATIVE_DMABUF=0` 禁用 DMA-BUF；优先使用 compositor 的 linux-dmabuf feedback 所报告的主 GPU 分配 GBM 缓冲；`PICO_SCREENCOPY_RENDER_NODE=/dev/dri/renderD129` 可手动指定分配设备。显式 `--capture pipewire` 或 `PICO_NIRI_PIPEWIRE=1` 保留一次授权及 restore token 的 Portal 路径。只有实际被头显请求串流的显示器才开始采集。

在「调优」中关闭「优先使用新一代 Wayland 采集」，重连后可对比旧协议。「局部刷新缓冲区」按缓冲区修补错过的变化区域，并在支持的 GPU 路径上启用局部转换。若画面有残影，可单独关闭此项，仍保留静止画面等待。桌面帧率为上限：设置 90 FPS 不会将 60 Hz 输出变为 90 Hz 画面源。

### 原生桌面画质与抗闪烁调整

原生编码采用 P3、空间 AQ、三帧大小的虚拟 VBV（不增加原始帧队列）、4 秒 GOP、无 B 帧及无 lookahead。拥塞先在编码前跳过新帧，保留待发送的参考帧链；独立检测每屏的 IDR 恢复。TCP 直接分段写入协议头和已编码帧，不再为封包复制整帧。

每屏遇到轻度/严重拥塞时分别下调 5%/20%。短时保留至少一半目标码率或 12 Mbps（取较高值，不超过原目标）；持续受压约 2 秒后可进一步降至多通道 4 Mbps、单通道 8 Mbps。连续 4 个健康且有视频写入的采样窗口后才上探，每步不超过当前值的 25%，且按活跃通道数分摊 6 Mbps；过期、空闲和等待 IDR 的样本不触发升速。原生 Wi-Fi 桌面以预算分配结果为目标，现有原生动态调速仍有 80 Mbps/屏的上限。建议三屏先用 35–45 Mbps/屏，避免同时高动态画面挤满无线链路。

### 竖屏与多屏 GPU 调度

1200×1920 HEVC 仍协商 1216×1920 编码尺寸，但 NV12 显存行跨度独立对齐为 1280 字节，避免把协议尺寸和 GPU 内存布局混为一谈。最多使用 4 个实际可用 Vulkan 计算队列，逐屏等待自己的 GPU fence，不在正常资源回收时等待整个设备。输出日志包含物理输入尺寸/stride、旋转、编码尺寸、NV12 pitch、实际发送码率、IDR、拒绝帧与转换峰值耗时。若单屏仍闪烁，可设置 `PICO_NATIVE_SHM_OUTPUTS=DP-1`（替换为实际竖屏名称，逗号分隔多个）仅对此屏使用原生 SHM + Vulkan/NVENC，其他屏保持 DMA-BUF，无门户弹窗。

### GPU 自适应与局部 Damage 转换

默认开启独立于网络 ABR 的 GPU 自适应帧率：仅按实际转换+编码耗时采样，持续超过帧预算的 82% 时降档，恢复余量后逐步升回协商帧率（最多 144 FPS，通常最低 30 FPS，不超过原目标）。不会仅因为静态桌面或网络等待而降低 GPU 帧率。原生 Wayland 未旋转、未反转、1:1 DMA-BUF 支持局部 NV12 转换，合并 Damage 区域并按 32×16 工作组及色度边界扩展，使用 vkCmdDispatchBase 复用已编译 Shader；双缓冲零拷贝模式分别累计每张 NV12 表面上次转换以来的变化，避免交替写入遗漏更新。每张表面的首帧、未知/大区域、旋转、缩放、SHM 及每 2 秒的刷新仍全帧转换。`PICO_DESKTOP_GPU_ADAPTIVE=0` 禁用 GPU 调速；`PICO_DESKTOP_PARTIAL_DAMAGE=0` 禁用局部转换；`PICO_DESKTOP_NVENC_PRESET=p2` 或 `p1` 可优先降低编码成本（默认 P3 保持画质）。常规 ABR 与五秒性能统计已降为 DEBUG，使用 `RUST_LOG=pico_connect_linux::desktop::native_desktop=debug` 查看。局部转换不等于局部传输或 ROI 编码。

新增像素精确 Shader 快速路径（含竖屏、镜像、Y 翻转）：原始尺寸匹配时用整数坐标 `texelFetch`，不需要归一化 UV 与双线性插值；真正缩放时保留原采样。Arch/CachyOS 安装 `glslang` 与 `spirv-tools` 后重新构建；CI/Release/Nix 已补编译依赖。未安装 glslangValidator 时使用内置原始 SPIR-V；`PICO_DESKTOP_FAST_SHADER=0` 可在运行时切回原始 Shader 进行 A/B 对照。PTX 并不直接加速 NVENC 硬件编码；当前优先避免 Intel/NVIDIA 跨 GPU 的额外导入与复制，尚未启用手写 CUDA PTX 转换路径。

### 竖屏触控与编码尺寸

原生 niri HEVC 保留实际有效画面分辨率：1200×1920 内容仍以 1216×1920 编码，右侧 16 像素黑边及 1280 字节 NV12 pitch 保留，不做对齐缩放。串流协议中的 VideoCodecConfig.width 与 effective_width 为 1216，render_width 与 DisplayStreamingParam.resolution.width 为 1200；布局与触控仍以实际逻辑输出为准。默认按 APK 的编码纹理归一化输入进行横向补偿：x_active=clamp(x_apk×1216/1200,0,1)，黑边夹紧在实际输出边缘，反向控制使用逆变换。无填充显示器保持 1:1。若头显固件已经将坐标归一化到有效画面，设置 PICO_DESKTOP_CODED_INPUT=0 禁用分离几何模式的补偿，避免重复校正。PICO_DESKTOP_LEGACY_PADDING=1 恢复旧的全部尺寸报告及输入补偿。需要重新连接头显验证其裁切和交互行为。其他采集后端保持原兼容逻辑。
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

### 帧耗时分位数

设置 `RUST_LOG=pico_connect_linux::frame_timing=debug`，各阶段每 256 个样本输出一次 P50、P95、P99（微秒）。Wayland 截屏按输出统计请求至取到帧的时间（`capture`）；等待画面变化的 `capture_damage_wait` 单独统计，含静止时间。原生桌面编码线程按通道记录 `encode`。TCP 按通道区分排队（`tcp_queue`）和写入本机套接字（`tcp_write`）；双目合并写入计入首通道。各窗口独立，不可相加推断头显端到端延迟。

Linux TCP 默认在连续两秒没有音视频写入后关闭忙轮询，恢复媒体写入时重新请求 50 微秒。设置 `PICO_TCP_BUSY_POLL_US` 可固定该值（0 禁用）；实际支持取决于内核和网卡。

`tcp_total` 按同一帧从入队到本机写入完成计时，不能用两个阶段的 P99 相加代替。排查偶发卡顿时短期开启 `RUST_LOG=pico_connect_linux::wire_video=trace`，可以按通道和帧序号关联 QSV 异步编码提交与 TCP 写入（限可识别序号的动态包）。提交耗时包含表面准备或缓存重发，不包含头显解码及显示时间。

Linux 原生 Wayland 帧节拍以及 NVENC PipeWire 限帧时的纯定时等待默认复用单调时钟 `timerfd`。线程阻塞等待，不自旋；有编码任务、网络背压或画面变化事件时保留事件唤醒。定时器不可用时自动回退到普通睡眠。设置 `PICO_DESKTOP_PRECISE_WAIT=0` 可禁用，用于对照测试。唤醒时间仍受系统调度影响。

原生 Wayland 在目标帧率达到输出刷新率且使用画面变化采集时，默认根据连续迟到的画面提前请求下一次采集。请求间隔下限从刷新周期的 75% 最多调整到 62.5%，稳定后逐步恢复；长时间静止后重置。设置 `PICO_DESKTOP_ADAPTIVE_LEAD=0` 可固定为原来的 75%。

### QSV Main10 分块调优（可选）

设置 `PICO_QSV_AUTOTUNE=1` 后，原生 Wayland QSV 异步流水线在单路、低功耗 HEVC 10-bit、编码宽度不足 3840 且默认使用双列分块时，可试用驱动默认分块。手动设置 `PICO_QSV_TILE_COLS` 会禁用试探。默认不开启，因为切换需要重建编码器并请求 IDR，可能短暂停顿。

只统计成功入队、非请求 IDR 且有 VPP 耗时的任务。连续两个 128 帧窗口的 VPP 加编码耗时 P99 均达到帧预算的 80% 后才试探。再测两个窗口，只有 P99 均值降低至少 10% 才保留新模式，否则恢复双列。结果只在当前单路阶段有效，不写磁盘。切换至多屏时恢复原有调度。
