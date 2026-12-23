# Third-party pieces

Everything in this repo is under the RUXN Personal Use License 1.1 ([LICENSE](LICENSE)), apart from what's listed here and in `REUSE.toml`.

- `shared/answers/data/windows-zones.txt` comes from Unicode's CLDR, under the [Unicode License v3](https://www.unicode.org/license.txt).
- The card names in `linux/app-core/src/setup/cards.rs` come from the PCI ID repository's `pci.ids`, under the 3-clause BSD licence.
- `guest/drivers/windows-display/` is a fork of [zako-vdd](https://github.com/qiin2333/zako-vdd), and the folder, my part included, is under the MIT licence in its own `LICENSE` file, apart from what's left of Microsoft's [indirect display sample](https://github.com/microsoft/Windows-driver-samples/tree/main/video/IndirectDisplay), which the driver started from. That stays under the Microsoft Public License, in `LICENSE-MS-PL` in the same folder. The Windows installer carries a build of it in `guest\display-driver\`, with both licences beside it, and the service installs it in each Windows guest.
- The tables and class numbers in the NVIDIA backend come from NVIDIA's open GPU kernel modules, under the MIT licence. Its notice is below.
- The function numbers, the layout of `NV_LOGICAL_GPU_DATA` and the status code in the Windows guest's NVAPI wrapper, `guest/nvapi-shim/`, come from NVIDIA's [NVAPI SDK](https://github.com/NVIDIA/nvapi) (`nvapi_interface.h`, `nvapi.h` and `nvapi_lite_common.h`), under the MIT licence. Its notice is below.
- The tables in the `nvfwd` device in `qemu/qemu-gpupv.patch` (`nv_tables.h`, `nv_tables_extra.h`, `fd_controls.h`, `class_tables.h`, `uvm_tables.h`), and `guest/linux/guest/fd_controls.h` and `guest/linux/guest/nv_tables_extra.h`, are made from those same modules, and each carries that notice. The offsets in `rm_layout.h` and `rusd.c` are from their public headers. Most of the numbers in `guest/linux/allow.txt` are from those headers too.
- The Time Synchronization channel in `qemu/qemu-gpupv.patch` follows Linux's `hv_util.c`. Its instance ID and message layout come from Microsoft's [OpenVMM](https://github.com/microsoft/openvmm), under the MIT licence.
- The DMA engine's copy packet in `linux/backend-amd/src/sdma_copy.rs` follows the one in Mesa's `src/amd/common/ac_cmdbuf_sdma.c`, under the MIT licence.
- The commands that close an encode session in `linux/backend-amd/src/video_close.rs`, and the packet numbers a session is read by there, follow Mesa's `src/gallium/drivers/radeonsi/radeon_vcn_enc_1_2.c`, `src/amd/common/ac_vcn.h` and `src/amd/common/ac_vcn_enc.h`, under the MIT licence.
- The xe query numbers and layouts in `linux/backend-intel/src/ioctl.rs` and `xe_query.rs` come from Linux's `include/uapi/drm/xe_drm.h`, under the MIT licence. The hwconfig key numbers in `linux/backend-intel/src/hwconfig.rs` come from Mesa's `src/intel/dev/intel_hwconfig_types.h`, under the MIT licence.
- The PIPE_CONTROL fields in `linux/backend-intel/src/work/a380.rs` and its tests follow Intel's [Xe HPG command definitions](https://github.com/intel/compute-runtime/blob/master/shared/source/generated/xe_hpg_core/hw_cmds_generated_xe_hpg_core.inl) in compute-runtime, under the MIT licence. Its notice is below.
- The platform numbers in `linux/backend-intel/src/generation.rs` and `protocol/`, the names of the fields they fill, the node numbering in `protocol/nodes.rs` (gmmlib's `UmKmEnum.h`) and the order of the GPU address partition in `protocol/partition.rs` (compute-runtime's `sharedata_wrapper.h`) come from Intel's [gmmlib](https://github.com/intel/gmmlib) and [compute-runtime](https://github.com/intel/compute-runtime), under the MIT licence. Their notice is below. The structure of the slice arrays in `protocol/shape.rs` follows gmmlib's `gtsysinfo.h` and the reader in compute-runtime's `wddm.cpp`, and the choice of feature flags in `protocol/record.rs` follows compute-runtime's Lunar Lake table (`hw_info_lnl.cpp`) and its default table (`hw_info.cpp`), under the same licence.
- A release comes with Microsoft's installer of [OpenSSH for Windows](https://github.com/PowerShell/Win32-OpenSSH), as Microsoft publishes it, which goes into a Windows guest whose SSH is on. It isn't in this repo. OpenSSH is under a BSD licence, and the installer carries its licence and the notices of what it's built with, and puts them beside the programs in the guest.
- A release also comes with virtio-win's network driver (NetKVM) and disk driver (viostor) from the same ISO, signed for Windows: `netkvm.inf`, `netkvm.sys`, `netkvm.cat` and `netkvmp.exe` from `NetKVM/w11/amd64/`, and `viostor.inf`, `viostor.sys` and `viostor.cat` from `viostor/w11/amd64/`, with the same licence. A Windows guest gets them through the agent, and its network card and disk then move to virtio.
- A release's QEMU comes with [virglrenderer](https://gitlab.freedesktop.org/virgl/virglrenderer), built from upstream's source with `qemu/virglrenderer-xe.patch` on it, under the MIT licence. It isn't in this repo, and its source is in the release's bundled source, with its licence.
- `qemu/virglrenderer-xe.patch`, and the two patches for Mesa in `guest/linux/setup/guest/amd/xe/`, which a Linux guest on an Intel card applies to its distro's Mesa as it builds it, come from cmspam's [xe-native-context-enablement](https://github.com/cmspam/xe-native-context-enablement) at commit 2294759572, under the MIT licence, as the files they add say. Each patch's first lines say what was changed here: one hunk left out of virglrenderer's, and two hunks of Mesa's fitted to Mesa 26.2.
- What a Windows host does through HCS, in `windows/hcs/` and `windows/host/src/machine.rs`, follows James Stringer's [App Sandbox](https://github.com/jamesstringer90/appsandbox), under the MIT licence: the machine document a UEFI Windows guest needs to start with only Virtual Machine Platform (its Secure Boot template, its state files, its TPM, and the screen HCS won't start without), giving the GPU only once the machine runs and by its partition adapter's path, finding each card and its driver's folder through SetupAPI, the guest's host driver store taking that folder under its own name, the ICS network and its endpoint, and the sector sizes of a new VHDX. A Linux guest's Secure Boot left off and its serial port, the two places Ubuntu's GRUB looks for its menu on a UEFI disk, and the host's `lxss\lib` becoming the guest's `/usr/lib/wsl/lib`, in `windows/host/src/windows/linux.rs` and `guest/linux/`, follow it too. None of its code is copied, as it's C and this is Rust, but those choices are its. The NVAPI wrapper in `guest/nvapi-shim/` follows its `tools/nvidia/nvapi_shim.c` in what it does: forwarding NVAPI's `nvapi_QueryInterface` to NVIDIA's DLL and answering `NvAPI_GPU_GetLogicalGpuInfo` and `NvAPI_GPU_GetAdapterIdFromPhysicalGpu` with one physical GPU and the guest adapter's LUID. It is written fresh, in Rust. The Windows app's console, `windows/app/src/console.rs`, is ported from its `src/backend_win/vm_display.c`: Windows' Remote Desktop control hosted through ATL, RdpBase's named-pipe connector and its context with their GUIDs and method tables, the callbacks that hand the pipe's connection to the control, the control's settings, and its waits, checks and rebuilds. The control's event numbers there were wrong, and here are those the control's type information gives a program that hosts it, by name. Its authentication level is set where the control keeps it, in its advanced settings, as appsandbox's went to the control, which has no such property. Its notice is below.
- `windows/host/guest/linux/dxgkrnl/guesthouse-compat.h` holds the two VMBus channel GUIDs of GPU-PV as Microsoft's [WSL kernel](https://github.com/microsoft/WSL2-Linux-Kernel) defines them in `include/linux/hyperv.h`, under the GPL 2. The global one is also what a WSL guest on this PC lists. The guest fetches `dxgkrnl`'s own source from that repository when it builds it, and none of it is in this repo. The build's flags, `vmalloc.h` included in every file and `_MAIN_KERNEL_` defined, follow what [dxgkrnl-dkms](https://github.com/staralt/dxgkrnl-dkms) found a stock kernel needs, under the GPL 2. None of its files are copied.
- The Windows installer (`scripts/windows-setup.ps1`) carries [remoteman](https://github.com/ruxnlabs/remoteman), also RUXN LLC's, under the GNU General Public License, version 3 or later (releases before 0.1.3: MIT), at the version `shared/remote-view/remoteman.json` pins, as remoteman releases it: its host's installer as `screen\remoteman-host-setup.exe`, which the service runs in each Windows guest, and its Windows viewer, its zip unpacked, in `viewer\`, with remoteman's `LICENSE` beside `remoteman.exe`. The end of the installed copy of this file names the version and the files. The host's installer carries remoteman's display driver, which, like `guest/drivers/windows-display/`, is a fork of [zako-vdd](https://github.com/qiin2333/zako-vdd) under the MIT licence, apart from what's left of Microsoft's indirect display sample under the Microsoft Public License, and it installs both licences with the driver in the guest. None of remoteman is in this repo.
- remoteman's viewer, in `viewer\`, comes with [FFmpeg](https://ffmpeg.org)'s libraries as DLLs beside it (`avcodec`, `avutil` and `swresample`), unchanged: an LGPL shared build, under the GNU Lesser General Public License version 3 or later. The viewer's zip carries FFmpeg's LGPL text and a notice of the build and where its source is, which the installer puts in `viewer\` with the DLLs, and the installer adds `GPL-3.0.txt` (`windows/installer/GPL-3.0.txt` here), the GPL 3 the LGPL 3 builds on, to the install folder. The DLLs can be replaced with another build of the same FFmpeg version. None of FFmpeg is in this repo.
- The Windows installer carries [WinFsp](https://github.com/winfsp/winfsp) (WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos), at the version `windows/winfsp.json` pins, as its project releases it, its MSI installer unmodified, as `guest\winfsp.msi`, with WinFsp's licence as `guest\WinFsp-License.txt` (`windows/installer/WinFsp-License.txt` here). The service gives both to a Windows guest that has a shared folder, which installs WinFsp (only its core feature) and mounts the folder as a drive with Guesthouse's own program, `guesthouse-guest-share.exe`. WinFsp is under the GNU General Public License, version 3, and is passed on under the GPLv3's own terms. Its author's exception for free and open source software isn't relied on; each Windows release offers WinFsp's complete source, the archive of the tag of the version it carries, which `windows/winfsp.json` pins by its SHA-256: at https://files.ruxn.com/p/guesthouse/ beside the installer (`winfsp-2.2-source.tar.gz` for WinFsp 2.2), and in the release on GitHub. `guesthouse-guest-share.exe` loads WinFsp's DLL in the guest, and is passed on under the GPLv3, which Guesthouse's GPL-2.0-or-later allows. None of WinFsp is in this repo apart from its licence text.
- A macOS machine runs on a part that isn't in this repo or in a release. The app fetches it when a macOS machine first needs it. It holds [reims-vgpu](https://github.com/steelbrain/reims-vgpu)'s QEMU and library and [reims-util](https://github.com/steelbrain/reims-util), each built from its author's source as it is, and the option ROM and guest drivers that reims-vgpu's repo has ready built. Those are under GPL-2.0-or-later or LGPL-3.0-or-later, and the QEMU under QEMU's own licences. `packaging/build-macos-part.sh` names the commits, and the part's release has the source of all of it. When a machine is made, reims-util fetches OpenCore, OcBinaryData and OVMF from their own projects. macOS comes from Apple, under Apple's licence.
- On a Linux host, a Windows machine with remote view switched on gets [remoteman](https://github.com/ruxnlabs/remoteman)'s host, under the GNU General Public License, version 3 or later, which isn't in this repo or in a release. The app fetches its installer from files.ruxn.com, at the version and SHA-256 `linux/app-core/src/remote_view/machine.rs` pins, and runs it in the guest, where it installs remoteman's display driver with both its licences, as above.
- An Android machine runs Guesthouse's build of LineageOS, which isn't in this repo or in a release. The app fetches it from files.ruxn.com when an Android machine is made, and `android/` here is how it's built. It holds LineageOS and the Android Open Source Project, mostly under the Apache License 2.0, with the Linux kernel under GPL-2.0 and other parts under their own licences; [microG](https://github.com/microg/GmsCore), under the Apache License 2.0; and [Digitalis](https://github.com/DigitalisX64), under the Apache License 2.0. Each image has the pinned manifest of the sources it was built from beside it on files.ruxn.com. The image holds no Google apps or services. It isn't an official LineageOS build.
- A Mac build's helpers include EDK2 firmware for arm64 (`edk2-aarch64-code.fd`, `edk2-aarch64-vars.fd`), staged at build time by `mac/build-firmware.sh` under the licences in EDK2's `edk2-licenses.txt`. The sandboxed file service `guesthouse-fsd` (`mac/fsd/src/`), which the Linux host's release carries as well, is under GPL-2.0-or-later and compiles against `mac/fsd/include/standard-headers/linux/fuse.h` (GPL-2.0-or-later OR BSD-2-Clause).
- A Mac build's helpers also carry `libkosm_host.dylib`, the Mac's half of Kosmodrom, built by `mac/build-kosm-host.sh` from [Mesa](https://mesa3d.org)'s source as ruxnlabs/mesa has it, at the commit that script names, under the MIT licence: the files of `src/kosmickrisp/bridge/remote/host/` and the Metal bridge beside it, with headers Mesa's own scripts make from that commit. None of it is in this repo. The script puts Mesa's licence page and a `SOURCE.txt` naming the commit in `Resources/kosm`. `guest/drivers/linux-pvg/driver/kosm_protocol.h` and `guest/drivers/linux-pvg/uapi/kosm_drm.h` are copies of that commit's files of the same names, under the MIT licence.
- `mac/rmframes/`, `mac/rmframes/rmf_snap.c`, and `mac/pvg-host/shim/rmframes/` are RUXN LLC's own, under the MIT licence, as each file says.
- Optional bundled MCP binaries (`ruxn-mcp` / `ruxn-mcp.exe` when staged via `-McpFrom` or `GUESTHOUSE_MCP_DIR`) come from [ruxn-mcp](https://github.com/ruxnlabs/ruxn-mcp), RUXN LLC, under the MIT OR Apache-2.0 licence. None of `ruxn-mcp` is in this repo; `shared/mcp` (`guesthouse-mcp-core`) carries Guesthouse's own GPL-2.0-or-later host-side frame encoder, key translator, and local RPC loop.
- `guest/drivers/linux-pvg/` is s3k000's Linux guest driver for the Mac host. Its kernel module, in `driver/`, is under GPL-2.0 only, as a Linux kernel module. `uapi/pvg_drm.h`, `driver/kosm_protocol.h`, `uapi/kosm_drm.h`, `package/build-mesa.sh`, `package/vm-mesa.sh`, `package/drirc/10-pvg.conf` and `vdec/` are under the MIT licence. The folder's `LICENSE` says which is which. Apart from what the next line names, none of it is copied from another project.
- `guest/drivers/linux-pvg/vdec/va_compat.h` stands in for the headers of [libva](https://github.com/intel/libva), under the MIT licence, where the Linux guest's video driver is checked without them. Its names, values and structures are libva's, whose notice is below. The package is built with the system's own libva headers.
- The Linux guest's driver package, which `guest/drivers/linux-pvg/package/` makes, carries a build of [Mesa](https://mesa3d.org) from our branch in [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa) at the commit `package/lib.sh` pins (KosmicKrisp with a bridge to our driver, and Zink), under the MIT licence, with some parts under other licences, as Mesa's `docs/license.rst` and `licenses/` say. The package's `pvg-mesa` carries those texts in its copyright file. Its `kosm-mesa` carries a second build of Mesa, KosmicKrisp with the kosm bridge alone, from the commit `mac/build-kosm-host.sh` names, under the same licences, with the same texts in its own copyright file. None of Mesa is in this repo.
- `guest/linux/layer/zink_on_nvidia.c` and `guest/linux/cast/glx_dri3.c` are mine, under the MIT licence, so that their fixes can go to Mesa.
- The Windows guest's share program, `guest/share/`, loads [WinFsp](https://winfsp.dev) at run time and doesn't link it or carry it. The layouts of the structures and the callback table in `guest/share/src/ffi.rs`, and its sizes and field offsets, are those of the pre-generated bindings in `winfsp_wrs_sys` 0.4.1 by Scille, under the MIT licence, whose notice is below. They in turn are WinFsp's own headers' (`winfsp/fsctl.h` and `winfsp/winfsp.h`, GPLv3 with the FLOSS exception), which are the source of the layouts. The structures are written out again here, in Rust, with their own names. The Hyper-V socket address and the Plan 9 attach arguments follow App Sandbox's `tools/agent/p9copy.c` (MIT, its notice is below).
- The Windows graphics driver for the Mac host, `guest/drivers/windows-pvg/`, is under its own licences, in its own `LICENSE`: the kernel driver under the GPL 2, the user-mode driver's own files and `winemetal.dll`'s under the MIT licence. The package also carries `ruxnvk.dll` and `ruxngl.dll` built from our `pvg-air` branch of [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa) (KosmicKrisp with the Kosmodrom bridge, and Zink with WGL), under Mesa's MIT and related licences.
- `guest/drivers/windows-pvg/dxmt-win/dxmt-faa73e4.diff` and `airconv-faa73e4.diff` are my changes to [DXMT](https://github.com/3Shain/dxmt) (Copyright (c) 2023-2026 Feifan He for CodeWeavers), at its commit `faa73e4a0686e432ce5d3bb99a02b5363d76885c`, under DXMT's licence, the GNU Lesser General Public License, version 2.1 or later (`guest/drivers/windows-pvg/LICENSE-LGPL-2.1`). The driver package carries DXMT's Direct3D 11 and DXGI built from that commit with the patch, as `ruxnd3d11.dll` and `ruxndxgi.dll`, and `winemetal.dll` has DXMT's shader compiler, airconv, linked in. None of DXMT is in this repo apart from the patches. Each release of the package offers DXMT's source at that commit with the patch beside it, at https://files.ruxn.com/p/guesthouse/ and in the release on GitHub. `ruxnumd.dll` loads DXMT's two DLLs at run time, so they can be swapped for your own build, and `winemetal.dll` is built from this folder by `dxmt-win/build.sh`, so it can be linked again with a changed airconv.
- airconv needs LLVM 15.0.7, which `guest/drivers/windows-pvg/dxmt-win/airconv-build.sh` fetches from [LLVM's release](https://github.com/llvm/llvm-project/releases/tag/llvmorg-15.0.7) and builds with `llvm15-mingw.diff`, a change of mine to it. LLVM's libraries are linked into `winemetal.dll`. LLVM is under the Apache License 2.0 with LLVM Exceptions, in `guest/drivers/windows-pvg/LICENSE-LLVM`, and the package carries that text.
- The user-mode parts are built with [llvm-mingw](https://github.com/mstorsjo/llvm-mingw), and link its libc++, libunwind and compiler-rt (Apache License 2.0 with LLVM Exceptions) and the [mingw-w64](https://www.mingw-w64.org) runtime's startup code (under the permissive licences in mingw-w64's `COPYING.MinGW-w64-runtime.txt`, whose notices the package carries). None of it is in this repo.
- The kernel driver's DDI table, its VidPN steps, its handling of the POST display and the answers its full driver gives the graphics kernel follow `viogpudo` and `viogpu3d` of [viogpu-wddm](https://github.com/utmapp/viogpu-wddm) (Copyright (C) 2019-2022 Red Hat, Inc., and Copyright 2019-2025 Red Hat, Inc. and/or its affiliates), under the 3-clause and 2-clause BSD licences. They are written again in C for one display, and none of its code is copied, but each file whose steps follow it says so. Its notices are below.
- The user-mode driver's adapter entry points, its caps answers, its DXGI tiers and kernel context, its residency requests and its translation of resource flags follow Triton in [UTM's Mesa branch neptune](https://github.com/utmapp/mesa/tree/neptune) (`src/virtio/neptune/triton/`, Copyright 2026 Turing Software LLC), under the MIT licence. None of its code is copied, and each file that follows it says so. Its notice is below.
- The kernel driver builds against Microsoft's Windows Driver Kit and links its `displib.lib`, `libcntpr.lib` and `BufferOverflowFastFailK.lib`, and the user-mode parts build against the Windows SDK's headers. Those are under Microsoft's licence, which you accept when you fetch them, and none of them is in this repo.

The guest's modules build against NVIDIA's headers and `nvidia-drm` from NVIDIA's own source, which you get yourself. A driver image carries the host's own driver files into a VM on your machine. None of that is in this repo.

## NVIDIA's open GPU kernel modules

```
Except where noted otherwise, the individual files within this package are
licensed as MIT:

    Copyright (c) 2021 NVIDIA CORPORATION & AFFILIATES. All rights reserved.

    Permission is hereby granted, free of charge, to any person obtaining a
    copy of this software and associated documentation files (the "Software"),
    to deal in the Software without restriction, including without limitation
    the rights to use, copy, modify, merge, publish, distribute, sublicense,
    and/or sell copies of the Software, and to permit persons to whom the
    Software is furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice shall be included in
    all copies or substantial portions of the Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
    THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
    FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
    DEALINGS IN THE SOFTWARE.

However, when linked together to form a Linux kernel module, the resulting Linux
kernel module is dual licensed as MIT/GPLv2.


		    GNU GENERAL PUBLIC LICENSE
		       Version 2, June 1991

 Copyright (C) 1989, 1991 Free Software Foundation, Inc.
                       51 Franklin St, Fifth Floor, Boston, MA  02110-1301  USA
 Everyone is permitted to copy and distribute verbatim copies
 of this license document, but changing it is not allowed.

			    Preamble

  The licenses for most software are designed to take away your
freedom to share and change it.  By contrast, the GNU General Public
License is intended to guarantee your freedom to share and change free
software--to make sure the software is free for all its users.  This
General Public License applies to most of the Free Software
Foundation's software and to any other program whose authors commit to
using it.  (Some other Free Software Foundation software is covered by
the GNU Library General Public License instead.)  You can apply it to
your programs, too.

  When we speak of free software, we are referring to freedom, not
price.  Our General Public Licenses are designed to make sure that you
have the freedom to distribute copies of free software (and charge for
this service if you wish), that you receive source code or can get it
if you want it, that you can change the software or use pieces of it
in new free programs; and that you know you can do these things.

  To protect your rights, we need to make restrictions that forbid
anyone to deny you these rights or to ask you to surrender the rights.
These restrictions translate to certain responsibilities for you if you
distribute copies of the software, or if you modify it.

  For example, if you distribute copies of such a program, whether
gratis or for a fee, you must give the recipients all the rights that
you have.  You must make sure that they, too, receive or can get the
source code.  And you must show them these terms so they know their
rights.

  We protect your rights with two steps: (1) copyright the software, and
(2) offer you this license which gives you legal permission to copy,
distribute and/or modify the software.

  Also, for each author's protection and ours, we want to make certain
that everyone understands that there is no warranty for this free
software.  If the software is modified by someone else and passed on, we
want its recipients to know that what they have is not the original, so
that any problems introduced by others will not reflect on the original
authors' reputations.

  Finally, any free program is threatened constantly by software
patents.  We wish to avoid the danger that redistributors of a free
program will individually obtain patent licenses, in effect making the
program proprietary.  To prevent this, we have made it clear that any
patent must be licensed for everyone's free use or not licensed at all.

  The precise terms and conditions for copying, distribution and
modification follow.

		    GNU GENERAL PUBLIC LICENSE
   TERMS AND CONDITIONS FOR COPYING, DISTRIBUTION AND MODIFICATION

  0. This License applies to any program or other work which contains
a notice placed by the copyright holder saying it may be distributed
under the terms of this General Public License.  The "Program", below,
refers to any such program or work, and a "work based on the Program"
means either the Program or any derivative work under copyright law:
that is to say, a work containing the Program or a portion of it,
either verbatim or with modifications and/or translated into another
language.  (Hereinafter, translation is included without limitation in
the term "modification".)  Each licensee is addressed as "you".

Activities other than copying, distribution and modification are not
covered by this License; they are outside its scope.  The act of
running the Program is not restricted, and the output from the Program
is covered only if its contents constitute a work based on the
Program (independent of having been made by running the Program).
Whether that is true depends on what the Program does.

  1. You may copy and distribute verbatim copies of the Program's
source code as you receive it, in any medium, provided that you
conspicuously and appropriately publish on each copy an appropriate
copyright notice and disclaimer of warranty; keep intact all the
notices that refer to this License and to the absence of any warranty;
and give any other recipients of the Program a copy of this License
along with the Program.

You may charge a fee for the physical act of transferring a copy, and
you may at your option offer warranty protection in exchange for a fee.

  2. You may modify your copy or copies of the Program or any portion
of it, thus forming a work based on the Program, and copy and
distribute such modifications or work under the terms of Section 1
above, provided that you also meet all of these conditions:

    a) You must cause the modified files to carry prominent notices
    stating that you changed the files and the date of any change.

    b) You must cause any work that you distribute or publish, that in
    whole or in part contains or is derived from the Program or any
    part thereof, to be licensed as a whole at no charge to all third
    parties under the terms of this License.

    c) If the modified program normally reads commands interactively
    when run, you must cause it, when started running for such
    interactive use in the most ordinary way, to print or display an
    announcement including an appropriate copyright notice and a
    notice that there is no warranty (or else, saying that you provide
    a warranty) and that users may redistribute the program under
    these conditions, and telling the user how to view a copy of this
    License.  (Exception: if the Program itself is interactive but
    does not normally print such an announcement, your work based on
    the Program is not required to print an announcement.)

These requirements apply to the modified work as a whole.  If
identifiable sections of that work are not derived from the Program,
and can be reasonably considered independent and separate works in
themselves, then this License, and its terms, do not apply to those
sections when you distribute them as separate works.  But when you
distribute the same sections as part of a whole which is a work based
on the Program, the distribution of the whole must be on the terms of
this License, whose permissions for other licensees extend to the
entire whole, and thus to each and every part regardless of who wrote it.

Thus, it is not the intent of this section to claim rights or contest
your rights to work written entirely by you; rather, the intent is to
exercise the right to control the distribution of derivative or
collective works based on the Program.

In addition, mere aggregation of another work not based on the Program
with the Program (or with a work based on the Program) on a volume of
a storage or distribution medium does not bring the other work under
the scope of this License.

  3. You may copy and distribute the Program (or a work based on it,
under Section 2) in object code or executable form under the terms of
Sections 1 and 2 above provided that you also do one of the following:

    a) Accompany it with the complete corresponding machine-readable
    source code, which must be distributed under the terms of Sections
    1 and 2 above on a medium customarily used for software interchange; or,

    b) Accompany it with a written offer, valid for at least three
    years, to give any third party, for a charge no more than your
    cost of physically performing source distribution, a complete
    machine-readable copy of the corresponding source code, to be
    distributed under the terms of Sections 1 and 2 above on a medium
    customarily used for software interchange; or,

    c) Accompany it with the information you received as to the offer
    to distribute corresponding source code.  (This alternative is
    allowed only for noncommercial distribution and only if you
    received the program in object code or executable form with such
    an offer, in accord with Subsection b above.)

