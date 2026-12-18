# NVIDIA Vulkan Video 桌面串流（实验）

仅在 Linux 原生桌面构建中按需开启，不修改默认后端。适用于有明确输出名称和变换信息的 Wayland screencopy（如 niri）。要求 Vulkan SDK 开发头与加载器 ≥ 1.3.275、优化版计算着色器、NVIDIA 驱动支持 VK_KHR_video_queue、VK_KHR_video_encode_queue、VK_KHR_video_encode_h264 与 VK_KHR_synchronization2。

## 验证

主程序还依赖 GStreamer 与 GStreamer Video 开发包。先用 `pkg-config --modversion gstreamer-1.0 gstreamer-video-1.0 vulkan` 确认可见。单张 NVIDIA 卡可在仓库根目录做一次合成色条快测（fish，不采集桌面）：

```fish
set gpu (nvidia-smi --query-gpu=uuid --format=csv,noheader)
test (count $gpu) -eq 1; and env PICO_VULKAN_VIDEO=$gpu bash tests/vulkan_video_h264.sh
```

多张卡请显式指定对应 UUID。完整四档测试（fish）：

```fish
nvidia-smi --query-gpu=uuid --format=csv,noheader
set gpu GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx # 替换成上面的目标 UUID
for fps in 60 90 120 165
    env PICO_VULKAN_VIDEO=$gpu PICO_VK_TEST_FPS=$fps bash tests/vulkan_video_h264.sh
    or break
end
```

可选实屏验证：先在要测试的屏幕播放视频，确认无隐私内容，再运行
`env PICO_VULKAN_VIDEO=$gpu PICO_VK_TEST_SCREEN=eDP-1 bash tests/vulkan_video_h264.sh`。
此命令从指定输出采集 64 帧，经过与实际串流相同的采集、转换、编码，缩放到 640×358 后在本机解码验证。临时码流在脚本退出时删除，不联网发送。此模式不测试颜色准确度。

这是实际硬件测试，没有 NVIDIA 控制设备时跳过（退出码 77），设备不支持时会失败，不会自动换后端。默认 60 fps，共 64 帧；90/120/165 fps 分别为 94/124/169 帧。这些档位检验 SPS 时间基和 GOP，不测实时吞吐，也不能代表 2.5K 165 Hz 实机流畅度。红绿蓝色条和灰阶渐变输入经 Vulkan 计算着色器转换、视频队列编码，再由独立的 ffprobe/ffmpeg 校验解码、640×358 裁剪、三平面 Y、U、V 值（含上下边缘）、帧数和关键帧位置。周期 IDR 跟随协商帧率（每秒一次），丢帧后的强制 IDR 会重新开始一个 GOP。从 0 计数，周期 IDR 在第 fps 帧，强制恢复在第 fps + 2 帧。ffmpeg 需包含 trace_headers，直接读取 SPS 中的 time_scale 和 num_units_in_tick；裸流的 ffprobe r_frame_rate 可能给出双倍帧率，不能作为验收依据。建议同时启用 Vulkan 验证层。无硬件可运行 `cargo nextest run --locked --features vulkan-video --lib desktop::vulkan_video`，验证选择条件、码流结构、故障隔离和超时取消。

## 串流

在 GUI 选择桌面 H.264、8 位 SDR、自动或 Screencopy 采集，编码器保持自动，设备使用自动或同一张 NVIDIA 卡。单次启动：

```fish
env PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1 cargo build --release --locked --features vulkan-video --bins
env PICO_VULKAN_VIDEO=$gpu target/release/pico-connect-gui
# 或直接运行命令行服务：
env PICO_VULKAN_VIDEO=$gpu target/release/pico-connect-linux --codec h264 --capture screencopy --encoder auto
```

严格模式仅覆盖实际桌面串流，不接管测速、VR 或音频。日志 `Vulkan Video H.264 first AU queued` 仅代表首帧进入发送队列；还要在头显验证画面、旋转、延迟和断链重连。初始化或运行失败会报告错误并停止该路，不会换成 NVENC、CUDA 或 FFmpeg。去掉环境变量后重新启动恢复默认路径。

