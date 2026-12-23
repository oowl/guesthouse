#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Makes the six .deb files in the build VM (Ubuntu 26.04 or Debian 13), or on
# the Ubuntu build-here.sh runs on, from what lib.sh's pvg_stage_inputs put in ~/pkg-in: the driver's
# sources (driver/, uapi/), the video driver's (vdec/), the Mesa install (stage/opt/pvg-mesa), this
# folder's files (tools/), Mesa's licences (mesa-licences/), Kosmodrom's
# window (panel/), and the version
# and sources in version and sources-*. The packages land in ~/pkg-out.
# Usage: vm-debs.sh (it uses sudo for dpkg-deb's root-owned files)
set -eu
in=$HOME/pkg-in
out=$HOME/pkg-out
work=$HOME/pkg-work
version=$(cat "$in/version")
t=$in/tools
rm -rf "$out" "$work"
mkdir -p "$out" "$work"
fill() { sed -e "s|@VERSION@|$version|g" -e "s|@SOURCE@|$2|g" -e "s|@DEPENDS@|${3:-}|g" "$1"; }
# Usage: control DIR. A package's control file: DIR/control.ID where the
# system the packages are made on (os-release's ID) has one of its own
# (Debian's names differ from Ubuntu's), else DIR/control.
system=$(. /etc/os-release && echo "${ID:-}")
control() { if [ -f "$1/control.$system" ]; then echo "$1/control.$system"; else echo "$1/control"; fi; }
# Usage: copyright DIR PACKAGE. Debian's copyright file, from copyright/PACKAGE.
copyright() {
	mkdir -p "$1/usr/share/doc/$2"
	cp "$t/copyright/$2" "$1/usr/share/doc/$2/copyright"
}
# Usage: mesa_copyright DIR PACKAGE SOURCES LICENCES. Mesa's copyright: ours, then which
# commit, then Mesa's licence page and every licence text of its licenses/ folder, as that
# commit has them.
mesa_copyright() {
	copyright "$1" "$2"
	(
		printf '\nBuilt from: %s\n' "$(cat "$3")"
		printf '\nMesa'"'"'s docs/license.rst:\n\n'
		cat "$4/docs/license.rst"
		find "$4/licenses" -type f | sort | while read -r f; do
			printf '\n\nMesa'"'"'s licenses/%s:\n\n' "${f#"$4"/licenses/}"
			cat "$f"
		done
	) >> "$1/usr/share/doc/$2/copyright"
}
# Usage: shlib_depends LIBDIR [PROGRAM...]. The libraries of the system's that the libraries in
# LIBDIR, and the programs named, link, as dpkg-shlibdeps finds them.
shlib_depends() {
	s_lib=$1
	shift
	mkdir -p "$work/shlib/debian"
	printf 'Source: pvg-mesa\n\nPackage: pvg-mesa\nArchitecture: arm64\n' > "$work/shlib/debian/control"
	# The libraries' names have no spaces.
	# shellcheck disable=SC2046
	(cd "$work/shlib" && dpkg-shlibdeps -O -l"$s_lib" --ignore-missing-info $(find "$s_lib" -type f -name "*.so*") "$@" 2>/dev/null |
		sed -n 's/^shlibs:Depends=//p')
}

# pvg-dkms: the sources in /usr/src/pvg-VERSION, as DKMS wants them.
d=$work/dkms
mkdir -p "$d/DEBIAN" "$d/usr/src/pvg-$version" "$d/usr/lib/modules-load.d" "$d/usr/lib/udev/rules.d" "$d/etc/modprobe.d"
cp -R "$in/driver" "$in/uapi" "$in/bus" "$t/dkms/Kbuild" "$d/usr/src/pvg-$version/"
mv "$d/usr/src/pvg-$version/bus/72-guesthouse-bus.rules" "$d/usr/lib/udev/rules.d/"
fill "$t/dkms/dkms.conf" "" > "$d/usr/src/pvg-$version/dkms.conf"
cp "$t/dkms/modules-load.conf" "$d/usr/lib/modules-load.d/pvg.conf"
cp "$t/dkms/modprobe.conf" "$d/etc/modprobe.d/pvg.conf"
fill "$(control "$t/dkms")" "$(cat "$in/sources-driver")" > "$d/DEBIAN/control"
echo /etc/modprobe.d/pvg.conf > "$d/DEBIAN/conffiles"
copyright "$d" pvg-dkms
for s in postinst prerm; do fill "$t/dkms/$s" "" > "$d/DEBIAN/$s"; chmod 755 "$d/DEBIAN/$s"; done