The source code for a work means the preferred form of the work for
making modifications to it.  For an executable work, complete source
code means all the source code for all modules it contains, plus any
associated interface definition files, plus the scripts used to
control compilation and installation of the executable.  However, as a
special exception, the source code distributed need not include
anything that is normally distributed (in either source or binary
form) with the major components (compiler, kernel, and so on) of the
operating system on which the executable runs, unless that component
itself accompanies the executable.

If distribution of executable or object code is made by offering
access to copy from a designated place, then offering equivalent
access to copy the source code from the same place counts as
distribution of the source code, even though third parties are not
compelled to copy the source along with the object code.

  4. You may not copy, modify, sublicense, or distribute the Program
except as expressly provided under this License.  Any attempt
otherwise to copy, modify, sublicense or distribute the Program is
void, and will automatically terminate your rights under this License.
However, parties who have received copies, or rights, from you under
this License will not have their licenses terminated so long as such
parties remain in full compliance.

  5. You are not required to accept this License, since you have not
signed it.  However, nothing else grants you permission to modify or
distribute the Program or its derivative works.  These actions are
prohibited by law if you do not accept this License.  Therefore, by
modifying or distributing the Program (or any work based on the
Program), you indicate your acceptance of this License to do so, and
all its terms and conditions for copying, distributing or modifying
the Program or works based on it.

  6. Each time you redistribute the Program (or any work based on the
Program), the recipient automatically receives a license from the
original licensor to copy, distribute or modify the Program subject to
these terms and conditions.  You may not impose any further
restrictions on the recipients' exercise of the rights granted herein.
You are not responsible for enforcing compliance by third parties to
this License.

  7. If, as a consequence of a court judgment or allegation of patent
