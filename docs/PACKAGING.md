# Packaging & Releases

Pull requests, manual runs (Actions → Build → Run workflow) and `v*` tags run [`.github/workflows/build.yml`](../.github/workflows/build.yml):

1. **Generic tarball** — built on Ubuntu 22.04 (needs glibc ≥ 2.35) by [`packaging/build-release.sh`](../packaging/build-release.sh).
   [`packaging/ci/check-binaries.sh`](../packaging/ci/check-binaries.sh) rejects binaries that need a newer glibc, carry an
   RPATH, or have unresolved libraries.
2. **Distro packages** — `.deb`, `.rpm` and Arch `.pkg.tar.zst`, all made from the unpacked tarball by [`packaging/nfpm-package.sh`](../packaging/nfpm-package.sh) with
   [nfpm](https://nfpm.goreleaser.com/) and [`packaging/nfpm.yaml`](../packaging/nfpm.yaml) (dependencies per distro family).
3. **Install tests** — each package is installed with its dependencies on Ubuntu 22.04/24.04, Debian 12/13, Fedora,
   openSUSE Tumbleweed/Leap 16 and Arch, then started.
4. **Nix** — [`nix/pico-connect-linux-bin.nix`](../nix/pico-connect-linux-bin.nix) wraps the tarball from step 1.
5. **Tag `vX.Y.Z`** — a draft GitHub release with all of the above and `SHA256SUMS`.

The packages of a PR or manual run are on the run's summary page as artifacts `pico-connect-linux-deb`, `-rpm`,
`-arch` and `-tarball`.

Unit tests (`cargo test` and the C++ driver tests) run on every push to any branch and on pull requests, in
[`.github/workflows/test.yml`](../.github/workflows/test.yml).

## Tarball layout

```
pico-connect-linux-<version>-x86_64/
  bin/pico-connect-linux, bin/pico-connect-gui
  lib/pico-connect-linux/driver_pico_linux.so, libpico_vulkan_layer.so
  lib/udev/rules.d/70-pico-connect-linux.rules
  lib/modules-load.d/pico-connect-linux.conf        (uinput)
  lib/firewalld/services/pico-connect-linux.xml
  share/applications/pico-connect-gui.desktop
  share/doc/, share/licenses/
  install.sh
```

The binaries find the driver files at `../lib/pico-connect-linux`, so the tree works from any prefix (`/usr`,
`/usr/local`, `~/.local`, or unpacked in place). The GUI copies the driver into SteamVR and registers it.

`./install.sh` installs per user into `~/.local`; `sudo ./install.sh /usr/local` installs system-wide, plus the udev
rules, uinput autoload and firewalld service. `--uninstall` removes them again.

## Packages

| Distribution | Package | Notes |
|---|---|---|
| Ubuntu 22.04+, Debian 12+, Mint, Pop!_OS, Zorin | `pico-connect-linux_<ver>_amd64.deb` | `sudo apt install ./pico-connect-linux_*.deb` |
| Fedora | `pico-connect-linux-<ver>.x86_64.rpm` | `sudo dnf install ./…rpm` |
| Fedora Atomic, Bazzite | same `.rpm` | `rpm-ostree install ./…rpm`, then reboot |
| openSUSE Tumbleweed, Leap 16 | same `.rpm` | `sudo zypper install --allow-unsigned-rpm ./…rpm` |
| Arch, Manjaro, EndeavourOS, CachyOS | `pico-connect-linux-<ver>-x86_64.pkg.tar.zst` | `sudo pacman -U ./…zst`; AUR: [`packaging/arch/PKGBUILD`](../packaging/arch/PKGBUILD) (`pico-connect-linux-bin`) |
| SteamOS and other glibc ≥ 2.35 systems | `pico-connect-linux-<ver>-x86_64.tar.gz` | `./install.sh` (per user, `~/.local`) |
| NixOS | `.#pico-connect-linux-bin` | release wrapper; `.#pico-connect-linux` builds from source |

musl-based distributions (Alpine, Void musl) are not supported.

**NVIDIA:** no package depends on NVIDIA libraries. The SteamVR driver loads NVENC (`libnvidia-encode.so.1`,
`libcuda.so.1`) from the installed NVIDIA driver at runtime, and desktop streaming uses GStreamer's `nvcodec`, which
every supported distro ships in its gst-plugins-bad package. GPU scaling of NVENC desktop streams (`cudaconvertscale`)
also needs NVRTC from the CUDA toolkit; without it the frames are scaled on the CPU and still encoded on the GPU. On
Nix, `.#pico-connect-linux-bin-cuda` includes NVRTC.

The packages install the udev rules and uinput autoload. On firewalld systems open the ports with
`firewall-cmd --permanent --add-service=pico-connect-linux && firewall-cmd --reload`; otherwise allow TCP `56137` and
UDP `5353`, `61375`, `61537`, `61735`.

## Building locally

```bash
packaging/build-release.sh 0.1.0                      # dist/pico-connect-linux-0.1.0-x86_64.tar.gz
packaging/nfpm-package.sh dist/pico-connect-linux-0.1.0-x86_64 0.1.0 dist/   # needs nfpm, envsubst
```

For a release-compatible build (glibc 2.35), run it in `ubuntu:22.04` after
[`packaging/ci/ubuntu-build-deps.sh`](../packaging/ci/ubuntu-build-deps.sh).

## Nix release wrapper

`nix/pico-connect-linux-bin.nix` downloads the release pinned in [`nix/release.json`](../nix/release.json), patches it
with `autoPatchelfHook` and wraps it with the same runtime environment as the source build
([`nix/runtime.nix`](../nix/runtime.nix)). After publishing a release, pin it with `nix/update-release.sh <version>`.
To use it with the NixOS module:

```nix
programs.pico-connect-linux.package = inputs.pico-connect-linux.packages.x86_64-linux.pico-connect-linux-bin;
```

## Releasing

1. Set `version` in `Cargo.toml`, commit, tag `vX.Y.Z` and push the tag.
2. Check the draft release created by the Build workflow, then publish it.
3. Run `nix/update-release.sh X.Y.Z` and set `pkgver` (and the checksum) in `packaging/arch/PKGBUILD`; commit both.
