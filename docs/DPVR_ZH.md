# DP-VR（DisplayPort 直连模式）

[English](DPVR.md)

DP-VR 把 SteamVR 的画面**不经压缩、直接通过 DisplayPort** 送到 PICO Space Pro（`5176×2804@90`，DP 1.4 + DSC）。
追踪、手柄、眼追/面捕和声音走 **WiFi**，全程不做视频编码。

状态：已在 PICO Space Pro + RTX 4090（NVIDIA 闭源驱动）+ KDE Plasma 6（Wayland）上跑通。
头显切换 DP 链路时 USB 模式不稳定，不推荐 DP-VR 配合 USB 使用。

## 前提条件

- 显卡支持 DisplayPort 1.4 + DSC，用 DP 线连接头显。
- KDE Plasma 6（Wayland），**需应用 KWin 补丁**（[`patches/kwin/`](../patches/kwin/README.md)）。
  头显同时支持 DP 桌面模式，EDID 没有标记 `non-desktop`，原版 KWin 不会把它租给 DRM Lease。
  NixOS 用户设置 `programs.pico-connect-linux.patchKWin = true;`。
- 安装 SteamVR，并执行 `pico-connect-linux --install-steamvr` 安装驱动。
- 头显和电脑在同一网络。

## 如何开启 DP-VR

1. 以 DP-VR 模式启动服务端，控制走 WiFi：

   ```bash
   pico-connect-linux --dpvr --dpvr-clarity 3 --no-usb
   ```

   也可以在 `pico-connect-gui` 里打开“DP-VR 无损直连模式”。
2. 头显插好 DP 线，先进入 **DP 桌面**，再在 PICO 互联里通过 WiFi 连接电脑。
3. 在头显里启动 SteamVR。

背后发生的事：服务端把 DP 模式（`dpMode`）告诉头显，把 PICO 的输出（`DP-1`）从 KDE 桌面上撤下来；
SteamVR 驱动通过 `wp_drm_lease_v1` 租用这个接口，用原子 KMS 直接输出画面。
退出 VR 后，输出会还给桌面，DP 桌面模式照常可用。

确认是否生效：在 `~/.local/share/Steam/logs/vrserver.txt` 里能看到 `[pico_dp] KMS: async present enabled`
和 `[pico_dp] Stats 2s: ... fps=90.0`。

## 清晰度档位（`--dpvr-clarity`）

DP 信号固定是 `5176×2804@90`，每只眼占 `2588×2800`，上下各 2 行是帧信息。
档位决定 SteamVR 每只眼渲染多大、再怎么塞进这块区域：

| 档位 | 单眼渲染分辨率 | 打包方式 | 显卡负担（两眼每帧像素） |
| :---: | :--- | :--- | :--- |
| 1 | `2800×2588` | 1:1 线性，只旋转 90° | ~1450 万 |
| 2 | `4200×3882` | 固定注视点 AADT：中心保留原始精度，越往边缘压得越多 | ~3260 万 |
| 3（默认） | `5600×5176` | 眼追 ET-AADT：注视点附近保留原始精度 | ~5800 万 |

- 档位 3 会跟随实时眼动注视点。注视点只能在眼图 `0.375～0.625` 的范围内移动，这一点与官方客户端相同。没有眼动数据时用画面中心。
- 重负载应用（如 VRChat）在档位 3 下受显卡限制（RTX 4090 约 40 帧）。想要 90 帧，可改用档位 2，或在 SteamVR 里调低该应用的分辨率。

其他参数：`--dpvr-rotation`（单眼面板旋转，默认 `0` = 顺时针 90°）。

## 头显端开关（adb）

以下是头显的临时系统属性，重启后恢复默认。通过 USB 或 WiFi adb 设置：

| 属性 | 作用 |
| :--- | :--- |
| `debug.pxr.dp.enable_partial_frame` | **推荐设为 `0`**，关闭**半帧拼接**。默认开启：一帧还在通过 DP 传输时，头显就先显示已收到的部分，其余部分沿用上一帧。帧节奏不稳（或刚进入 VR）时，这会表现为画面中的**竖向切割线**。设为 `0` 后只显示完整的帧。 |
| `debug.pxr.dp.loglevel` | 设为 `5` 输出详细 DP 输入日志（`DPPartialManager`、`parseEyeFrameMeta ... tailValid=`）。 |
| `debug.pxr.dp.dump_once` | 设为 `1` 把下一帧 DP 输入转储到 `/sdcard/dp_dump_left.bmp` / `dp_dump_right.bmp`（需要 loglevel 5）。 |