采集优先使用线性 DMA-BUF；共享内存输入需要上传，可用 `PICO_NATIVE_DMABUF=0` 显式选择。Vulkan 着色器输出 BT.709 有限范围 NV12，设备内复制到双平面编码图像，通过信号量交给视频队列。源图像按驱动访问/编码粒度与 AVC 宏块对齐，仅将画面外的右侧和底部补为有限范围黑色（Y=16、Cb/Cr=128）；画面尺寸和 SPS 裁剪不变。补边用一次初始化的常量缓冲区，仅回读压缩数据。固定 CBR 向驱动提供一秒名义 GOP/IDR 周期；需要恢复时仍可以提前插入 IDR。单参考帧、无 B 帧、每路单个在途编码任务。尚未接入动态码率、HEVC、HDR、跨 GPU 中转或 PipeWire 门户。此处“纯 Vulkan”指桌面像素转换和编码 API，不承诺绕过 GPU 内部硬编单元，也不表示应用其他模块不依赖 FFmpeg 或 NVENC。


## 验收条件

- 设备 UUID 必须一致；H.264 High、4:2:0、8 位、NV12 双平面源图像和双层参考图像、单 P 参考、CBR、编码结果偏移/长度反馈必须全部可用。
- 显示尺寸宽高均为偶数，NV12 行距 256 字节对齐，SPS 使用 16×16 宏块并裁掉右/下补齐。以 2560×1440 为例，60 Hz 至少 Level 5.1，120 Hz 至少 5.2，165 Hz 至少 6.0，高码率可能要求更高等级；驱动不够则拒绝，不降级。
- 硬件验证前不视为可发布。首次传输须有 Annex B SPS、PPS 和 IDR；再验证持续 P 帧、恢复请求及头显可见画面。可将 UUID 改成不存在的值做负向测试，期望记录停止而非启用其他编码器。

## 故障与隔离

服务启动先校验严格模式与设备设置。编码失败通过当前桌面流的代次回报，已被替换的旧流无权关闭新流。实际提交的完整 PICO 包超限时终止该路并报告，避免无限请求 IDR。桌面性能统计在首个数据包入队后才记录 Vulkan Video；这仍不能证明接收端成功解码。

每路有独立操作系统线程，最多同时 8 路（含隔离中的线程）。只有异步会话持有发送端，驱动线程只持有采集与 GPU 资源。停止时不等待驱动；首次请求最多等 8 秒，之后单次请求最多等 3 秒。转换和视频队列各自使用 2 秒栅栏期限。若超时，隔离线程在栅栏完成或设备丢失前保留资源和名额，不在驱动仍使用时销毁设备。如果驱动永久挂起，名额可能直到应用退出才能释放；不会自动切换后端。硬件冒烟测试使用同一编码器但直接运行，建议由外部进程设置总超时。

CI 的功能构建运行 `cargo nextest run --locked --features vulkan-video --lib desktop::vulkan_video:: strict_vulkan` 以及 `cargo check --locked --features vulkan-video --bins`。这覆盖真实会话的无设备失败路径、包大小、取消和参数校验；不能替代硬件验收。

## RTX 4070 Laptop 实测诊断

