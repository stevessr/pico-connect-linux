# VR 办公 / VR Office（实验分支）

不需要启动 SteamVR 或安装 OpenVR 游戏组件。使用 **native-openvr 原始双眼路径**，
不是 `native-openvr-gpu`。原生窗口模式需要下述 Wayland 协议。仅逐窗授权模式需要PipeWire 和能选择窗口的
[xdg-desktop-portal-gnome](https://github.com/niri-wm/niri/blob/main/docs/wiki/Screencasting.md)，
并安装 gst-launch-1.0、pipewiresrc、videorate、videoscale、videoconvert 和 fdsink。
建议先确认 `gst-inspect-1.0 pipewiresrc` 可用。

## 在两端启动

在当前桌面会话的仓库里编译。先退出原有的 PICO 服务，不要用 sudo：

```sh
cargo build --locked --release --bin pico-connect-linux
env PICO_NATIVE_HOME=office ./target/release/pico-connect-linux --vr-source native-openvr
```

戴上头显，用原版 PICO 客户端通过 Wi-Fi 请求 PCVR（界面仍标为 SteamVR）。
收到头部追踪后会显示原来的 Home 房间。在第二个终端，仍在仓库里选择下列模式之一。启动本身不分享窗口。

## 原生窗口模式（niri 等支持的合成器）

**会分享当前会话中合成器列出的窗口，可能包括其他工作区和敏感内容。** 仅在信任当前头显连接时执行。无需逐窗 Portal 选择，合成器仍决定可见内容。只显示当前页，关闭窗口时自动补位。

```sh
./target/release/pico-connect-linux office share-all
./target/release/pico-connect-linux office list
./target/release/pico-connect-linux office page 2
./target/release/pico-connect-linux office clear
```

默认以初次枚举为准。若明确要让随后打开的窗口（包括新对话框）也加入，请改用 `office share-all --follow`。切换模式前先 `office clear`。用 list 确认模式、页数和当前页面板 ID；只有多页时才需要 page。每页最多 6 个窗口，翻页释放旧页采集，保留手动位置。记下 list 中的 ID 后，可在其他页使用 place、remove 调整或撤销该窗口，无需重新打开它。

需要 `ext_foreign_toplevel_list_v1`、`ext_foreign_toplevel_image_capture_source_manager_v1`、`ext_image_copy_capture_manager_v1` 和 `wl_shm`。缺协议时请手动改用下方逐窗授权；不会回退到桌面截图。受保护内容可能由合成器涂黑，live 仅表示收到了帧。停止或拒绝的源不会自动重试。仅支持普通方向的 32 位 RGB/BGR 共享内存，每窗最高 20 帧/秒，原始缓冲上限 40 MiB。

## 逐窗授权模式（Portal）

```sh
./target/release/pico-connect-linux office add editor
./target/release/pico-connect-linux office list
```

niri 用户可先用 `./target/release/pico-connect-linux office windows` 查看本机窗口清单（只显示窗口 ID、工作区和应用标识）。niri 的窗口 ID 不是面板编号，列出也不等于已授权。

在电脑的系统选择器里授权一个窗口。操作返回 OK 代表请求已送达；
只有 list 显示 live 才代表收到完整窗口画面。显示 pending 时请完成授权，
或用 remove 取消。第一个窗口就绪后可反复 add，每次授权一个窗口。
editor 和 chat 是自选的本地标签，不是应用标识，也不会自动匹配窗口。
ID 以 list 为准；关闭或取消的槽位用 remove 释放。

```sh
./target/release/pico-connect-linux office add chat
./target/release/pico-connect-linux office list
./target/release/pico-connect-linux office place 1 -0.70 0.10 1.40 1.25
./target/release/pico-connect-linux office place 2 0.65 0.00 1.80 1.10
./target/release/pico-connect-linux office distance 1.6
./target/release/pico-connect-linux office grid
./target/release/pico-connect-linux office remove 2
./target/release/pico-connect-linux office clear
```

- place：编号、左右位置（向右为正）、上下位置（向上为正）、向前距离、宽度，
  单位米，以 Home 初始头部位置和房间正前方为参考。距离 0.4–2.9 米，宽度 0.15–4 米。
  distance 设置所有面板距离；grid 重新自动排布。不会改变桌面窗口在主机上的位置。
- Portal 模式最多 12 个会话槽位。画面由系统窗口选择器提供，不会私自抓取全桌面、自动分享新窗口或绕过隐私遮挡。
  未明确返回 window 类型的门户拒绝使用。不要选择 niri 动态投屏目标，除非希望跟随目标切换。
  不支持单窗口门户的 X11 环境没有截屏兜底。
- Portal 模式每窗一个 GStreamer 子进程，RGBA 1024×640 等比留边、最高 24 帧/秒；
  Home 按头部追踪以最高 30 帧/秒合成立体眼图。静态窗口重复使用最后一幅图。
  实际帧率取决于机器、窗口数与 VR 编码负载。先用一两个窗口测试。
- 这是观看和排布功能，操作应用仍用电脑键鼠，没有 VR 手柄点选、拖动或输入注入。
  游戏接管后窗口不会覆盖游戏，但授权采集仍在后台，游戏停止出帧约 750 毫秒后恢复显示。
  临时离开请先 clear；移除、撤销或停止服务会结束相应采集。授权与排布不跨会话持久化。
  双眼合成后、进入编码队列前会再次检查每个窗口的采集会话。若期间已收到撤权、移除或翻页，
  整对旧画面都会丢弃；已进入编码队列、网络或头显的画面无法追回。
- 检查步骤：打开两个不同颜色的窗口，再移动头部、改变距离、拖动窗口内容；
  确认每眼视差、内容变化和重叠遮挡正确。撤销一个窗口，确认另一个继续；
  clear 后应只有原房间。重启时去掉环境变量即可回到普通 Home。

### 不翻页查看和调整

在正在运行的 Office 会话中，以下命令只查询已有清单或修改虚拟布局，不请求新授权，也不切换正在采集的页面：

```sh
./target/release/pico-connect-linux office inspect     # 当前页 JSON
./target/release/pico-connect-linux office inspect 2   # Wayland 模式第二页
./target/release/pico-connect-linux office depth 7 1.25 # 将面板 7 固定在 1.25 米，保留横纵位置和宽度
./target/release/pico-connect-linux office reset 7      # 仅让面板 7 回到自动网格
```

先看 `pages` 确认页数，再用 `panels[].id` 指定面板，不用 niri 窗口 ID。页码从 1 开始，Portal 只有一页。
`off-page` 表示未在当前页采集，不代表已成功取得窗口画面。切到该页后再看状态。
`manual` 表示手动定位；`metres` 的 x、y、distance、width 均以米为单位。