infringement or for any other reason (not limited to patent issues),
conditions are imposed on you (whether by court order, agreement or
otherwise) that contradict the conditions of this License, they do not
excuse you from the conditions of this License.  If you cannot
distribute so as to satisfy simultaneously your obligations under this
License and any other pertinent obligations, then as a consequence you
may not distribute the Program at all.  For example, if a patent
license would not permit royalty-free redistribution of the Program by
all those who receive copies directly or indirectly through you, then
the only way you could satisfy both it and this License would be to
refrain entirely from distribution of the Program.

If any portion of this section is held invalid or unenforceable under
any particular circumstance, the balance of the section is intended to
apply and the section as a whole is intended to apply in other
circumstances.

It is not the purpose of this section to induce you to infringe any
patents or other property right claims or to contest validity of any
such claims; this section has the sole purpose of protecting the
integrity of the free software distribution system, which is
implemented by public license practices.  Many people have made
generous contributions to the wide range of software distributed
through that system in reliance on consistent application of that
system; it is up to the author/donor to decide if he or she is willing
to distribute software through any other system and a licensee cannot
impose that choice.

This section is intended to make thoroughly clear what is believed to
be a consequence of the rest of this License.

  8. If the distribution and/or use of the Program is restricted in
certain countries either by patents or by copyrighted interfaces, the
original copyright holder who places the Program under this License
may add an explicit geographical distribution limitation excluding
those countries, so that distribution is permitted only in or among
countries not thus excluded.  In such case, this License incorporates
the limitation as if written in the body of this License.

  9. The Free Software Foundation may publish revised and/or new versions
