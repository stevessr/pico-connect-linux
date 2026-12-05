# KWin patch: DRM lease for the PICO DisplayPort output

`kwin-pico-drm-lease.patch` — tested on KWin **6.8.3** (KDE Plasma 6, Wayland, NVIDIA).

## Why it is needed

DP-VR scans frames out directly on the headset's DisplayPort connector. The SteamVR driver gets
that connector from the compositor through the Wayland `wp_drm_lease_v1` protocol and then drives
it with atomic KMS (`steamvr-driver/dp_kms.h`).

Stock KWin only offers connectors whose EDID sets `non-desktop`. PICO Space Pro also has a **DP
desktop mode**, so its EDID (vendor `PIR`) does not set it, and KWin never offers the connector.
Without this patch the driver keeps logging `no Wayland DRM lease for the PICO connector`.

## What it changes

- Outputs with EDID vendor `PIR` (or connectors listed in `KWIN_DRM_LEASE_CONNECTORS`, e.g.
  `KWIN_DRM_LEASE_CONNECTORS=DP-1`) become leasable **while they are disabled on the desktop**.
  `pico-connect-linux` disables the PICO output when DP-VR starts and re-enables it afterwards.
- Enabling the output again (KDE display settings / `kscreen-doctor`) withdraws the offer and revokes
  an active lease, so the DP desktop mode keeps working.
- After a lease ends the connector is offered again right away (nvidia-drm may not send a hotplug
  uevent on lease revoke).

Real `non-desktop` HMDs behave exactly as before.

## Applying it

### NixOS (this flake)

```nix
programs.pico-connect-linux = {
  enable = true;
  patchKWin = true;  # swaps only the kwin_wayland compositor binary
};
```

Or use the package directly: `pico-connect-linux.packages.x86_64-linux.kwin-pico-drm-lease`.

### Other distributions

Rebuild KWin from your distribution's source package with the patch applied
(`patch -p1 < kwin-pico-drm-lease.patch` in the KWin source tree), install it, and log in again.
On a KWin version other than 6.8.x the hunks may need small adjustments.

---

## 中文说明

DP-VR 需要通过 Wayland `wp_drm_lease_v1` 从 KWin 租用头显的 DP 接口，再由 SteamVR 驱动直接做 KMS 输出。原版 KWin 仅对 EDID 标记为 `non-desktop` 的显示器提供租用，而 PICO Space Pro 为支持 DP 桌面模式未设置该标记，因此未应用补丁时无法租用（驱动日志持续出现 `no Wayland DRM lease for the PICO connector`）。

补丁让 EDID 厂商为 `PIR` 的输出（或 `KWIN_DRM_LEASE_CONNECTORS` 指定的接口）在**桌面上被禁用时**可以出租；重新启用时撤回并收回租约，DP 桌面模式不受影响。NixOS 用户在本 flake 的模块里设置 `programs.pico-connect-linux.patchKWin = true;` 即可（仅替换 `kwin_wayland` 合成器，其余 Plasma 组件无需重新构建）；其他发行版需应用补丁并重新构建 KWin。
