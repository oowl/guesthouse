# Kosmodrom for Kali Linux 2026.3 arm64

The [Custom Linux ISO installer](../../../../../mac/README.md) can carry two
Debian packages inside the temporary initramfs. Use the original arm64
installer, select Xfce and eject the ISO after installation. The installed
system can then bring up Kosmodrom before LightDM, even offline.

* `guesthouse-kosm-kmod` provides `pvg.ko` for `7.1.5+kali-arm64` and runs
  depmod on installation and removal. Its PCI alias lets udev load it on
  subsequent boots. A udev rule grants the active seat access to the
  driver's render node through logind. The package also carries the
  corresponding driver sources and a DKMS configuration under `/usr/src`.
  DKMS also builds the drivers of the Mac app's bus, which carries sound.
  The installer's own kernel has `pvg.ko` alone.
* `guesthouse-kosm-mesa` uses Kali's Mesa and Vulkan loader. It registers
  the KosmicKrisp ICD in `/usr/share/vulkan/icd.d` and reuses the Alpine
  [Zink settings](../alpine/mesa/10-guesthouse-kosm.conf) and
  [Xorg configuration](../alpine/mesa/20-guesthouse-kosm.conf). A build
  linked to SPIRV-Tools loads its private copy from `/opt/kosm-mesa/lib`.
  On an active Kosmodrom display the login and Xsession scripts ask Mesa's
  device-select layer to expose the preferred GPU. This keeps applications
  from querying KosmicKrisp's KHR_display extensions on Lavapipe. To see
  all devices, use `MESA_VK_DEVICE_SELECT_FORCE_DEFAULT_DEVICE=0`. Explicit
  Vulkan loader driver paths remain available to individual applications.

## Build

Start from the Guesthouse root. In an arm64 Kali build environment with
the matching kernel headers, kbuild tools, compiler, binutils and pahole,
build the [driver](../../driver) from the same checkout as the Mac agent.

```sh
abi=7.1.5+kali-arm64
driver=$PWD/guest/drivers/linux-pvg/driver
make -C "/lib/modules/$abi/build" M="$driver" modules
objcopy --strip-debug "$driver/pvg.ko" "$PWD/pvg.ko"
modinfo -F vermagic "$PWD/pvg.ko"
```

Keep the original BTF sections. The package builder checks the module's
architecture, PCI alias and kernel release. This external module requires
a kernel that accepts it. An unsigned build can set the kernel's unsigned
module flag. There is no dependency pin on a kernel package.

For the Vulkan driver, use the same Mesa revision as the Mac graphics
helper. [vm-mesa.sh](../vm-mesa.sh) builds KosmicKrisp for glibc. In a
disposable arm64 build environment with its [build dependencies](../vm-packages.sh)
and the Mesa checkout at `$HOME/kosm-src`, run the following.

```sh
PVG_MESA_KIND=kosm PVG_KOSM_X86_BUILD=no sh guest/drivers/linux-pvg/package/vm-mesa.sh
icd=$HOME/kosm-stage/opt/kosm-mesa/lib/libvulkan_kosmickrisp.so
readelf -d "$icd" | grep -E 'NEEDED|RUNPATH'
```

For a dynamic dependency on `libSPIRV-Tools.so`, use the exact arm64 library
and licence from the ICD build environment. The ICD must have a RUNPATH of
`/opt/kosm-mesa/lib` or `$ORIGIN`. Omit both SPIRV arguments below if the ICD
has no such dependency.

[build.py](build.py) uses Python 3, readelf and dpkg-deb. On macOS, put
`llvm-readelf` and `llvm-ar` on PATH for the portable build. Both backends
create root-owned archive entries without elevated privileges. Use
identical inputs, tool versions and `SOURCE_DATE_EPOCH` to reproduce a
build on the same backend. The default timestamp is 2000-01-01 UTC.

```sh
out=target/mac-helpers/Resources/kali/2026.3/arm64
python3 guest/drivers/linux-pvg/package/kali/build.py "$out" \
    --module pvg.ko --mesa "$HOME/kosm-src" --icd "$icd" \
    --spirv /usr/lib64/libSPIRV-Tools.so --spirv-license "$spirv_license"
(cd "$out" && shasum -a 256 -c SHA256SUMS)
```

Set `spirv_license` to the SPIRV-Tools licence file and adjust the library
path to the builder's layout. Keep both packages and `SHA256SUMS` together.
Pass `--helpers target/mac-helpers` to [nightly.sh](../../../../../mac/nightly.sh)
with the other Mac helpers in place. The checksums detect damaged files.
Distribute the resources as part of the signed app. The packages carry
Guesthouse and Mesa licensing information under `/usr/share/doc` and
the SPIRV-Tools licence when applicable. Retain the matching source trees
and build instructions for redistribution.

## Kernel updates

The [kernel hook](kernel-postinst) starts `guesthouse-kosm-dkms.service`
asynchronously after a kernel update. The service also checks at boot
in case the system was offline or already had a newer kernel. On the
original ISO kernel alone, this check finishes without contacting APT.
For a new kernel the service uses the guest's configured APT sources to
install `dkms`, matching headers and their build dependencies. It adds
`linux-headers-arm64` when it matches the new kernel. It then registers
the bundled sources and builds for installed kernels with headers.
Check the journal for a successful build before the first reboot.
To retry immediately after connecting to the network, run
`sudo systemctl start guesthouse-kosm-dkms.service` and check its journal.

Keep both `linux-image-arm64` and `linux-headers-arm64` installed and
upgrade them together. DKMS builds for new kernel releases via the
distribution's kernel and header hooks. It skips the prebuilt installer
kernel. A first boot on a newer kernel uses the EFI display until the
module is built and the guest reboots. Keep the previous bootable kernel
until the new driver works. Missing headers, changed kernel APIs and
signature enforcement can prevent a new module from building or loading.

```sh
journalctl -b -u guesthouse-kosm-dkms.service
sudo dkms status -m guesthouse-kosm
modinfo -k "$(uname -r)" -n pvg
```

## Verify and remove

The [first-boot service](../../../../../mac/host/src/agent/kali-kosm.sh)
checks the running kernel, device and files before the offline transaction.
It asks APT to simulate the installation, rejects changes to other packages
and checks the Vulkan library for missing symbols. It then installs the two
local archives with dpkg. The service runs in a private network namespace.
If desktop dependencies are missing, install them from Kali's repositories
and reboot to retry before the display manager starts. A successful
setup removes its staging files and service. Check the original boot's
journal and the current device state.

```sh
journalctl -b -u guesthouse-kosm.service
dpkg-query -W guesthouse-kosm-kmod guesthouse-kosm-mesa
cat /sys/bus/pci/drivers/pvg/*/kosm
grep 'glamor X acceleration' /var/log/Xorg.0.log
```

Expect `up` and a Zink renderer using the Mac GPU. To return to the
installer's EFI framebuffer after a successful install, remove both
packages and reboot. The in-use graphics module stays loaded until shutdown.

```sh
sudo apt remove guesthouse-kosm-mesa guesthouse-kosm-kmod
sudo systemctl reboot
```