- 混合显卡笔记本使用上面的 NVIDIA UUID，先跑合成色条再测实屏。UUID 只负责选卡，不能证明当前 Linux 驱动可编码。若形如 vkCreateDevice 失败，先用 vulkaninfo 确认同一 NVIDIA 设备公开上述四项扩展、同步 2 和 H.264 编码队列。缺失的驱动能力不能靠切换采集模式补齐。
- 提示 level 超限时先降分辨率和帧率；CBR 超限按日志中的 kbps 上限调低；参考帧格式或时间基不符时停止该路，不把受损码流发给头显。SPS 只标出名义时钟，不声称静止桌面或阻塞时仍有恒定帧率。
- 实屏测试只选无敏感内容的输出。脚本只写本机临时目录并在退出时删除，不上传。随后连接头显，以持续移动画面测试，断开并重连，检查新通道的首帧及实际画面。独立解码成功并不代表网络端收到数据。
- 每 5 秒查看“Vulkan Video desktop (host, not headset)”日志。capture_fps 为新采集且转换成功的帧率，encode_fps 包含缓存画面重编码，queued_fps 仅表示入队。capture_convert_ms 为成功采集、等待和转换的平均耗时，encode_validate_ms 包括设备复制、编码、等待栅栏、封包和码流校验，均为主机墙钟，不是 GPU 时间戳或头显端到端延迟。
- deferred 统计因队列繁忙而推迟编码的新画面（可能被更新画面替换），不是丢包；rejected 是完整包未获入队，channel_changed 是切换通道时抛弃的旧结果。无新画面的空轮询不计丢帧。TCP 有待发画面、USB 队列无空位时暂缓编码。若编码完成后仍因竞争未能入队，下一帧请求 IDR 并复用尚未发送的序号。已入队后被传输层清理的帧不会重新编号。指标按通道汇总，不写入画面、窗口名或 GPU UUID。
- late_idr_requests 计编码返回后、入队前读到的合并请求；late_p_drops 只计因此抛弃的同通道 P 帧。若同时换通道，该帧仅归 channel_changed；若刚完成 IDR 则仍尝试入队。stale_link_rejected 是 rejected 的子集，表明 PRC1 重连使这次提交过期，不能再与 rejected 相加。
- recovery_pending 和 recovery_pending_ms 表示主机首次观察到恢复需求后仍在等待 IDR 入队，跨 5 秒窗口保留起点。重复请求不重置计时。recovery_idr_queued 只计此后成功入队的 IDR，recovery_mean_ms 是这些事件的平均等待时间（无事件时为 0）。单纯启动或周期 IDR 不算恢复。这里不测头显端解码，也不表示套接字写入成功。
- recovery_max_ms 是本窗口内成功入队的恢复 IDR 最长等待时间，可能超过 5 秒。idr_feedback 统计实际读到的合并反馈；feedback_while_pending 是等待恢复期间又读到的子集，不包含每轮检查 TCP 门控。若本窗口发生恢复或仍在等待，退出时会输出一次 “Vulkan Video recovery at stream end” 尾窗摘要，避免短会话或异常退出漏报。进程被强杀时不能保证输出。
- tcp_recovery_tracked=true 时，以下是单个编码会话的累计值，不是 5 秒增量。每张已入队的 TCP 恢复 IDR 带一张进程内票据。tcp_recovery_written_total 仅统计主机完整写完包头和载荷的票据；tcp_recovery_unfinished_total 统计未确认完整写入就结束的票据（清队列、写错误或取消，可能已写出一部分）；tcp_recovery_outstanding 是采样时尚未结算的数量。退出摘要不等待队列排空，不能把未决算成失败。重建编码会话后重新计数。过期连接拒绝的帧没有入队，不获票据。USB 不跟踪写入；主机写完不等于 TCP ACK 或头显解码。

## 压缩帧封包微基准（无需显卡）

```fish
cargo nextest run --locked --features vulkan-video --lib --run-ignored only --no-capture packet_copy_bench
```

同一进程交替测三轮，每轮合计 64 MiB。取同一尺寸各自三轮 ns/frame 的中位数。旧路径用复用的 Vec 模拟 C++ 暂存，再复制到 Rust Vec 和最终协议包；新路径从合成只读切片直接写入最终包。P 帧整段负载复制从 3 次降到 1 次，每帧少一次整帧分配；IDR 单独拼入只读 SPS/PPS，仅额外生成短协议头。单路始终只有一张在途图片，队列仅持有已拥有的 Bytes，不借用 GPU 指针。

这里只测主机内存中的 P 帧封包，不含驱动映射读取、编解码、网络与头显时间。仍有显存内的转换与复制、压缩结果回读和套接字发送，不能由此推断端到端增益。
