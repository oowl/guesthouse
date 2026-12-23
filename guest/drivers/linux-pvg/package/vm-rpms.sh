#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Makes the six .rpm files in a Fedora build VM, what vm-debs.sh makes as
# .deb files elsewhere, from what lib.sh's pvg_stage_inputs put in ~/pkg-in:
# the same files in Fedora's places (GBM's backends in /usr/lib64/gbm), the
# same scriptlets (Fedora's own where a package has DIR/postinst.fedora and
# the like), each package's Requires from DIR/control.fedora, and the
# libraries our Mesa links found by rpmbuild itself, as dpkg-shlibdeps does
# for the .deb. The packages land in ~/pkg-out.
# Usage: vm-rpms.sh (rpmbuild as the user; the files are root's in the package)
set -eu
in=$HOME/pkg-in
out=$HOME/pkg-out
work=$HOME/pkg-work
version=$(cat "$in/version")
t=$in/tools
release=1$(rpm --eval '%{?dist}')
rm -rf "$out" "$work"
mkdir -p "$out" "$work"
fill() { sed -e "s|@VERSION@|$version|g" -e "s|@SOURCE@|$2|g" "$1"; }
copyright() {
	mkdir -p "$1/usr/share/doc/$2"
	cp "$t/copyright/$2" "$1/usr/share/doc/$2/copyright"
}
# Usage: script DIR NAME. A package's script, Fedora's own when there is one.
script() { if [ -f "$1/$2.fedora" ]; then echo "$1/$2.fedora"; else echo "$1/$2"; fi; }
# Usage: mesa_copyright TREE PACKAGE SOURCES LICENCES. After ours: which commit, then
# Mesa's licence page and every licence text of its licenses/ folder, as that commit has them.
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
# Usage: own_libraries DIR. The names of the libraries in DIR as a pattern, by
# soname and, for modules with none, by file name; a dot is \\. in a %global.
own_libraries() {
	(find "$1" -type f -name "*.so*" -exec readelf -d {} + 2>/dev/null |
		sed -n 's/.*(SONAME).*\[\(.*\)\]/\1/p'; find "$1" -name "*.so*" | sed 's|.*/||') |
		sort -u | sed 's/[.+]/\\\\&/g' | paste -sd '|' -
}

# pvg-dkms: the sources in /usr/src/pvg-VERSION, as DKMS wants them.
d=$work/dkms
mkdir -p "$d/usr/src/pvg-$version" "$d/usr/lib/modules-load.d" "$d/usr/lib/udev/rules.d" "$d/etc/modprobe.d"
cp -R "$in/driver" "$in/uapi" "$in/bus" "$t/dkms/Kbuild" "$d/usr/src/pvg-$version/"
mv "$d/usr/src/pvg-$version/bus/72-guesthouse-bus.rules" "$d/usr/lib/udev/rules.d/"
fill "$t/dkms/dkms.conf" "" > "$d/usr/src/pvg-$version/dkms.conf"
cp "$t/dkms/modules-load.conf" "$d/usr/lib/modules-load.d/pvg.conf"
cp "$t/dkms/modprobe.conf" "$d/etc/modprobe.d/pvg.conf"
copyright "$d" pvg-dkms

# pvg-mesa, as vm-debs.sh lays it out, with GBM's backend in /usr/lib64/gbm.
m=$work/mesa
mkdir -p "$m/usr/share/vulkan/icd.d" "$m/usr/lib64/gbm" "$m/etc/guesthouse" \
	"$m/usr/lib/pvg-mesa" "$m/usr/lib/udev/rules.d" "$m/etc/glvnd/egl_vendor.d"
