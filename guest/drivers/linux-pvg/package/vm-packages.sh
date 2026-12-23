#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# The build's packages, run as root in the build VM (vm.sh ssh sudo sh -s <
# vm-packages.sh) or on the Ubuntu that build-here.sh runs on. What a build of
# the module, of our Mesa and of the .deb files needs. The kernel's headers
# are those of the running kernel, or PVG_HEADERS (a container's kernel is
# not Ubuntu's: linux-headers-generic there). LLVM 21
# (Ubuntu 26.04's own), clang, libclc and the SPIR-V translator only for
# mesa_clc, a tool of the build; the Mesa that is packaged links no LLVM.
#
# On Debian 13 the same with its own LLVM 19, which has the SPIR-V translator
# (backports' LLVM 21 has none), and spirv-tools, which holds what Ubuntu's
# spirv-tools-dev does. The module is built for the backports kernel (7.3),
# which the guest runs; PVG_HEADERS names its headers when the VM still runs
# trixie's own 6.12.
#
# On Fedora 45 the same by dnf: kernel-devel of the running kernel (or
# PVG_HEADERS), Fedora's LLVM (23, the default) for mesa_clc, with clang and
# the SPIR-V translator of that version; no libclc, which mesa_clc for
# KosmicKrisp does not use (and LLVM 23's has no pkg-config file). rpm-build
# for the .rpm files.
#
# And for Kosmodrom's window (vm-panel.sh, a GPUI program): cargo, and the
# development files of what GPUI links beside Wayland and xcb: xkbcommon,
# fontconfig and freetype. Fedora's own Rust is new enough for the workspace;
# Debian 13's is not, so Debian and Ubuntu get rustup, which fetches the
# stable toolchain when vm-panel.sh first runs.
set -eu
export DEBIAN_FRONTEND=noninteractive
. /etc/os-release
if [ "${ID:-}" = fedora ]; then
	dnf -q -y --setopt=install_weak_deps=False install \
		gcc gcc-c++ make dkms rpm-build git rsync file sudo curl ca-certificates xz tar \
		"${PVG_HEADERS:-kernel-devel-$(uname -r)}" \
		meson ninja-build pkgconf-pkg-config cmake bison flex \
		python3-mako python3-pyyaml python3-packaging python3-ply \
		glslang spirv-tools spirv-tools-devel patchelf \
		llvm-devel clang clang-devel spirv-llvm-translator-devel \
		libdrm-devel libva-devel expat-devel zlib-ng-compat-devel libzstd-devel elfutils-libelf-devel systemd-devel \
		wayland-devel wayland-protocols-devel libglvnd-devel vulkan-loader-devel \
		libX11-devel libxcb-devel libXext-devel libXfixes-devel libxshmfence-devel \
		libXxf86vm-devel libXrandr-devel \
		lld qemu-user-static-x86 \
		rust cargo libxkbcommon-devel libxkbcommon-x11-devel fontconfig-devel freetype-devel
	# Kosmodrom's driver for x86-64 (vm-mesa.sh) is built against Fedora's
	# x86-64 packages in a sysroot of their own: their files only, no
	# scriptlet of theirs runs (nothing x86-64 runs here but meson's checks,
	# through qemu-user). The libraries the aarch64 build links, and GCC's
	# runtime and C++ headers, which clang takes from there. filesystem
	# comes first, alone: its links /lib64 and the like are otherwise made
	# by its own scriptlet before anything else unpacks.
	x86() {
		dnf -q -y --installroot="${PVG_X86_ROOT:-/opt/pvg-x86-root}" --forcearch=x86_64 --use-host-config \
			--releasever="$VERSION_ID" --setopt=install_weak_deps=False --setopt=tsflags=noscripts install "$@"
	}
	x86 filesystem
	x86 glibc-devel gcc-c++ libdrm-devel expat-devel zlib-ng-compat-devel libzstd-devel \
		elfutils-libelf-devel systemd-devel wayland-devel wayland-protocols-devel \
		libX11-devel libxcb-devel libXext-devel libXfixes-devel libxshmfence-devel \
		libXxf86vm-devel libXrandr-devel xcb-util-keysyms-devel
	echo "vm-packages: done, $(rpm -qa | wc -l) packages, $(rpm --root "${PVG_X86_ROOT:-/opt/pvg-x86-root}" -qa | wc -l) in the x86-64 sysroot"
	exit 0
fi
llvm=21
spirv="spirv-tools-dev"
[ "${ID:-}" = debian ] && llvm=19 spirv=
apt-get -q update
# $spirv is empty or one name, and is left out when empty.
# shellcheck disable=SC2086
apt-get -q -y install --no-install-recommends \
	build-essential dkms debhelper fakeroot dpkg-dev git rsync file sudo curl ca-certificates \
	"${PVG_HEADERS:-linux-headers-$(uname -r)}" \
	meson ninja-build pkg-config cmake bison flex \
	python3-mako python3-yaml python3-packaging python3-ply \
	glslang-tools spirv-tools $spirv patchelf \
	"llvm-$llvm-dev" "clang-$llvm" "libclang-$llvm-dev" "libclang-cpp$llvm-dev" "libclc-$llvm-dev" \
	"libllvmspirvlib-$llvm-dev" \
	libdrm-dev libva-dev libexpat1-dev zlib1g-dev libzstd-dev libelf-dev libudev-dev \
	libwayland-dev wayland-protocols libwayland-egl-backend-dev libglvnd-dev libvulkan-dev \
	libx11-dev libx11-xcb-dev libxext-dev libxfixes-dev libxcb1-dev libxcb-dri3-dev \
	libxcb-present-dev libxcb-randr0-dev libxcb-shm0-dev libxcb-sync-dev libxcb-xfixes0-dev \
	libxcb-glx0-dev libxshmfence-dev libxxf86vm-dev libxrandr-dev \
	rustup libxkbcommon-dev libxkbcommon-x11-dev libfontconfig-dev libfreetype-dev
echo "vm-packages: done, $(dpkg -l | grep -c '^ii') packages"
