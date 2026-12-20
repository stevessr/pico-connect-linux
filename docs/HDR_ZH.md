# 头显 HDR

[English](HDR.md)

记录 PICO Space Pro（`ro.product.device=swan`）怎样处理 HDR 桌面串流。2026-12-06 用内置测试图配合头显截图实测。

## 结论

- 桌面串流可以是 HDR：发 **10-bit HEVC（Main 10），并在 VUI 里标明 BT.2020 / PQ** 就够了，不需要额外的协议扩展。
- 头显会把 PQ 色调映射到面板上。源码注释里面板峰值约 **150 nits**，所以 HDR 不会让画面亮很多，它的作用是让高光平滑过渡，而不是直接截断。
- **头显会读 HDR10 静态元数据**：MaxCLL（内容亮度 SEI）决定色调曲线的输入范围，应按内容的实际峰值发送。
- **饱和色的高光会偏色**：映射后每个通道单独截断，饱和色变亮时会偏黄、发白。要避免这种情况，需要在电脑端编码前先压缩高光。

## HDR 桌面串流

运行在 HDR 模式下的物理显示器，会直接从它的 HDR 桌面采集，在电脑端按头显面板做色调映射后串流。条件满足时自动启用，GUI 的 **串流 → HDR** 里显示当前状态。

需要满足：

- NVIDIA 显卡和 CUDA 版本（NVENC、`cudaconvertscale`）。HDR10 输出需要 H.265。
- 显示器处于 HDR 模式，合成器以高于 8 bit 的 PQ / BT.2020 扫描输出（KWin 用 FP16 或 10 bit 缓冲）。
- `pico-kms-fd` 有权读取扫描输出缓冲（CAP_SYS_ADMIN）：
  - NixOS：`programs.pico-connect-linux.desktopHdr = true;`
  - 其他发行版：`sudo setcap cap_sys_admin+ep /usr/lib/pico-connect-linux/pico-kms-fd`（用 `install.sh` 安装的在 `<prefix>/lib/pico-connect-linux/pico-kms-fd`）。

  这个辅助程序只做一件事：通过 socket 把某个显示器当前的帧缓冲以只读 DMA-BUF 交出去。它不加载插件，也不执行其他程序。但授权之后，本机任何用户都能读到显示器上的画面。

GUI 停留在串流页时，每隔几秒检测一次上面这些条件。缺少任何一项，HDR 分组就会变灰禁用，并说明该怎么处理；条件都满足时，列出当前处于 HDR 模式的显示器。`pico-kms-fd --check` 输出的是同样的检测结果。

影响范围：

- 只作用于物理显示器，且上面的条件都满足时才启用。虚拟显示器、SDR 显示器以及任何失败情况都走原来的采集（ScreenCast / screencopy / X11）；HDR 采集一帧都没出时，也会回退到原路径。
- 键鼠共享（PCH）、剪贴板、显示器布局照常工作。
- 扫描输出缓冲里没有硬件光标，所以会把光标平面合成进画面。

颜色映射（`src/desktop/hdr.rs`，思路同 ImmersiveVR 的 `blit.frag`）：

1. 用 BT.2446 方法 A 把亮度缩限以内的信号亮度映射到面板范围，高光柔和过渡；按 MaxRGB 计算，保持色相。
2. **头显 HDR 模式**（默认打开）下按 10-bit HDR10 发出：先套用头显自身曲线的反函数（在 MaxCLL 1000 下实测，此时始终发送 MaxCLL 1000），头显按亮度缩放后正好得到目标颜色，不会出现单通道截断。
3. 关闭后（`--desktop-hdr-sdr`）按普通 SDR 串流发出：用保持亮度的色域裁剪转到 BT.709，再做 sRGB 编码，和 ImmersiveVR 写入 SDR 交换链的做法一样。

| 设置 | 默认 | |
| --- | ---: | --- |
| 头显 HDR 模式 | 开 | 下次串流生效。 |
| 亮度缩限 | 320 nits | 实时生效。 |

```sh
pico-connect-linux --desktop-hdr-max-nits 320     # 另有 --desktop-hdr-sdr、--no-desktop-hdr
```

