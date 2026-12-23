# Building the Windows graphics driver

Everything here is cross-built on an arm64 Mac. Nothing needs Visual Studio, the package's catalog is made on Windows. The production DXMT shader helpers use Xcode's Metal compiler. The kernel driver is built with clang and lld-link against Microsoft's driver kit. The user-mode parts are built with llvm-mingw.

## What you need

All of it goes in one folder, called `ROOT` below. None of it is in this repo.

| Where in `ROOT` | What | From |
|---|---|---|
| `.tools/llvm-mingw` | llvm-mingw 20261117, the macOS universal build | [its releases](https://github.com/mstorsjo/llvm-mingw/releases) |
| `.tools/wdk/microsoft.windows.wdk.arm64` | Microsoft's driver kit for arm64, 10.0.28000 | the `Microsoft.Windows.WDK.ARM64` package on nuget.org, unzipped |
| `.tools/wdk/microsoft.windows.sdk.cpp`, `.tools/wdk/microsoft.windows.sdk.cpp.arm64` | the Windows SDK's headers and arm64 libraries, 10.0.28000 | the `Microsoft.Windows.SDK.CPP` and `Microsoft.Windows.SDK.CPP.arm64` packages, unzipped |
| `.tools/src/dxmt` | DXMT at commit `faa73e4a0686e432ce5d3bb99a02b5363d76885c` | `git clone https://github.com/3Shain/dxmt` |
| `.tools/src/mesa` | Mesa (`pvg-air`) at the source pin in `mac/build-kosm-host.sh` | `git clone -b pvg-air https://github.com/ruxnlabs/mesa` |
| `.venv/bin/meson`, `.venv/bin/cmake` | meson, cmake, mako, pyyaml, packaging | `python3 -m venv ROOT/.venv && ROOT/.venv/bin/pip install meson cmake mako pyyaml packaging` |

Also `ninja`, `python3`, `lld-link` (`LLD_LINK` names it if it isn't `/opt/homebrew/bin/lld-link`), and `osslsigncode` from Homebrew, plus `llvm`, `spirv-tools`, `spirv-llvm-translator`, `libclc`, `bison`, and `pkgconf` for the Mesa tools and Windows Vulkan/OpenGL ICDs.

Microsoft's packages are under Microsoft's licence, which you accept when you fetch them. Don't commit them or pass them on.

## Steps

1. DXMT's shader compiler, airconv, and the LLVM 15 it needs, for the Mac and for Windows on arm64 (and 32-bit x86 for WoW64). This takes a while the first time, and fetches LLVM 15.0.7's source and checks its SHA-256:

        sh dxmt-win/airconv-build.sh ROOT

   After changing the airconv patches, use a fresh build root. The fetch step applies the patches when it first creates `ROOT/.tools/airconv-src`.

2. The kernel driver, the user-mode driver and the tools:

        sh ruxnwddm/build.sh ROOT

3. `winemetal.dll`, DXMT's Direct3D 11, Direct3D 12, and DXGI under our names (`ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxndxgi.dll`), and the test programs:

        sh dxmt-win/build.sh ROOT

   To rebuild only the two winemetal DLLs for an existing DXMT package after step 1, use `RUXN_STANDIN=0 CHECKS=0 sh dxmt-win/build.sh ROOT --winemetal`. The outputs are `ROOT/build/dxmt-win/obj/winemetal.dll` (ARM64X) and `ROOT/build/dxmt-win/obj-x86/winemetal32.dll` (x86). Both must go into the package before generating its catalog. Set `DEVELOPER_DIR` to an Xcode installation with the Metal toolchain for both build steps.

4. In the dedicated Mesa build checkout, prepare the same verified source tree as the Mac helper and Windows CI. Run from `guest/drivers/windows-pvg` with `ROOT` replaced by the build directory:

        tree=$(sh ../../../mac/build-kosm-host.sh --source-tree ROOT/.tools/src/mesa)
        git -C ROOT/.tools/src/mesa read-tree -m -u HEAD "$tree"

   Build Mesa's native SPIR-V and AIR tools, then the Vulkan 1.4 (`ruxnvk.dll`) and OpenGL 4.6 (`ruxngl.dll`) ICDs:

        sh vk-win/mesa-tools-build.sh ROOT
        sh vk-win/build.sh ROOT
        sh gl-win/build.sh ROOT

The output is in `ROOT/build/ruxnwddm`, `ROOT/build/dxmt-win`, `ROOT/build/vk-win`, and `ROOT/build/gl-win`. `ruxnumd.dll`, `winemetal.dll`, `ruxndxgi.dll`, `ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxnvk.dll`, and `ruxngl.dll` are built as ARM64X hybrid DLLs so both native arm64 and x64 apps under Prism load them, alongside 32-bit x86 companion DLLs (`ruxnumd32.dll`, `winemetal32.dll`, `ruxndxgi32.dll`, `ruxnd3d11_32.dll`, `ruxnd3d12_32.dll`, `ruxnvk32.dll`, `ruxngl32.dll`) for 32-bit x86 WoW64 processes.

## Check DXIL shader inputs

On a Windows ARM64 test guest with Kosmodrom, put `d3d12more-x64.exe` from the DXMT build beside its `ruxndxgi.dll`, `ruxnd3d12.dll` and `winemetal.dll`. In a command prompt run

    set RUXN_AIR_CACHE=0
    d3d12more-x64.exe dxmt inputmask

The two controls and three partial-mask cases should each report `wrong=0/256` for both colour patterns. The vertex and pixel shaders read all four components even when the input usage mask reports only X. This test runs only when named in direct DXMT mode because the modified shaders are unsigned.

Rasterizer ordered views are tested on the Mac with DXC and vkd3d-compiler, against the airconv built in step 1:

    DXC=/path/to/dxc VKD3D=/path/to/vkd3d-compiler sh dxmt-win/rov/check.sh ROOT OUT

For the driver in Windows, build `dxmt-win/rov/rovwin.cpp` with llvm-mingw (`aarch64-w64-mingw32-clang++ -std=c++20 -O2 -static -s rovwin.cpp -o rovwin.exe -ld3d11 -ld3d12 -ld3dcompiler_47`) and put it beside `rov.hlsl` and the files of `OUT/shaders`. It has to end with `all ordered shaders are right`.

## Checking private placed buffers

Winemetal can keep a Metal buffer view after the guest releases its
resource. The heap still owns the storage. The next resource gets a new
guest object and a reference to the heap. Reuse requires the same private
heap, 64 KiB aligned offset, options and exact length (1 to 65,536 bytes),
and completion of the previous submission. Both lengths at one offset
share the completion mark. Releasing the heap retires its views.

Set `RUXN_PLACED_BUFFERS` before starting the process. It defaults to off.
Use `1` for one length at each of 2,048 table entries, or `2` for two
lengths at each of 1,024 entries. Either mode retains at most 2,048 idle
views. Collisions and work in flight can reduce reuse. Shared heaps keep
their usual path.

Run these explicit tests with the installed driver on Windows ARM64.
Use a fresh process for each setting. Leave profiling off for timings.

    set RUXN_PLACED_BUFFERS=1
    d3d12more.exe system placedwidth
    set RUXN_PLACED_BUFFERS=2
    d3d12more.exe system placedwidth
    d3d12more.exe system placedbuf
    d3d12more.exe system placedupload
    set RUXN_PLACED_BUFFERS=

`placedwidth` alternates lengths at 76 fixed offsets, introduces a third
length and returns to the first two. Each block checks addresses and reads
back previously written bytes, a full write and a partial overwrite. Look
for eight completed fences and `placedwidth PASS`. Compare blocks 3 and 4
after both lengths have been seen. The other tests compare repeated and
fresh offsets on default and upload heaps.

For a separate diagnostic run set `RUXNUMD_PROFILE_DIR` to an existing
directory, `RUXNUMD_FRAME_STATS=1` and `RUXNUMD_TIMELINE=1`. The process
profile replaces verbose buffer and successful placement records with
per-Present `umd12 timing` lines. Each records the performance counter,
frequency and the count, summed ticks, earliest start and latest end of
inner CreatePlacedResource calls reported since the last sample. Calls
on different threads can overlap. Zero calls give zero timestamps.
`umd12 pixel` times shader handling in the driver and `umd12 pipeline`
times the inner graphics pipeline creation. Match them by pixel shader
hash. These CPU timings exclude work before the driver receives the
shader and do not measure GPU execution. With reuse enabled,
`winemetal: placed_v2` reports cumulative lookups, hits and idle views.

## Signing

Build the Kosmodrom panel on Windows before gathering the files to sign. From the repository root,
run `rustup target add aarch64-pc-windows-msvc` and
`cargo build --locked --release --target aarch64-pc-windows-msvc -p guesthouse-kosm-panel`.
Put `target/aarch64-pc-windows-msvc/release/guesthouse-kosm-panel.exe` beside the driver files.
`release/sign.ps1` signs the panel with the same test certificate as the graphics driver.

Windows only loads a kernel driver that's signed. For a test build, make your own test certificate and set `SIGN_CERT` and `SIGN_KEY` to its PEM certificate and key before step 2. Without them the driver is built and not signed. The user-mode DLLs don't need a signature of their own, but the package's catalog, `ruxnwddm-full.cat`, covers every file in it and must be signed with the same certificate. The catalog is made on Windows, with PowerShell's `New-FileCatalog -CatalogVersion 2.0` over the package's folder, and signed with `Set-AuthenticodeSignature` (or with `Inf2Cat` and `signtool` from the driver kit).

Never put the private key in the package or in this repo. `release/package.sh` refuses a folder that has one.

## The setup program

The driver is installed by one file, `guesthouse-guest-setup.exe`. Three steps make it, all on the Mac:

1. `dotnet build -c Release release/GuesthouseResize.csproj -o SIGNED_DIR` builds the display helper, and `ruxnmft/build.sh ROOT` the video decoder's DLLs; put them beside the signed driver files.
2. `release/payload.sh SIGNED_DIR PAYLOAD` lays out what the program installs: `setup.ps1`, `driver\` with the INF, the catalog and the INF's files, the display helper, the Kosmodrom panel, the Media Foundation decoder and the public certificate when `SIGNED_DIR` has one. It prints the version, from the INF's `DriverVer`.
3. Build `windows/setup` twice, for Windows on ARM with `--features guest` (the program) and for the Mac (the packer), then pack:
   `guesthouse-setup --pack --exe target/aarch64-pc-windows-gnullvm/release/guesthouse-setup.exe --payload PAYLOAD --version VERSION --out guesthouse-guest-setup.exe`.

To sign with your own certificate, sign the exes and DLLs in `PAYLOAD` before step 3, and the packed exe after it; signing the packed exe changes nothing the program reads. `guesthouse-setup --pack --uninstaller --exe ... --version VERSION --out PAYLOAD/uninstall.exe` makes the uninstaller ahead, so that it is signed with the rest.

Try it in a guest with `guesthouse-guest-setup.exe --dry-run`, which changes nothing.

The Windows graphics workflow stages the signed setup files as the `windows-pvg-setup-payload` artifact for step 3. Its separate loose-file publication serves older Mac apps and does not register a decoder.

### Video decode

Build with `sh ruxnmft/build.sh ROOT` before signing. Put both `ruxnmft.dll` (ARM64X, native ARM64 and x64 through Prism) and `ruxnmft32.dll` (x86) in the signing folder. Both need an embedded signature Windows trusts. The two 64-bit architectures share one COM registration. The installer invokes `media.ps1` for both registry views. It retains the current registered copies under `Decoders` while it updates the payload under `media`. Existing players may keep a DLL loaded until they close. The helper checks both files before changing registration. On a failed install or uninstall it attempts to restore the previous pair in reverse order and reports any rollback errors. Uninstall unregisters the copies it owns before removing the files. If a registered DLL is missing or its signature is invalid, repair the installation before uninstalling.

In a test guest run `vtprobe.exe --registered` to enumerate the transform for H.264 and HEVC and create it through COM. After removal run `vtprobe.exe --unregistered` in a fresh process. This checks that neither codec lists the transform and that COM reports the class as unregistered. Repeat both checks with ARM64, x64 and x86 builds of the probe.

In an isolated lab clone with synthetic USB sources only, `vtprobe.exe --synthetic` plays a 500 Hz tone and checks 1 kHz PCM and a two-tone YUY2 image from the Guesthouse USB devices. Feed the devices before starting the probe and impose a process timeout because a camera read can block. WaveOut completion alone does not verify the tone at the virtual output.

Use `vtprobe.exe --play STREAM h264 1920 1080 60` or `hevc` with an Annex B file and its `.idx` (byte offset, byte count and presentation frame number at 60 Hz). Leave the full index in place. The optional final number selects the first 60 presentation times, including any extra input needed to decode them. The probe drains, checks presentation times and durations, and draws numbered frames with GDI. It reports total decoded frames including references, frames in the interval ready by its deadline, and GDI submissions overall and by that deadline. A submission counts only as a draw request. Verify visibility independently at the guest desktop. The decoder uses the named virtio-serial port and handles one player at a time. Registration does not make it the preferred decoder or provide DXVA.

Run `vtprobe.exe --cadence 120` on a 1920 × 1080 desktop to check 120 numbered synthetic frames without the decoder. The optional count defaults to 60 and accepts 1 through 255. Use the same count for each `--play` test. At 60 fps, 120 frames span 119 intervals or 1.98333 seconds. Count each number on its first appearance at the exported desktop, even if a faster desktop shows that number several times.

The player queues up to six NV12 frames at 1080p and two at larger sizes. The desktop thread uses NEON for unscaled ARM64 conversion. It primes the window while the decoder fills the queue. At a reported 60 Hz it follows the compositor via DwmFlush. At higher rates the timer follows the original video timestamps. On a fast desktop (at least 90 Hz) it limits catch-up to a quarter of a video interval per frame to give the compositor time to consume a late bitmap. A 120 Hz virtual desktop gives each 60 fps timestamp two scanout opportunities. Verify `refresh_hz` in the output, since the guest can select a different mode.

Set `GUESTHOUSE_VDEC_STATS=1` in the probe process to log payload bytes, read count, time spent reading and time spent decompressing at session close. After playback, each `GDI` line gives the frame number, nominal deadline, time ready for the blit and time drawn in seconds from the start of input. The trace covers up to 32,768 frames. For longer clips within that limit, the top marker row carries the low byte of the frame number and the second row carries the high byte. The readiness and drawing deadlines include startup. The decoder duration includes any wait for a free display slot.

QEMU patch 0026 reduces notifications across multiple guest buffers. Windows vioser can still complete one read per 4 KiB descriptor. The client limits the requested read length accordingly and reuses compressed frame storage.

The peers negotiate display order and LZ4 independently. The Windows reader initially requests raw NV12. It times payload reads alone and requests compression below 150 MB/s, returning to raw above 200 MB/s. These are initial thresholds from a synthetic 1080p socket test. LZ4 costs about 8 ms per 3.1 MB frame on that host and typically saves about half the bytes. The host can always send raw NV12 when a block saves less than one eighth. Monitor the helper log for hardware use and actual payload bytes.

## The package of loose files

Mac apps from before the setup program fetch the driver as loose files. With the files signed, `release/package.sh SIGNED_DIR OUT_DIR` lays that package out: each file under the name it's published by, a `.sha256` beside each, and `guesthouse-windows-driver-latest.json`. `SIGNED_DIR` holds `ruxnwddm.sys`, `ruxnwddm-full.inf`, `ruxnwddm-full.cat`, `ruxnumd.dll`, `winemetal.dll`, `ruxndxgi.dll`, `ruxnd3d11.dll`, `ruxnd3d12.dll`, `ruxnvk.dll`, `ruxnvk_icd.json`, `ruxngl.dll`, the 32-bit x86 WoW64 files (`ruxnumd32.dll`, `winemetal32.dll`, `ruxndxgi32.dll`, `ruxnd3d11_32.dll`, `ruxnd3d12_32.dll`, `ruxnvk32.dll`, `ruxnvk32_icd.json`, `ruxngl32.dll`), `guesthouse-kosm-panel.exe`, and the public certificate as `ruxn-driver.cer`.

## Checking conservative rasterization

On a Windows guest with the driver installed, run in a command prompt

```bat
d3d12conservative.exe
d3d12conservative-x64.exe
d3d12conservative.exe warp
```

It draws 64 triangles in every way the driver supports and compares them,
pixel by pixel, with what a calculation on the CPU says they touch. Then it
draws indexed strips with cuts and compares them with the same triangles in a
list. The last line should be `conservative rasterization PASS`. `warp` puts Microsoft's own
rasterizer through the same check. On Windows 11 build 26100 that one doesn't
pass: it leaves out triangles smaller than a pixel behind a geometry shader and
doesn't keep the order of ordered views everywhere.

## Checking D3D12 logic operations

Build DXMT and winemetal together when changing the pipeline interface.
On a Windows guest with the driver installed, run the two commands from
the test programs directory.

```bat
d3d12logic-x64.exe
d3d12logic-x64.exe warp
```

The first selects Kosmodrom through system D3D12. The second selects
WARP. Use `d3d12logic.exe` for native ARM64. The test compiles shader
model 5.0 shaders with the system D3DCompiler_47 DLL. The pixel shader
reads the background and source colours from two aligned offsets in an
upload buffer through a root CBV at b0. The test requires
RGBA8_UINT and compares the 16 operations, partial channel masks,
ordinary writes, a second XOR and an untouched control against CPU
results. It also checks RGBA8_UNORM and BGRA8_UNORM. For each of those
formats the test expects either correct pixels when advertised or
E_INVALIDARG on the first logic pipeline when unsupported.

## Checking ExecuteIndirect of many draws

`d3d12multi.exe` (`d3d12multi-x64.exe` under Prism) draws 17 lists of
commands through ExecuteIndirect and again one by one, and compares the
images. Each line should end with `ok` and the last with `PASS`. Add
`warp` for Microsoft's software adapter.

    d3d12multi.exe
    d3d12multi.exe time 240000 100000 7
    set RUXN_MULTI_DRAW=0
    d3d12multi.exe time 240000 100000 7

`time` prints how long seven passes with MaxCommandCount 240,000 take when
the count buffer says 100,000. `RUXN_MULTI_DRAW=0` goes back to one
indirect draw a command, as on a Mac without the feature. Another number is
the least MaxCommandCount handed over in one record (32 without it).
