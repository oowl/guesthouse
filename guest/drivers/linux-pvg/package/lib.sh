# shellcheck shell=sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# What both ways of making the package share, sourced by make-package.sh
# (on a Mac, with the build VM) and build-here.sh (on Ubuntu 26.04 arm64
# itself): where our Mesa comes from, how the package's inputs are laid out,
# and the manifest the Mac app reads.

# Our Mesa: Zink, with EGL, GBM and GL (vm-mesa.sh), which draws through
# Kosmodrom's Vulkan driver. The package is built from this commit unless
# PVG_MESA_TREE names a tree of one's own. It has a commit that lets Zink
# offer GL 3 and later and GLES 3 on KosmicKrisp, which has no transform
# feedback: GL 4.6 and GLES 3.1 instead of GL 2.1 and GLES 2.0.
PVG_MESA_REPO=https://github.com/ruxnlabs/mesa.git
PVG_MESA_PIN=566a32dfccbcdfbef24ca04301f79f3da510269f

# Kosmodrom's Vulkan driver (kosm-mesa): KosmicKrisp with the bridge kosm, in
# /opt/kosm-mesa, from the same patched tree as the Mac app's
# libkosm_host.dylib. mac/build-kosm-host.sh pins the base and both trees.
# Usage: pvg_kosm_pin ROOT
pvg_kosm_pin() {
	sed -n 's/^MESA_COMMIT=\([0-9a-f]\{40\}\)$/\1/p' "$1/mac/build-kosm-host.sh"
}

# Fedora's GCC 16 takes a -Wnonnull in Mesa's src/air for an error; it stays a
# warning. Given to vm-mesa.sh's meson, as words with no spaces in them.
PVG_FEDORA_MESA_OPTIONS="-Dc_args=-Wno-error=nonnull -Dcpp_args=-Wno-error=nonnull"

# Mesa wants wayland-protocols 1.50 and Ubuntu 26.04 has 1.47. Both the
# upstream release and Buildroot's source mirror must match Mesa's wrap hash.
PVG_PROTOCOLS_URL=https://gitlab.freedesktop.org/wayland/wayland-protocols/-/releases/1.50/downloads/wayland-protocols-1.50.tar.xz
PVG_PROTOCOLS_MIRROR=https://sources.buildroot.net/wayland-protocols/wayland-protocols-1.50.tar.xz
PVG_PROTOCOLS_SHA256=4460c20cfcf68b994a5ee206ed15fc19ad312f16c96075186e83b0e3f4aa48a5

# The packages in the folder, by their names in it, install.sh first: the
# .deb files, or with pvg_rpm_release set (Fedora's, "1.fc45") the .rpm files.
# A build sets it from the system it runs on; a job that only handles a built
# package (the workflow's publish job) gives it as PVG_RPM_RELEASE.
pvg_rpm_release=${PVG_RPM_RELEASE:-}
pvg_package_files() {
	if [ -n "$pvg_rpm_release" ]; then
		r=$1-$pvg_rpm_release
		echo install.sh guesthouse-guest-agent.py "pvg-dkms-$r.noarch.rpm" "pvg-mesa-$r.aarch64.rpm" "kosm-mesa-$r.aarch64.rpm" \
			"guesthouse-desktop-$r.noarch.rpm" "guesthouse-gnome-$r.noarch.rpm" "guesthouse-plasma-$r.noarch.rpm"
		return
	fi
	echo install.sh guesthouse-guest-agent.py "pvg-dkms_$1_all.deb" "pvg-mesa_$1_arm64.deb" "kosm-mesa_$1_arm64.deb" \
		"guesthouse-desktop_$1_all.deb" "guesthouse-gnome_$1_all.deb" "guesthouse-plasma_$1_all.deb"
}

# The name a file is published under on files.ruxn.com, which the manifest gives.
pvg_published_name() {
	echo "guesthouse-linux-driver-$1-$2"
}

pvg_manifest_name=guesthouse-linux-driver-latest.json

# The Mac's guest helper, which install.sh puts in place of an older one.
# Usage: pvg_copy_helper ROOT OUT
pvg_copy_helper() {
	cp "$1/mac/host/src/guest_channel/guesthouse-guest-agent.py" "$2/"
}

