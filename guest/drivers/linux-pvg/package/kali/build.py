#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-or-later
# Usage: python3 build.py OUT --module pvg.ko --icd ICD.so --mesa MESA_TREE [--spirv LIB --spirv-license FILE]
"""Package arm64 Kosmodrom drivers and DKMS sources for the Kali 2026.3 installer."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile


PACKAGE = Path(__file__).resolve().parent.parent
ABI = "7.1.5+kali-arm64"
VERSION = (PACKAGE / "version.txt").read_text().strip() + "+kali4"
KMOD = "guesthouse-kosm-kmod"
MESA = "guesthouse-kosm-mesa"
LIBDIR = "/opt/kosm-mesa/lib"
ICD = "libvulkan_kosmickrisp.so"
SPIRV = "libSPIRV-Tools.so"
EPOCH = int(os.environ.setdefault("SOURCE_DATE_EPOCH", "946684800"))


def inspect(path, *flags):
    tool = os.environ.get("READELF") or shutil.which("readelf") or "llvm-readelf"
    text = subprocess.check_output([tool, "-h", "-W", *flags, path], text=True)
    if not re.search(r"Machine:\s+AArch64", text) or "little endian" not in text or "ELF64" not in text:
        sys.exit(f"{path}: expected an arm64 ELF")
    return text


def validate(args):
    info = inspect(args.module, "-p", ".modinfo")
    if (f"vermagic={ABI} " not in info or "alias=pci:v00001AF4d000010F1" not in info
            or not re.search(r"name=pvg$", info, re.M)):
        sys.exit(f"{args.module}: expected Guesthouse pvg.ko for {ABI}")
    symbols = inspect(args.icd, "-d", "--dyn-syms")
    if "vk_icdGetInstanceProcAddr" not in symbols or not re.search(rf"\(SONAME\).*\[{re.escape(ICD)}\]", symbols):
        sys.exit(f"{args.icd}: expected the KosmicKrisp Vulkan ICD")
    if (f"[{SPIRV}]" in symbols) != bool(args.spirv):
        sys.exit(f"pass --spirv only for an ICD linked against {SPIRV}")
    if args.spirv:
        if not re.search(rf"\(SONAME\).*\[{re.escape(SPIRV)}\]", inspect(args.spirv, "-d")):
            sys.exit(f"{args.spirv}: wrong SPIRV-Tools library")
        if not re.search(r"\(RUNPATH\).*\[(?:\$ORIGIN|/opt/kosm-mesa/lib)\]", symbols):
            sys.exit(f"{args.icd}: set RUNPATH to {LIBDIR} or $ORIGIN before packaging")


def put(root, path, data, mode=0o644):
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(data, Path):
        shutil.copyfile(data, target)
    else:
        target.write_text(data)
    target.chmod(mode)


def control(root, name, depends, description):
    put(root, "DEBIAN/control", f"""Package: {name}
Version: {VERSION}
Architecture: arm64
Maintainer: Guesthouse contributors <144541403+s3k000@users.noreply.github.com>
Section: {"kernel" if name == KMOD else "libs"}
Priority: optional
Depends: {depends}
Description: {description}
""")


def dkms(root):
    source = f"usr/src/guesthouse-kosm-{VERSION}"
    # Kbuild can leave objects and generated .mod.c files in the input tree.
    for pattern in ("driver/Makefile", "driver/*.c", "driver/*.h", "uapi/*.h"):
        for path in PACKAGE.parent.glob(pattern):
            if not path.name.endswith(".mod.c"):
                put(root, f"{source}/{path.relative_to(PACKAGE.parent)}", path)
    # dkms.conf builds the bus's modules beside pvg.
    bus = PACKAGE.parent.parent / "linux-kosm-bus"
    for pattern in ("Kbuild", "*.c", "*.h"):
        for path in bus.glob(pattern):
            if not path.name.endswith(".mod.c"):
                put(root, f"{source}/bus/{path.name}", path)
    put(root, f"{source}/Kbuild", PACKAGE / "dkms/Kbuild")
    put(root, "usr/lib/udev/rules.d/72-guesthouse-bus.rules", bus / "72-guesthouse-bus.rules")
    conf = (PACKAGE / "dkms/dkms.conf").read_text()
    conf = conf.replace('PACKAGE_NAME="pvg"', 'PACKAGE_NAME="guesthouse-kosm"')
    conf = conf.replace("@VERSION@", VERSION)
    # Leave the offline module in place even if its headers get installed later.
    conf += f"""
if [ "$kernelver" = "{ABI}" ]; then
    BUILD_EXCLUSIVE_KERNEL='^$'
fi
"""
    put(root, f"{source}/dkms.conf", conf)
    unit = "guesthouse-kosm-dkms.service"
    put(root, f"usr/lib/systemd/system/{unit}", PACKAGE / "kali" / unit)
    for name, dest in [("setup-dkms.sh", "usr/lib/guesthouse-kosm/setup-dkms.sh"),
                       ("kernel-postinst", "etc/kernel/postinst.d/zz-guesthouse-kosm"),
                       ("postinst", "DEBIAN/postinst"), ("prerm", "DEBIAN/prerm")]:
        script = (PACKAGE / "kali" / name).read_text()
        put(root, dest, script.replace("@VERSION@", VERSION).replace("@ABI@", ABI), 0o755)


def kernel(root, args):
    control(root, KMOD, "kmod", "Guesthouse Kosmodrom display driver and DKMS sources for Kali")
    dkms(root)
    put(root, f"usr/lib/modules/{ABI}/extra/pvg.ko", args.module)
    put(root, f"usr/share/doc/{KMOD}/copyright", (PACKAGE.parent / "LICENSE").read_text()
        + "\nThe modules are GPL-2.0-only. See /usr/share/common-licenses/GPL-2.\n")
    # Give the active seat access without permanently adding users to render.
    put(root, "usr/lib/udev/rules.d/70-guesthouse-kosm.rules",
        'SUBSYSTEM=="drm", KERNEL=="renderD*", DRIVERS=="pvg", TAG+="uaccess"\n')
    put(root, "DEBIAN/postrm", f"""#!/bin/sh
