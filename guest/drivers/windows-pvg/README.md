# Windows graphics driver for the Mac host

This is the graphics driver for a Windows 11 for ARM guest on the Mac host. Windows gets a real GPU adapter, and what it draws is drawn by the Mac's own GPU, with no copy of the frame on the CPU.

It's early. It's test signed, so the guest runs with test signing on, and it has been tried on one Mac. Expect rough edges, and please send a report when something draws wrong.

## What you should know

- The device this driver talks to is Kosmodrom's, PCI `1af4:10f1`. What the guest draws is carried out by Kosmodrom's helper on the Mac. See `docs/mac-host.md`.
- The driver is for Windows on arm64 only.
- It isn't signed by Microsoft. The package is signed with a test certificate, which the Mac app's installer trusts in the guest and then turns test signing on.

## What works

- The desktop. Windows composes it on this adapter, not in software, and flips each frame to the screen.
- Edge on the GPU, with its sandbox on: canvas, compositing, WebGL and video say "Hardware accelerated" on `edge://gpu`. A WebGL scene runs at about 50 frames a second, and a video plays alongside it.
- Direct3D 11 at feature level 11.1, and 11.0, 10.1 and 10.0. Draws, render targets, clears, sampling, compute with raw buffers, block-compressed textures (BC1 to BC7), texture arrays, cubes and 3D textures, and multisampling at 4x.

## What doesn't work yet