ln -s /run/pvg-mesa/10_pvg.json "$m/etc/glvnd/egl_vendor.d/10_pvg.json"
# GLX's vendor where glvnd opens it, through /run as the EGL vendor file (egl-vendor).
ln -s /run/pvg-mesa/libGLX_pvg.so.0 "$m/usr/lib64/libGLX_pvg.so.0"
cp -a "$in/stage/opt" "$m/"
rm -f "$m"/opt/pvg-mesa/lib/libgbm.so*
rm -rf "$m/opt/pvg-mesa/include" "$m/opt/pvg-mesa/lib/pkgconfig" "$m/opt/pvg-mesa/share/pkgconfig"
rm -f "$m"/opt/pvg-mesa/share/glvnd/egl_vendor.d/*.json
cp "$t/mesa-pkg/10_pvg.json" "$m/opt/pvg-mesa/share/glvnd/egl_vendor.d/10_pvg.json"
cp "$t/mesa-pkg/egl-vendor" "$m/usr/lib/pvg-mesa/egl-vendor"
chmod 755 "$m/usr/lib/pvg-mesa/egl-vendor"
cp "$t/mesa-pkg/71-pvg-mesa.rules" "$m/usr/lib/udev/rules.d/"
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
	{ echo "vm-rpms: no library_path in pvg-mesa's Vulkan driver file"; exit 1; }
cp "$t/mesa-pkg/graphics.conf" "$m/etc/guesthouse/graphics.conf"
cp "$t/mesa-pkg/graphics-from-mac" "$m/usr/lib/pvg-mesa/"
chmod 755 "$m/usr/lib/pvg-mesa/graphics-from-mac"
mkdir -p "$m/usr/lib/systemd/system/multi-user.target.wants"
cp "$t/mesa-pkg/guesthouse-graphics.service" "$m/usr/lib/systemd/system/"
ln -s ../guesthouse-graphics.service "$m/usr/lib/systemd/system/multi-user.target.wants/"
ln -s /opt/pvg-mesa/lib/gbm/dri_gbm.so "$m/usr/lib64/gbm/pvg_gbm.so"
cp "$t/mesa-pkg/mesa.env" "$m/etc/guesthouse/mesa.env"
mkdir -p "$m/opt/pvg-mesa/share/drirc.d"
cp "$in/drirc/"*.conf "$m/opt/pvg-mesa/share/drirc.d/"
mesa_copyright "$m" pvg-mesa "$in/sources-mesa" "$in/mesa-licences"
# Our libraries are ours alone: no Provides from /opt/pvg-mesa (Fedora's own
# packages must not take them), and no Requires of what they give each other.
ours=$(own_libraries "$m/opt/pvg-mesa/lib")
[ -n "$ours" ] || { echo "vm-rpms: no libraries in /opt/pvg-mesa/lib"; exit 1; }

# kosm-mesa: Kosmodrom's Vulkan driver in /opt/kosm-mesa, its driver file
# there alone (in none of the loader's folders), guesthouse-kosm, cma,
# Chromium's flag for Kosmodrom (chromium, chromium-flags), and Kosmodrom's
# window, whose libraries rpmbuild finds as it does the driver's (those it
# links; the ones it opens itself, Wayland's and the Vulkan loader, and
# fontconfig's files are in control.fedora).
q=$work/kosm
mkdir -p "$q/usr/bin" "$q/usr/lib/kosm-mesa"
cp -a "$in/kosm-stage/opt" "$q/"
rm -rf "$q/opt/kosm-mesa/include" "$q/opt/kosm-mesa/lib/pkgconfig" "$q/opt/kosm-mesa/share/pkgconfig"
cp "$t/kosm-pkg/guesthouse-kosm" "$q/usr/bin/"
cp "$t/kosm-pkg/cma" "$t/kosm-pkg/chromium" "$t/kosm-pkg/chromium-flags" "$t/kosm-pkg/fex" "$q/usr/lib/kosm-mesa/"
chmod 755 "$q/usr/bin/guesthouse-kosm" "$q/usr/lib/kosm-mesa/cma" "$q/usr/lib/kosm-mesa/chromium" \
	"$q/usr/lib/kosm-mesa/fex"
# Kosmodrom's driver for the x86-64 programs FEX runs (kosm-pkg/fex), which
# vm-mesa.sh cross-builds into the install (or PVG_KOSM_X86 handed in): its
# driver file beside the aarch64 one. Fedora's package always has it; its
# Requires are the x86-64 rootfs's business, not this system's.
x86=$q/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so
[ -f "$x86" ] || { echo "vm-rpms: kosm-mesa has no x86-64 driver ($x86): vm-mesa.sh builds it, or PVG_KOSM_X86"; exit 1; }
chmod 755 "$x86"
sed 's|"library_path" *: *"[^"]*"|"library_path": "/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so"|' \
	"$q/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json" \
	> "$q/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json"
chmod 644 "$q/usr/lib/kosm-mesa/chromium-flags"
# The VA-API driver, hardware video for browsers and players. It is in this
# package and not one of its own: it hands out video frames as dma-bufs, which
# only the Vulkan driver built with it is sure to take in, and it asks the
# kernel driver alone whether it may. libva looks for a driver by the card's
# name, pvg. USE_STUB_VA=0: without libva's headers the build fails.
va=$q/usr/lib64/dri
make -C "$in/vdec" clean
make -C "$in/vdec" USE_STUB_VA=0 kosm_drv_video.so
nm -D --defined-only "$in/vdec/kosm_drv_video.so" | grep -q ' __vaDriverInit_1_' ||
	{ echo "vm-rpms: kosm_drv_video.so has no entry for libva"; exit 1; }
mkdir -p "$va"
install -m 755 "$in/vdec/kosm_drv_video.so" "$va/"
ln -s kosm_drv_video.so "$va/pvg_drv_video.so"
# Kosmodrom's window in the app menu, guesthouse-kosm-panel, which vm-panel.sh
# built for this system (or PVG_KOSM_PANEL handed in), with its root helper,
# polkit action, desktop entry and icon.
[ -f "$in/panel/guesthouse-kosm-panel" ] ||
	{ echo "vm-rpms: kosm-mesa has no Kosmodrom window ($in/panel/guesthouse-kosm-panel): vm-panel.sh builds it, or PVG_KOSM_PANEL"; exit 1; }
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
mesa_copyright "$q" kosm-mesa "$in/sources-kosm" "$in/kosm-licences"
kosm_ours=$(own_libraries "$q/opt/kosm-mesa/lib")
[ -n "$kosm_ours" ] || { echo "vm-rpms: no libraries in /opt/kosm-mesa/lib"; exit 1; }

# guesthouse-desktop.
g=$work/desktop
mkdir -p "$g/usr/lib/systemd/system" "$g/usr/libexec/guesthouse" "$g/etc/guesthouse" "$g/etc/pam.d"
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
cp "$(script "$t/desktop" pam)" "$g/etc/pam.d/guesthouse-desktop"
copyright "$g" guesthouse-desktop

# guesthouse-gnome. dconf owns Fedora's /etc/dconf/profile/user; the
# scriptlet puts our database in it instead (gnome/postinst.fedora).
n=$work/gnome
mkdir -p "$n/usr/lib/systemd/system" "$n/usr/libexec/guesthouse" "$n/usr/lib/environment.d" \
	"$n/etc/dconf/db/guesthouse.d"
cp "$t/gnome/guesthouse-gnome-prepare.service" "$t/gnome/guesthouse-gnome-up@.service" "$n/usr/lib/systemd/system/"
cp "$t/gnome/gnome-prepare" "$n/usr/libexec/guesthouse/"
chmod 755 "$n/usr/libexec/guesthouse/gnome-prepare"
cp "$t/gnome/environment.conf" "$n/usr/lib/environment.d/90-guesthouse-gnome.conf"
cp "$t/gnome/dconf-defaults" "$n/etc/dconf/db/guesthouse.d/10-guesthouse"
copyright "$n" guesthouse-gnome

# guesthouse-plasma.
k=$work/plasma
mkdir -p "$k/usr/lib/systemd/system" "$k/usr/libexec/guesthouse" "$k/usr/lib/environment.d" "$k/usr/lib/udev/rules.d" "$k/etc/xdg"
cp "$t/plasma/guesthouse-plasma-prepare@.service" "$t/plasma/guesthouse-plasma-up@.service" \
	"$t/plasma/guesthouse-plasma-again.service" "$k/usr/lib/systemd/system/"
cp "$t/plasma/plasma-prepare" "$t/plasma/plasma-again" "$k/usr/libexec/guesthouse/"
chmod 755 "$k/usr/libexec/guesthouse/plasma-prepare" "$k/usr/libexec/guesthouse/plasma-again"
# KWin again when the Mac's graphics helper was replaced while the machine runs.
cp "$t/plasma/73-guesthouse-plasma-again.rules" "$k/usr/lib/udev/rules.d/"
cp "$t/plasma/environment.conf" "$k/usr/lib/environment.d/90-guesthouse-plasma.conf"
cp "$t/plasma/kscreenlockerrc" "$k/etc/xdg/"
copyright "$k" guesthouse-plasma

# Usage: field CONTROL NAME. A field of a control.fedora file.
field() { sed -n "s/^$2: *//p" "$1"; }
# Text for a spec file: rpm expands % there.
escape() { sed 's/%/%%/g'; }
# Usage: scriptlet SECTION FILE MAPPING. A deb maintainer script as an rpm
# scriptlet: MAPPING sets $1 as dpkg would give it (rpm gives 1 for an
# install, 2 for an upgrade, 0 for the last removal).
scriptlet() {
	[ -f "$2" ] || return 0
	printf '\n%s -p /bin/sh\n%s\n' "$1" "$3"
	fill "$2" "" | sed '1{/^#!/d;}' | escape
}
post='set -- configure'
pre_un='if [ "$1" -eq 0 ]; then set -- remove; else set -- upgrade; fi'
post_un='if [ "$1" -eq 0 ]; then set -- remove; else set -- upgrade; fi'