```bash
adb shell setprop debug.pxr.dp.enable_partial_frame 0
```

这个属性在头显重启后会丢失：每次头显重启后、进入 VR 之前重新设置一次。设置后立即生效，不需要重启 SteamVR。服务端不会自动设置它（不依赖 adb）。

## 电脑端开关

放在 `~/.local/share/pico-connect-linux/` 下的标志文件，SteamVR 启动时读取：

| 文件 | 作用 |
| :--- | :--- |
| `dp-lead-us` | 提前起跑量。文件不存在 = 自动调整；`0` = 关闭；`1000`～`10000` = 固定值（微秒）。 |
| `dp-live-gaze` | 写 `0`：档位 3 不跟随注视点，固定在画面中心。 |
| `dp-vk-display` | 改用旧的 `VK_KHR_display` 输出（NVIDIA 上会让两眼都显示左半帧，仅供调试）。 |
| `dp-kms-buffers` | 扫描缓冲数量（1～4，默认 3）。 |
| `dp-debug-markers` | 在左半帧画绿色方块、右半帧画红色方块。 |

vrserver 环境变量：`PICO_DP_VK_DISPLAY=1`、`PICO_DP_KMS_TILED=1`（直接渲染到 Vulkan 导出的分块缓冲，NVIDIA 上有问题）、
`PICO_DP_LIVE_GAZE=0`、`PICO_DP_KMS_EDID_RATE=1`（不尝试 90.000 Hz 的重定时模式）。

## 输出原理（简述）

- SteamVR → 驱动：着色器把两眼画面打包成 `5176×2804`，每眼的帧信息（帧号、FOV、姿态、注视点）写在第 `0` 行和第 `2803` 行。
- 扫描缓冲是 **nvidia-drm 自己分配的 DRM dumb buffer**，再导入 Vulkan。由 Vulkan 导出的 dma-buf 在 NVIDIA 上会被扫描成别处的显存内容。
- 全异步：GPU 自己等 SteamVR 的 timeline 信号，显示引擎通过 `IN_FENCE_FD` 等 GPU 渲染完，`Present()` 微秒级返回。
- 提前起跑：告诉 SteamVR 垂直同步比真实时刻早 `lead`，让画面正好赶上这次刷新；`lead` 根据“GPU 完成到垂直同步”的余量自动调整。
- 帧节拍：*上一帧*上屏后就开始下一帧，允许一帧同时在渲染，帧率跟随 GPU（例如 70 帧）而不会锁在 45；若有渲染好的帧一直在排队，会自动排空。
- nvidia-drm 没有 CRTC vblank 事件，垂直同步由翻页事件加显示模式的精确周期推算。

## 已知问题

- EDID 只提供 `89.939 Hz`，NVIDIA 不接受 90.000 Hz 的重定时模式，DP 时序会相对头显的 90 Hz 屏幕慢慢漂移。
- 眼动注视点有时长时间停在固定值；注视点的限制范围以图像中心为中心，而不是以每只眼平视的位置为中心。
- 驱动的 `Present()` 没能及时返回时，`vrcompositor` 日志会出现 `WaitForAcquire timed out`。改成异步输出后，只有 GPU 严重落后时（比如重型地图加载中）才会出现。
- USB 模式：DP 链路变化时头显的 USB 经常卡死，请使用 `--no-usb`。
- 头显端 USB-C 插头的朝向有影响（在 PICO Space Pro 上遇到）。朝某一面插入时，头显照样进入 DP Alt Mode 并拉高 HPD，
  但电脑始终检测不到显示器：`/sys/class/drm/card*-DP-*/status` 一直是 `disconnected`，驱动日志反复出现
  `0 leasable connector(s)`。把插头翻过来插即可。目前还不确定是线材还是头显的问题。
- 其他显示器可能让 DP 链路起不来。同一块 RTX 4090 上还接着多台 4K 显示器时，头显以 8.1 Gbps × 4 通道做链路训练一直失败
  （头显 `adb logcat`：`lt_log_summary ... trained=N lane_err=262140`），电脑端现象同上。拔掉一台显示器后立刻正常，
  瓶颈在显卡的显示输出而不是线材。怀疑线材之前，先看头显日志里的 `trained=`。
