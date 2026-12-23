# Linux graphics driver for the Mac host

This is the Linux guest's driver for the Mac host's graphics device, and the package the Mac app installs it with in an Ubuntu guest. With it, Ubuntu on a Mac draws on the Mac's GPU: weston, GNOME or KDE Plasma, GL through Zink, and Vulkan. It's s3k000's work.

## What you should know

- The device is Kosmodrom's: a PCI function (1af4:10f1) the Mac app's QEMU gives the machine, behind which the Mac's graphics process draws on Metal. `docs/mac-host.md` describes the host's side.
- It's early. It has been tried on one Mac, with Ubuntu 26.04 for arm64 on its own kernel (7.0), and with Debian 13 for arm64 on the kernel of trixie-backports (7.3).

## What's here

| Path | What | Licence |
|---|---|---|
| `driver/` | The kernel module `pvg`: the PCI device, a display through KMS, its surfaces, and Kosmodrom's part in the kernel (`pvg_kosm*.c`, below) | GPL-2.0, as a Linux kernel module |
| `uapi/pvg_drm.h` | What a program includes to reach the driver: a surface as a buffer object, and what the driver can do | MIT |
| `driver/kosm_protocol.h`, `uapi/kosm_drm.h` | Kosmodrom's records and its calls for programs. Both are copies of Mesa's `src/kosmickrisp/bridge/remote/` files of the same names, byte for byte | MIT |
| `vdec/` | The VA-API driver `kosm_drv_video.so`: hardware video for browsers and players, decoded by the Mac. `make check` tests its streams with no VM | MIT |
| `package/` | The Ubuntu package: DKMS, our Mesa's place beside Ubuntu's, the desktops, `install.sh`, and the scripts that make it | GPL-2.0-or-later, apart from `build-mesa.sh`, `vm-mesa.sh` and `drirc/` (MIT) |

Each file's SPDX line says its licence, and [LICENSE](LICENSE) says it per folder.

## Building the module

It builds out of tree against a kernel's headers. On Ubuntu 26.04 for arm64, from this folder:

```sh
sudo apt install build-essential linux-headers-$(uname -r)
make -C /lib/modules/$(uname -r)/build M=$PWD/driver modules
sudo insmod driver/pvg.ko
```

It only does anything in a Mac host's guest, where the device is. The CI job in `.github/workflows/linux-pvg.yml` builds it this way against Ubuntu 26.04's headers, and once through DKMS, on every change here.

In a guest the package does it with DKMS instead, which builds the module again for every kernel Ubuntu installs, so a kernel update needs nothing from Guesthouse. `package/dkms/dkms.conf` is that setup; the sources go in `/usr/src/pvg-VERSION` with `driver/` and `uapi/` side by side, as here.

## What the driver says of itself

The module has a folder in debugfs, `/sys/kernel/debug/pvg/0000:00:05.0/` (the device's PCI address), readable by root. Beside `counts`, how flips ended and frames were shown, and `kosm`, Kosmodrom's state and counts, two files are for reading a running guest, by a person or a script. They are plain text with stable names; a value is a number without a unit (bytes, milliseconds as the name says) or one word, so a line splits on spaces. A time is the kernel log's clock in seconds, as `dmesg` shows it, so the two lie beside the log. A name gets new keys or columns at the end only.

`info` is one `name: value` a line: the package's `version` and `source`, the start of a SHA-256 of the sources the module was built from, which tells one build from another; the interface's version for programs (`uapi`); how many `events` there were and how many are kept; and the device's state: its interrupt `vectors`, `kms`, `firmware`, its `modes`, the host's `preferred` mode, the mode `shown`, and whether the `connector` is `there` or `gone`.
`events` has a head line, then the last 512 notable things, oldest first: `seq time pid comm code name a b c`. `seq` counts every event from the driver's start, so a gap at the front says how many were let go. `pid` and `comm` are the process it happened in (`0 -` in the interrupt handler; a worker of the kernel's has its own name). `code` is `E` and two digits and `name` its word, both stable; `a`, `b` and `c` are numbers whose meaning the code says. The codes are in `driver/pvg_events.h` with a line each: a mode set or not set, no memory for a picture, a probe that failed and at what. Not every flip. A fault's line in the kernel's log carries the same code and name, `pvg 0000:00:05.0: E60 mode-not-set: ...`, written by the same call, so `journalctl -k | grep ' E60 '` finds what `events` has. A code that can come in a storm goes to the log as the kernel's ratelimit lets it, and its event with it.

