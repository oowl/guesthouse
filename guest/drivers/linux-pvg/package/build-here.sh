#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Makes the Linux driver package on the Ubuntu 26.04, Debian 13 or Fedora 45
# arm64 it runs on (Debian: with the backports kernel's headers), a
# machine, a CI runner or a container, with no build VM: what make-package.sh
# makes, from the same scripts. vm-mesa.sh builds our Mesa, vm-debs.sh makes
# the .deb files (Fedora: vm-rpms.sh the .rpm files), and DKMS builds the
# module once as a check, and vm-panel.sh builds Kosmodrom's window with cargo.
# Run as root, or as a user who may use sudo, after
# vm-packages.sh (in a container with PVG_HEADERS=linux-headers-generic;
# Fedora: kernel-devel).
#
# Usage: build-here.sh PROJECT_ROOT OUT_DIR
# Environment:
#   PVG_VERSION      the package's version (version.txt)
#   PVG_MESA_TREE    a Mesa tree of one's own, PVG_MESA_COMMIT its commit (HEAD);
#                    without it lib.sh's pinned commit is fetched
#   PVG_KOSM_TREE, PVG_KOSM_COMMIT  the same for Kosmodrom's Mesa; without it
#                    the commit mac/build-kosm-host.sh pins is fetched. On Fedora it
#                    is built for x86-64 as well (vm-mesa.sh, after vm-packages.sh
#                    made its sysroot)
#   PVG_KOSM_X86     that x86-64 driver built elsewhere, of the same commit: it
#                    goes into kosm-mesa and none is cross-built
#   PVG_KOSM_PANEL   Kosmodrom's window, guesthouse-kosm-panel, built elsewhere
#                    for this system: it goes into kosm-mesa and cargo builds
#                    none (vm-panel.sh does otherwise, from this tree)
#   PVG_WORK         where the build happens (target/linux-pvg/here); Mesa's
#                    build folders stay there, so a second run is quicker
#   PVG_KERNEL       the kernel whose headers the DKMS check builds against
#                    (the newest generic one installed)
set -eu
root=$(cd "$1" && pwd)
out=$2
here=$root/guest/drivers/linux-pvg/package
. "$here/lib.sh"
version=${PVG_VERSION:-$(cat "$here/version.txt")}
work=${PVG_WORK:-$root/target/linux-pvg/here}
. /etc/os-release
system="${ID:-} ${VERSION_ID:-}"
# Fedora's packages are .rpm files named with its release (1.fc45), and
# its Mesa is built with the options make-package.sh gives it.
mesa_options=
case $system in
"ubuntu 26.04") headers_glob='linux-headers-*-generic' ;;
"debian 13") headers_glob='linux-headers-*-arm64' ;;
"fedora 45")
	pvg_rpm_release=1.fc${VERSION_ID}
	mesa_options=$PVG_FEDORA_MESA_OPTIONS
	;;
*) system= ;;
esac
[ -n "$system" ] && [ "$(uname -m)" = aarch64 ] || {
	echo "build-here: this is for Ubuntu 26.04, Debian 13 or Fedora 45 on arm64, not ${PRETTY_NAME:-this system}" >&2
	exit 1
}
sudo=
[ "$(id -u)" = 0 ] || sudo=sudo
start=$(date +%s)
mkdir -p "$work/home/dl"

if [ -n "${PVG_MESA_TREE:-}" ]; then
	mesa_tree=$PVG_MESA_TREE
	mesa_commit=$(git -C "$mesa_tree" rev-parse "${PVG_MESA_COMMIT:-HEAD}")
else
	mesa_tree=$work/mesa-src
	pvg_fetch_mesa "$mesa_tree"
	mesa_commit=$PVG_MESA_PIN
fi
if [ -n "${PVG_KOSM_TREE:-}" ]; then
	kosm_tree=$PVG_KOSM_TREE
	kosm_commit=$(git -C "$kosm_tree" rev-parse "${PVG_KOSM_COMMIT:-HEAD}")
else
	kosm_commit=$(pvg_kosm_pin "$root")
	[ -n "$kosm_commit" ] || { echo "build-here: mac/build-kosm-host.sh names no Mesa commit" >&2; exit 1; }
	kosm_tree=$work/kosm-src
	pvg_fetch_mesa "$kosm_tree" "$kosm_commit"
	kosm_commit=$(sh "$root/mac/build-kosm-host.sh" --source-tree "$kosm_tree")
fi
pvg_fetch_protocols "$work/home/dl/wayland-protocols-1.50.tar.xz"
driver_commit=${GITHUB_SHA:-$(git -C "$root" rev-parse HEAD 2>/dev/null || echo unknown)}
echo "build-here: version $version, driver $driver_commit, Mesa $mesa_commit, Kosmodrom's Mesa $kosm_commit"

# vm-mesa.sh and vm-debs.sh work in their user's home, as in the VM; here
# that is a folder of the build's own.
export HOME="$work/home"
rm -rf "$HOME/mesa-src"
mkdir -p "$HOME/mesa-src"
git -C "$mesa_tree" archive "$mesa_commit" | tar -x -C "$HOME/mesa-src"
[ "$(cat "$HOME/mesa-commit" 2>/dev/null)" = "$mesa_commit" ] || rm -rf "$HOME/build-mesa" "$HOME/build-clc"
echo "$mesa_commit" > "$HOME/mesa-commit"
# Empty or options with no spaces in them.
# shellcheck disable=SC2086
sh "$here/vm-mesa.sh" $mesa_options
echo "build-here: Mesa after $(($(date +%s) - start)) s"
rm -rf "$HOME/kosm-src"
mkdir -p "$HOME/kosm-src"
git -C "$kosm_tree" archive "$kosm_commit" | tar -x -C "$HOME/kosm-src"
[ "$(cat "$HOME/kosm-mesa-commit" 2>/dev/null)" = "$kosm_commit" ] ||
	rm -rf "$HOME/build-kosm-mesa" "$HOME/build-kosm-clc" "$HOME/build-kosm-mesa-x86"
