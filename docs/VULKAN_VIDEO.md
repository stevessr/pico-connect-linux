# NVIDIA Vulkan Video 桌面串流（实验）

仅在 Linux 原生桌面构建中按需开启，不修改默认后端。适用于有明确输出名称和变换信息的 Wayland screencopy（如 niri）。要求 Vulkan SDK 开发头与加载器 ≥ 1.3.275、优化版计算着色器、NVIDIA 驱动支持 VK_KHR_video_queue、VK_KHR_video_encode_queue、VK_KHR_video_encode_h264 与 VK_KHR_synchronization2。

## 验证

在仓库根目录运行（fish）：

```fish
nvidia-smi --query-gpu=uuid --format=csv,noheader
set gpu GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx # 替换成上面的目标 UUID
env PICO_VULKAN_VIDEO=$gpu bash tests/vulkan_video_h264.sh
```

可选实屏验证：先在要测试的屏幕播放视频，确认无隐私内容，再运行
`env PICO_VULKAN_VIDEO=$gpu PICO_VK_TEST_SCREEN=eDP-1 bash tests/vulkan_video_h264.sh`。
此命令从指定输出采集 64 帧，经过与实际串流相同的采集、转换、编码，缩放到 640×358 后在本机解码验证。临时码流在脚本退出时删除，不联网发送。此模式不测试颜色准确度。

这是实际硬件测试，没有 NVIDIA 控制设备时跳过（退出码 77），设备不支持时会失败，不会自动换后端。64 帧红绿蓝色条和灰阶渐变输入经 Vulkan 计算着色器转换、视频队列编码，再由独立的 ffprobe/ffmpeg 校验解码、640×358 裁剪、三平面 Y、U、V 值（含上下边缘）、帧数和关键帧位置。周期 IDR 跟随协商帧率（每秒一次），丢帧后的强制 IDR 会重新开始一个 GOP。测试固定 60 fps，第 60 帧为周期 IDR，第 62 帧为强制恢复（从 0 计数）。建议同时启用 Vulkan 验证层。无硬件可运行 `cargo nextest run --locked --features vulkan-video --lib desktop::vulkan_video`，验证选择条件、码流结构、故障隔离和超时取消。

## 串流

在 GUI 选择桌面 H.264、8 位 SDR、自动或 Screencopy 采集，编码器保持自动，设备使用自动或同一张 NVIDIA 卡。单次启动：

```fish
env PICO_REQUIRE_NATIVE_DESKTOP=1 PICO_REQUIRE_OPT_SHADER=1 cargo build --release --locked --features vulkan-video --bins
env PICO_VULKAN_VIDEO=$gpu target/release/pico-connect-gui
# 或直接运行命令行服务：
env PICO_VULKAN_VIDEO=$gpu target/release/pico-connect-linux --codec h264 --capture screencopy --encoder auto
```

严格模式仅覆盖实际桌面串流，不接管测速、VR 或音频。日志 `Vulkan Video H.264 first AU queued` 仅代表首帧进入发送队列；还要在头显验证画面、旋转、延迟和断链重连。初始化或运行失败会报告错误并停止该路，不会换成 NVENC、CUDA 或 FFmpeg。去掉环境变量后重新启动恢复默认路径。

采集优先使用线性 DMA-BUF；共享内存输入需要上传，可用 `PICO_NATIVE_DMABUF=0` 显式选择。Vulkan 着色器输出 BT.709 有限范围 NV12，设备内复制到双平面编码图像，通过信号量交给视频队列。仅回读压缩数据。首版固定 CBR、单参考帧、无 B 帧、每路单个在途编码任务。尚未接入动态码率、HEVC、HDR、跨 GPU 中转或 PipeWire 门户。此处“纯 Vulkan”指桌面像素转换和编码 API，不承诺绕过 GPU 内部硬编单元，也不表示应用其他模块不依赖 FFmpeg 或 NVENC。


## 验收条件

- 设备 UUID 必须一致；H.264 High、4:2:0、8 位、NV12 双平面源图像和双层参考图像、单 P 参考、CBR、编码结果偏移/长度反馈必须全部可用。
- 显示尺寸宽高均为偶数，NV12 行距 256 字节对齐，SPS 使用 16×16 宏块并裁掉右/下补齐。以 2560×1440 为例，60 Hz 至少 Level 5.1，120 Hz 至少 5.2，165 Hz 至少 6.0，高码率可能要求更高等级；驱动不够则拒绝，不降级。
- 硬件验证前不视为可发布。首次传输须有 Annex B SPS、PPS 和 IDR；再验证持续 P 帧、恢复请求及头显可见画面。可将 UUID 改成不存在的值做负向测试，期望记录停止而非启用其他编码器。

## 故障与隔离

服务启动先校验严格模式与设备设置。编码失败通过当前桌面流的代次回报，已被替换的旧流无权关闭新流。实际提交的完整 PICO 包超限时终止该路并报告，避免无限请求 IDR。桌面性能统计在首个数据包入队后才记录 Vulkan Video；这仍不能证明接收端成功解码。

每路有独立操作系统线程，最多同时 8 路（含隔离中的线程）。只有异步会话持有发送端，驱动线程只持有采集与 GPU 资源。停止时不等待驱动；首次请求最多等 8 秒，之后单次请求最多等 3 秒。转换和视频队列各自使用 2 秒栅栏期限。若超时，隔离线程在栅栏完成或设备丢失前保留资源和名额，不在驱动仍使用时销毁设备。如果驱动永久挂起，名额可能直到应用退出才能释放；不会自动切换后端。硬件冒烟测试使用同一编码器但直接运行，建议由外部进程设置总超时。

CI 的功能构建运行 `cargo nextest run --locked --features vulkan-video --lib desktop::vulkan_video:: strict_vulkan` 以及 `cargo check --locked --features vulkan-video --bins`。这覆盖真实会话的无设备失败路径、包大小、取消和参数校验；不能替代硬件验收。