```sh
sudo cat /sys/kernel/debug/pvg/*/info
sudo awk '$6 == "mode-not-set"' /sys/kernel/debug/pvg/*/events
```

## Flips and adaptive sync

The device has no vblank: it shows a frame when it is told of one and then says so. Four module parameters decide when a page flip's event goes out; `modinfo pvg` lists them, and all but `vrr` can be written in `/sys/module/pvg/parameters/` while the driver runs.

| Parameter | Default | What |
|---|---|---|
| `flip` | `2` | `0` the vblank timer alone, `1` the device's word that the frame is shown, `2` that word and then the timer's next tick. With `2` a frame counts as taken at the first tick after the device was told of it, so a word that comes after that tick ends the flip at once |
| `flip_grace_us` | `1500` | With `flip=2`, a commit at most this many microseconds (and a quarter period) after a tick no flip has used is taken at that tick. `0` turns it off |
| `vrr` | `1` | The connector offers adaptive sync (`vrr_capable`). While the compositor sets `VRR_ENABLED` on the CRTC a flip ends at the device's word, never sooner than one frame time of the mode after the last one. Read once, at load: `pvg.vrr=0` on the kernel's command line turns it off (the initramfs loads the driver, so a line in `/etc/modprobe.d` needs the initramfs made again) |
| `vrr_floor` | `1` | With adaptive sync, a flip that comes sooner than one frame time after the last is held to exactly that time and its event stamped with it. `0` holds it to the timer's next tick instead |

Nothing changes until a compositor turns adaptive sync on. KDE Plasma does so for a program in full screen when System Settings, Display, Adaptive sync is Automatic, and for everything when it is Always; `guesthouse-plasma` writes Never for a new account, so there it is that setting's choice. GNOME does only with its experimental `variable-refresh-rate` feature. The `flips:` and `flips.vrr:` lines of debugfs' `counts` say how flips ended.

## Kosmodrom

Kosmodrom is how Vulkan reaches the Mac's GPU. A program's KosmicKrisp, built with Mesa's `-Dkosmickrisp-bridge=kosm`, writes its work as records into memory it shares with the Mac's graphics process, which replays them on Metal; Mesa's `src/kosmickrisp/bridge/remote/PROTOCOL.md` describes them. Every program takes it (below), and the display goes through it too: every frame, the cursor, and the mode list, which is read from Kosmodrom's kernel block.

The device's BAR 4 has a doorbell page and a page of registers, and of its four interrupts the third is Kosmodrom's. At probe the driver hands the graphics process two pages and waits up to two seconds for its answer; with a process of another major version of the protocol, or none, the probe fails and the machine has no card of this driver's. The calls in `uapi/kosm_drm.h` then give a program a context, regions of guest memory (in pieces of whatever pages are free when the graphics process speaks protocol 1.5; contiguous and from CMA for an older one, which is why such a guest wants `cma=` on its kernel's command line), waits and fences. debugfs' `kosm` says whether it is up and counts what it did. The function's sysfs file `kosm` (`/sys/bus/pci/drivers/pvg/*/kosm`), which anyone may read, says `up` while a program can use it, `gone` once the graphics process has gone (until the next boot) and `off` while there is none; the package's `guesthouse-kosm` reads it.

### Which programs use it

Every program does. Kosmodrom is the one way a program's Vulkan, and its GL over Zink, reaches the Mac's GPU. `/etc/guesthouse/graphics.conf` (from `pvg-mesa`) can take single programs off it:

```
default = kosm
some-tool = software
/home/*/tools/* = software
```