# pvg-mesa: /opt/pvg-mesa, and what makes it the pvg device's: glvnd's
# vendor file, offered only while a card of pvg's is there (a link in
# /etc/glvnd to /run, which egl-vendor fills from a udev rule), the Vulkan
# driver file, GBM's backend.
m=$work/mesa
mkdir -p "$m/DEBIAN" "$m/usr/share/vulkan/icd.d" "$m/usr/lib/aarch64-linux-gnu/gbm" "$m/etc/guesthouse" \
	"$m/usr/lib/pvg-mesa" "$m/usr/lib/udev/rules.d" "$m/etc/glvnd/egl_vendor.d"
ln -s /run/pvg-mesa/10_pvg.json "$m/etc/glvnd/egl_vendor.d/10_pvg.json"
# GLX's vendor where glvnd opens it, through /run as the EGL vendor file (egl-vendor).
ln -s /run/pvg-mesa/libGLX_pvg.so.0 "$m/usr/lib/aarch64-linux-gnu/libGLX_pvg.so.0"
cp -a "$in/stage/opt" "$m/"
# Ubuntu's libgbm serves every process (vm-mesa.sh); headers and pkg-config
# files are for builds, which the guest does not do against ours.
rm -f "$m"/opt/pvg-mesa/lib/libgbm.so*
rm -rf "$m/opt/pvg-mesa/include" "$m/opt/pvg-mesa/lib/pkgconfig" "$m/opt/pvg-mesa/share/pkgconfig"
# Mesa's own vendor file names the library by its name alone; ours by its path.
rm -f "$m"/opt/pvg-mesa/share/glvnd/egl_vendor.d/*.json
cp "$t/mesa-pkg/10_pvg.json" "$m/opt/pvg-mesa/share/glvnd/egl_vendor.d/10_pvg.json"
cp "$t/mesa-pkg/egl-vendor" "$m/usr/lib/pvg-mesa/egl-vendor"
chmod 755 "$m/usr/lib/pvg-mesa/egl-vendor"
cp "$t/mesa-pkg/71-pvg-mesa.rules" "$m/usr/lib/udev/rules.d/"
for s in postinst prerm; do cp "$t/mesa-pkg/$s" "$m/DEBIAN/$s"; chmod 755 "$m/DEBIAN/$s"; done
# The Vulkan driver file in the loader's folders names route.c's library,
# which gives each program Kosmodrom's driver, or none, as
# /etc/guesthouse/graphics.conf says (the Mac app's choice at boot,
# guesthouse-graphics.service). Kosmodrom's driver file, which kosm-mesa has
# in /opt/kosm-mesa alone, gives the loader's file its version.
cc -O2 -Wall -Wextra -fPIC -shared -pthread -Wl,-soname,libvulkan_route.so -Wl,-z,nodelete \
	-o "$m/usr/lib/pvg-mesa/libvulkan_route.so" "$t/mesa-pkg/route.c" -ldl
sed 's|"library_path" *: *"[^"]*"|"library_path": "/usr/lib/pvg-mesa/libvulkan_route.so"|' \
	"$in/kosm-stage/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json" \
	> "$m/usr/share/vulkan/icd.d/pvg_kosmickrisp_icd.aarch64.json"
grep -q libvulkan_route "$m/usr/share/vulkan/icd.d/pvg_kosmickrisp_icd.aarch64.json" ||
	{ echo "vm-debs: no library_path in pvg-mesa's Vulkan driver file"; exit 1; }
cp "$t/mesa-pkg/graphics.conf" "$m/etc/guesthouse/graphics.conf"
cp "$t/mesa-pkg/graphics-from-mac" "$m/usr/lib/pvg-mesa/"
chmod 755 "$m/usr/lib/pvg-mesa/graphics-from-mac"
mkdir -p "$m/usr/lib/systemd/system/multi-user.target.wants"
cp "$t/mesa-pkg/guesthouse-graphics.service" "$m/usr/lib/systemd/system/"
ln -s ../guesthouse-graphics.service "$m/usr/lib/systemd/system/multi-user.target.wants/"
ln -s /opt/pvg-mesa/lib/gbm/dri_gbm.so "$m/usr/lib/aarch64-linux-gnu/gbm/pvg_gbm.so"
cp "$t/mesa-pkg/mesa.env" "$m/etc/guesthouse/mesa.env"
mkdir -p "$m/opt/pvg-mesa/share/drirc.d"
cp "$in/drirc/"*.conf "$m/opt/pvg-mesa/share/drirc.d/"
# The libraries of Ubuntu's that ours link.
depends=$(shlib_depends "$m/opt/pvg-mesa/lib")
[ -n "$depends" ] || { echo "vm-debs: dpkg-shlibdeps found nothing"; exit 1; }
fill "$t/mesa-pkg/control" "$(cat "$in/sources-mesa")" "$depends" > "$m/DEBIAN/control"
printf '/etc/guesthouse/mesa.env\n/etc/guesthouse/graphics.conf\n' > "$m/DEBIAN/conffiles"
mesa_copyright "$m" pvg-mesa "$in/sources-mesa" "$in/mesa-licences"

# kosm-mesa: Kosmodrom's Vulkan driver in /opt/kosm-mesa, its driver file
# there alone (in none of the loader's folders), guesthouse-kosm, cma,
# Chromium's flag for Kosmodrom (chromium, chromium-flags), and Kosmodrom's
# window, whose libraries dpkg-shlibdeps finds with the driver's (those it
# links; the ones it opens itself, Wayland's and the Vulkan loader, and
# fontconfig's files are in control).
q=$work/kosm
mkdir -p "$q/DEBIAN" "$q/usr/bin" "$q/usr/lib/kosm-mesa"
cp -a "$in/kosm-stage/opt" "$q/"
rm -rf "$q/opt/kosm-mesa/include" "$q/opt/kosm-mesa/lib/pkgconfig" "$q/opt/kosm-mesa/share/pkgconfig"
cp "$t/kosm-pkg/guesthouse-kosm" "$q/usr/bin/"
cp "$t/kosm-pkg/cma" "$t/kosm-pkg/chromium" "$t/kosm-pkg/chromium-flags" "$t/kosm-pkg/fex" "$q/usr/lib/kosm-mesa/"
chmod 755 "$q/usr/bin/guesthouse-kosm" "$q/usr/lib/kosm-mesa/cma" "$q/usr/lib/kosm-mesa/chromium" \
	"$q/usr/lib/kosm-mesa/fex"
# Kosmodrom's driver for the x86-64 programs FEX runs (kosm-pkg/fex), where
# vm-mesa.sh cross-built it into the install (Fedora only, so far) or
# PVG_KOSM_X86 handed one in: its driver file beside the aarch64 one.
# Without the library the file is left out and such programs find no GPU.
if [ -f "$q/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so" ]; then
	chmod 755 "$q/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so"
	sed 's|"library_path" *: *"[^"]*"|"library_path": "/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so"|' \
		"$q/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json" \
		> "$q/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json"
fi
chmod 644 "$q/usr/lib/kosm-mesa/chromium-flags"
# The VA-API driver, hardware video for browsers and players. It is in this
# package and not one of its own: it hands out video frames as dma-bufs, which
# only the Vulkan driver built with it is sure to take in, and it asks the
# kernel driver alone whether it may. libva looks for a driver by the card's
# name, pvg. USE_STUB_VA=0: without libva's headers the build fails.
va=$q/usr/lib/aarch64-linux-gnu/dri
make -C "$in/vdec" clean
make -C "$in/vdec" USE_STUB_VA=0 kosm_drv_video.so
nm -D --defined-only "$in/vdec/kosm_drv_video.so" | grep -q ' __vaDriverInit_1_' ||
	{ echo "vm-debs: kosm_drv_video.so has no entry for libva"; exit 1; }
mkdir -p "$va"
install -m 755 "$in/vdec/kosm_drv_video.so" "$va/"
ln -s kosm_drv_video.so "$va/pvg_drv_video.so"
# Kosmodrom's window in the app menu, guesthouse-kosm-panel, which vm-panel.sh
# built for this system (or PVG_KOSM_PANEL handed in), with its root helper,
# polkit action, desktop entry and icon.
[ -f "$in/panel/guesthouse-kosm-panel" ] ||
	{ echo "vm-debs: kosm-mesa has no Kosmodrom window ($in/panel/guesthouse-kosm-panel): vm-panel.sh builds it, or PVG_KOSM_PANEL"; exit 1; }
mkdir -p "$q/usr/libexec/guesthouse" "$q/usr/share/applications" "$q/usr/share/polkit-1/actions"
cp "$in/panel/guesthouse-kosm-panel" "$q/usr/bin/"
cp "$t/kosm-pkg/kosm-panel-helper" "$q/usr/libexec/guesthouse/"
chmod 755 "$q/usr/bin/guesthouse-kosm-panel" "$q/usr/libexec/guesthouse/kosm-panel-helper"
cp "$t/kosm-pkg/com.ruxn.guesthouse.KosmPanel.desktop" "$q/usr/share/applications/"
mkdir -p "$q/usr/share/icons/hicolor/256x256/apps"
install -m 644 "$t/kosm-pkg/kosmodrom.png" \
	"$q/usr/share/icons/hicolor/256x256/apps/com.ruxn.guesthouse.KosmPanel.png"
cp "$t/kosm-pkg/com.ruxn.guesthouse.kosm-panel.policy" "$q/usr/share/polkit-1/actions/"
chmod 644 "$q/usr/share/applications/com.ruxn.guesthouse.KosmPanel.desktop" \
	"$q/usr/share/polkit-1/actions/com.ruxn.guesthouse.kosm-panel.policy"
for s in postinst prerm; do cp "$t/kosm-pkg/$s" "$q/DEBIAN/$s"; chmod 755 "$q/DEBIAN/$s"; done
depends=$(shlib_depends "$q/opt/kosm-mesa/lib" "$q/usr/bin/guesthouse-kosm-panel" "$va/kosm_drv_video.so")
[ -n "$depends" ] || { echo "vm-debs: dpkg-shlibdeps found nothing for kosm-mesa"; exit 1; }
fill "$t/kosm-pkg/control" "$(cat "$in/sources-kosm")" "$depends" > "$q/DEBIAN/control"
mesa_copyright "$q" kosm-mesa "$in/sources-kosm" "$in/kosm-licences"

# guesthouse-desktop.
g=$work/desktop
mkdir -p "$g/DEBIAN" "$g/usr/lib/systemd/system" "$g/usr/libexec/guesthouse" "$g/etc/guesthouse" "$g/etc/pam.d"
cp "$t/desktop/guesthouse-desktop@.service" "$g/usr/lib/systemd/system/"
for f in desktop-prepare weston-session first-start clipboard fex-ordering guesthouse-hswap.sh bg-cpus-generator; do
	cp "$t/desktop/$f" "$g/usr/libexec/guesthouse/"
	chmod 755 "$g/usr/libexec/guesthouse/$f"
done
# The clipboard shared with the Mac: its port is the person's to open, and its helper starts with
# their desktop, whichever it is.
mkdir -p "$g/usr/lib/udev/rules.d" "$g/usr/lib/systemd/user/graphical-session.target.wants"
cp "$t/desktop/72-guesthouse-clipboard.rules" "$g/usr/lib/udev/rules.d/"
# weston again when the Mac's graphics helper was replaced while the machine runs.
cp "$t/desktop/73-guesthouse-desktop-again.rules" "$g/usr/lib/udev/rules.d/"
cp "$t/desktop/guesthouse-clipboard.service" "$g/usr/lib/systemd/user/"
ln -s ../guesthouse-clipboard.service "$g/usr/lib/systemd/user/graphical-session.target.wants/"
# FEX's ordering as the Mac's processors run, set before anyone signs in, whichever desktop: on
# at every boot without asking, as the clipboard's helper is.
mkdir -p "$g/usr/lib/systemd/system/multi-user.target.wants"
cp "$t/desktop/guesthouse-fex-ordering.service" "$g/usr/lib/systemd/system/"
ln -s ../guesthouse-fex-ordering.service "$g/usr/lib/systemd/system/multi-user.target.wants/"
cp "$t/desktop/guesthouse-hswap.service" "$g/usr/lib/systemd/system/"
ln -s ../guesthouse-hswap.service "$g/usr/lib/systemd/system/multi-user.target.wants/"
# Steam quiet while a game runs, whichever Plasma: a KWin script for every account (on unless the
# account turns it off) and the account's switch for it. Without KWin it is never read.
mkdir -p "$g/usr/share/kwin/scripts" "$g/usr/bin"
cp -R "$t/desktop/steam-quiet" "$g/usr/share/kwin/scripts/guesthouse-steam-quiet"
cp "$t/desktop/steam-quiet.sh" "$g/usr/bin/guesthouse-steam-quiet"
chmod 755 "$g/usr/bin/guesthouse-steam-quiet"
# Non-GPU background housekeeping CPU quarantine (guesthouse-bg.slice + generator + CLI).
mkdir -p "$g/usr/lib/systemd/system-generators" "$g/usr/lib/systemd/user-generators" \
	"$g/usr/lib/systemd/system/user@.service.d"
ln -s /usr/libexec/guesthouse/bg-cpus-generator "$g/usr/lib/systemd/system-generators/guesthouse-bg-cpus-generator"
ln -s /usr/libexec/guesthouse/bg-cpus-generator "$g/usr/lib/systemd/user-generators/guesthouse-bg-cpus-generator"
cp "$t/desktop/guesthouse-bg.slice" "$g/usr/lib/systemd/system/"
cp "$t/desktop/guesthouse-bg.slice" "$g/usr/lib/systemd/user/"
cp "$t/desktop/user-cpuset.conf" "$g/usr/lib/systemd/system/user@.service.d/50-guesthouse-cpuset.conf"
for u in dnf-makecache.service dnf5-makecache.service packagekit.service \
	apt-daily.service apt-daily-upgrade.service unattended-upgrades.service \
	fwupd.service fwupd-refresh.service fstrim.service \
	plocate-updatedb.service mlocate-updatedb.service man-db.service \
	systemd-coredump@.service btrfs-scrub@.service btrfs-balance@.service; do
	mkdir -p "$g/usr/lib/systemd/system/$u.d"
	cp "$t/desktop/bg-cpus-dropin.conf" "$g/usr/lib/systemd/system/$u.d/50-guesthouse-bg.conf"
done
for u in kde-baloo.service localsearch-3.service tracker-miner-fs-3.service \
	tracker-extract-3.service tinysparql-3.service; do
	mkdir -p "$g/usr/lib/systemd/user/$u.d"
	cp "$t/desktop/bg-cpus-dropin.conf" "$g/usr/lib/systemd/user/$u.d/50-guesthouse-bg.conf"
done
cp "$t/desktop/bg-cpus.conf" "$g/etc/guesthouse/bg-cpus.conf"
cp "$t/desktop/bg-cpus.sh" "$g/usr/bin/guesthouse-bg-cpus"
chmod 755 "$g/usr/bin/guesthouse-bg-cpus"
cp "$t/desktop/weston.ini" "$g/etc/guesthouse/weston.ini"
cp "$t/desktop/pam" "$g/etc/pam.d/guesthouse-desktop"
fill "$t/desktop/control" "" > "$g/DEBIAN/control"
printf '/etc/guesthouse/weston.ini\n/etc/guesthouse/bg-cpus.conf\n/etc/pam.d/guesthouse-desktop\n' > "$g/DEBIAN/conffiles"
copyright "$g" guesthouse-desktop
for s in postinst prerm; do cp "$t/desktop/$s" "$g/DEBIAN/$s"; chmod 755 "$g/DEBIAN/$s"; done

# guesthouse-gnome: GNOME in place of weston, chosen by install.sh --gnome.
n=$work/gnome
mkdir -p "$n/DEBIAN" "$n/usr/lib/systemd/system" "$n/usr/libexec/guesthouse" "$n/usr/lib/environment.d" \
	"$n/etc/dconf/profile" "$n/etc/dconf/db/guesthouse.d"
cp "$t/gnome/guesthouse-gnome-prepare.service" "$t/gnome/guesthouse-gnome-up@.service" "$n/usr/lib/systemd/system/"
cp "$t/gnome/gnome-prepare" "$n/usr/libexec/guesthouse/"
chmod 755 "$n/usr/libexec/guesthouse/gnome-prepare"
cp "$t/gnome/environment.conf" "$n/usr/lib/environment.d/90-guesthouse-gnome.conf"
cp "$t/gnome/dconf-profile" "$n/etc/dconf/profile/user"
cp "$t/gnome/dconf-defaults" "$n/etc/dconf/db/guesthouse.d/10-guesthouse"
fill "$(control "$t/gnome")" "" > "$n/DEBIAN/control"
printf '/etc/dconf/profile/user\n/etc/dconf/db/guesthouse.d/10-guesthouse\n' > "$n/DEBIAN/conffiles"
copyright "$n" guesthouse-gnome
for s in postinst prerm postrm; do cp "$t/gnome/$s" "$n/DEBIAN/$s"; chmod 755 "$n/DEBIAN/$s"; done

# guesthouse-plasma: KDE Plasma in place of weston, chosen by install.sh --plasma.
k=$work/plasma
mkdir -p "$k/DEBIAN" "$k/usr/lib/systemd/system" "$k/usr/libexec/guesthouse" "$k/usr/lib/environment.d" "$k/usr/lib/udev/rules.d" "$k/etc/xdg"
cp "$t/plasma/guesthouse-plasma-prepare@.service" "$t/plasma/guesthouse-plasma-up@.service" \
	"$t/plasma/guesthouse-plasma-again.service" "$k/usr/lib/systemd/system/"
cp "$t/plasma/plasma-prepare" "$t/plasma/plasma-again" "$k/usr/libexec/guesthouse/"
chmod 755 "$k/usr/libexec/guesthouse/plasma-prepare" "$k/usr/libexec/guesthouse/plasma-again"
# KWin again when the Mac's graphics helper was replaced while the machine runs.
cp "$t/plasma/73-guesthouse-plasma-again.rules" "$k/usr/lib/udev/rules.d/"
cp "$t/plasma/environment.conf" "$k/usr/lib/environment.d/90-guesthouse-plasma.conf"
# kxkbrc is plasma-prepare's to write at each start, from the Mac's layout.
cp "$t/plasma/kscreenlockerrc" "$k/etc/xdg/"
fill "$t/plasma/control" "" > "$k/DEBIAN/control"
echo /etc/xdg/kscreenlockerrc > "$k/DEBIAN/conffiles"
copyright "$k" guesthouse-plasma
for s in postinst prerm; do cp "$t/plasma/$s" "$k/DEBIAN/$s"; chmod 755 "$k/DEBIAN/$s"; done

for p in dkms:pvg-dkms_${version}_all mesa:pvg-mesa_${version}_arm64 kosm:kosm-mesa_${version}_arm64 \
	desktop:guesthouse-desktop_${version}_all \
	gnome:guesthouse-gnome_${version}_all plasma:guesthouse-plasma_${version}_all; do
	dir=$work/${p%%:*}
	sudo chown -R root:root "$dir"
	sudo dpkg-deb --root-owner-group -Zxz --build "$dir" "$out/${p#*:}.deb" > /dev/null
	sudo chown -R "$(id -u):$(id -g)" "$dir"
done
ls -l "$out"
for f in "$out"/*.deb; do dpkg-deb -I "$f" | sed -n 's/^ \(Package\|Version\|Depends\|Installed-Size\):/vm-debs: &/p'; done
