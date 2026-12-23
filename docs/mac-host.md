# The Mac host

This is the Mac app: `mac/app/` is the GPUI desktop app (on `shared/ui`), `mac/screen/` is the standalone Rust + AppKit/Metal viewer, `mac/Agent/` is the background agent, and `mac/host/` is the Rust core. It runs Windows 11 for ARM or Ubuntu on Apple silicon, with the guest drawing on the Mac's GPU.

For Windows guests, [Osmose](app-windows.md#macos-on-apple-silicon) can show each program in a separate Mac window.

It is a preview, and both guest driver packages are published and downloaded automatically during an install:

- The Windows guest driver package (test-signed for Windows 11 ARM) is published at `https://files.ruxn.com/p/guesthouse-windows-driver/`. Express requires the package before Windows Setup starts.
- The Ubuntu guest's driver package is built from `guest/drivers/linux-pvg/` and our Mesa branch in [ruxnlabs/mesa](https://github.com/ruxnlabs/mesa), and published on files.ruxn.com by `.github/workflows/linux-package.yml`. If it cannot be reached, an Ubuntu install offers to go on without it.

The graphics process and native VMM are here: `mac/pvg-host` and `shared/vmm/`, below. The nightly build carries `guesthouse-vmm`, `guesthouse-pvg-host`, `libkosm_host.dylib`, `guesthouse-fsd`, `rmhost`, and the EDK2 firmware inside the app (`Contents/Helpers`, `Contents/Frameworks`, and `Contents/Resources/firmware`), each signed with the hardened runtime. `Contents/Resources/NOTICE.txt` says what is in the app, under what licence and where its source is. A build signed with a Developer ID runs only the copies inside its own bundle, takes no program path from Settings, the environment or a request, and the app and the agent talk over XPC only. Ad hoc and development builds keep lookup overrides and the Unix socket.

The guest's GPU is Kosmodrom, below: the guest's drivers send their work to the graphics process, which runs it on Metal 4. No device of Apple's ParavirtualizedGraphics framework is made, so a macOS update does not take a machine's screen away.

## How the pieces fit

These programs run for one machine. The app, the viewer and the agent are the person's own. The rest serve the guest, and are listed by what they may touch.

- The app, `mac/app`, shows the machines and their settings. It doesn't run a machine itself.
- The viewer, `mac/screen` (`guesthouse-screen`), runs in its own window per machine with a floating top pill, reading the guest's `IOSurface` frames from `rmframes` with no copy and displaying `BGRA8` or HDR `'RGhA'` surfaces on Metal.
  Hold the pointer briefly in the middle third of the top edge to show the controls. The speaker opens a per-VM volume slider and mute button. The camera and microphone buttons share the default Mac inputs until switched off or the viewer closes. The guest sees standard USB Video Class and USB Audio Class devices.
  The lightning button opens a movable card with Mac and guest GPU, CPU and RAM readings. Drag the card to move it. Click its close button or the lightning button to dismiss it. The guest agent supplies guest CPU and memory. Where those counters are unavailable, the card labels the VMM process figures separately. The Kosmodrom GPU figure measures completed Metal execution for that VM.
  In a Linux guest with the updated agent, run the installed agent with `--gpu-busy` for one reading. On Windows, run the installed agent with `-GpuBusy`. To install the standalone monitor, copy `guest/windows/gpu-monitor` into the guest and run `Install.cmd` there.
- The agent, `mac/Agent` on the core in `mac/host`, owns the running machines, so they carry on when the app quits. It starts `guesthouse-vmm`, `guesthouse-kosm-helper`, the graphics process, and any enabled helpers for each machine and talks to them over sockets.
  Shut Down and Restart ask the guest's helper first, whose own system then powers off without the desktop asking about unsaved work. Without a helper that can, or while a program in the guest holds shutdowns back, the agent presses the power button instead, which a desktop may answer with a question. A machine that is shut down because its window or the app was closed only gets the button.
  On wake or resume, the agent checks the guest clock. By default it only reports an old Windows helper that cannot set the clock. For testing, start the agent with `GUESTHOUSE_REPLACE_WINDOWS_HELPER=1` to let it offer the bundled helper to version 1 once per run. The Mac allows 60 seconds from the clock check to confirm the new helper. Windows keeps a backup and restores it if the replacement exits or remains unconfirmed for 60 seconds after starting. The update requires the original GuesthouseAgent scheduled task and runs inside the guest.

With the person's whole account, as any program of theirs:

- `guesthouse-pvg-host`, the graphics process in `mac/pvg-host`, one per machine. It serves the machine's graphics device, Kosmodrom's, with `libkosm_host.dylib`: the guest's work runs on Metal 4 in this process, so if it fails, it's this process that goes, not `guesthouse-vmm` or the agent. It hands the guest's picture to the viewer as IOSurfaces, through `rmframes`, with no copy on the way. It maps all of the guest's memory and uses the Mac's GPU.
- `guesthouse-share`, the WebDAV server for a Windows machine's shared folder (`shared/share`). `guesthouse-vmm` forwards connections from the guest to `10.0.2.4` on port 80 over `share.sock`. The server applies the folder's read-only or read-write setting. The agent ends it with the machine, and where no agent is left it ends by itself once `guesthouse-vmm` has gone.
- `rmhost`, while a machine may be seen from another device. It listens on the network, on the machine's port, and talks to `guesthouse-vmm` over its control socket (`vmm.sock`).

In a sandbox each enters by itself, once it has opened what it needs:

- `guesthouse-vmm`, the native hypervisor VMM in `shared/vmm/`, with the `com.apple.security.hypervisor` entitlement on macOS. It provides the `pvg-fwd` device (`kosm-only=on`) over shared memory, hands the graphics process the guest's memory and Kosmodrom's doorbell over a socket, and enters a Seatbelt sandbox.
- `guesthouse-kosm-helper`, the split helper process in `mac/kosm-bus-host/` that runs sandboxed networking, audio, and VirtIO-FS supervision outside `guesthouse-vmm` with zero entitlements.
- `guesthouse-fsd`, the VirtIO-FS file service in `mac/fsd/` for Linux shared folders. It enters a Seatbelt sandbox restricted to the selected folder before handling guest requests.
- The keeper, `guesthouse-pvg-host --keep` (`guesthouse-pvg-keep` in a list of processes), a child of the graphics process that holds `guesthouse-vmm`'s connection and the guest's memory, so that another graphics process can take over when one ends. It can open nothing, reach no network or service and start no program; it may only remove its own socket.
- `guesthouse-vdec`, the VideoToolbox hardware decode helper in `mac/vdec/`. The agent starts it with each Windows and Linux machine, and it decodes H.264 and HEVC for the guest over the virtio-serial port `com.ruxn.guesthouse.vdec`. For a Linux guest's VA-API driver (`guest/drivers/linux-pvg/vdec/`) it also decodes VP9 in profiles 0 and 2 and, on a Mac from M3 on, AV1 in profile 0; the driver asks for each and does not offer one that the helper or the Mac has not. In a Windows guest its other end is a Media Foundation decoder, `ruxnmft` (`guest/drivers/windows-pvg/ruxnmft/`), registered by Guesthouse Graphics setup for ARM64, x64 and x86 programs. It accepts Annex B access units with parameter sets in the stream or in the media type and returns packed NV12. The transform gives each port command five seconds (250 ms for CLOSE). After losing its session it waits for a clean point, reopens with the media type header and marks the first new output as discontinuous. Updated peers negotiate presentation order, end-of-stream drain and lossless compression of individual frames. The Windows driver reports no Direct3D 11 video decoder profiles, and there is no video encode for a guest. The decoder sandbox denies access by default. It allows the `vdec.sock` socket, system library and ICU reads, metadata on /var and /tmp, the virtualization status query, the named CoreMedia video decoder service and its IOSurface clients. When it ends while its machine runs, the agent starts another, at most three in a minute; after that the machine runs on without one.

[Keeping guests apart](security.md#on-a-mac) says what a guest gets if it takes one of them over.

To build the helper programs for the app:

```sh
sh mac/build-pvg-host.sh
sh mac/build-kosm-host.sh
sh mac/fsd/build.sh --helpers target/mac-helpers
sh mac/kosmfb/build.sh --helpers target/mac-helpers
```

That leaves the graphics process, `libkosm_host.dylib` (Kosmodrom, below), `guesthouse-fsd`, and `kosmfb.rom` in `target/mac-helpers/`, laid out for `mac/nightly.sh --helpers` (below). `mac/build-firmware.sh` stages the two EDK2 `.fd` files from Homebrew's `qemu` package at build time without bundling QEMU.

The graphics process is s3k000's work.

### Windows shared folders

For a Windows machine with a shared folder on NAT, the agent starts one `guesthouse-share` WebDAV server before `guesthouse-vmm`. Each guest connection to `10.0.2.4:80` opens a new stream to `share.sock` in the machine's private run folder. No TCP port opens on the Mac. The server takes at most 128 connections at a time and times out stalled reads and writes after 60 seconds. The agent that started it can replace it up to three times in a minute. Clients must reconnect after a restart. The server supports byte ranges and closes idle connections promptly after a response. Windows WebClient still applies its file size and directory limits. A read-only mapping refuses changes with HTTP 403, which Windows may report as error 1920.

### Kosmodrom

Kosmodrom is how Windows 11 ARM (by default, on protocol 1.10) and Linux guests reach the Mac's GPU directly on Metal. On Linux, KosmicKrisp built with Mesa's `-Dkosmickrisp-bridge=kosm` writes records into guest memory; on Windows, `ruxnwddm` + DXMT + KosmicKrisp do the same (supporting D3D12 with mesh shaders and GPU timestamps, D3D11, D3D9, Vulkan, and OpenGL, plus direct display, cursor, and `'RGhA'` HDR/EDR frames). `libkosm_host.dylib`, built from Mesa's `src/kosmickrisp/bridge/remote/host/`, reads those records in place in the graphics process and replays them on Metal. Mesa's `src/kosmickrisp/bridge/remote/PROTOCOL.md` describes the records.

The guest's whole display is Kosmodrom's too (protocol 1.9). The guest's kernel names each surface's pages to the dylib, which lays its textures over them, a program's and the display's alike. A frame is a record in Kosmodrom's kernel ring: the graphics process copies that surface on the GPU, from a texture the dylib hands out (`kosm_host_own_surface_texture`), into the frame it publishes with `--frames`, and answers with Kosmodrom's interrupt. The frames it publishes are made anew when a record's size is not theirs. In a development build, `GUESTHOUSE_KOSM_ZERO_COPY_SCANOUT=1` in the agent's environment leaves the copy out and hands readers the guest's own surface. That saves GPU time, but the guest may draw into a surface a reader still holds, so a reader can see two frames in one. The cursor comes the same way, its place and whether it shows in each record and its picture when that changed (read from the guest kernel's memory and copied before anything else is done with it). The mode list goes the other way: the control socket's `modes` and the viewer's size are written into Kosmodrom's kernel block with its interrupt. A surface's memory goes back to the guest only when Metal has let go of everything over it. `status` ends in `kosm on|off shown N refused N cursor N` and the copy counts.

The device is `guesthouse-vmm`'s `pvg-fwd` (`kosm-only=on`): a PCI function of its own identity, 1af4:10f1, with Kosmodrom's BAR 4 and four MSI vectors, the third Kosmodrom's. The guest needs a driver package that knows the device: Windows 0.3.239 or newer, Linux 0.1.16 or newer. A guest with an older one has the firmware's picture only, until its driver is updated. The id is not a registered one yet.

The graphics process loads `libkosm_host.dylib` from beside itself (in the app, `Contents/Helpers/`) and checks it speaks the process's interface; without it the machine doesn't start. The guest's driver takes it if its protocol has the same major version. `GUESTHOUSE_KOSM_HOST` names another dylib for a try.

The dylib checks the guest's records itself, as section 9 of `PROTOCOL.md` says, and section 14 lists what it does not keep apart yet, among them one guest process's shaders from another's memory. `mac/build-kosm-host.sh` builds the dylib from the Mesa commit it names, the one whose `kosm_protocol.h` the guest's driver carries, and the nightly puts it in the app.

### The picture before a driver

A guest's firmware and installer show only if the device carries a driver for them: its option ROM. `mac/kosmfb` is ours: a small UEFI driver that puts a framebuffer on the device's early framebuffer registers and publishes it as a Graphics Output Protocol. Every machine gets `kosmfb.rom` from `Contents/Resources/firmware` in the app, or from its own folder if that has one, so the boot prompt, Setup's pages and an installer show, and so does Windows until its driver runs. The firmware's framebuffer is guest memory: `guesthouse-vmm` tells the graphics process where it is, and the process copies it into the published frame ten times a second until the guest's kernel driver shows its first frame. Without the ROM the start is dark until then, about ten seconds.

### A Windows install

In **New Machine → Install Windows**, use **Download** to open [Microsoft’s ARM64 download page](https://www.microsoft.com/software-download/windows11arm64). Select the multi-edition ISO and a language there. Compare its SHA-256 with Microsoft’s value. **Choose** also takes any ARM64 Windows 11 ISO you already have. The app checks the ARM64 boot file, Windows Setup and at least one ARM64 Windows 11 image (build 22000 or newer) in the WIM or ESD. These checks identify the image but do not authenticate the ISO. Allow about 30 GB free after downloading it.

Express suggests 4–8 GiB of RAM and up to eight cores, depending on the Mac. The virtual disk starts at 64 GiB and grows as Windows writes to it. This VM lacks TPM and Secure Boot and uses the existing test-signed Windows driver. Microsoft support and Windows updates are not guaranteed on this configuration.

The agent checks the signed Kosmodrom package and pinned VirtIO files before booting. It answers the DVD prompt, partitions the new disk, lets you pick the edition when an ISO carries more than one, and enables offline account setup so you can create a local account without signing in to Microsoft. Review the licence, supply your own product key if you have one, and set up your account on the Windows screen. Use **Watch It Install** to return to that screen. Express never supplies account details, a key or licence consent. The old agent request without the Express flag retains its original unattended behaviour.

After the first administrator sign-in the installer runs the graphics package, installs the network driver and sets up Guesthouse Tools. Sign in again after the automatic restart. Guesthouse checks the display, driver version, network, update task, serial driver and clipboard helper, and asks the running guest agent for its version. The progress bar is an estimate. If the disk goes quiet for five minutes, check the Windows screen for prompts.

Once Windows Setup starts, shut down the guest to pause it. Choose **Try Again** to resume with the existing disk and firmware. A failed Tools check keeps the RUXN drive attached for repair. Follow the error on screen before retrying. For later driver updates shut down the guest and use **Display**. The existing updater checks the signed release, applies it on the next boot and verifies the active driver, including after a required restart.

Express shows a Windows report after sign-in. Open **Display** to check again. The report checks helper processes in the active session, both decoder registrations, the shared drive and selected services. It does not play a video or try a network login.

Windows serial ports use the prefix `com.ruxn.guesthouse.`. The installer grants interactive users read and write access to the clipboard device alone. The SYSTEM agent renews device permissions when it opens its port. It never grants interactive access to a whole class. A migration from the old class rule restarts Windows once.

| Port | Who uses it |
| --- | --- |
| `agent` | GuesthouseAgent, SYSTEM. No interactive access. |
| `clipboard` | The signed-in user's clipboard and drag and drop helper. |
| `apps` | The signed-in user's Osmose helper, only when Osmose is enabled. |
| `vdec` | The Media Foundation decoder loaded into a user's player. |

Shared drives use WebDAV through the Windows WebClient service. They have no serial port.

To remove the Mac guest tools and Guesthouse Graphics, finish any pending update, close Windows applications and run this in an administrator PowerShell window inside the guest.

    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Guesthouse\guesthouse-remove.ps1"

Restart Windows afterwards. The script lists what was removed and what remains. To also remove the current package's driver certificate or turn off test signing, append `-RemoveCertificate` or `-DisableTestSigning` to the same command **before** uninstalling. Other test drivers may stop working. VirtIO drivers, personal files and Windows settings without a saved previous value stay in place.

### Updating Windows Tools

Shut Windows down and choose **Display → Update Windows Tools**. Start Windows
and sign in after any required restart. Display shows the agent's report when
you reopen it. A graphics driver update also carries the session helpers.
Guests predating the startup task need the one-time administrator command shown
in Display. App bundles with GuesthouseOsmose.exe install it for each sign-in.

### Unattended Windows sign-in

For new non-Express Windows installations, the first sign-in installs the driver.
The reboot signs in once more to finish desktop setup. Windows asks for credentials
on subsequent starts. The elevated cleanup task removes the Winlogon password,
the LSA secret and the cached answer file. It disables automatic sign-in even if
the desktop script fails to finish within 150 seconds.

Only automation that needs a desktop after every reboot should include
`"keep_windows_auto_logon": true` in its `install` or `start_over` request. Windows
then keeps the password as an LSA secret. Anyone with console access can use the
account after a restart. The app leaves this off. Express and Linux reject the
option. Updating the tools on an existing machine leaves its sign-in settings alone.

See `mac/README.md` for how to build it.

## Nightly builds

A nightly build of the Mac app is built by hand, on a Mac, with `mac/nightly.sh`. It builds the checked-out commit in Release, stamped with the commit's date and its first 8 hex digits, and puts in the programs it is given with `--helpers` (below). It signs every program in the app with the hardened runtime, inside out, checks the signatures, makes a compressed disk image and signs that too, and, when it is given a notary key, notarises and staples. It writes `Guesthouse-nightly-YYYYMMDD-<8 hex>.dmg`, its `.sha256` and `guesthouse-macos-nightly.json` (version, commit, date, file, size, sha256 and the lowest macOS) into the output folder, and uploads nothing. It works in two parts, `--stage FOLDER` (the build, which needs no key) and `--from-stage FOLDER` (the signing, which builds nothing); with neither, both run. The identity and the notary key come from the environment and are never printed; a `.p12` goes into a keychain the script makes and deletes. With no identity it signs ad hoc, and with no notary key it doesn't notarise, and says so. The app's Settings can look for a nightly: Updates, Look for nightly builds, which is off unless you turn it on.

The first one was published on 2026-11-28.

The repo also carries `.github/workflows/mac-nightly.yml`, which does the same in jobs on a GitHub-hosted Mac (the `xcode-27` image): the helpers in one job, the app in another, the signing in the one job that has the keys, and then a check and the upload to files.ruxn.com. It is started by hand and does nothing on a pull request or when `main` hasn't changed since the last nightly. It needs these:

- An environment called `mac-nightly`, limited to `main`, with five secrets: `MAC_SIGN_P12_BASE64` and `MAC_SIGN_P12_PASSWORD` (the Developer ID Application certificate and its key), `MAC_NOTARY_KEY`, `MAC_NOTARY_KEY_ID` and `MAC_NOTARY_ISSUER_ID` (an App Store Connect key that notarises). `mac/nightly.sh` never prints them and puts the certificate in a keychain of its own that it deletes.
- The Worker behind files.ruxn.com taking `mac-nightly.yml` for the project `guesthouse-nightly`, whose files are at `/p/guesthouse-nightly/`, as it takes `release-files.yml` for `/p/guesthouse/`. It takes only `Guesthouse-nightly-YYYYMMDD-<8 hex>.dmg` and its `.dmg.sha256` (written once), and `Guesthouse-nightly.dmg`, its `.sha256` and `guesthouse-macos-nightly.json` (which are replaced). The upload has no secret: `scripts/files-publish.sh` sends the job's GitHub OIDC token.
- For the 14-day cleanup (`mac-nightly-cleanup.yml`), the repository variable `FILES_BUCKET` and an environment `mac-nightly-cleanup` with the bucket's keys. Without them the cleanup does nothing.

A nightly is the release's major and minor with the date as the patch (`0.1.20261128`), so it is newer than the release it follows and older than the next one.

## Helpers inside the app

`mac/nightly.sh --helpers FOLDER` puts the programs the app runs inside the app, each signed with the hardened runtime and its own entitlements (`mac/Nightly/entitlements/NAME.entitlements`, none if there is no file). The folder is laid out as the app wants it:

- the programs (`guesthouse-pvg-host` and `rmhost`) and `libkosm_host.dylib` go to `Contents/Helpers`, beside what `mac/build.sh` already put there (`guesthouse-vmm`, `guesthouse-kosm-helper`, `guesthouse-fsd`, `guesthouse-screen`, `guesthouse-vdec`, `guesthouse-vm`, `guesthouse-share`, `guesthouse-frame-snap`, and `ruxn-mcp` when `GUESTHOUSE_MCP_DIR` was set for the build), where the app looks for them first and the graphics process looks for the dylib;
- `Resources/` goes to `Contents/Resources`: the EDK2 firmware (`edk2-aarch64-code.fd`, `edk2-arm-vars.fd`) and the firmware option ROM (`kosmfb.rom`, built by `mac/kosmfb/build.sh`, which the helpers job runs) in `Contents/Resources/firmware`;
- `Frameworks/` goes to `Contents/Frameworks`: libraries `swtpm` needs.

`sh mac/rmhost/build.sh --helpers FOLDER` puts `rmhost` in such a folder. `guesthouse-vmm` needs the hypervisor entitlement; the graphics process needs no entitlement, so it has none in a signed build, and in an ad hoc build only the one that lets it load `libkosm_host.dylib`. `guesthouse-kosm-helper`, `guesthouse-vdec`, `guesthouse-fsd`, and `guesthouse-share` have none. The decoder `mac/build.sh` puts in the app is `mac/vdec`'s program, the one that enters its sandbox; `mac/vdec/build.sh` builds the same decoder without one. `sh mac/build-pvg-host.sh`, `sh mac/build-kosm-host.sh`, `sh mac/fsd/build.sh --helpers FOLDER`, and `sh mac/build-firmware.sh` populate the rest of the helpers folder.

`sh mac/Nightly/check-bundle.sh APP_OR_DMG` looks at such an app and changes nothing: each program is in `Contents/Helpers` (`guesthouse-vmm`, `guesthouse-kosm-helper`, `guesthouse-fsd`, `guesthouse-vdec`, and `guesthouse-share` among them, `libkosm_host.dylib` beside the graphics process, and no `qemu-system-aarch64`), every Mach-O file has the hardened runtime and the app's identity, `guesthouse-vmm` and the helpers have the entitlements above and no others, and the decoder is the one that enters its sandbox. `--lookup` also runs the app's own lookup on it.

The helpers that serve a machine, the graphics process and the decoder, keep these conventions, which the agent relies on:

- **Arguments.** `--socket PATH` is `guesthouse-vmm`'s end. The graphics process also takes `--frames NAME`, `--control PATH` and `--resume PATH`. Nothing the guest can influence is an argument. A wrong command line gets the usage line on standard error, byte for byte as before: `pvg-host: usage: …` and exit status 1 from the graphics process, `usage: … --socket /path/to/vdec.sock` and 2 from the decoder (`mac/pvg-host/tests/usage.rs`, `mac/vdec/tests/decoder.rs`).
- **The log and last words.** A helper writes lines that start with its name and a colon (`pvg-host: `, `guesthouse-vdec: `) to standard error. The agent puts its standard output and error in its log in the machine's run folder, and adds to that log when it starts another in its place. The last line that isn't blank and isn't the agent's own is the helper's last words: the reason the app shows when the graphics process ends first, and the words in the agent's line when the decoder ends.
- **Exit.** The graphics process leaves with 0 when `guesthouse-vmm` has gone, a machine's ordinary end, and with 1 and its reason as its last line on any failure. The decoder connects again whenever `guesthouse-vmm` drops it, and leaves with 0 when the process of `--vmm-pid=PID`, its machine's `guesthouse-vmm`, has gone, or when it is ended. The agent reads neither's exit status.
- **Files in the run folder.** A pid file (`host.pid`, `vdec.pid`) holds the process's id and start time, by which an agent that starts again finds it running, and the log is beside it (`host.out`, `vdec.out`). The graphics process also has `host.args` (what it was started with, for one in its place), `host.sock` (`guesthouse-vmm`'s end), `host.keep` (the keeper's) and `control.sock`. The decoder connects to `vdec.sock`, which `guesthouse-vmm` listens on. Every run of a machine uses these names, so whoever clears up after a run holds the lock on the machine's folder meanwhile, and a start waits for it.
- **Readiness is the socket.** The graphics process does everything that can fail before it binds `host.sock`, and the agent starts `guesthouse-vmm` once that socket is there; it gives it 5 seconds. The decoder has nothing to wait for: it connects to `vdec.sock` once `guesthouse-vmm` is up, and again after `guesthouse-vmm` drops it.
- **`GUESTHOUSE_JAIL`.** The keeper and the decoder enter their sandbox by themselves. With `GUESTHOUSE_JAIL=off` in their environment they don't, and say so in one line (`guesthouse-vdec: running without a sandbox (GUESTHOUSE_JAIL=off)`). If entry fails, both log why. The decoder exits before it connects, and the keeper continues without confinement. The keeper says nothing when it went in, as its line would become the graphics process's last words.