- No tessellation. Hull and domain shaders are refused when a program makes them.
- Geometry shaders go through, but nothing has tested one yet.
- Unordered access views other than a raw buffer, typed and structured buffers, and indirect dispatch are offered but thin. Pixel shaders can use them too, also rasterizer-ordered ones.
- Target-independent rasterization, which feature level 11.1 asks for, is drawn at the colour target's own sample count. The driver says that the GPU is tile-based, as Apple's are, and what Direct2D draws has the same edges as at 11.0.
- B4G4R4A4 textures, which 11.1 also asks for, aren't offered. `CheckFormatSupport` says so.
- Direct3D 12 stops at feature level 12_1. See [Feature levels](#feature-levels).
- Multisampling is 4x only. 2x, 8x and 16x aren't offered.
- The driver offers no video decoder, so video is decoded on the CPU.
- A process can hold about 1 GiB of GPU memory and 16,384 objects. A program that wants more gets out-of-memory.
- Some programs fail to make a swap chain with "Failed to find an output". I'm looking at that now.
- No Direct3D 9 driver of its own. Direct3D 9 goes through Windows' Direct3D 9 on 12. The package also carries a Direct3D 12 runtime (`ruxnd3d12.dll`), a Vulkan 1.4 driver (`ruxnvk.dll`) and an OpenGL 4.6 driver (`ruxngl.dll`), which [BUILDING.md](BUILDING.md) says how to build. Browsers get OpenGL ES through ANGLE on Direct3D 11.

## VSync while idle

Windows controls the virtual display's VSync timer through ControlInterrupt.
When Windows disables VSync, one pending callback can still run. The timer
then stays idle until Windows enables VSync again, even if the application
has not submitted another frame. Flips still wake the display worker directly
or through a DPC.

To check a quiet interval, run `wddmtool.exe pvg` as administrator before
and after it. Compare the changes in `vsyncs` (timer callbacks),
`vsync_reports` (notifications to Windows), `vsync_parks` (entries into
timer idle, including startup without a request), and `vsync_parked_100ns`
(time spent idle while the display worker is running, in 100 ns units).
These counters describe the display timer. Measuring vCPU load also requires
host thread CPU times.

## Direct3D 11 buffer counters

Games can use `CopyStructureCount` to fill an indirect draw argument with
the number of elements in an append buffer. The counter belongs to the
unordered access view, so two views of one buffer can have different counts.

Run `d3d11tri.exe counter` in the guest to check the system driver. The
test sets two counts, binds the views again with the counts preserved,
then resets them. It checks all six results at different byte offsets
and verifies that the words on either side stayed intact. A successful
run prints `d3d11tri: counter PASS` and exits with code 0.

## Legacy Direct3D 11 windows

Some programs present by a blt whose destination is a surface Windows makes
itself and reads with the CPU (Unigine Heaven 4.0 in a window). There is no
shared surface to draw into, so the user-mode driver waits until the frame is
finished and the kernel driver writes it into that surface during the
present. Windows then draws it into the window, with or without the focus and
clipped by the windows above it. A frame of another size than the window is
stretched to the nearest pixel. Eight and ten bits a channel are supported on
either side, FP16 is not. The kernel names the destination only during a
present, so the first present of each buffer is made this way whatever its
destination turns out to be, and a window that draws only once has its
picture. `bltwin.exe` checks that for one or more windows. Set `RUXNUMD_BLT_CPU=0` in a program's environment to turn this
off for it. The registry values `BltCpuFilled` (size of the first such
surface) and `BltCpuUnfilled` (an error among the first ones) under the
driver's `Parameters` key tell whether it was used. Flips, and blts into a
surface on the device, do not take this path.

Two older experiments go other ways to such a window and replace the default
when set. To try GPU presentation for one such game, set
`RUXNUMD_GPU_WINDOW=1` in the game's environment before launching it.
The driver attaches a DirectComposition visual to the foreground window
of that process. The game draws directly into two alternating BGRA buffers
shared with the desktop compositor. A separate device presents a buffer
after the game's GPU work completes. If the compositor is busy, the game
can draw an intervening frame to its original target without displaying it.

This experiment assumes a single window and one discardable, single-sample
RGBA8 render target. It scales the visual to the client area, including
borderless fullscreen. Applications that read back their backbuffer or
preserve its contents across frames should leave the option off.

For comparison, `RUXNUMD_BLT_WINDOW=1` uses a staging readback and GDI.
Both switches default to off. The readback option takes precedence if
both are set. An administrator can use `wddmtool.exe pvg` to correlate
the recent imported surfaces of a game and the desktop compositor by
process, context, mapping, dimensions and low token bits.

## Feature levels

Direct3D 11 programs get 11.1. The desktop compositor stays at 11.0.
`RUXNUMD_PIPELINE=110` in a program's environment takes it back to 11.0, and
`101` to 10.1.

Direct3D 12 programs get 12_1 with conservative rasterization tier 1 when the
Mac app has mesh stages (Kosmodrom 1.10), and 12_0 on an older one.
`RUXNUMD_PIPELINE12=120` in a program's environment takes it back to 12_0
without conservative rasterization. `DEFAULT_LEVEL` in
`ruxnwddm/umd12_adapter.c` is what a program gets without the switch.

## Conservative rasterization

Metal has none. A Direct3D 12 pipeline that turns it on is drawn on object
and mesh stages, which need Kosmodrom 1.10 on the Mac. The vertex shader
runs in the object stage. The mesh stage runs the geometry shader, if there
is one, and draws in place of each triangle the outline of all pixel centers
whose pixels touch it, seven corners for a triangle that isn't clipped. The
outline lies in the triangle's own plane, so depth and interpolated values
are the triangle's, extrapolated, and the pixel shader stays as it is. With
multisampling one triangle around the outline is drawn, so that every pixel is
shaded once with all of its samples, and the pixel shader discards what the
original doesn't touch.

It is tier 1: pixels up to 1/64 pixel away can be drawn as well, up to 1/4
where coordinates are very large, and triangles without area are left out.
These pipelines fail to be made, with the reason in the log: with
tessellation, with stream output, with a forced sample count other than the
target's, with a geometry shader that emits lines, points, more than 18
vertices or more than Metal's 32 KiB a mesh (16 vertices for each triangle),
and with a pixel shader that reads `SV_Barycentrics` or uses
`GetAttributeAtVertex`. ExecuteIndirect draws, also with root constants and
root descriptors per command. Direct3D 11 doesn't offer it.

These draws are left out: strips with adjacency, lists with adjacency when no
geometry shader takes it, and ExecuteIndirect with vertex or index buffers per
command. The log says which, at the first, second, fourth and so on, with how
many there were.

In an indexed triangle strip with cuts (`IBStripCutValue`), which way round a
triangle is depends on all indices before it. Beyond 1024 indices a compute
pass goes through them once before the draw. It takes about 5 ms for a million
indices on an M5, and splits the render pass. ExecuteIndirect has 16 MiB for
these tables, shared equally by its commands. A command whose strip needs more
draws nothing, and the log says so when the index buffer is large enough for
that.

Where a triangle's plane leaves the depth range within a pixel of its edge,
Metal's depth clamp draws about one pixel in a million twice. With
multisampling, a triangle whose plane has its horizon nearby is drawn as the
outline after all. Pixels on that outline's inner edges are then shaded twice,
and one that the horizon passes through can mix values from both sides.

Every triangle is one mesh threadgroup and five or more triangles, about 60
ns of GPU time each on an M5: 8 ms for 130,000. Programs that don't use
conservative rasterization keep their pipelines unchanged. `d3d12conservative.exe`
checks it, see BUILDING.md.

## Rasterizer-ordered views

Both Direct3D 11 and 12 report rasterizer-ordered views, Direct3D 11 only on a
device at feature level 11.1, which is Windows' own rule. DXMT's shader
compiler maps them to Metal's raster order groups. Direct3D 11 binds each view
by itself, so the view has the group. Direct3D 12 reads views from descriptors,
where Metal doesn't order buffers. There the shader reads a word that has the
group before its first and after its last ordered access, with a fence inside
each read (`transforms/order_rov.cpp`). Shaders without such views don't
change.

A shader that runs for each sample is ordered by sample, as in Direct3D. One
that runs for each pixel can't be used on a multisampled target. The host GPU
runs it for more than one of a pixel's samples, so the pipeline fails to be made
and the log says `rasterizer ordered views at pixel frequency on a multisampled
target`. Direct3D 12 programs get `E_OUTOFMEMORY` for it, as for every pipeline
that can't be made, because Windows removes the device for any other error.
Direct3D 11 has no pipelines, so ours is only made at the draw, where no error
can be returned. The draw is left out and the program doesn't learn of it. The
log has the line above, and `left_out` in the `umd11 stats` lines
(`RUXNUMD_FRAME_STATS=1`) counts the process's draws without a pipeline.

`dxmt-win/rov/check.sh` tests the shader compiler on the Mac, `rovwin.exe`
the driver in Windows.

## How it fits together

The machine needs a Kosmodrom-capable QEMU, the corresponding Mac helper and
`kosmfb.rom`. The miniport binds to PCI `1af4:10f1` and gives the helper the
pages of its SDR surfaces directly. With protocol 1.11 and
`KOSM_FEATURE_SURFACE_FP16`, it additionally offers linear scRGB
(`R16G16B16A16_FLOAT`) source modes that fit the helper's pitch and size
limits. By default the monitor advertises SDR. The experimental
`GUESTHOUSE_KOSM_HDR10=1` host switch enables negotiation of packed 10-bit
scanout on protocol 1.12. A helper with FP16 and both packed formats enables
the HDR monitor descriptor. Windows on the test clone reports HDR support,
but its active desktop stayed in SDR after the HDR request. Older helpers keep
the existing SDR modes.

In `wddmtool kosm`, `fp16_scanout` reports negotiated support,
`owned_fp16_regions` counts submitted FP16 region imports and
`owned_fp16_shows` counts acknowledged flips. `standard_fp16_shows` is the
subset from Windows standard primary allocations. On the Mac,
`owned_fp16_copies` and `owned_pq_copies` count completed GPU copies to
linear FP16 and BT.2100 PQ output slots.

| Folder | What it is | Licence |
|---|---|---|
| `ruxnwddm/` | The kernel driver, `ruxnwddm.sys`: a WDDM 2.2 render and display driver. The user-mode driver, `ruxnumd.dll` (the `umd_*` files), which Windows' Direct3D 11 runtime loads. `wddmtool`, `dispcfg` and `umdtest`, small tools to look at it in a guest | kernel driver and tools GPL-2.0, user-mode driver MIT |
| `dxmt-win/` | `winemetal.dll`, the layer that turns Metal's calls into Kosmodrom's records (`wm_*`, `winemetal_pvg.*`), and the build of [DXMT](https://github.com/3Shain/dxmt) for Windows on top of it, with our patch to it and to LLVM 15 for its shader compiler, airconv | MIT, the patches under their project's licence |
| `dxmt-win/helpers/` | DXMT's helper shaders for clears, written by hand as AIR | MIT |
| `release/` | `payload.sh` and `setup.ps1`, the files and the script of the driver's setup program; `package.sh` and `install.ps1`, the package of loose files for older Mac apps | GPL-2.0-or-later |

The user-mode driver hands Direct3D 11 to DXMT, which turns it into Metal. Metal here isn't macOS's: it's `winemetal.dll`, which writes what the Mac's GPU should do as Kosmodrom's records, into memory the kernel driver shares with the host. The kernel driver sets that up and shows the frames.

## Experimental shared heap pool

Set `RUXN_HEAP_POOL=1` for a 64-bit guest process to reuse shared heaps of 4 to 8 MiB.
The pool is off by default. It can hold up to eight 36 MiB regions per process.
Below 256 MiB of available guest RAM it stops growing and releases empty regions
on the next periodic check during GPU retirement. Other allocations can still use
dedicated regions outside this limit.

## Build

See [BUILDING.md](BUILDING.md). In short: it builds on a Mac, with llvm-mingw for the user-mode parts and clang with Microsoft's driver kit for the kernel driver. The kit can't be in this repo, so you fetch it yourself.

## How it's installed

By one program, `guesthouse-guest-setup.exe`: Guesthouse's Windows setup program (`windows/setup`) built with its `guest` feature, with the driver's files packed into it. It installs into `Program Files\Guesthouse\Graphics`, shows as **Guesthouse Graphics** in Settings > Apps, and removes everything again from there. Run with `--silent` it shows nothing; `--dry-run` changes nothing and writes what it would do to its log.

The Mac app does this for you. At the end of a Windows install it puts the setup program on a small disk for the guest and runs it silently, and it does the same for a driver update. The program runs `release/setup.ps1` from its files, which gives the driver to Windows with `pnputil`, starts the display helper and adds **Kosmodrom** to the Start menu. While the package is test signed it carries the public certificate, and the script then trusts it and turns test signing on; a package without the certificate is one Microsoft signed, and gets neither. It never carries a private key.

The app takes the program only when its manifest, `guesthouse-windows-setup-latest.json`, is signed with the release key (RELEASING.md, "The release key"). Mac apps from before the setup program read `guesthouse-windows-driver-latest.json` instead: the same driver as loose files with `release/install.ps1`, which the workflow below still publishes.

## How the package is built and published

`.github/workflows/windows-pvg.yml` runs by hand. The `build` job makes the unsigned driver on a Mac, and `panel` builds the ARM64 executable on Windows. The `sign` job runs on main in the `windows-driver` environment. It uses `release/sign.ps1` to sign the driver and panel with the test certificate and make the catalog. The `package` job runs `release/package.sh` on the signed files. The `publish` job signs `guesthouse-windows-driver-latest.json` with the release key and uploads the result to `https://files.ruxn.com/p/guesthouse-windows-driver/` with `scripts/files-publish.sh`.

The files are named `guesthouse-windows-driver-VERSION-NAME`, with a `.sha256` beside each, and the file site takes each name once. Only `guesthouse-windows-driver-latest.json`, the manifest the Mac app reads first, is replaced, and it is uploaded last. The version is the INF's `DriverVer`, so a new package needs a new one; a build of a version that is already published uploads nothing. The package is test signed, not signed by Microsoft. In a fork without the environment, `sign` finds no certificate, says so and stops, and the rest of the workflow still passes.

## Licence

The kernel driver is GPL-2.0-only OR MIT; the code in it that talks to the device is ported from s3k000's Linux driver, and he agreed to these terms for it. The user-mode driver's own files and `winemetal.dll`'s are MIT. `ruxnumd.dll` loads DXMT's two DLLs, which are LGPL-2.1-or-later, and `winemetal.dll` has DXMT's shader compiler linked in, so the Direct3D side of the package as a whole is under the LGPL-2.1-or-later. While `ruxnpvg_ioctl.h` is GPL-2.0, the built `winemetal.dll` that includes it is distributed under GPL-2.0 as a whole; its other sources stay MIT and LGPL-2.1-or-later. The LGPL's text is in [LICENSE-LGPL-2.1](LICENSE-LGPL-2.1), LLVM's in [LICENSE-LLVM](LICENSE-LLVM), and which file is under what is in [LICENSE](LICENSE). What I took from other projects is in `THIRD-PARTY.md` in the repo's root.

The wire library and the first version of the kernel driver's device code are the work of the contributor who wrote the Mac host's graphics process. Thank you.
