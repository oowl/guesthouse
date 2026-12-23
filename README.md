<div align="center">

<img src="site/public/icon.svg" width="96" alt="Guesthouse">

# Guesthouse

**Share one GPU across your host and every virtual machine.**

Windows, Ubuntu, Android, and macOS guests running real 3D, compute, and hardware video on your primary graphics card, without VFIO passthrough, dummy plugs, or losing your desktop display.

[Website](https://guesthouse.ruxn.com) · [Packages](https://pkg.ruxn.com) · [Download](https://guesthouse.ruxn.com/#download) · [Card Support](docs/card-support.md) · [Architecture](ARCHITECTURE.md) · [Enterprise](https://ruxn.com/enterprise/) · [Discord](https://discord.gg/rN3VARayZV)

[![Checks](https://img.shields.io/github/actions/workflow/status/ruxnlabs/guesthouse/checks.yml?branch=main&style=flat-square&label=checks)](https://github.com/ruxnlabs/guesthouse/actions/workflows/checks.yml)
[![Release](https://img.shields.io/github/v/release/ruxnlabs/guesthouse?style=flat-square&label=linux&color=2ea043)](https://github.com/ruxnlabs/guesthouse/releases/latest)
[![Licence](https://img.shields.io/badge/licence-RUXN%20Personal%20Use%201.1-555?style=flat-square)](LICENSE)

<br>

<img src="site/public/shots/mac-windows-screen.jpg" alt="Windows 11 ARM running inside Guesthouse on Apple silicon at 2x Retina DPI" width="100%">

<sub>Windows 11 ARM running inside Guesthouse's floating-pill Metal viewer on Apple silicon at 2x Retina DPI (`ruxnwddm` + Kosmodrom).</sub>

</div>

<br>

| | |
|:---:|:---:|
| <img src="site/public/shots/mac-app-hardware.jpg" alt="Guesthouse macOS GPUI app managing Windows 11 on ARM"> | <img src="site/public/shots/superposition-running.jpg" alt="Unigine Superposition benchmarking at 122 FPS inside a Windows VM on Linux"> |
| **Apple silicon host** · Native macOS GPUI app, Retina scaling, per-VM controls | **Linux host** · Unigine Superposition at 122 FPS in a Windows VM |
| <img src="site/public/shots/nvidia-smi-in-ubuntu.jpg" alt="nvidia-smi and CUDA inside an Ubuntu guest"> | <img src="site/public/shots/windows-guest-gpu.jpg" alt="RTX 5090 partitioned inside a Windows 11 guest on a Windows host"> |
| **Ubuntu guests** · `nvidia-smi`, CUDA, and Vulkan via `nvfwd` | **Windows 11 host** · RTX 5090 shared via Virtual Machine Platform |

> [!NOTE]
> **Early days.** Linux 0.24.0 is out, Windows 0.17.0 is a preview, and macOS has signed nightlies. NVIDIA and AMD cards are stable, Intel Arc is experimental, and Android / macOS guests on Linux are previews ([Android](docs/android.md), [macOS](docs/macos.md)). Tested GPUs and known limits live in [docs/card-support.md](docs/card-support.md).

## Install

### Linux &amp; macOS (universal installer)

```sh
curl -fsSL https://pkg.ruxn.com/install.sh | sh
```

The script detects Linux or macOS automatically. Specify a platform explicitly with `--os=linux` (`--linux`) or `--os=macos` (`--macos`), or inspect the plan without changing files using `--dry-run`:

```sh
curl -fsSL https://pkg.ruxn.com/install.sh | sh -s -- --os=linux --dry-run
curl -fsSL https://pkg.ruxn.com/install.sh | sh -s -- --os=macos --dry-run
```

### Linux native packages (`pkg.ruxn.com`)

- **Signed distro repositories** for Debian 13 / Ubuntu 24.04+ (`apt`), Fedora (`dnf`), Arch (`pacman`), and Proxmox VE are published at **[pkg.ruxn.com](https://pkg.ruxn.com)** ([setup instructions](docs/install.md#packages)).
- Prefer a single portable file? Download the GUI AppImage from [releases](https://github.com/ruxnlabs/guesthouse/releases/latest) or read [docs/install.md](docs/install.md) for what `install.sh` touches.
- NixOS users can use the [flake](docs/nixos.md); headless and CLI-only setups use `guesthouse-vm` ([docs/headless.md](docs/headless.md)).

### Windows 11 (Home or Pro, x64)

- Grab the installer at [guesthouse.ruxn.com/#download](https://guesthouse.ruxn.com/#download) (requires Virtual Machine Platform; no Hyper-V Pro license needed). See [docs/windows-host.md](docs/windows-host.md).

### macOS (Apple silicon Nightly Preview)

- Install via `curl -fsSL https://pkg.ruxn.com/install.sh | sh -s -- --os=macos` or download the signed and notarized nightly `.dmg` at [guesthouse.ruxn.com/#download](https://guesthouse.ruxn.com/#download).
- Requires Apple silicon and macOS 27. Windows and Linux guest driver packages are fetched automatically during install.
- The guest's GPU is Kosmodrom, which runs the guest's work on Metal 4. See [docs/mac-host.md](docs/mac-host.md).

## What Guesthouse does

- **Direct GPU sharing, no API translation overhead on Linux/Windows hosts.** Linux hosts speak Hyper-V GPU-PV over VMBus (`dxgkrnl`) so Windows guests load the stock NVIDIA, AMD, or Intel driver. Windows hosts partition the card through HCS / Virtual Machine Platform.
- **Zero-copy frame paths.** Local displays stay in GPU memory (DMA-BUF on Linux, DXGI on Windows, IOSurface on macOS) up to 4K, HDR, and high refresh rates.
- **Hardware video &amp; compute.** NVENC, NVDEC, CUDA (`nvfwd`) and OpenCL on NVIDIA, and AMD's hardware decoders and encoders on Radeon.
- **Portability &amp; isolation.** Snapshots, auto-snapshots before driver upgrades, instant clones, throwaway VMs, and portable machine exports ([docs/copies.md](docs/copies.md)). On Linux, QEMU and the GPU daemon run sandboxed under Landlock and seccomp ([docs/security.md](docs/security.md)).
- **Remote access &amp; desktop integration.** LAN streaming with hardware video encode via [remoteman](https://remoteman.ruxn.com) ([docs/remote-view.md](docs/remote-view.md)), drag-and-drop file transfer, shared folders, Wayland app windows ([docs/app-windows.md](docs/app-windows.md)), and the host's shared CUPS printers in a Windows VM ([docs/windows-printers.md](docs/windows-printers.md)).

## Building from source

Each host builds on its own OS (no GPU required to compile or run unit tests):

- **Linux** (Rust 1.95+, GPUI for the app, pure-Rust Wayland/X11/Vulkan without GTK for the screen, patched QEMU in `qemu/` to run VMs):
  ```sh
  cargo test
  cargo build -p guesthouse-screen && cargo run -p guesthouse-app
  ```
- **Windows 11** (Rust 1.95+, MSVC build tools):
  ```powershell
  cargo test
  cargo build --release -p guesthouse-service -p guesthouse-host-windows
  ```
- **macOS** (Rust + Xcode 27): `cargo test -p guesthouse-host-mac` and `sh mac/build.sh` (see [docs/mac-host.md](docs/mac-host.md)).

More architecture notes in [ARCHITECTURE.md](ARCHITECTURE.md) and contributor workflow in [CONTRIBUTING.md](CONTRIBUTING.md).

## Support &amp; bug reports

Choose **Send Report** in the app's **•••** menu (or run `guesthouse-report` from a terminal; [what a report includes](docs/reporting.md)), file bugs in [GitHub Issues](https://github.com/ruxnlabs/guesthouse/issues), or drop into [Discord](https://discord.gg/rN3VARayZV).

## Bring your own

No proprietary NVIDIA, AMD, Intel, or Microsoft binaries live in this repository. You bring your own OS images and vendor GPU drivers. See [THIRD-PARTY.md](THIRD-PARTY.md) for bundled components. macOS guests run Apple's OS under Apple's license; Android images are built from LineageOS, not Google Android.

## Commercial support

Teams running Guesthouse on workstations, CI runners or GPU servers can arrange paid pilots, support contracts, custom engineering and commercial licensing through [RUXN LLC Enterprise](https://ruxn.com/enterprise/). Reach us at [x@ruxn.com](mailto:x@ruxn.com).

<!-- LICENSE-SUMMARY:START -->
## Licence

Copyright (C) 2026 RUXN LLC.

Licensed under the **RUXN Personal Use License 1.1** ([LICENSE](LICENSE)): free for individual personal, non-commercial use only, subject to the conditions and restrictions in `LICENSE` (including no scraping for datasets and no training AI models on the code or docs).

- **Commercial / business use:** requires a separate commercial license from RUXN LLC ([x@ruxn.com](mailto:x@ruxn.com)).
- **Separate open-source components:** Separate open-source components (kernel drivers, QEMU patches, display drivers, WinFsp share helper, Nix/libvirt-spice packaging and docs, and third-party libraries) remain under their own licenses as listed in REUSE.toml, LICENSES/ and THIRD-PARTY.md.
- **Earlier releases:** Earlier versions released prior to the license change remain under GPL-2.0-or-later for those versions.
<!-- LICENSE-SUMMARY:END -->

<sub>NVIDIA, GeForce, and CUDA are trademarks of NVIDIA Corporation. AMD and Radeon are trademarks of Advanced Micro Devices, Inc. Intel and Arc are trademarks of Intel Corporation. Microsoft, Windows, and Direct3D are trademarks of the Microsoft group of companies. Apple and macOS are trademarks of Apple Inc. Google, Android, and Google Play are trademarks of Google LLC. LineageOS is a trademark of LineageOS. Ubuntu is a trademark of Canonical Ltd. Linux is the registered trademark of Linus Torvalds. Vulkan and OpenGL ES are trademarks of the Khronos Group Inc. Guesthouse is a RUXN LLC project and is not made, endorsed, or supported by any of those organizations.</sub>
