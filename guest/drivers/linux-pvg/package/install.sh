#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Guesthouse's Linux driver package for the system it was made on, Ubuntu
# 26.04 or Debian 13 on arm64, or Fedora 45 on aarch64 (@SYSTEM@ here): installs the kernel driver
# (pvg-dkms), our Mesa (pvg-mesa), Kosmodrom's Vulkan driver for the programs
# started with guesthouse-kosm (kosm-mesa) and the desktop (guesthouse-desktop) from
# the folder it lies in, with what they need from the system's archive. Run as root, with the network. On /dev/ttyAMA0 it says
# exactly one of
#   guesthouse: driver installed
#   guesthouse: driver failed CODE
# and exits 0 or 1. The desktop starts at the next boot, which then says
# "guesthouse: first start ok" once weston is up.
#
# The desktop is weston, or Ubuntu's GNOME (guesthouse-gnome) with
# "install.sh --gnome" or GUESTHOUSE_DESKTOP=gnome, or KDE Plasma
# (guesthouse-plasma) with "install.sh --plasma" or GUESTHOUSE_DESKTOP=plasma,
# and from then on at every later install, since /etc/guesthouse/desktop
# says which.
#
# CODE is one of:
#   root      not run as root
#   system    not the system the package was made for (@SYSTEM@), on arm64
#   files     a file of the package is missing or its sum is not the manifest's
#   network   the system's archive could not be reached in 3 minutes
#   headers   the running kernel's headers could not be installed
#   packages  apt (dnf) could not install the four packages and their dependencies
#   module    DKMS did not build or install pvg.ko for the running kernel
#   account   no account to start the desktop for
#
# Its log is /var/log/guesthouse/driver-install.log. When it went well the
# package's version is in /var/lib/guesthouse/driver-version.
set -u
here=$(cd "$(dirname "$0")" && pwd)
version=@VERSION@
# The system the package was made on, as os-release names it.
system="@SYSTEM@"
log=/var/log/guesthouse/driver-install.log
serial() { echo "guesthouse: $*" > /dev/ttyAMA0 2>/dev/null || true; }
note() { echo "install.sh: $*"; }
fail() {
	note "failed: $1${2:+, $2}"
	serial "driver failed $1"
	exit 1
}
[ "$(id -u)" = 0 ] || { echo "install.sh: run it as root" >&2; serial "driver failed root"; exit 1; }
mkdir -p /var/log/guesthouse /var/lib/guesthouse
exec >> "$log" 2>&1
note "$(date -u '+%Y-%m-%d %H:%M:%S') version $version from $here"

. /etc/os-release
# Fedora's package is .rpm files and dnf; the others' .deb files and apt.
case "$system" in
fedora\ *)
	format=rpm
	[ "${ID:-} ${VERSION_ID:-}" = "$system" ] && [ "$(uname -m)" = aarch64 ] ||
		fail system "${PRETTY_NAME:-unknown} $(uname -m)"
	;;
*)
	format=deb
	[ "${ID:-} ${VERSION_ID:-}" = "$system" ] && [ "$(dpkg --print-architecture)" = arm64 ] ||
		fail system "${PRETTY_NAME:-unknown} $(dpkg --print-architecture 2>/dev/null)"
	;;
esac

# The files, against the manifest beside them.
manifest=$here/guesthouse-linux-driver-latest.json
[ -f "$manifest" ] || fail files "no manifest"
work=/var/cache/guesthouse/driver-$version
rm -rf "$work"
mkdir -p "$work"
python3 - "$manifest" "$here" "$work" <<'EOF' || fail files "see above"
import hashlib, json, shutil, sys
manifest, here, work = sys.argv[1:4]
for entry in json.load(open(manifest))["files"]:
    path = f"{here}/{entry['as']}"
    digest = hashlib.sha256(open(path, "rb").read()).hexdigest()
    if digest != entry["sha256"].lower():
        sys.exit(f"{entry['as']}: sha256 {digest}, the manifest says {entry['sha256']}")
    shutil.copy(path, work)