echo "$kosm_commit" > "$HOME/kosm-mesa-commit"
# shellcheck disable=SC2086
PVG_MESA_KIND=kosm PVG_KOSM_X86_BUILD=$(pvg_kosm_x86_build) sh "$here/vm-mesa.sh" $mesa_options
echo "build-here: Kosmodrom's Mesa after $(($(date +%s) - start)) s"
# Kosmodrom's window, from this tree as it is, unless one is handed in.
panel=${PVG_KOSM_PANEL:-}
if [ ! -f "$panel" ]; then
	sh "$here/vm-panel.sh" "$root"
	panel=$HOME/panel-out/guesthouse-kosm-panel
fi
echo "build-here: Kosmodrom's window after $(($(date +%s) - start)) s"

rm -rf "$HOME/pkg-in"
pvg_stage_inputs "$HOME/pkg-in" "$here" "$root/guest/drivers/linux-pvg" "$HOME/mesa-stage" "$mesa_tree" "$mesa_commit" \
	"$version" "guest/drivers/linux-pvg at $driver_commit" "$(pvg_mesa_source "$mesa_tree" "$mesa_commit")"
pvg_stage_kosm "$HOME/pkg-in" "$here" "$HOME/kosm-stage" "$kosm_tree" "$kosm_commit" \
	"$(pvg_mesa_source "$kosm_tree" "$kosm_commit" "${PVG_KOSM_TREE:-}")"
pvg_stage_panel "$HOME/pkg-in" "$panel"
if [ -n "$pvg_rpm_release" ]; then
	sh "$here/vm-rpms.sh"
else
	sh "$here/vm-debs.sh"
fi

# The check: DKMS builds and installs the module from the package, for
# the system's newest kernel (Debian 13: backports'). A container runs another
# kernel, so the kernel is named, not taken from uname.
if [ -n "$pvg_rpm_release" ]; then
	kernel=${PVG_KERNEL:-$(ls -1 /usr/src/kernels 2>/dev/null | sort -V | tail -1)}
else
	kernel=${PVG_KERNEL:-$(find /usr/src -maxdepth 1 -name "$headers_glob" | sed 's|.*/linux-headers-||' | sort -V | tail -1)}
fi
[ -n "$kernel" ] || { echo "build-here: no kernel headers to check the module with" >&2; exit 1; }
if [ -n "$pvg_rpm_release" ]; then
	# dnf takes the package as a local file and finds its Requires; its
	# scriptlet adds the sources to DKMS and builds the module for every
	# kernel-devel there is, which a failure of is only a message there, so
	# the module is looked for.
	# A container has kernel-devel's tree in /usr/src/kernels but no kernel
	# in /lib/modules, where the scriptlet and DKMS look for the build link
	# that the kernel's own package makes.
	if [ ! -e "/lib/modules/$kernel/build" ]; then
		$sudo mkdir -p "/lib/modules/$kernel"
		$sudo ln -s "/usr/src/kernels/$kernel" "/lib/modules/$kernel/build"
	fi
	$sudo dnf -q -y install "$HOME/pkg-out/pvg-dkms-$version-$pvg_rpm_release.noarch.rpm"
	dkms status -m pvg -v "$version" -k "$kernel" | grep -q installed ||
		{ cat "/var/lib/dkms/pvg/$version/build/make.log" >&2; exit 1; }
	module=$(find "/lib/modules/$kernel" -name 'pvg.ko*' | head -1)
	[ -n "$module" ] || { echo "build-here: the module is not installed for $kernel" >&2; exit 1; }
	modinfo -F vermagic "$module"
	for m in kosm_bus kosm_stream kosm_audio; do
		find "/lib/modules/$kernel" -name "$m.ko*" | grep -q . || { echo "build-here: no module $m" >&2; exit 1; }
	done
	$sudo dnf -q -y remove pvg-dkms
else
	$sudo dpkg -i "$HOME/pkg-out/pvg-dkms_${version}_all.deb"
	$sudo dkms install -m pvg -v "$version" -k "$kernel" ||
		{ cat "/var/lib/dkms/pvg/$version/build/make.log" >&2; exit 1; }
	for m in pvg kosm_bus kosm_stream kosm_audio; do
		modinfo -F vermagic "/lib/modules/$kernel/updates/dkms/$m.ko"*
	done
	$sudo dpkg -r pvg-dkms
fi
if dkms status -m pvg | grep -q .; then
	echo "build-here: removing pvg-dkms left something in DKMS" >&2
	exit 1
fi

rm -rf "$out"
mkdir -p "$out"
if [ -n "$pvg_rpm_release" ]; then cp "$HOME"/pkg-out/*.rpm "$out/"; else cp "$HOME"/pkg-out/*.deb "$out/"; fi
sed -e "s|@VERSION@|$version|" -e "s|@SYSTEM@|$system|" "$here/install.sh" > "$out/install.sh"
chmod 755 "$out/install.sh"
pvg_copy_helper "$root" "$out"
pvg_write_manifest "$out" "$version"
ls -l "$out"
cat "$out/$pvg_manifest_name"
echo "build-here: done after $(($(date +%s) - start)) s"