pvg_sha256() {
	if command -v sha256sum > /dev/null; then
		sha256sum "$1" | cut -d ' ' -f 1
	else
		shasum -a 256 "$1" | cut -d ' ' -f 1
	fi
}

# Where the package says its Mesa came from: the pinned repository, or the
# tree PVG_MESA_TREE (or for kosm-mesa PVG_KOSM_TREE, given as OWN) named.
# Usage: pvg_mesa_source TREE COMMIT [OWN]
pvg_mesa_source() {
	if [ -n "${3-${PVG_MESA_TREE:-}}" ]; then
		echo "Mesa, a tree of its builder's, at $(git -C "$1" rev-parse "$2")"
	elif [ "$(git -C "$1" cat-file -t "$2")" = tree ]; then
		echo "Mesa from $PVG_MESA_REPO at $(git -C "$1" rev-parse HEAD) (tree $(git -C "$1" rev-parse "$2"))"
	else
		echo "Mesa from $PVG_MESA_REPO at $(git -C "$1" rev-parse "$2")"
	fi
}

# Usage: pvg_fetch_mesa DIR [COMMIT]. The pinned commit (or COMMIT), alone,
# into DIR, checked by its hash. A DIR that holds it already is left as it is.
pvg_fetch_mesa() {
	f_pin=${2:-$PVG_MESA_PIN}
	if [ "$(git -C "$1" rev-parse HEAD 2>/dev/null)" = "$f_pin" ]; then
		return
	fi
	rm -rf "$1"
	git init -q "$1"
	git -C "$1" fetch -q --depth 1 "$PVG_MESA_REPO" "$f_pin"
	git -C "$1" checkout -q --detach FETCH_HEAD
	[ "$(git -C "$1" rev-parse HEAD)" = "$f_pin" ] || {
		echo "the Mesa fetched from $PVG_MESA_REPO is not $f_pin" >&2
		return 1
	}
}

# Usage: pvg_fetch_protocols FILE. wayland-protocols' release, checked by its sum.
pvg_fetch_protocols() (
	if [ -f "$1" ] && [ "$(pvg_sha256 "$1")" = "$PVG_PROTOCOLS_SHA256" ]; then
		return 0
	fi
	tmp=$(mktemp "$1.XXXXXX") || return 1
	trap 'rm -f "$tmp"' EXIT
	for url in "$PVG_PROTOCOLS_URL" "$PVG_PROTOCOLS_MIRROR"; do
		if curl -fsSL --retry 3 -o "$tmp" "$url"; then
			if [ "$(pvg_sha256 "$tmp")" = "$PVG_PROTOCOLS_SHA256" ]; then
				mv -f "$tmp" "$1"
				return
			fi
			echo "SHA-256 mismatch for $url" >&2
		fi
	done
	echo "Could not fetch wayland-protocols 1.50 with Mesa's SHA-256" >&2
	return 1
)

# Usage: pvg_stage_inputs IN HERE DRIVER_DIR MESA_STAGE MESA_TREE MESA_COMMIT VERSION DRIVER_SOURCE MESA_SOURCE
# Lays out in IN what vm-debs.sh makes the .deb files from (vm-rpms.sh the .rpm files): the driver's
# sources (driver/, uapi/), the bus's (bus/), the video driver's (vdec/), the Mesa install (stage/opt/pvg-mesa), this
# folder's package files (tools/), Zink's options (drirc/), Mesa's licences
# (mesa-licences/), and the version and the sources in version, sources-*.
pvg_stage_inputs() {
	# sh has no local variables, so these carry a prefix of their own.
	s_in=$1 s_here=$2 s_driver=$3 s_stage=$4 s_tree=$5 s_commit=$6
	mkdir -p "$s_in/stage" "$s_in/tools" "$s_in/drirc" "$s_in/mesa-licences"
	# DKMS builds this copy after the checkout is gone. Follow the shared cursor header.
	cp -RL "$s_driver/driver" "$s_driver/uapi" "$s_driver/vdec" "$s_in/"
	cp -RL "$s_driver/../linux-kosm-bus" "$s_in/bus"
	cp -R "$s_stage/opt" "$s_in/stage/"
	cp -R "$s_here/dkms" "$s_here/mesa-pkg" "$s_here/desktop" "$s_here/gnome" "$s_here/plasma" "$s_here/copyright" "$s_in/tools/"
	cp "$s_here/drirc/"*.conf "$s_in/drirc/"
	git -C "$s_tree" archive "$s_commit" docs/license.rst licenses | tar -x -C "$s_in/mesa-licences"
	echo "$7" > "$s_in/version"
	echo "$8" > "$s_in/sources-driver"
	echo "$9" > "$s_in/sources-mesa"
}