`default` is for every program no line names; `NAME` is a program's file name and `/PATH` its path (both as shell patterns); the first line that names a program wins. `kosm` is Kosmodrom, `software` gives the program no GPU of the Mac's. The word `pvg`, in an older file or from an older Mac app, means `kosm`. The Vulkan driver file in the loader's folders, `/usr/share/vulkan/icd.d/pvg_kosmickrisp_icd.aarch64.json`, names no driver but `/usr/lib/pvg-mesa/libvulkan_route.so`, which at a program's first Vulkan call reads the file, loads Kosmodrom's driver and gives the loader that driver's own entry points. Each program so sees one GPU, and Zink takes that one. It holds for programs with capabilities, whose loader ignores `VK_DRIVER_FILES` (KWin has `cap_sys_nice`). A program sent to Kosmodrom while it is not up (the function's sysfs file `kosm` says other than `up`), or without `kosm-mesa`, gets no driver: it finds no GPU and draws in software, with a software Vulkan driver of the system's own if one is installed or without Vulkan, and the journal has one line with the program's name (`guesthouse graphics: PROGRAM has no GPU, Kosmodrom is not up: it draws in software`). At a boot without Kosmodrom `guesthouse-graphics.service` also takes our Mesa's GL out of glvnd's sight for that boot (`/usr/lib/pvg-mesa/egl-vendor software`), so that the system's Mesa draws GL, the desktop's too, in software, and says so in the journal. A new program follows a changed file at once; KWin and Xwayland at their next session. `GUESTHOUSE_GRAPHICS=kosm` or `software` overrides the file for one program (not for one with capabilities), and `GUESTHOUSE_GRAPHICS_DEBUG=1` prints the choice and why. The Mac app sets the `default` line at boot through QEMU's fw_cfg entry `opt/com.ruxn.guesthouse/graphics` (`guesthouse-graphics.service` runs `/usr/lib/pvg-mesa/graphics-from-mac` before anyone signs in); without the entry the file stays as it is.

An x86-64 program under FEX, Steam and its web helper and a Steam game among them, gets Kosmodrom's driver built for x86-64: `/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so`, with its driver file `kosmickrisp_mesa_icd.x86_64.json` beside the aarch64 one in `/opt/kosm-mesa/share/vulkan/icd.d`. `/usr/lib/kosm-mesa/fex on` (the package runs it) writes FEX's system-wide configuration, `/usr/share/fex-emu/Config.json`, which puts `VK_DRIVER_FILES` naming both files (and not their folder, as Steam's container, pressure-vessel, opens each entry as a file) into the environment of every program FEX starts, so the program's own x86-64 Vulkan loader finds the driver, and the x86-64 Mesa of FEX's rootfs draws GL over it with Zink. No launcher and no game needs a word of its own, a program installed later goes there as well, and it holds in Steam's container (pressure-vessel hands the variable on). A program of this machine's own that such a program starts inherits the variable and finds the aarch64 file in the list; each loader passes over the other architecture's file. FEX's Vulkan thunk is not the rule: with it an x86-64 program on Wayland falls at once and Steam's window never comes. A single program may still have it through a FEX AppConfig of its own whose `HostEnv` names `VK_DRIVER_FILES=/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json`; the router, which such a program reaches when its `HostEnv` names the loader's file instead, knows it by the program FEX runs, not by FEX, and reads `graphics.conf` at `/run/interpreter-host/etc` in Steam's container. The package scripts build the x86-64 library on Fedora: `vm-mesa.sh` cross-builds the same Mesa commit with clang and lld against a sysroot of Fedora's x86-64 packages, which `vm-packages.sh` puts in `/opt/pvg-x86-root` with no scriptlet run, and meson's checks run through `qemu-x86_64-static`. The library needs what the aarch64 one links (glibc 2.38 or newer, libdrm, Wayland, xcb and X11, libstdc++) from the x86-64 rootfs, and no SPIRV-Tools. Debian's and Ubuntu's packages have no x86-64 library yet (`vm-mesa.sh` says so in one line), and there such programs find no GPU. `PVG_KOSM_X86=FILE` hands `make-package.sh` or `build-here.sh` one built elsewhere from the same commit instead; then nothing is cross-built. There is no 32-bit build; a 32-bit x86 program draws in software.

`guesthouse-kosm`, from `kosm-mesa`, starts one program on Kosmodrom whatever the file says (a program `graphics.conf` sends to `software`, say):

```sh
guesthouse-kosm vkcube
```

In Steam, a game's launch options `guesthouse-kosm %command%` do the same. Kosmodrom's own Vulkan driver file is `/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json`, in none of the folders the Vulkan loader looks in. `guesthouse-kosm` reads the function's sysfs file `kosm`; when it says `up`, the program gets `VK_DRIVER_FILES` naming Kosmodrom's driver file (and its x86-64 driver file beside it when installed), and sees one GPU, Kosmodrom's. When it says anything else (the helper has gone), the program starts as it would without it. Setting `VK_DRIVER_FILES` to that file by hand does the same without the check: with no Kosmodrom up such a program finds no GPU. For an x86-64 program that draws through FEX's Vulkan thunk, whose loader reads FEX's host environment, `guesthouse-kosm` sets `FEX_HOSTENV` to the same `VK_DRIVER_FILES`, both files where both are installed, which FEX takes over a `HostEnv` of an AppConfig.

Chromium gets `--use-angle=vulkan` when it runs on Kosmodrom. GL over Zink offers only GL 2.1 and GLES 2.0, so Chromium's own GL path finds no GLES 3 and draws everything in software; with ANGLE over Vulkan it draws its canvases, WebGL 2.0 and video on the Mac's GPU, on X11 and Wayland alike. `/usr/lib/kosm-mesa/chromium-flags` decides as `libvulkan_route.so` would for Chromium's program (`GUESTHOUSE_GRAPHICS`, then `graphics.conf`, and only while Kosmodrom is up) and adds the flag to `CHROMIUM_FLAGS`; without Kosmodrom nothing changes, and a `--use-angle=` of one's own is left alone. Chromium's start script reads it through a line in `/etc/chromium/chromium.conf` on Fedora (also when Chromium is installed after `kosm-mesa`; `CHROMIUM_USER_FLAGS` in the environment replaces it there, as it replaces that file's flags) and through `/etc/chromium.d/guesthouse-kosm` on Debian. `/usr/lib/kosm-mesa/chromium off` takes the line away, `on` puts it back. Ubuntu's Chromium is a snap, which reads neither, and Google Chrome's start script reads no such file.

With a graphics process that speaks Kosmodrom's protocol 1.5, a program's regions and its context block are made of whatever pages the guest has free: runs of 2 MiB where there are such, down to 16 KiB, which the Mac's side shows to Metal as one range. They need no reservation, and they go back to the guest when the program frees them or ends. The module's `kosm_pieces` (2 by default; 1: regions only; 0: contiguous memory as below) may be changed while the driver runs and holds for what is made after; debugfs' `kosm` says how much memory is in pieces, and for each context what it holds. Counter-Strike 2 holds about 1.4 GiB of regions that way (1.2 GiB of memory a program can map, 0.2 GiB of command streams) and runs with no `cma=` at all.

For an older graphics process, Kosmodrom's regions come from CMA, so `kosm-mesa` puts `cma=` on the kernel's command line, from the next boot on: 2816 MiB with 8 GiB of guest memory or more, a quarter of the memory with less. Counter-Strike 2 with the desktop on Kosmodrom holds about 2.1 GB of regions (of 64 MiB, which it keeps) and runs out with 2 GiB; with too little CMA a program's allocations fail as out of device memory. 2816 MiB is about the most there is: the kernel puts CMA below 4 GiB, and the Mac's guests have their memory from 1 GiB on. When CMA refuses a region for a moment, though it has room (pages that cannot move just then, under memory pressure), the driver tries again for up to two seconds. A program's regions end with the program, also when a child it forked without exec still has the device open. The kernel lends CMA to movable pages while no region needs it. On Fedora the boot entries are changed with `grubby` (and `/etc/kernel/cmdline` where there is one), on Debian and Ubuntu by `/etc/default/grub.d/90-kosm-mesa.cfg` and `update-grub`. A `cma=` that was there before is left as it is; removing the package takes away only its own. `/usr/lib/kosm-mesa/cma on` sizes it again after the guest's memory changed.

### The Kosmodrom window

`guesthouse-kosm-panel`, in the app menu as Kosmodrom (and from a shell by that name), is a small window in `kosm-mesa`, drawn with GPUI in the look of the Guesthouse app: `guest/linux/kosm-panel`, built from `shared/ui`'s pieces, with the desktop's light or dark and its titlebar buttons where the desktop has them. It shows whether Kosmodrom is up, gone or off (the function's sysfs file `kosm`), the graphics device, the driver package's version (`/var/lib/guesthouse/driver-version`), whether the x86-64 driver is there, whether FEX is, and what FEX's rule says. It changes the lines of `/etc/guesthouse/graphics.conf`, `default` among them; FEX's rule, as `/usr/lib/kosm-mesa/fex on|off` does; and, for one program, FEX's Vulkan thunk: the program's `~/.fex-emu/AppConfig/NAME.json` gets a `ThunkConfig` that names `~/.fex-emu/guesthouse-vulkan-thunk.json` and a `HostEnv` with `VK_DRIVER_FILES` naming the aarch64 driver file. A file of that name it did not write is left alone. Under Plasma it also switches `guesthouse-steam-quiet`.

The window never runs as root. What needs root goes through `/usr/libexec/guesthouse/kosm-panel-helper graphics|fex on|off` under `pkexec`, with the polkit action `com.ruxn.guesthouse.kosm-panel` (administrator's password, kept for a few minutes). The helper checks every line it is given and refuses the whole file, saying which line and why, when one is not a comment or `NAME = kosm|software`.

The window draws with Vulkan, as every GPUI window does: on Kosmodrom while it is up, and on the system's software driver otherwise, which is why `kosm-mesa` depends on `mesa-vulkan-drivers`. That driver changes no program's route: the loader lists the Mac's GPU before a software one, and a program sent to `software`, or started while Kosmodrom is not up, finds the software driver alone, as it did on a system that had it already. Where no window can open (no display, or no Vulkan device at all) the program prints the status page as text, says why on stderr and exits with 1. Its text fields take what the keys say; no input method composes in them.

## Secure Boot

The module isn't signed. The Mac app's machines have no Secure Boot (QEMU's firmware there has none), so Linux loads it and notes that it taints the kernel. With Secure Boot on, Ubuntu's kernel would refuse it until DKMS's own key is enrolled with `mokutil`, which needs someone at the firmware's screen.

## The package

The app fetches the package by its manifest from `files.ruxn.com/p/guesthouse-linux-driver/`, a project of its own on the file site, puts it on a small disk labelled `RUXN`, and a service in the installed system runs `install.sh` from it once for each version. The folder holds:

| File | What |
|---|---|
| `install.sh` | Installs the packages below with what they need from Ubuntu's archive, after checking each file against the manifest |
| `pvg-dkms_V_all.deb` | The sources for DKMS of the module and of the Mac app's bus (`guest/drivers/linux-kosm-bus`: `kosm_bus`, `kosm_stream`, `kosm_audio`), loaded at every start, and the udev rule for the bus's channels. The bus carries sound, the clipboard, video decoding and the guest helper. Its input, files and network modules are not in the package |
| `pvg-mesa_V_arm64.deb` | Our Mesa in `/opt/pvg-mesa` (GL over Zink, EGL, GLX, GBM; no Vulkan driver of its own), used on the pvg device only. Ubuntu's Mesa stays and serves everything else. Also `/etc/guesthouse/graphics.conf` and the library that gives each program's Vulkan Kosmodrom's driver by it |
| `kosm-mesa_V_arm64.deb` | Kosmodrom's Vulkan driver in `/opt/kosm-mesa`, every program's, with FEX's rule for the programs FEX runs (and Fedora's with the driver's x86-64 build for them), `cma=` on the kernel's command line (below), the Kosmodrom window, and the VA-API driver `kosm_drv_video.so` with the link `pvg_drv_video.so`, by which libva finds it for the card (in `/usr/lib/aarch64-linux-gnu/dri`, Fedora's in `/usr/lib64/dri`). It is in this package because its frames need the Vulkan driver of the same build |
| `guesthouse-desktop_V_all.deb` | weston on the pvg device at boot, at the scale and with the keyboard layout the app gives |
| `guesthouse-gnome_V_all.deb`, `guesthouse-plasma_V_all.deb` | Ubuntu's GNOME or KDE Plasma in weston's place, when the install asked for one |
| `guesthouse-linux-driver-latest.json` | `{"version": V, "files": [{"name": "guesthouse-linux-driver-V-FILE", "as": FILE, "sha256": HEX}], "signature": HEX}` |

The app takes the package only when the manifest carries the release key's signature of its fields (RELEASING.md, "The release key"), which `linux-package.yml` adds as it publishes it, and checks every file against that SHA-256 before it puts it on the disk. `install.sh` comes on the same disk, so its own check against the manifest is of the disk, not of where the package came from.

`install.sh` runs as root, with the network. On the serial port it says exactly `guesthouse: driver installed`, or `guesthouse: driver failed CODE`, where CODE is `root`, `system`, `files`, `network`, `headers`, `packages`, `module` or `account` (its header says what each means). Its log is `/var/log/guesthouse/driver-install.log`.

Each `.deb` has its copyright file in `/usr/share/doc/PACKAGE/copyright`. `pvg-mesa`'s and `kosm-mesa`'s carry Mesa's licence page and every licence text of Mesa's `licenses/` folder, from the commit each was built from.

The version is in `package/version.txt`. In that project each file is published as `guesthouse-linux-driver-V-FILE`, once, and the manifest last; a new version is a new `version.txt`.

### Kosmodrom command buffers

In the pinned Mesa source, the generated Vulkan dispatch code and the driver must agree on
the command-buffer layout. A primary buffer recorded with `ONE_TIME_SUBMIT` skips the replay copy.

For a Linux comparison, launch the same Vulkan program in a new process with
`KK_KOSM_PRIMARY_REPLAY=false`. This also skips the extra guest queue for reusable primary
buffers. The Mac replays their remote streams. Secondary buffers always keep their queue.
Unset the variable or set it to `true` for the default behavior. The option only affects
Linux Kosmodrom clients and must be set before the process starts.

### Building it

`package/build-here.sh` makes the folder on Ubuntu 26.04 for arm64 itself, a machine, a runner or a container, with no VM. As root:

```sh
PVG_HEADERS=linux-headers-generic sh guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/build-here.sh $PWD target/linux-pvg/package
```

That's what `.github/workflows/linux-package.yml` runs, and on a push to main it publishes the result. In a container the headers are `linux-headers-generic`, since the container runs another kernel; on a real Ubuntu leave `PVG_HEADERS` out.

The Kosmodrom window is a Rust program, so the package is built where cargo is: `package/vm-panel.sh` builds `guesthouse-kosm-panel` from this repo with the versions `Cargo.lock` names (cargo fetches the crates), for the libraries of the system it runs on, and strips it; `kosm-mesa` carries it. `build-here.sh` runs it on the tree it is given, and `make-package.sh` in the build VM, on the repo at the driver's commit. The workspace takes Rust 1.88 or newer. Fedora's own is new enough; Debian 13's is 1.85, so on Debian and Ubuntu `vm-packages.sh` installs `rustup`, and `vm-panel.sh` takes its stable toolchain into the builder's home the first time. `PVG_KOSM_PANEL=FILE` hands `make-package.sh` or `build-here.sh` a program built elsewhere for the same system instead; then cargo builds none. A package is not made without the window.

`package/make-package.sh` makes the same folder on a Mac, in an Ubuntu 26.04 arm64 VM started by the QEMU that `qemu/mac/build.sh` builds:

```sh
PVG_IMAGE=ubuntu-26.04-server-cloudimg-arm64.img sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 900
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh sudo sh -s < guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/package
```

For a Debian 13 guest the package is made the same way on Debian's own generic arm64 cloud image (`debian-13-generic-arm64.qcow2` from cloud.debian.org) as the build VM, in a VM folder of its own; `vm.sh` notes which system the VM is, and `make-package.sh` keeps that Mesa apart (`target/linux-pvg/mesa-debian-13`). Debian 13's own kernel, 6.12, is too old for the module, so the VM needs the kernel of trixie-backports (7.3), as the guest gets it:

```sh
export PVG_VM=$PWD/target/linux-pvg/vm-debian PVG_VM_PORT=22641
PVG_IMAGE=debian-13-generic-arm64.qcow2 sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 900
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo PVG_HEADERS=linux-headers-arm64/trixie-backports sh -s' < guest/drivers/linux-pvg/package/vm-packages.sh
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo DEBIAN_FRONTEND=noninteractive apt-get -y install linux-image-arm64/trixie-backports'
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/package-debian
```

Its `install.sh` takes Debian 13 alone, its GNOME is Debian's (`gnome/control.debian`), and DKMS builds the module only for kernels from 7.0 on. The Mac app fetches it from a project of its own on the file site (`driver::LINUX_DEBIAN`), which `.github/workflows/linux-package.yml` publishes from a Debian 13 container, with trixie-backports added for the kernel headers.

For a Fedora 45 guest (aarch64) the package is `.rpm` files, made the same way on Fedora's `Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2` (from dl.fedoraproject.org, checked against `Fedora-Cloud-45-1.4-aarch64-CHECKSUM`). When the VM is Fedora, `make-package.sh` makes the packages with `vm-rpms.sh` instead of `vm-debs.sh`: the same six, with the same files and scriptlets, in Fedora's places (`/usr/lib64/gbm`, `/etc/gdm/custom.conf`), with Requires from `*/control.fedora` and the libraries our Mesa links found by rpmbuild. QEMU's socket paths must stay under 104 bytes, so the VM folder is reached by a short link:

```sh
ln -sfn $PWD/target/linux-pvg/fedora/vm /tmp/ghfed
export PVG_VM=/tmp/ghfed PVG_VM_PORT=22651
PVG_IMAGE=Fedora-Cloud-Base-Generic-45-1.4.aarch64.qcow2 sh guest/drivers/linux-pvg/package/vm.sh $PWD make
sh guest/drivers/linux-pvg/package/vm.sh $PWD start 3600
sh guest/drivers/linux-pvg/package/vm.sh $PWD ssh 'sudo sh -s' < guest/drivers/linux-pvg/package/vm-packages.sh
PVG_VM_UP=yes sh guest/drivers/linux-pvg/package/make-package.sh $PWD target/linux-pvg/fedora/pkg
sh guest/drivers/linux-pvg/package/vm.sh $PWD stop
```

Mesa is built with Fedora's GCC 16, which takes a `-Wnonnull` in Mesa's `src/air` for an error, so `make-package.sh` passes `-Wno-error=nonnull` there; it links no LLVM (mesa_clc is built with Fedora's LLVM 23). dkms brings `kernel-devel-matched` and with it Fedora's newest kernel, so DKMS builds the module for the running kernel and that one (7.2 and 7.3 were tried). dconf owns Fedora's `/etc/dconf/profile/user`, so `guesthouse-gnome` adds its database to that file instead of shipping one. The packages are unsigned: dnf installs them as local files (`install.sh` checks them against the manifest first), but plain `rpm -i` refuses them unless given `--nosignature`.

The Mac app fetches it from a project of its own on the file site (`driver::LINUX_FEDORA`), which `.github/workflows/linux-package.yml` publishes from a `fedora:45` container with no VM: `build-here.sh` takes Fedora 45 and runs `vm-mesa.sh` and `vm-rpms.sh` as the VM does, with `PVG_HEADERS=kernel-devel`. It checks the module by having dnf install `pvg-dkms` and DKMS build it against `kernel-devel`'s newest tree. A container has no kernel in `/lib/modules`, so the check gives that tree the `build` link a kernel package would make.

Both fetch our Mesa at the commit `package/lib.sh` pins, Kosmodrom's at the commit `mac/build-kosm-host.sh` pins (with the same verified patches for the guest library and the Mac's `libkosm_host.dylib`), and wayland-protocols 1.50 at the sum Mesa's own wrap file names, and check all three. `PVG_MESA_TREE` (and `PVG_MESA_COMMIT`) builds from a Mesa tree of your own instead, `PVG_KOSM_TREE` (and `PVG_KOSM_COMMIT`) Kosmodrom's. Nothing in the package is signed and it holds no key.

### Our Mesa

GL is Zink over Kosmodrom's Vulkan driver. That's s3k000's branch of Mesa in [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa). `vm-mesa.sh` builds it for the package: Zink with EGL, GLX and GBM and no Vulkan driver, no LLVM linked, through glvnd under the vendor name `pvg`, every library with the run path `/opt/pvg-mesa/lib`. EGL finds the vendor through glvnd's vendor file; GLX through `libGLX_pvg.so.0` in the system's library folder, which the Plasma and GNOME sessions ask for by name (`__GLX_VENDOR_LIBRARY_NAME=pvg`), because Xwayland names `mesa` to every client. Both lead to `/run/pvg-mesa`, which `egl-vendor` fills only while a card of the pvg driver is there; otherwise glvnd takes the system's Mesa.
