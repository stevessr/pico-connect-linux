# 打包与发布

PR、手动运行（Actions → Build → Run workflow）和 `v*` 标签会运行 [`.github/workflows/build.yml`](../.github/workflows/build.yml)：

1. **通用 tarball**：在 Ubuntu 22.04 上由 [`packaging/build-release.sh`](../packaging/build-release.sh) 构建（要求 glibc ≥ 2.35）。
   [`packaging/ci/check-binaries.sh`](../packaging/ci/check-binaries.sh) 会拒绝需要更新 glibc、带 RPATH 或有未解析库的文件。
2. **发行版包**：`.deb`、`.rpm` 和 Arch 的 `.pkg.tar.zst`，都由解开的 tarball 经 [nfpm](https://nfpm.goreleaser.com/) 和
   [`packaging/nfpm.yaml`](../packaging/nfpm.yaml)（按发行版写依赖）生成。
3. **安装测试**：在 Ubuntu 22.04/24.04、Debian 12/13、Fedora、openSUSE Tumbleweed/Leap 16、Arch 上连同依赖安装并启动。
4. **Nix**：用 [`nix/pico-connect-linux-bin.nix`](../nix/pico-connect-linux-bin.nix) 包装第 1 步的 tarball。
5. **打 `vX.Y.Z` 标签**：创建一个草稿 GitHub release，附带以上所有文件和 `SHA256SUMS`。

PR 或手动运行产出的包在该次运行的摘要页里，artifact 名为 `pico-connect-linux-deb`、`-rpm`、`-arch`、`-tarball`。

单元测试（`cargo test` 和 C++ 驱动测试）在推送任意分支和 PR 时运行，见 [`.github/workflows/test.yml`](../.github/workflows/test.yml)。

## Tarball 结构

```
pico-connect-linux-<version>-x86_64/
  bin/pico-connect-linux, bin/pico-connect-gui
  lib/pico-connect-linux/driver_pico_linux.so, libpico_vulkan_layer.so
  lib/udev/rules.d/70-pico-connect-linux.rules
  lib/modules-load.d/pico-connect-linux.conf        （uinput）
  lib/firewalld/services/pico-connect-linux.xml
  share/applications/pico-connect-gui.desktop
  share/doc/、share/licenses/
  install.sh
```

程序在 `../lib/pico-connect-linux` 找驱动文件，所以整个目录放在任何前缀下都能用（`/usr`、`/usr/local`、`~/.local`，或者直接解压运行）。
GUI 会把驱动复制到 SteamVR 并注册。

`./install.sh` 按用户装到 `~/.local`；`sudo ./install.sh /usr/local` 装到系统，并装上 udev 规则、uinput 自动加载和 firewalld 服务。
`--uninstall` 卸载。

## 各发行版的包

| 发行版 | 包 | 说明 |
|---|---|---|
| Ubuntu 22.04+、Debian 12+、Mint、Pop!_OS、Zorin | `pico-connect-linux_<ver>_amd64.deb` | `sudo apt install ./pico-connect-linux_*.deb` |
| Fedora | `pico-connect-linux-<ver>.x86_64.rpm` | `sudo dnf install ./…rpm` |
| Fedora Atomic、Bazzite | 同一个 `.rpm` | `rpm-ostree install ./…rpm` 后重启 |
| openSUSE Tumbleweed、Leap 16 | 同一个 `.rpm` | `sudo zypper install --allow-unsigned-rpm ./…rpm` |
| Arch、Manjaro、EndeavourOS、CachyOS | `pico-connect-linux-<ver>-x86_64.pkg.tar.zst` | `sudo pacman -U ./…zst`；AUR 用 [`packaging/arch/PKGBUILD`](../packaging/arch/PKGBUILD)（`pico-connect-linux-bin`） |
| SteamOS 及其他 glibc ≥ 2.35 的系统 | `pico-connect-linux-<ver>-x86_64.tar.gz` | `./install.sh`（按用户装到 `~/.local`） |
| NixOS | `.#pico-connect-linux-bin` | release 包装器；`.#pico-connect-linux` 是源码构建 |

不支持基于 musl 的发行版（Alpine、Void musl）。

**NVIDIA：** 各包都不依赖 NVIDIA 的库。SteamVR 驱动运行时从已安装的 NVIDIA 驱动加载 NVENC（`libnvidia-encode.so.1`、
`libcuda.so.1`）；桌面串流用 GStreamer 的 `nvcodec`，所有支持的发行版的 bad 插件包里都带有它。桌面串流的 GPU 缩放
（`cudaconvertscale`）还需要 CUDA 工具包里的 NVRTC，没有时改在 CPU 上缩放，编码仍在 GPU 上进行。Nix 的
`.#pico-connect-linux-bin-cuda` 自带 NVRTC。

各包会装上 udev 规则和 uinput 自动加载。用 firewalld 的系统执行
`firewall-cmd --permanent --add-service=pico-connect-linux && firewall-cmd --reload` 开放端口；其他情况放行 TCP `56137` 和
UDP `5353`、`61375`、`61537`、`61735`。

## 本地构建

```bash
packaging/build-release.sh 0.1.0                      # dist/pico-connect-linux-0.1.0-x86_64.tar.gz
packaging/nfpm-package.sh dist/pico-connect-linux-0.1.0-x86_64 0.1.0 dist/   # 需要 nfpm、envsubst
```

要和 release 一样兼容（glibc 2.35），在 `ubuntu:22.04` 里先运行
[`packaging/ci/ubuntu-build-deps.sh`](../packaging/ci/ubuntu-build-deps.sh) 再构建。

## Nix release 包装器

`nix/pico-connect-linux-bin.nix` 下载 [`nix/release.json`](../nix/release.json) 固定的 release，用 `autoPatchelfHook` 修补，
并用与源码构建相同的运行环境（[`nix/runtime.nix`](../nix/runtime.nix)）包装。发布新 release 后执行
`nix/update-release.sh <version>` 更新固定版本。在 NixOS 模块中使用：

```nix
programs.pico-connect-linux.package = inputs.pico-connect-linux.packages.x86_64-linux.pico-connect-linux-bin;
```

## 发布流程

1. 修改 `Cargo.toml` 的 `version`，提交，打 `vX.Y.Z` 标签并推送标签。
2. 检查 Build 工作流创建的草稿 release，然后发布。
3. 运行 `nix/update-release.sh X.Y.Z`，并更新 `packaging/arch/PKGBUILD` 的 `pkgver`（和校验和），一起提交。