of the General Public License from time to time.  Such new versions will
be similar in spirit to the present version, but may differ in detail to
address new problems or concerns.

Each version is given a distinguishing version number.  If the Program
specifies a version number of this License which applies to it and "any
later version", you have the option of following the terms and conditions
either of that version or of any later version published by the Free
Software Foundation.  If the Program does not specify a version number of
this License, you may choose any version ever published by the Free Software
Foundation.

  10. If you wish to incorporate parts of the Program into other free
programs whose distribution conditions are different, write to the author
to ask for permission.  For software which is copyrighted by the Free
Software Foundation, write to the Free Software Foundation; we sometimes
make exceptions for this.  Our decision will be guided by the two goals
of preserving the free status of all derivatives of our free software and
of promoting the sharing and reuse of software generally.

			    NO WARRANTY

  11. BECAUSE THE PROGRAM IS LICENSED FREE OF CHARGE, THERE IS NO WARRANTY
FOR THE PROGRAM, TO THE EXTENT PERMITTED BY APPLICABLE LAW.  EXCEPT WHEN
OTHERWISE STATED IN WRITING THE COPYRIGHT HOLDERS AND/OR OTHER PARTIES
PROVIDE THE PROGRAM "AS IS" WITHOUT WARRANTY OF ANY KIND, EITHER EXPRESSED
OR IMPLIED, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE.  THE ENTIRE RISK AS
TO THE QUALITY AND PERFORMANCE OF THE PROGRAM IS WITH YOU.  SHOULD THE
PROGRAM PROVE DEFECTIVE, YOU ASSUME THE COST OF ALL NECESSARY SERVICING,
REPAIR OR CORRECTION.

  12. IN NO EVENT UNLESS REQUIRED BY APPLICABLE LAW OR AGREED TO IN WRITING