EOF
# apt reads the packages as its own user, which a FAT disk may not let it.
chmod 644 "$work"/*.$format

# >>> guest helper
# (tools/lanes/clock-hold --package runs this part alone, up to its end line)
# The Mac's guest helper, which its install put in, from this package when it
# is newer: helper 2 sets the clock after the Mac sleeps. Its version is the
# line HELPER_VERSION (none: 1). A text that does not compile stays out.
helper=/usr/local/sbin/guesthouse-guest-agent.py
helper_version() { sed -n 's/^HELPER_VERSION = \([0-9]\{1,4\}\)$/\1/p' "$1" 2>/dev/null | head -n 1; }
if [ -f "$helper" ] && [ -f "$work/guesthouse-guest-agent.py" ]; then
	had=$(helper_version "$helper")
	has=$(helper_version "$work/guesthouse-guest-agent.py")
	if [ -n "$has" ] && [ "$has" -gt "${had:-1}" ] &&
		python3 -c 'import sys; compile(open(sys.argv[1]).read(), sys.argv[1], "exec")' "$work/guesthouse-guest-agent.py" &&
		install -m 0755 "$work/guesthouse-guest-agent.py" "$helper.new" && mv -f "$helper.new" "$helper"; then
		restorecon "$helper" 2> /dev/null || true
		systemctl try-restart guesthouse-guest-agent.service
		note "guest helper ${had:-1} -> $has"
	fi
fi
# <<< guest helper

chosen=$(cat /etc/guesthouse/desktop 2>/dev/null || true)
case ${1:-} in --gnome) chosen=gnome ;; --plasma) chosen=plasma ;; esac
case ${GUESTHOUSE_DESKTOP:-} in gnome | plasma) chosen=$GUESTHOUSE_DESKTOP ;; esac
case $chosen in gnome | plasma) ;; *) chosen= ;; esac

if [ $format = rpm ]; then
	# No weak dependencies, as apt's --no-install-recommends. One dnf at a
	# time: at a first boot cloud-init may run one a while.
	dnf="dnf -y --setopt=install_weak_deps=False"
	dnf_wait() {
		n=0
		while pgrep -x 'dnf|dnf5' > /dev/null && [ $n -lt 120 ]; do sleep 5; n=$((n + 1)); done
	}
	tries=0
	dnf_wait
	until dnf -q makecache; do
		tries=$((tries + 1))
		[ $tries -ge 18 ] && fail network
		sleep 10
	done
	dnf_wait
	$dnf install "kernel-devel-$(uname -r)" || fail headers "kernel-devel-$(uname -r)"
	# dkms brings kernel-devel-matched, and with it the newest kernel, whose
	# initramfs dracut makes with zstd: the zstd program must be as new as
	# libzstd then, which nothing else asks for.
	$dnf upgrade zstd libzstd || true
	extra=
	[ -n "$chosen" ] && extra=$(ls "$work"/guesthouse-"$chosen"-"$version"-*.noarch.rpm)
	# Six names at most, with no spaces in them.
	# shellcheck disable=SC2086
	$dnf install "$work"/pvg-dkms-*.rpm "$work"/pvg-mesa-*.rpm "$work"/kosm-mesa-*.rpm \
		"$work"/guesthouse-desktop-*.rpm $extra ||
		fail packages
else
export DEBIAN_FRONTEND=noninteractive
# At a first boot cloud-init or unattended-upgrades may hold dpkg's lock a while.
apt="apt-get -q -o DPkg::Lock::Timeout=600"
tries=0
until $apt update; do
	tries=$((tries + 1))
	[ $tries -ge 18 ] && fail network
	sleep 10
done
headers="linux-headers-$(uname -r)"
# Debian 13 runs the kernel of trixie-backports, whose headers pvg-dkms needs
# by their metapackage (>= 7): apt takes trixie's own (6.12) unless told.
# The metapackage brings the headers of each later backports kernel as well.
[ "${ID:-}" = debian ] && headers="$headers linux-headers-arm64/trixie-backports"
# Two names at most, with no spaces in them.
# shellcheck disable=SC2086
$apt -y install $headers || fail headers "$headers"
extra=
[ -n "$chosen" ] && extra="$work/guesthouse-${chosen}_${version}_all.deb"
# debconf would ask which display manager when GDM and SDDM are both there.
[ "$chosen" = plasma ] && echo "sddm shared/default-x-display-manager select sddm" | debconf-set-selections
[ "$chosen" = gnome ] && echo "gdm3 shared/default-x-display-manager select gdm3" | debconf-set-selections
$apt -y install --no-install-recommends "$work"/pvg-dkms_*.deb "$work"/pvg-mesa_*.deb \
	"$work"/kosm-mesa_*.deb "$work"/guesthouse-desktop_*.deb $extra || fail packages
fi
dkms status -m pvg -v "$version" -k "$(uname -r)" | grep -q installed ||
	fail module "$(dkms status -m pvg 2>&1)"
for m in pvg kosm_bus kosm_stream; do
	modinfo -k "$(uname -r)" $m > /dev/null || fail module "modinfo finds no $m"
done
account=$(head -1 /etc/guesthouse/desktop-user 2>/dev/null)
desktop=guesthouse-desktop@$account.service
[ -n "$chosen" ] && desktop=guesthouse-$chosen-up@$account.service
[ -n "$account" ] && systemctl is-enabled "$desktop" > /dev/null || fail account
# The next start says "first start ok" again.
rm -f /var/lib/guesthouse/first-start-ok
echo "$version" > /var/lib/guesthouse/driver-version
note "installed for $account${chosen:+ with $chosen}, module $(modinfo -k "$(uname -r)" -F filename pvg)"
serial "driver installed"
exit 0
