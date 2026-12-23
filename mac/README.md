# Guesthouse for macOS

A Mac app that runs Windows and Linux virtual machines on Apple silicon. Guests with a matching Kosmodrom driver can use the Mac's GPU. The desktop window (`mac/app`) uses the shared GPUI UI (`shared/ui`), the viewer (`mac/screen`) is a standalone AppKit/Metal window with a floating top pill, and a background agent (`mac/Agent`) owns the running machines so they carry on when the app quits. It shares its rules with the Linux and Windows hosts through the crates in `shared/`, and the Mac's part of it is `mac/host`.

I'm saying the awkward parts first, because you should know them before you build it.

## Kosmodrom Monitor

Press **Command-K**, choose **Kosmodrom Monitor** and double-click the selected launcher in Finder. The [profiling guide](../tools/kosm-monitor/kit/README.md) explains how to start a Windows game with the bundled scripts, follow driver activity and compare reports. The tools require Python 3.9 or later on the Mac. They run only on request.

## What you should know

- Guesthouse isn't made, endorsed or supported by Apple. macOS and Apple silicon are theirs.
- It is not on the App Store and won't be. The App Store's sandbox would not let it do this. You build it, or you take a build signed with a Developer ID.
- It needs macOS 27 and a Mac with Apple silicon.

## Installing Linux

In **New Machine**, choose **Express Linux Install** for Ubuntu 26.04, Fedora 45 or Debian 13 with GNOME, KDE Plasma or Minimal (Weston). Guesthouse downloads the image, checks it against the distribution's published checksum and sets up the account, desktop and drivers. You can also supply a local image for the selected release. Use the ARM64 live-server ISO for Ubuntu, the generic ARM64 cloud archive for Debian or the generic aarch64 cloud image for Fedora.

Choose **Custom Linux ISO** to run a distribution's own installer. Use an ARM64 (aarch64) ISO that boots via UEFI and supports the virtual hardware, including NVMe and USB. Choose the CPU count, memory and disk size, then click **Create**. Guesthouse starts the machine with a blank disk and the ISO attached read-only. Keep the ISO at its original location until you eject it.

For a recognized Alpine Standard aarch64 ISO, Guesthouse attaches a temporary read-only configuration disc. It tells Alpine to load `simpledrm` when its modules become available, so the login prompt appears in the viewer. The original ISO stays unchanged. Guesthouse skips this step if the ISO already contains an Alpine configuration overlay.

For the official **Kali Linux 2026.3 ARM64 installer** (`kali-linux-2026.3-installer-arm64.iso`), Guesthouse checks the image against its published SHA-256 and starts **Graphical install** directly. You still choose the disk, account and desktop. The installer uses the viewer and adds a [display rule](host/src/agent/kali-display.finish) so LightDM can start on the EFI framebuffer. The ISO stays unchanged. Other Kali images, including customized images, keep their own boot menu.

With the [Kali graphics packages](../guest/drivers/linux-pvg/package/kali/README.md) in the app, choose Xfce for automatic Kosmodrom setup. The first disk boot installs both packages offline before login. The installer kernel (`7.1.5+kali-arm64`) has a prebuilt module. On the first kernel update a separate service uses Kali's configured repositories to install DKMS and matching headers. Allow the build to finish before rebooting. If the first boot already uses a newer kernel, reboot after DKMS finishes. The EFI desktop uses software rendering until a compatible module is available.

If the screen stays on the boot menu or goes blank, open **Overview → Open Serial Console** and press Return. This connects Terminal to the guest's serial port. As a fallback on Alpine, sign in as `root` and run `modprobe simpledrm`.

When installation finishes, shut down the guest, choose **Storage → Linux installer ISO → Eject** and start the machine from disk. If Kali reboots to the installer's language selection after reporting completion, turn the machine off there and eject the ISO before restarting. The serial console remains available while the machine runs. With a custom ISO, install your preferred desktop in the guest.

