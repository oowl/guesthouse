#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# make-package.sh's check in the build VM: the DKMS package just made
# (~/pkg-out) installs, DKMS builds and installs the module of its version
# for the VM's running kernel (the one the guest runs; Debian 13:
# backports'), and its removal leaves nothing of pvg in DKMS. A pvg-dkms the
# VM has from before, or sources of pvg DKMS kept, would answer in its
# place, as `dkms status -m pvg` names every version: they go first, and
# the answer is looked for under this version alone. It says what it did on
# stdout, the package tools' own words go to ~/dkms-check.log, and it ends
# with 1 when the check fails.
# Usage: dkms-check.sh rpm|deb VERSION PACKAGE_FILE
set -u
kind=$1 version=$2 file=$3
# Debian's PATH for an account has no sbin, where dkms and modinfo are.
PATH=$PATH:/usr/sbin:/sbin
kernel=$(uname -r)
log=$HOME/dkms-check.log
: > "$log"
fail() {
	echo "make-package: the DKMS check failed: $*"
	tail -20 "$log"
	exit 1
}
# A package tool as root, its words in the log, which stays this account's.
root() {
	{ sudo "$@"; } >> "$log" 2>&1
}
case $kind in
rpm) before=$(rpm -q pvg-dkms 2> /dev/null | grep -v 'not installed' | paste -sd ' ' -) ;;
deb) before=$(dpkg-query -W -f '${db:Status-Abbrev}${Version}\n' pvg-dkms 2> /dev/null | sed -n 's/^ii *//p') ;;
*) fail "the kind is rpm or deb, not $kind" ;;
esac
if [ -n "$before" ]; then
	echo "make-package: the build VM had pvg-dkms $before; it is removed for the check"
	case $kind in
	rpm) root rpm -e --nodeps --allmatches pvg-dkms ;;
	deb) root dpkg -r --force-depends pvg-dkms ;;
	esac
fi
for old in $(dkms status -m pvg 2> /dev/null | sed -n 's|^pvg/\([^,:]*\)[,:].*|\1|p' | sort -u); do
	echo "make-package: DKMS kept pvg $old; removed for the check"
	root dkms remove -m pvg -v "$old" --all
done
dkms status -m pvg | grep -q . && fail "pvg is still in DKMS before the install: $(dkms status -m pvg)"

# rpm itself takes no package without a signature (dnf takes local files).
case $kind in
rpm) root rpm -i --nodeps --nosignature "$file" || fail "rpm -i $file" ;;
deb) root dpkg -i "$file" || fail "dpkg -i $file" ;;
esac
status=$(dkms status -m pvg -v "$version" -k "$kernel")
echo "$status"
case $status in
*": installed"*) ;;
*)
	cat "/var/lib/dkms/pvg/$version/build/make.log" >> "$log" 2> /dev/null
	fail "pvg $version is not installed for $kernel"
	;;
esac
# DKMS's place: updates/dkms (Debian, Ubuntu), extra (Fedora's dkms).
module=$(modinfo -k "$kernel" -n pvg 2> /dev/null)
case $module in
*/updates/dkms/* | */extra/*) echo "$module: $(modinfo -F vermagic "$module")" ;;
*) fail "the module the kernel finds is ${module:-none}, not DKMS's" ;;
esac
for m in kosm_bus kosm_stream kosm_audio; do
	modinfo -k "$kernel" -n "$m" > /dev/null 2>&1 || fail "the package made no module $m"
done
# Out again whatever needs it (a VM with the desktop packages has them).
case $kind in
rpm) root rpm -e --nodeps "pvg-dkms-$version" || fail "rpm -e pvg-dkms-$version" ;;
deb) root dpkg -r --force-depends pvg-dkms || fail "dpkg -r pvg-dkms" ;;
esac
dkms status -m pvg | grep -q . && fail "removing pvg-dkms left $(dkms status -m pvg)"
echo "make-package: DKMS built and installed pvg $version for $kernel, and removed it again"