WILL ANY COPYRIGHT HOLDER, OR ANY OTHER PARTY WHO MAY MODIFY AND/OR
REDISTRIBUTE THE PROGRAM AS PERMITTED ABOVE, BE LIABLE TO YOU FOR DAMAGES,
INCLUDING ANY GENERAL, SPECIAL, INCIDENTAL OR CONSEQUENTIAL DAMAGES ARISING
OUT OF THE USE OR INABILITY TO USE THE PROGRAM (INCLUDING BUT NOT LIMITED
TO LOSS OF DATA OR DATA BEING RENDERED INACCURATE OR LOSSES SUSTAINED BY
YOU OR THIRD PARTIES OR A FAILURE OF THE PROGRAM TO OPERATE WITH ANY OTHER
PROGRAMS), EVEN IF SUCH HOLDER OR OTHER PARTY HAS BEEN ADVISED OF THE
POSSIBILITY OF SUCH DAMAGES.

		     END OF TERMS AND CONDITIONS

	    How to Apply These Terms to Your New Programs

  If you develop a new program, and you want it to be of the greatest
possible use to the public, the best way to achieve this is to make it
free software which everyone can redistribute and change under these terms.

  To do so, attach the following notices to the program.  It is safest
to attach them to the start of each source file to most effectively
convey the exclusion of warranty; and each file should have at least
the "copyright" line and a pointer to where the full notice is found.

    <one line to give the program's name and a brief idea of what it does.>
    Copyright (C) <year>  <name of author>

    This program is free software; you can redistribute it and/or modify
    it under the terms of the GNU General Public License as published by
    the Free Software Foundation; either version 2 of the License, or
    (at your option) any later version.

    This program is distributed in the hope that it will be useful,
    but WITHOUT ANY WARRANTY; without even the implied warranty of
    MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
    GNU General Public License for more details.

    You should have received a copy of the GNU General Public License
    along with this program; if not, write to the Free Software
    Foundation, Inc., 51 Franklin St, Fifth Floor, Boston, MA  02110-1301  USA