# Usage: spec DIR TREE ARCH SOURCE CONFFILE... The package of TREE, from
# DIR's control.fedora and scripts; SOURCE names the sources-* file that
# @SOURCE@ is (driver, mesa, or - for none).
spec() {
	s_dir=$1 s_tree=$2 s_arch=$3 s_source=$4
	shift 4
	c=$s_dir/control.fedora
	name=$(field "$c" Package)
	f=$work/$name.spec
	{
		echo "Name: $name"
		echo "Version: $version"
		echo "Release: $release"
		echo "Summary: $(field "$c" Description | escape)"
		echo "License: $(field "$c" License)"
		echo "URL: https://github.com/ruxnlabs/guesthouse"
		echo "Packager: $(field "$c" Maintainer)"
		[ "$s_arch" = noarch ] && echo "BuildArch: noarch"
		requires=$(field "$c" Depends | sed "s|@VERSION@|$version|g")
		[ -n "$requires" ] && echo "Requires: $requires"
		conflicts=$(field "$c" Conflicts)
		[ -n "$conflicts" ] && echo "Conflicts: $conflicts"
		echo '%global debug_package %{nil}'
		echo '%global __os_install_post %{nil}'
		echo '%define _build_id_links none'
		case $name in
		pvg-mesa)
			echo '%global __provides_exclude_from ^/opt/pvg-mesa/.*$'
			echo "%global __requires_exclude ^($ours)"
			;;
		kosm-mesa)
			echo '%global __provides_exclude_from ^(/opt/kosm-mesa|/usr/lib64/dri)/.*$'
			echo '%global __requires_exclude_from ^/opt/kosm-mesa/x86_64/.*$'
			echo "%global __requires_exclude ^($kosm_ours)"
			;;
		esac
		echo
		echo '%description'
		sed -n '/^Description:/,$p' "$c" | sed '1d; s/^ //; s/^\.$//' | fill /dev/stdin "$(cat "$in/sources-$s_source" 2>/dev/null)" | escape
		echo
		echo '%install'
		echo "cp -a $s_tree/. %{buildroot}/"
		scriptlet %post "$(script "$s_dir" postinst)" "$post"
		scriptlet %preun "$(script "$s_dir" prerm)" "$pre_un"
		scriptlet %postun "$(script "$s_dir" postrm)" "$post_un"
		# The old package's scriptlets of an upgrade run after the new %post;
		# from 0.1.12 and older they leave /run/pvg-mesa empty until the next
		# boot. Look for the card once more at the end of the transaction.
		[ "$name" = pvg-mesa ] && scriptlet %posttrans "$(script "$s_dir" postinst)" "$post"
		# Chromium installed after kosm-mesa: its chromium.conf gets the line then.
		[ "$name" = kosm-mesa ] && printf '\n%s\n%s\n' '%triggerin -p /bin/sh -- chromium' \
			'/usr/lib/kosm-mesa/chromium on || true'
		echo
		echo '%files'
		echo '%defattr(-,root,root,-)'
		# Our own folders; the system's (/usr/lib/systemd/system and the like) stay its own.
		(cd "$s_tree" && find . -type d | sed 's|^\.||' | grep -E \
			'^/opt/pvg-mesa|^/opt/kosm-mesa|^/usr/src/pvg-|^/usr/lib/pvg-mesa$|^/usr/lib/kosm-mesa$|^/etc/guesthouse$|^/usr/libexec/guesthouse$|^/etc/dconf/db/guesthouse\.d$|^/usr/share/kwin/scripts/guesthouse-|^/usr/share/doc/' |
			grep -v '^/usr/share/doc$' | sed 's/^/%dir /')
		(cd "$s_tree" && find . ! -type d | sed 's|^\.||' | sort) | while read -r p; do
			case " $* " in
			*" $p "*) echo "%config(noreplace) $p" ;;
			*) echo "$p" ;;
			esac
		done
	} > "$f"
	rpmbuild -bb --quiet --define "_topdir $work/rpm" --define "_rpmdir $out" \
		--define '_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm' "$f" > "$work/$name.log" 2>&1 ||
		{ tail -30 "$work/$name.log"; echo "vm-rpms: rpmbuild of $name failed"; exit 1; }
}
# pvg-dkms's postinst and prerm are Fedora's own (the deb's use Debian's
# DKMS helpers).
spec "$t/dkms" "$d" noarch driver /etc/modprobe.d/pvg.conf
spec "$t/mesa-pkg" "$m" aarch64 mesa /etc/guesthouse/mesa.env /etc/guesthouse/graphics.conf
spec "$t/kosm-pkg" "$q" aarch64 kosm
spec "$t/desktop" "$g" noarch - /etc/guesthouse/weston.ini /etc/guesthouse/bg-cpus.conf /etc/pam.d/guesthouse-desktop
spec "$t/gnome" "$n" noarch - /etc/dconf/db/guesthouse.d/10-guesthouse
spec "$t/plasma" "$k" noarch - /etc/xdg/kscreenlockerrc
ls -l "$out"
for f in "$out"/*.rpm; do
	echo "vm-rpms: $(rpm -qp --qf '%{NAME} %{VERSION}-%{RELEASE} %{ARCH} %{SIZE}' "$f")"
	echo "vm-rpms:   requires $(rpm -qp --requires "$f" | grep -v '^rpmlib(' | sort -u | paste -sd ' ' -)"
done