没有 CAP_SYS_ADMIN 也能测试采集：`examples/kms_fake_helper.rs` 用同样的协议提供一块已知色块的缓冲（设 `PICO_KMS_FAKE_CURSOR=1` 再加一个光标）。在 `--gst-pipeline` 里把它作为 `picokmssrc` 的 `helper=` 传入；`--patches MIN MAX [sdr]` 会打印串流里应有的数值。

## 头显的处理流程

1. 解码后的画面作为 HDR 缓冲交给空间合成器（`com.pico.spatial.runtime_service`，`libspatial.engine.so`）。
2. 合成器检测到 HDR 内容后写入 `screen_spline_backlight_mode=1`，系统随即切到 HDR 背光曲线（logcat：`setSplineToggle, isHdrState: true`）。SDR 串流不会触发这一步。
3. 色调映射是"HDR10 → SDR 1D LUT，按亮度缩放"：
   - 先算 BT.2020 亮度，查 LUT 得到输出亮度。
   - 每个通道乘以"输出亮度 / 输入亮度"。
   - 结果按通道截断到 `[0, 1]`。
   - LUT 横轴范围是 `0 … max(MaxCLL, 500)` nits。不发元数据时，表现和 MaxCLL = 1000 一样。

`libstreaming_server.so` 里的 `to_bt709_sdr` 着色器（PQ 按 100 nits 硬截断）**不是**桌面面板用的路径，不要据此下结论。

## 实测数据

灰阶，头显截图中的 8-bit 输出值：

| 信号 (nits) | MaxCLL 1000 | MaxCLL 4000 |
| ---: | ---: | ---: |
| 100 | 137 | 130 |
| 203（SDR 白） | 189 | 181 |
| 400 | 234 | 217 |
| 1000 | 255 | 225 |
| 2000 | 255 | 237 |
| 4000 | 255 | 246 |
| 10000 | 255 | 246 |

- MaxCLL 决定哪一段亮度被压进面板，超过 MaxCLL 的部分全部截平。
- MaxCLL 越大，给高光留的空间越多，但日常内容会变暗。

色度恒定的柔和橙色（线性 BT.2020 RGB 1 : 0.6 : 0.35），MaxCLL 1000：

| 信号 (nits) | 输出 RGB | 线性 R:G |
| ---: | --- | ---: |
| 80 | 161, 115, 93 | 2.08 |
| 203 | 238, 173, 138 | 2.05 |
| 250 | 254, 191, 150 | 1.90 |
| 400 | 255, 217, 172 | 1.44 |
| 1000 | 254, 241, 188 | 1.13 |

- 到 203 nits 左右色相都保持不变。
- 再往上红色通道截顶，颜色变成浅黄。MaxCLL 4000 时规律相同。

## 测试模式

```sh
PICO_DESKTOP_HDR_TEST=1 pico-connect-gui      # 桌面串流改为显示 PQ 测试图
PICO_DESKTOP_HDR_MAXCLL=4000                  # MaxCLL / 母版峰值（默认 1000，0 = 不发元数据）
PICO_DESKTOP_HDR_MAXFALL=400                  # MaxFALL（默认 min(MaxCLL, 400)）
```

测试图共四行：

1. 灰阶，0 到 10000 nits。
2. 同一颜色，80 到 1000 nits 逐级变亮。
3. PQ 渐变条。
4. BT.2020 三原色，分别在 203 和 1000 nits。

每块都标有亮度数字。测试图以 10-bit HEVC 发送，附带两种 SEI：
- 母版显示 SEI，由 NVENC 根据 GStreamer caps 生成；
- 内容亮度 SEI，由服务端插入。

不连头显也可以离线编码检查：

```sh
nix develop .#cuda -c cargo run --release --example capture_probe -- hdr=chart.h265
ffprobe -show_frames -read_intervals '%+#1' chart.h265 | grep -A3 side_data_type
```

要看实际效果，在头显里用系统截图（串流时 `adb screencap` 会失败），文件在 `/sdcard/DCIM/Screenshots/`。截图是映射后的 SDR 输出，不包含 HDR 背光提升。