Also add information on how to contact you by electronic and paper mail.

If the program is interactive, make it output a short notice like this
when it starts in an interactive mode:

    Gnomovision version 69, Copyright (C) year name of author
    Gnomovision comes with ABSOLUTELY NO WARRANTY; for details type `show w'.
    This is free software, and you are welcome to redistribute it
    under certain conditions; type `show c' for details.

The hypothetical commands `show w' and `show c' should show the appropriate
parts of the General Public License.  Of course, the commands you use may
be called something other than `show w' and `show c'; they could even be
mouse-clicks or menu items--whatever suits your program.

You should also get your employer (if you work as a programmer) or your
school, if any, to sign a "copyright disclaimer" for the program, if
necessary.  Here is a sample; alter the names:

  Yoyodyne, Inc., hereby disclaims all copyright interest in the program
  `Gnomovision' (which makes passes at compilers) written by James Hacker.

  <signature of Ty Coon>, 1 April 1989
  Ty Coon, President of Vice

This General Public License does not permit incorporating your program into
proprietary programs.  If your program is a subroutine library, you may
consider it more useful to permit linking proprietary applications with the
library.  If this is what you want to do, use the GNU Library General
Public License instead of this License.
```

## NVIDIA's NVAPI SDK

```
SPDX-FileCopyrightText: Copyright (c) 2019-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
SPDX-License-Identifier: MIT

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the "Software"),
to deal in the Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, sublicense,
and/or sell copies of the Software, and to permit persons to whom the
Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

## Intel's gmmlib and compute-runtime

```
MIT License

Copyright (c) 2017 Intel Corporation
Copyright (C) 2021 Intel Corporation

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## App Sandbox

```
MIT License

Copyright (c) 2026 James Stringer

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## winfsp_wrs_sys

```
MIT License

Copyright (c) Scille (the winfsp_wrs_sys authors, @Scille/parsec-dev and @Scille/rust-code-owners)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## viogpu-wddm

```
Copyright (C) 2019-2022 Red Hat, Inc.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met :
1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and / or other materials provided with the distribution.
3. Neither the names of the copyright holders nor the names of their contributors
   may be used to endorse or promote products derived from this software
   without specific prior written permission.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS ``AS IS'' AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED.IN NO EVENT SHALL THE COPYRIGHT HOLDERS OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS
OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION)
HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
SUCH DAMAGE.
```

```
Copyright 2019-2025 Red Hat, Inc. and/or its affiliates.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.```

## libva

What `guest/drivers/linux-pvg/vdec/va_compat.h` declares is in libva's `va/va.h`, `va/va_backend.h`, `va/va_drmcommon.h`, `va/va_dec_hevc.h`, `va/va_dec_vp9.h` and `va/va_dec_av1.h`:

```
Copyright (c) 2007-2009 Intel Corporation. All Rights Reserved.
Copyright (c) 2007 Intel Corporation. All Rights Reserved.
Copyright (c) 2012 Intel Corporation. All Rights Reserved.
Copyright (c) 2014 Intel Corporation. All Rights Reserved.
Copyright (c) 2019 Intel Corporation. All Rights Reserved.

Permission is hereby granted, free of charge, to any person obtaining a
copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sub license, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice (including the
next paragraph) shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NON-INFRINGEMENT.
IN NO EVENT SHALL INTEL AND/OR ITS SUPPLIERS BE LIABLE FOR
ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## Triton

```
Copyright 2026 Turing Software LLC

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Plugin ZIP archives