On **Alpine Standard 3.25 aarch64**, builds that include the [Alpine graphics packages](../guest/drivers/linux-pvg/package/alpine/README.md) also prepare Kosmodrom for a normal `setup-alpine` installation in `sys` mode. Keep networking enabled and choose a package mirror. On the first disk boot OpenRC checks the LTS kernel version and package signatures, downloads dependencies from Alpine and loads the driver. Kosmodrom takes over the display automatically when ready. Other distributions need their own compatible driver.

If the kernel does not match the bundled module, the guest can keep using `simpledrm`. Check `/var/log/guesthouse-kosm.log` in the guest. If a mirror was unavailable, reboot with networking or run `rc-service guesthouse-kosm start` before starting the desktop. An existing installation does not receive APKs just by starting it with a newer Guesthouse app.

## What works

- Making a machine from a disk image, installing Windows 11 for ARM from an ISO you give it, or installing Linux as described above.
- Starting, shutting down and turning off a machine, with the machine's screen in a window, the keyboard and the mouse.
- In Advanced → Startup & Sleep, turn on **Pause When This Mac Sleeps** for a Windows or Linux machine. The agent checks this setting each time the Mac goes to sleep. It tries to pause a running machine within three seconds and resumes it on wake. A machine you paused yourself stays paused. Installations are skipped. The machine stays in memory and needs the agent running. The setting is off by default. Use `guesthouse-vm set MACHINE pause-on-sleep on` or `off` and check with `guesthouse-vm show MACHINE`.
- Turn on **Clipboard** under **Sharing** for each machine you want to share with. It starts off. Once enabled, the default **Mac → Guest** mode is **Automatic**, including on existing machines without a mode setting. While one of this machine's windows has focus, the viewer advertises the available formats to a compatible helper. Any guest program can request the contents before you paste. The Linux text helper requests them immediately. **On Command** requires **Send Mac Clipboard to Guest** from the viewer menu (Control-Command-V). That command also works with older helpers in Automatic mode. **Off** stops sending to the guest. The viewer skips items marked concealed, transient or automatically generated. It never automatically forwards a copy marked as coming from a guest.
- **Guest → Mac** lets guest copies replace your Mac clipboard only while this machine has focus. A background copy can arrive when you return to its window. **Plain Text Only** limits both directions to text up to 1 MiB. File copies and drags have separate switches for each direction. Turning off a direction or using plain text disables both for that direction. Changes apply while the machine runs.
- Check settings with `guesthouse-vm show MACHINE`. Use `guesthouse-vm set MACHINE clipboard-to-guest automatic`, `command` or `off`. The other keys take `on` or `off` and are `clipboard`, `clipboard-to-mac`, `clipboard-plain-text`, `clipboard-files-to-guest`, `clipboard-files-to-mac`, `clipboard-drag-to-guest` and `clipboard-drag-to-mac`. In `machine.json` replace hyphens with underscores and use JSON booleans for switches.
- The guest's end is a helper in the Linux driver package's desktop (`guest/drivers/linux-pvg/package/desktop/clipboard`), which needs `wl-clipboard`. The way back to the Mac needs a desktop with Wayland's data-control protocol, which Plasma has; it has been tried with Fedora and Plasma only. A Windows machine's end is `guest/drivers/windows-pvg/clipboard/`, which its install compiles in the guest and starts at every sign-in; it needs virtio-win's serial driver (`vioser`), which the install takes from virtio-win's pinned ISO and puts in at the first logon. The helper runs with the person's ordinary rights, and vioser's ports let only SYSTEM and administrators open them, so the install grants interactive users read and write access to the clipboard port alone. The SYSTEM agent renews individual grants at boot and after a serial device restart. A helper that is in but whose port is still shut to them is reported as not in (`0xportclosed`, with the helper's version). On Windows 11 ARM the helper started automatically at sign-in for both an administrator with UAC enabled and a local standard user. The standard user copied files in both directions with two tabs open in the same Explorer window.
- With the Windows v2 helper the same switch shares screenshots (PNG, TIFF on the Mac and bitmap on Windows), RTF with plain text, and file copies. Install Clipboard Support or a driver update offers the new helper on older Windows installations. Sign out and back in if prompted. Finder copies always require confirmation on the Mac before the helper receives the files, including when Explorer requests them during a paste. Files copied in Explorer become temporary file URLs on the Mac. Paste before closing the viewer or turning sharing off.
- For a copy into Windows, bring a local Explorer folder to the foreground and drag Finder items onto the viewer. The helper copies to the selected tab. Keep the same tab and folder open until the copy finishes. If the helper cannot identify the tab or detects a tab change, it cancels the drop. When another application is in front, the destination is the Windows Desktop. It adds a number on conflicts. To copy out, use an unlocked pointer and move an Explorer drag through the Mac target and past the right edge of the viewer window. Keep holding until the Mac drag takes over, then release over Finder. The viewer shows progress for outgoing binary transfers of at least 1 MiB. Escape or leaving the viewer cancels a pending clipboard send. An item already delivered can stay in place. If the helper restarts, send the item again. The older guest agent can still receive a drop on the guest Desktop without the new clipboard channel. This also requires sharing and Drag to Guest, and it flattens folders.
- Each binary item is limited to 64 MiB including the file tree, with up to 100 entries and 32 levels. Links are rejected. Images are limited to 32 million pixels, RTF to 4 MiB plus the text. A copied tree carries names, directories and file contents only. On the Mac, the viewer stages incoming items privately and adds the macOS quarantine attribute. It skips transfers with .app components or bidirectional formatting controls in names, and those whose top-level items have a name with a leading dot. The session helper and Mac verify SHA-256 before publishing. What the guest sends is rewritten before a Mac program sees it: an image is decoded in the viewer by a decoder in Rust and passed on as a new PNG of its pixels alone, and RTF is reduced to text, formatting and links to web or mail addresses (no pictures, objects, fields or other links); when that fails the plain text is pasted. `"clipboard_plain_text": true` in a machine's machine.json limits its clipboard to plain text in both directions. See [the Windows transfer notes](../guest/drivers/windows-pvg/clipboard/README.md).
- Linux and Windows machines have audio output through the Mac via `guesthouse-kosm-helper` when `sound` in the machine's `machine.json` is on (the default). Otherwise the device is silent.
- With the machine off, use `guesthouse-vm set MACHINE disk-flush full`, `fsync` or `none`. Check the saved choice with `guesthouse-vm show MACHINE`. The `disk_flush` setting in `machine.json` applies to the main image, writable extra disks and the USB stick. The default `fsync` keeps the existing macOS sync behaviour, which can leave data in the drive's write cache. `full` also asks the drive to empty that cache, which can slow frequent writes. It requires a filesystem that supports `F_FULLFSYNC`. A failed full flush reports an I/O error. **Only use `none` for disposable data.** It ignores guest flushes and a crash can corrupt the disk.
- The screen viewer can share the Mac's default microphone or camera with a running Linux or Windows machine. Each input starts off. Use its button in the screen window's top controls and grant Guesthouse Microphone or Camera access when macOS asks. These controls are per viewer and are not saved in `machine.json`. Turning one on connects a virtual USB Audio Class microphone or USB Video Class camera over `mic.sock` or `camera.sock` until you turn it off or close the viewer. The Rust viewer's media path has fixture coverage and the USB devices were exercised in Fedora. End-to-end capture on Windows with the Rust viewer has not been verified.
- Shared folders for Linux (VirtIO-FS via `guesthouse-fsd`) and Windows (`guesthouse-share` WebDAV over NAT networking).
- Hardware video decode for Windows guests, H.264 and HEVC, through VideoToolbox in `guesthouse-vdec` (`mac/vdec/`). The agent starts it with each Windows machine when the helper binary is available, and the guest reaches it over the virtio-serial port `com.ruxn.guesthouse.vdec`. The guest's end is a Media Foundation decoder, `ruxnmft` (`guest/drivers/windows-pvg/ruxnmft/`), that takes H.264 or HEVC and gives NV12. Guesthouse Graphics setup registers it for ARM64, x64 and x86 programs. The transform and the Mac negotiate presentation order and lossless LZ4 blocks on the serial port. A peer from before this negotiation still uses raw NV12 in decode order.
- Hardware video decode for browsers and players in a Linux guest, through the same `guesthouse-vdec`: H.264, HEVC, VP9 in profiles 0 and 2 and, on a Mac from M3 on, AV1 in profile 0. The guest's end is a VA-API driver, `kosm_drv_video.so` (`guest/drivers/linux-pvg/vdec/`), in the Linux driver's package from 0.1.24 on. The Mac's GPU copies each picture into memory of the guest's, which a browser shows without a copy of its own. Eight videos of 3840x2160 are decoded at a time, and pictures of 10 bits up to 5120x4368; what is beyond that a browser decodes itself, except HEVC, for which it has no decoder.
- For a Linux machine on NAT, Large MTU is on by default (`"large_mtu": false` in `machine.json` opts out, and the switch in Network toggles it for the next start). When Kosm-Net is active, it uses a 32768-byte MTU on the virtual link; otherwise the link uses 1500 bytes.
- A Linux machine's processors in x86's memory ordering, for x86 programs under FEX: **x86 Memory Ordering (TSO)** on the machine's Processor & Memory card, or `guesthouse-vm set MACHINE tso on`, from the next start. `auto` takes the choice out of `machine.json` again and is off for now, and `guesthouse-vm show MACHINE` says which it is. With it on, `guesthouse-vmm` sets the mode on every virtual processor, and a Mac that refuses it doesn't start the machine, as FEX would then run without any ordering. The guest learns it at every boot from the firmware file `opt/com.ruxn.guesthouse/tso`, which is there only when the mode is on; FEX's own ordering can be turned off in the guest then, and only then (`FEX_TSOENABLED=0`). The Linux driver package's desktop does that at every boot before anyone signs in (`guest/drivers/linux-pvg/package/desktop/fex-ordering`): `FEX_TSOENABLED=0` for every session while the file says 1, `1` otherwise. Tried with Fedora 45 and Plasma.
- Every machine's graphics device is Kosmodrom's: `guesthouse-vmm`'s `pvg-fwd` (`kosm-only=on`), a PCI function of its own (1af4:10f1), and the graphics process `guesthouse-pvg-host`, which loads `libkosm_host.dylib` and runs the guest's work on Metal 4. The guest's programs, its buffers and its whole display go through Kosmodrom (protocol 1.9), so a guest needs a driver package that knows this device: Windows 0.3.239 or newer, Linux 0.1.16 or newer. A guest with an older one starts with the firmware's picture only, until its driver is updated. The firmware's picture comes from `kosmfb.rom` (`mac/kosmfb`), in `Contents/Resources/firmware` in the app. Every Linux guest is told `kosm` at every start as the firmware file `opt/com.ruxn.guesthouse/graphics`. The `graphics`, `graphics_device`, `default_graphics_device`, `guest_graphics` and `option_rom` keys of an older `machine.json` are ignored.
- The Windows graphics driver and the Ubuntu one, installed at the end of an install. The Windows driver is test signed, so a Windows guest runs with test signing on.
- Viewing a machine from another device, with pairing. It needs `rmhost`, which is in `mac/rmhost` and built with `sh mac/rmhost/build.sh`.
- Sending a bug report, with a preview of what is in it first.
- Snapshots of a machine that is turned off: taking one, going back to one and deleting one. Each is a clone of the disk and the firmware settings, so it shares space with them until either changes.

## What doesn't work yet

- There is no stable release yet, only nightly builds. The nightly builds are signed with a Developer ID and notarised. Automatic installs download the published Windows or Linux guest driver packages.
- Windows 11 ARM64 Express opens Microsoft’s download page and checks the ISO you select. Complete licence and account prompts inside Windows. See [the Windows install guide](../docs/mac-host.md#a-windows-install).
- There is no video encode for a guest, and the Windows driver offers Direct3D 11 no video decoder (it reports no decoder profiles), so only Media Foundation reaches the decode.
- A snapshot of a running machine. A machine has to be turned off to take one or go back to one, and its disk has to be on an APFS volume with its folder.
- An install doesn't set a guest up for sound yet. A Fedora guest sees the card and has no driver for it until `kernel-modules` is installed for its kernel, as Fedora's cloud image leaves the sound drivers out, and it has no sound server.
- The screen window doesn't pass every key to the guest. Command-Tab, Mission Control, and the Globe key stay with the Mac.
- It has been tried on one Mac and one kind of GPU. Expect rough edges.

## How much memory a machine holds

`guesthouse-vm telemetry` shows what each running machine is set to have and, as **guest RAM resident**, how much of that is in the Mac's memory now. That is the figure to read, and the total adds only that. The app's memory card uses it too, and so does the screen when the guest doesn't report its own use.

It counts each page once, whoever touched it. It leaves out what macOS has compressed and what the guest has given back, and it isn't all a machine takes: the virtual machine's own memory and the graphics process come on top. A machine started by an older app shows `guest RAM not read` until its next start, and is left out of the total.

The second line has two counters of the virtual machine's process, **VMM RSS** and **VMM footprint** (which has compressed memory too). macOS adds a page to them once for each mapping it was touched through, and the guest's RAM has two: the guest's own and the one the process reads and writes disks through. So they can come to more than the machine is set to have without anything leaking, and they are marked with `*`.

## Choosing an extra disk controller on Linux

The boot disk and new data disks use NVMe. For a Linux guest with the
`virtio_pci` and `virtio_blk` drivers, you can change the controller of
an individual data disk. Shut the machine down first. In Storage under Virtual Disks,
choose NVMe or VirtIO block with an I/O thread below the disk's path.
For the command line, check the disk number
against its path each time, as removing a disk renumbers later entries.

```sh
guesthouse-vm disk Fedora list
guesthouse-vm disk Fedora controller 1 virtio-blk-iothread
```

The app shows the controller next to each disk not on NVMe. Use `virtio-blk`
or `virtio-blk-iothread` for VirtIO block storage. Each VirtIO disk gets
one queue per virtual CPU up to four. The raw image and its read-only
setting stay the same. To switch back, run
`guesthouse-vm disk Fedora controller 1 nvme` while the machine is off.

Linux device names and by-id links change with the controller. Check
`/etc/fstab` and use filesystem UUIDs or partition UUIDs before switching.
For a Linux guest whose initramfs includes `virtio_pci` and `virtio_blk`
and whose mounts and kernel command line use UUIDs, you can also switch the
boot disk (`bootindex=1`) to `virtio-blk-pci` on a dedicated non-polling
IOThread (`sys-io`) while the machine is off:

```sh
guesthouse-vm set Fedora system-disk-virtio on
```

Set `"system_disk_virtio": false` (or `guesthouse-vm set Fedora system-disk-virtio off`)
to return to NVMe (the default).
The selection travels with a duplicate or export. An app from before
this setting ignores it and starts the disk on NVMe, so the guest sees
the same data under a different device name. Machine snapshots do not
back up extra disk data. Windows guests keep NVMe: the Mac's Windows
install does not bring virtio-win's disk driver (viostor).

## Build

You need Xcode 27, XcodeGen and Rust with the `aarch64-apple-darwin` target. The native VMM is in `shared/vmm`, the graphics process is in `mac/pvg-host`, and `docs/mac-host.md` says how to build the helpers. The nightly build carries them inside the app. An app you build yourself finds them through its Settings or an environment variable, or in `Contents/Helpers` if you put them there with `mac/nightly.sh --helpers`.

```sh
./build.sh
```

That runs `build-core.sh` (cargo builds the GPUI app, the viewer and the Rust core, `mac/host`, with its `guesthouse-share` and `guesthouse-vm`; it also builds `guesthouse-frame-snap` and `guesthouse-vdec`), `xcodegen generate` and `xcodebuild`. The app ends up in `build/dd/Build/Products/Release/Guesthouse.app`, signed ad hoc, or with your certificate if you set `GUESTHOUSE_SIGN_IDENTITY`.

The core's tests run without a guest:

```sh
cargo test -p guesthouse-host-mac
```

## Sharing folders with Windows

With the machine shut down, go to **Sharing**. Choose a folder or turn on
**Mac Folders** to put Desktop, Documents and Downloads on one drive.
Each starts read-only. Choose Off to keep a folder private or Read & Write
to allow changes and deletion. Windows libraries stay where they are.
Shut down Windows to change or remove these permissions.

The agent opens the selected folders when the machine starts. If macOS asks,
allow access for each folder you want to share. To change a denial, use
**System Settings → Privacy & Security → Files and Folders** or deselect
that folder in Guesthouse.

The drive needs NAT networking and Windows WebClient. With GuesthouseStart
installed, the mapping task tries **Preferred Drive** first, then a free
letter. The app shows the letter reported by Windows. Older installations
can still use the displayed WebDAV address. Mac Folders also requires the
bundled share server with Unix socket support.

On both Windows and Linux, **Quarantine Guest Files** marks files the guest
writes. macOS may ask before opening programs or scripts from that drive,
including local builds. The option starts off. Use matching helper
builds, and a Mac volume that supports extended attributes.

## Experimental VirtIO-FS for Linux

Use a trusted Linux guest and a dedicated folder owned by your Mac account. `mac/fsd/build.sh` builds the standalone sandboxed
file service (`guesthouse-fsd`). The guest needs kernel support for VirtIO-FS and the updated
`guesthouse-share.service`. New Fedora, Ubuntu and Debian installs include the
mount service. The guest sees the folder at `/mnt/Guesthouse`.

For an existing guest, copy `guesthouse-share.sh` and `guesthouse-share.service`
from the app's `Contents/Resources/virtiofs/` or [the installer](host/src/install/)
into the guest while 9p is still available. Run these commands in the guest
from the directory containing the two files, then shut it down.

```sh
sudo install -m 0755 guesthouse-share.sh /usr/local/sbin/guesthouse-share
sudo install -m 0644 guesthouse-share.service /etc/systemd/system/
if command -v restorecon >/dev/null; then
    sudo restorecon -F /usr/local/sbin/guesthouse-share /etc/systemd/system/guesthouse-share.service
fi
sudo systemctl daemon-reload
sudo systemctl enable guesthouse-share.service
```

With the machine off, choose the folder under **Sharing**, turn on **Read Only**
and then **VirtIO-FS (Experimental)**. The equivalent commands on the Mac are

```sh
guesthouse-vm set NAME share "/path/to/folder"
guesthouse-vm set NAME share-read-only on
guesthouse-vm set NAME share-virtiofs on
```

After boot, `findmnt -M /mnt/Guesthouse` should show `guesthouse-fs`, `virtiofs`
and `ro,nosuid,nodev` or `rw,nosuid,nodev`. The service exposes ordinary files
and directories on the same volume owned by your Mac account. It skips
symlinks, multiply linked files and special files.

### Choosing access

The share starts read-only with dotfiles hidden. Two separate choices under
**Sharing** work while the machine is off.

- **Read Only** off (`guesthouse-vm set NAME share-read-only off`) lets the
  guest change and delete files. Writes affect the Mac immediately, even in a
  throwaway machine. There is no quota. Guest snapshots do not protect the folder.
- **Project Files** on (`guesthouse-vm set NAME share-project-files on`) exposes
  **all dotfiles**, including `.git`, `.vscode`, editor temporary files and
  `.env`. Remove secrets first. With write access the guest can change Git
  configuration and hooks that may run code on the Mac. Use a separate working
  copy that you trust and can restore.

Both choices are tied to the selected directory. Choosing a folder again or
switching back to 9p turns **Read Only** back on and **Project Files** off.
Replacing the directory invalidates the grants for the new directory. Check
the effective settings with `guesthouse-vm show NAME`.

Linux VirtIO-FS shares cache positive name lookups and attributes for 1000 ms
by default (`cache-ms=1000`). With the machine off,
`guesthouse-vm set NAME share-cache-ms 0` disables caching, or choose any
value from 0 to 5000 milliseconds. A host deletion, rename, or attribute
change can stay hidden until the last reply expires and the guest looks again.
New names remain visible on the next lookup. A newly opened directory gets a
fresh listing. Selecting another folder or switching to 9p resets this setting
to its default.

### Git and editors

Ordinary VirtIO-FS shares expose files to all guest users. New Mac files are private
(0600) and directories use 0700. For existing files, Project Files presents the Mac owner's
permissions to the first Linux user (UID and GID 1000) until Linux chooses a mode. It does not change
ownership on the Mac or isolate the files from guest administrators. Use
`id -u` in Linux to check which account owns the project in the guest.

With both Project Files and writes enabled, Git can create read-only objects
and track the executable bit. Editors can save via hidden files and atomic
rename. Linux can set access and modification times below the share root.
The guest's owner bits live in the `com.ruxn.guesthouse.project-mode` extended
attribute. For example, `chmod 755` shows 0700 in Linux and leaves Mac permissions
alone. Files must remain readable
by the owner and directories must remain readable and searchable. Special
bits, changing ownership, links, extended attributes and shared writable
memory mappings are unsupported.

Before handling guest requests, `guesthouse-fsd` enters a
macOS Seatbelt sandbox for the chosen
folder. If that fails, the share stays unavailable. Keep sensitive files,
including hidden ones, out of the folder. Leave the root in place. Avoid
simultaneous edits and moving items outside the folder while sharing. An open
file may remain readable after a move or replacement.

If the mount fails, check `systemctl status guesthouse-share.service` in Linux.
Use matching builds of `guesthouse-vmm` and `guesthouse-fsd`, and update the guest mount
script even if read-only VirtIO-FS already worked. There is no automatic
fallback. To return to 9p, shut down the machine and run
`guesthouse-vm set NAME share-virtiofs off`. Enable writes separately for 9p
if desired.

## Where things are

- `shared/vmm/` (`guesthouse-vmm`) is the native Rust VMM (Hypervisor.framework on Apple Silicon, KVM on Linux).
- `mac/kosm-bus-host/` (`guesthouse-kosm-helper`) runs the sandboxed networking, audio, and VirtIO-FS supervision helpers.
- `mac/fsd/` (`guesthouse-fsd`) is the Seatbelt-sandboxed VirtIO-FS file service for Linux shared folders.
- `mac/host/` is the Rust core: machines, the agent, installs, reports, the rules of the app's pages. The agent's Swift shell calls it through `mac/host/include/guesthouse_core.h`.
- `mac/helper/` (`guesthouse-helper-mac`) is what the helpers that serve a machine share: the guest's memory, helper IPC framing, the keeper, their sandboxes.
- `mac/app/` is the GPUI desktop app (`shared/ui`), `mac/screen/` is the standalone Rust + AppKit/Metal screen viewer, `mac/vdec/` is the VideoToolbox H.264/HEVC decode helper, `mac/Agent/` is the background agent, `mac/Shared/` is what the bundled Swift targets share, and `mac/Launchd/` holds the agent's launchd plist.
- `mac/Tests/` are the Swift tests of how the app and the agent hold each other to a code requirement. `mac/rmframes/` is how the graphics process hands the screen to the viewer as IOSurfaces, MIT. `mac/kosmfb/` is the MIT-licensed UEFI driver that gives a guest's firmware its screen on the graphics device. The helpers carry `kosmfb.rom`.

If you add logic that doesn't touch the system, put it in a shared crate if one has it, or shape it like the other hosts' version first.

## Licence

See the repo's `LICENSE`. `rmframes/` and `kosmfb/` are MIT. What I took from other projects is in `THIRD-PARTY.md` in the repo's root.