# Usage: pvg_stage_kosm IN HERE KOSM_STAGE KOSM_TREE KOSM_COMMIT KOSM_SOURCE
# Adds to IN what kosm-mesa is made from: the install of Kosmodrom's Vulkan
# driver (kosm-stage/opt/kosm-mesa), its package files and panel icon (tools/kosm-pkg), its
# Mesa's licences (kosm-licences/) and where it came from (sources-kosm).
# The install has the driver for x86-64 too (for the programs FEX runs,
# kosm-pkg/fex) where vm-mesa.sh cross-built it, in
# opt/kosm-mesa/x86_64/lib64. PVG_KOSM_X86, when it names a file, is that
# commit's driver built for x86-64 elsewhere, and goes there in its place.
pvg_stage_kosm() {
	mkdir -p "$1/kosm-stage" "$1/kosm-licences"
	cp -R "$3/opt" "$1/kosm-stage/"
	if [ -f "${PVG_KOSM_X86:-}" ]; then
		mkdir -p "$1/kosm-stage/opt/kosm-mesa/x86_64/lib64"
		cp "$PVG_KOSM_X86" "$1/kosm-stage/opt/kosm-mesa/x86_64/lib64/libvulkan_kosmickrisp.so"
	fi
	cp -R "$2/kosm-pkg" "$1/tools/"
	cp "$2/../../../linux/kosm-panel/assets/kosmodrom.png" "$1/tools/kosm-pkg/"
	git -C "$4" archive "$5" docs/license.rst licenses | tar -x -C "$1/kosm-licences"
	echo "$6" > "$1/sources-kosm"
}

# Usage: pvg_stage_panel IN FILE. Adds to IN Kosmodrom's window, the program
# guesthouse-kosm-panel that vm-panel.sh built (or PVG_KOSM_PANEL handed in),
# which kosm-mesa carries (panel/).
pvg_stage_panel() {
	mkdir -p "$1/panel"
	cp "$2" "$1/panel/guesthouse-kosm-panel"
}

# What vm-mesa.sh is told about the x86-64 build (PVG_KOSM_X86_BUILD): no
# when PVG_KOSM_X86 hands one in, else what the caller's environment says.
pvg_kosm_x86_build() {
	if [ -f "${PVG_KOSM_X86:-}" ]; then echo no; else echo "${PVG_KOSM_X86_BUILD:-}"; fi
}

# Usage: pvg_write_manifest OUT VERSION. The manifest beside the files in OUT,
# in the shape of the Windows one: every file once, its published name, its
# name in the package and its SHA-256.
pvg_write_manifest() {
	(
		cd "$1" || exit 1
		first=yes
		printf '{"version": "%s", "files": [\n' "$2"
		for f in $(pvg_package_files "$2"); do
			[ -f "$f" ] || { echo "$f is missing" >&2; exit 1; }
			[ $first = yes ] || printf ',\n'
			first=no
			printf '  {"name": "%s", "as": "%s", "sha256": "%s"}' "$(pvg_published_name "$2" "$f")" "$f" "$(pvg_sha256 "$f")"
		done
		printf '\n]}\n'
	) > "$1/$pvg_manifest_name.part"
	mv "$1/$pvg_manifest_name.part" "$1/$pvg_manifest_name"
}

# Usage: pvg_publish_folder OUT VERSION PUBLISH. Copies the package in OUT
# into PUBLISH under the names it is published under, and the manifest.
pvg_publish_folder() {
	mkdir -p "$3"
	for f in $(pvg_package_files "$2"); do
		cp "$1/$f" "$3/$(pvg_published_name "$2" "$f")"
	done
	cp "$1/$pvg_manifest_name" "$3/"
}