The [plugin archive reader](shared/plugins/src/archive.rs) uses the Rust crate [zip 9.9.0](https://crates.io/crates/zip/9.9.0) (MIT) to open and inspect a package before installation. Two more crates come with `zip`.

- [typed-path 0.13.0](https://crates.io/crates/typed-path/0.13.0) parses file paths inside archives. Its licence is `MIT OR Apache-2.0`.
- [constant_time_eq 0.6.2](https://crates.io/crates/constant_time_eq/0.6.2) provides constant-time byte comparisons for `zip`. Its licence is `CC0-1.0 OR MIT-0 OR Apache-2.0`.

Each `OR` gives a choice of terms for that crate. The MIT notices for `zip` and `typed-path` are reproduced below. The [CC0-1.0 dedication](https://creativecommons.org/publicdomain/zero/1.0/legalcode) for `constant_time_eq` is in its `LICENSE-CC0` file. The source archive includes the crates and their licence files under `vendor/`.

### zip

```text
The MIT License (MIT)

Copyright (c) 2014 Mathijs van de Nes

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### typed-path

```text
Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

## The Linux app's window: GPUI and what it brings

The Linux app, `guesthouse` (`linux/app`), the shared window it draws (`shared/ui`), and the Linux guests' Kosmodrom window (`guest/linux/kosm-panel`, which the Linux driver package's `kosm-mesa` carries as the program `guesthouse-kosm-panel`) are built on [GPUI](https://github.com/zed-industries/gpui) 0.3.0, Zed Industries' UI framework, under the Apache License 2.0, as published on crates.io. With it come 393 crates nothing else here uses, GPUI's own among them, each as published on crates.io at the version `Cargo.lock` names, and each under the licence its own package gives. `cargo deny` (`deny.toml`) holds every one of them to licences GPL-2.0-or-later can take in. A release's source (`guesthouse-VERSION-source.tar.xz`) carries all of them with their licence files, as `cargo vendor` takes them. By licence, as their packages state it:

  - Apache-2.0 or MIT (193): `accesskit`, `accesskit_atspi_common`, `accesskit_consumer`, `accesskit_macos`, `accesskit_unix`, `accesskit_windows`, `addr2line`, `ahash`, `aligned`, `android_system_properties`, `anyhow`, `arbitrary`, `as-slice`, `async-fs`, `async-net`, `atspi`, `atspi-common`, `atspi-proxies`, `backtrace`, `bit-set`, `bit-vec`, `bit_field`, `bitstream-io`, `cbc`, `console_error_panic_hook`, `const-random`, `const-random-macro`, `core-foundation`, `core-foundation-sys`, `core-graphics`, `core-graphics-types`, `core-text`, `core_detect`, `cosmic-text`, `crossbeam-deque`, `crossbeam-epoch`, `ctor`, `data-url`, `dirs`, `dirs-sys`, `document-features`, `dyn-clone`, `either`, `enumn`, `etagere`, `euclid`, `float-ord`, `font-types`, `foreign-types`, `foreign-types-macros`, `foreign-types-shared`, `getrandom`, `gif`, `gimli`, `gpu-allocator`, `half`, `hash32`, `hashbrown`, `heapless`, `heck`, `hkdf`, `http`, `image`, `image-webp`, `inventory`, `itertools`, `jni-sys`, `jni-sys-macros`, `khronos-egl`, `kurbo`, `linebender_resource_handle`, `link-section`, `linktime-proc-macro`, `litrs`, `lyon_geom`, `lyon_path`, `mac-notification-sys`, `md-5`, `multiversion`, `multiversion-macros`, `multiversion_no_op`, `naga`, `naga-types`, `ndk-sys`, `no_std_io2`, `notify-rust`, `ntapi`, `num`, `num-bigint-dig`, `num-complex`, `num-derive`, `num-iter`, `num-rational`, `num_cpus`, `object`, `parking_lot`, `parking_lot_core`, `paste`, `pastey`, `pathfinder_geometry`, `pathfinder_simd`, `pbkdf2`, `pin-project`, `pin-project-internal`, `pollster`, `polycool`, `ppv-lite86`, `presser`, `profiling`, `profiling-procmacros`, `qoi`, `quick-error`, `rand`, `rand_chacha`, `rand_core`, `range-alloc`, `rangemap`, `raw-window-metal`, `rayon`, `rayon-core`, `read-fonts`, `ref-cast`, `ref-cast-impl`, `renderdoc-sys`, `resvg`, `roxmltree`, `rustc-demangle`, `rustc-hash`, `rustc_version`, `semver`, `serde_bytes`, `serde_derive_internals`, `serde_spanned`, `serde_urlencoded`, `simdutf8`, `simplecss`, `siphasher`, `skrifa`, `smol`, `smol_str`, `static_assertions`, `svg_fmt`, `svgtypes`, `swash`, `sys-locale`, `target-features`, `tauri-winrt-notification`, `toml`, `toml_datetime`, `toml_edit`, `toml_write`, `unicode-bidi`, `unicode-properties`, `unicode-script`, `unicode-vo`, `unicode-width`, `usvg`, `waker-fn`, `wasm-bindgen-futures`, `web-sys`, `web-time`, `weezl`, `wgpu`, `wgpu-core`, `wgpu-core-deps-apple`, `wgpu-core-deps-emscripten`, `wgpu-core-deps-linux-android-bsd`, `wgpu-core-deps-wasm`, `wgpu-core-deps-windows`, `wgpu-hal`, `wgpu-naga-bridge`, `wgpu-sync`, `wgpu-types`, `winapi`, `winapi-i686-pc-windows-gnu`, `winapi-x86_64-pc-windows-gnu`, `windows`, `windows-collections`, `windows-core`, `windows-future`, `windows-implement`, `windows-interface`, `windows-link`, `windows-numerics`, `windows-registry`, `windows-result`, `windows-strings`, `windows-threading`, `windows-version`, `wio`, `yazi`, `zed-font-kit`, `zeno`.
  - MIT (94): `aligned-vec`, `arg_enum_proc_macro`, `ashpd`, `av-scenechange`, `block2`, `built`, `bytes`, `calloop`, `calloop-wayland-source`, `cfg_aliases`, `color_quant`, `convert_case`, `crunchy`, `derive_more`, `derive_more-impl`, `embed-resource`, `equator`, `equator-macro`, `fax`, `filedescriptor`, `fontconfig-parser`, `fontdb`, `freetype-sys`, `harfrust`, `http-body`, `imagesize`, `interpolate_name`, `is-docker`, `is-wsl`, `libredox`, `loop9`, `maybe-rayon`, `new_debug_unreachable`, `nom`, `noop_proc_macro`, `objc-sys`, `objc2`, `objc2-app-kit`, `objc2-core-data`, `objc2-core-image`, `objc2-encode`, `objc2-foundation`, `objc2-metal`, `objc2-quartz-core`, `oo7`, `open`, `ordered-float`, `phf`, `phf_generator`, `phf_macros`, `phf_shared`, `pico-args`, `redox_syscall`, `redox_users`, `rgb`, `schemars`, `schemars_derive`, `seahash`, `simd_helpers`, `spin`, `strum`, `strum_macros`, `sysinfo`, `taffy`, `tiff`, `tokio`, `vswhom`, `vswhom-sys`, `wayland-cursor`, `wayland-protocols-plasma`, `wayland-protocols-wlr`, `which`, `windows-capture`, `winnow`, `winreg`, `x11`, `xcb`, `xml-rs`, `xmlwriter`, `y4m`, `yeslogic-fontconfig-sys`, `zbus`, `zbus-lockstep`, `zbus-lockstep-macros`, `zbus_macros`, `zbus_utils`, `zbus_xml`, `zed-scap`, `zed-xim`, `zed-xim-ctext`, `zed-xim-parser`, `zgvariant`, `zgvariant_derive`, `zruntime`.
  - Apache-2.0 (24): `codespan-reporting`, `gl_generator`, `glutin_wgl_sys`, `gpui`, `gpui-macros`, `gpui_derive_refineable`, `gpui_http_client`, `gpui_platform`, `gpui_platform_apple`, `gpui_platform_ios`, `gpui_platform_linux`, `gpui_platform_macos`, `gpui_platform_web`, `gpui_platform_windows`, `gpui_refineable`, `gpui_renderer_d3d11`, `gpui_renderer_wgpu`, `gpui_scheduler`, `gpui_shared_string`, `gpui_sum_tree`, `gpui_util`, `khronos_api`, `spirv`, `unicode-linebreak`.
  - Apache-2.0 or MIT or Zlib (20): `dispatch2`, `glow`, `macro_rules_attribute`, `macro_rules_attribute-proc_macro`, `objc2-app-kit`, `objc2-core-foundation`, `objc2-core-graphics`, `objc2-core-text`, `objc2-core-video`, `objc2-io-surface`, `objc2-metal`, `objc2-quartz-core`, `objc2-security`, `objc2-ui-kit`, `objc2-uniform-type-identifiers`, `objc2-user-notifications`, `tinyvec`, `zune-core`, `zune-inflate`, `zune-jpeg`.
  - MIT or Unlicense (11): `byteorder`, `byteorder-lite`, `jiff`, `jiff-core`, `jiff-static`, `jiff-tzdb`, `jiff-tzdb-platform`, `same-file`, `termcolor`, `walkdir`, `winapi-util`.
  - BSD-3-Clause (7): `avif-serialize`, `exr`, `lebe`, `ravif`, `subtle`, `tiny-skia`, `tiny-skia-path`.
  - Unicode-3.0 (4): `icu_locale_fallback`, `icu_locale_fallback_data`, `icu_segmenter`, `icu_segmenter_data`.
  - BSD-2-Clause (3): `av1-grain`, `rav1e`, `v_frame`.
  - MPL-2.0 (3): `cbindgen`, `dwrote`, `option-ext`.
  - Apache-2.0 or BSD-2-Clause or MIT (3): `mach2`, `zerocopy`, `zerocopy-derive`.
  - Apache-2.0 or BSD-3-Clause (2): `moxcms`, `pxfm`.
  - Apache-2.0 WITH LLVM-exception or Apache-2.0 or MIT (2): `wasip2`, `wit-bindgen`.
  - Apache-2.0 or CC0-1.0 or MIT-0 (1): `dunce`.
  - (Apache-2.0 or MIT) AND BSD-3-Clause (1): `encoding_rs`.
  - Apache-2.0 or CC0-1.0 (1): `imgref`.
  - (MIT or Apache-2.0) AND NCSA (1): `libfuzzer-sys`.
  - Apache-2.0 or LGPL-2.1-or-later or MIT (1): `r-efi`.
  - Apache-2.0 or BSL-1.0 (1): `ryu`.
  - Apache-2.0 or GPL-2.0-only (1): `self_cell`.
  - Zlib (1): `slotmap`.
  - CC0-1.0 (1): `tiny-keccak`.

- The MPL-2.0 crates above are used unchanged, and their source, with the licence, is in a release's source as published.
- The Wayland protocol bindings, [wayland-client, wayland-backend and wayland-protocols](https://github.com/Smithay/wayland-rs) by Elinor Berger and the Smithay project, are under the MIT licence. They carry the protocols' own XML, under each protocol's licence (MIT for those of `wayland-protocols`). `shared/ui/src/activation.rs` asks for `xdg-activation-v1` through them. None of the protocol files are copied here.
- The AppImage carries three fonts from [DejaVu](https://dejavu-fonts.github.io/), as Ubuntu 24.04's `fonts-dejavu-core` and `fonts-dejavu-mono` have them: `DejaVuSans.ttf`, `DejaVuSans-Bold.ttf` and `DejaVuSansMono.ttf`, in `installer-libs/fonts/`, for an install window on a PC with no font configuration. They are under the Bitstream Vera Fonts licence, with DejaVu's changes in the public domain, and Ubuntu's copyright files for both packages go beside them in `installer-libs/licences/`. Their source package is in the release's bundled source, with the AppImage's other libraries. None of them is in this repo.

## Trademarks

NVIDIA, GeForce and CUDA are trademarks of NVIDIA Corporation. AMD and Radeon are trademarks of Advanced Micro Devices, Inc. Intel and Arc are trademarks of Intel Corporation. Microsoft, Windows and Direct3D are trademarks of the Microsoft group of companies. Apple and macOS are trademarks of Apple Inc. Google, Android and Google Play are trademarks of Google LLC. LineageOS is a trademark of LineageOS. Ubuntu is a trademark of Canonical Ltd. Linux is the registered trademark of Linus Torvalds. Vulkan and OpenGL ES are trademarks of the Khronos Group Inc. Other names are trademarks of their owners. They're used here only to say what Guesthouse works with, and Guesthouse isn't made, endorsed or supported by NVIDIA, AMD, Intel, Microsoft, Apple, Google, the LineageOS project or Canonical.
- `mac/rmframes/` is mine, under the MIT licence, so that the graphics process and other tools can use the same way of handing a screen to another process without taking the rest.
- `mac/rmhost/` builds `rmhost` against [remoteman](https://github.com/ruxnlabs/remoteman)'s core, also RUXN LLC's, under the GNU General Public License, version 3 or later, at the commit `mac/rmhost/remoteman-source.json` pins (the version `shared/remote-view/remoteman.json` names). The build fetches it and links it, and none of remoteman is in this repo. An `rmhost` built with `serve` is under the GPL 3 or later as a whole; the files in `mac/rmhost/` are mine, under the MIT licence, and `rmhost` is a program of its own that the Mac app runs.