set -e
if [ "$1" = remove ] && [ -d /lib/modules/{ABI}/kernel ]; then
    depmod -a {ABI}
fi
""", 0o755)


def mesa(root, args):
    control(root, MESA, f"{KMOD} (= {VERSION}), libgl1-mesa-dri, libvulkan1, "
            "libc6, libgcc-s1, libstdc++6, libdrm2, libexpat1, libudev1, libwayland-client0, "
            "libx11-xcb1, libxcb1, libxcb-dri3-0, libxcb-keysyms1, libxcb-present0, "
            "libxcb-randr0, libxcb-shm0, libxcb-sync1, libxcb-xfixes0, libxshmfence1, "
            "libzstd1, zlib1g", "Guesthouse Kosmodrom Vulkan driver and Zink configuration")
    put(root, f"{LIBDIR[1:]}/{ICD}", args.icd, 0o755)
    for path in ("etc/profile.d/guesthouse-kosm.sh", "etc/X11/Xsession.d/60guesthouse-kosm"):
        put(root, path, PACKAGE / "kali/vulkan.sh")
    vk = args.mesa / "src/vulkan"
    manifests = root / "usr/share/vulkan/icd.d"
    manifests.mkdir(parents=True)
    subprocess.run([sys.executable, "-I", vk / "util/vk_icd_gen.py", "--api-version", "1.4",
                    "--xml", vk / "registry/vk.xml", "--icd-lib-path", LIBDIR,
                    "--icd-filename", ICD, "--out", manifests / "guesthouse_kosm.aarch64.json"],
                   check=True)
    for folder, name in [("drirc.d", "10-guesthouse-kosm.conf"),
                         ("X11/xorg.conf.d", "20-guesthouse-kosm.conf")]:
        put(root, f"usr/share/{folder}/{name}", PACKAGE / "alpine/mesa" / name)
    doc = f"usr/share/doc/{MESA}"
    notices = ("KosmicKrisp is part of Mesa. See license.rst and licenses/ here.\n"
               "The Guesthouse settings are GPL-2.0-or-later. See /usr/share/common-licenses/GPL-2.\n")
    if args.spirv:
        notices += "SPIRV-Tools is distributed under Apache-2.0. See SPIRV-Tools-LICENSE here.\n"
    put(root, f"{doc}/copyright", notices + "\n" + (PACKAGE.parent / "LICENSE").read_text())
    put(root, f"{doc}/license.rst", args.mesa / "docs/license.rst")
    for path in (args.mesa / "licenses").rglob("*"):
        if path.is_file():
            put(root, f"{doc}/{path.relative_to(args.mesa)}", path)
    if args.spirv:
        put(root, f"{LIBDIR[1:]}/{SPIRV}", args.spirv, 0o755)
        put(root, f"{doc}/SPIRV-Tools-LICENSE", args.spirv_license or args.mesa / "licenses/Apache-2.0")


def portable_deb(root, out):
    """Build the same Debian 2.0 layout on macOS with LLVM's GNU ar writer."""
    def metadata(entry):
        entry.uid = entry.gid = 0
        entry.uname = entry.gname = "root"
        entry.mtime = EPOCH
        return entry

    with tempfile.TemporaryDirectory(dir=root.parent) as temp:
        (Path(temp) / "debian-binary").write_bytes(b"2.0\n")
        for name, folder in [("control", root / "DEBIAN"), ("data", root)]:
            with tarfile.open(Path(temp) / f"{name}.tar.xz", "w:xz", format=tarfile.GNU_FORMAT) as tar:
                for path in sorted(folder.iterdir()):
                    if path.name != "DEBIAN":
                        tar.add(path, "./" + path.name, filter=metadata)
        subprocess.run(["llvm-ar", "--format=gnu", "rcD", out, "debian-binary",
                        "control.tar.xz", "data.tar.xz"], cwd=temp, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    for option in ("module", "icd", "mesa"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--spirv", type=Path)
    parser.add_argument("--spirv-license", type=Path)
    args = parser.parse_args()
    os.environ["LC_ALL"] = "C"
    os.umask(0o022)
    validate(args)
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.out.resolve()) as temp:
        sums = []
        for name, stage in [(KMOD, kernel), (MESA, mesa)]:
            root = Path(temp) / name
            stage(root, args)
            deb = root.with_suffix(".deb")
            if shutil.which("dpkg-deb"):
                subprocess.run(["dpkg-deb", "--root-owner-group", "-Zxz", "--build", root, deb],
                               check=True)
            else:
                portable_deb(root, deb)
            sums.append(f"{hashlib.sha256(deb.read_bytes()).hexdigest()}  {deb.name}\n")
        (Path(temp) / "SHA256SUMS").write_text("".join(sums))
        for filename in (f"{KMOD}.deb", f"{MESA}.deb", "SHA256SUMS"):
            (Path(temp) / filename).replace(args.out / filename)


if __name__ == "__main__":
    main()
