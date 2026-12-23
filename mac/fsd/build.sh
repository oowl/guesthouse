#!/bin/sh
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Builds guesthouse-fsd (the sandboxed VirtIO-FS / Kosm-FS helper, for macOS and Linux) standalone
# from mac/fsd/src/guesthouse-fsd.c using the vendored Linux FUSE header in
# mac/fsd/include/, without requiring a QEMU source checkout or build.
#
#   sh mac/fsd/build.sh [--out FILE] [--helpers FOLDER]
#
#   --out FILE        write the binary to FILE (default: mac/build/guesthouse-fsd), on macOS signed arm64
#   --helpers FOLDER  also stage guesthouse-fsd into FOLDER/ and guest mount units into
#                     FOLDER/Resources/virtiofs/ for mac/nightly.sh --helpers
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
out=$here/../build/guesthouse-fsd
helpers=
while [ $# -gt 0 ]; do
    case $1 in
        --out | -o) out=${2:?--out wants a file path}; shift 2 ;;
        --helpers) helpers=${2:?--helpers wants a folder}; shift 2 ;;
        -h | --help) sed -n '3,11p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "fsd/build.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done

# Resolve caller-relative paths before any directory changes.
case $out in /*) ;; *) out=$PWD/$out ;; esac
if [ -n "$helpers" ]; then
    case $helpers in /*) ;; *) helpers=$PWD/$helpers ;; esac
fi

system=$(uname -s)
case $system in
    Darwin) command -v xcrun >/dev/null 2>&1 || { echo "fsd/build.sh: xcrun is missing" >&2; exit 1; } ;;
    Linux)
        [ -z "$helpers" ] || { echo "fsd/build.sh: --helpers is for the Mac app" >&2; exit 2; }
        command -v "${CC:-cc}" >/dev/null 2>&1 || { echo "fsd/build.sh: ${CC:-cc} is missing" >&2; exit 1; }
        ;;
    *) echo "fsd/build.sh: guesthouse-fsd builds on macOS and Linux only" >&2; exit 1 ;;
esac

src=$here/src/guesthouse-fsd.c
inc=$here/include
[ -f "$src" ] || { echo "fsd/build.sh: missing source $src" >&2; exit 1; }
[ -f "$inc/standard-headers/linux/fuse.h" ] || {
    echo "fsd/build.sh: missing vendored header $inc/standard-headers/linux/fuse.h" >&2
    exit 1
}

deploy_target=${MACOSX_DEPLOYMENT_TARGET:-27.0}
out_dir=$(dirname "$out")
mkdir -p "$out_dir"
tmp_out=$out.tmp.$$
cleanup() {
    rm -f "$tmp_out"
}
trap cleanup EXIT INT TERM HUP

if [ "$system" = Linux ]; then
    # Undefined first, as some compilers have a lower one of their own. macOS's headers always do 2.
    "${CC:-cc}" -std=gnu11 -D_GNU_SOURCE -O2 -Wall -Wextra -Werror \
        -U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=3 \
        -fPIE -pie -fstack-protector-strong -Wl,-z,relro,-z,now \
        -I "$inc" \
        -ffile-prefix-map="$repo=guesthouse" \
        "$src" -o "$tmp_out" -lpthread
    mv -f "$tmp_out" "$out"
    exit 0
fi

xcrun clang -std=gnu11 -O2 -Wall -Wextra -Werror \
    -arch arm64 \
    -I "$inc" \
    -mmacosx-version-min="$deploy_target" \
    -ffile-prefix-map="$repo=guesthouse" \
    "$src" -o "$tmp_out"

codesign --force --options runtime --identifier com.ruxn.guesthouse.fsd --sign - "$tmp_out" >/dev/null 2>&1
chmod +x "$tmp_out"
mv -f "$tmp_out" "$out"

if ! file -b "$out" | grep -q 'Mach-O.*arm64'; then
    echo "fsd/build.sh: $out is not an arm64 Mach-O executable" >&2
    exit 1
fi

if [ -n "$helpers" ]; then
    mkdir -p "$helpers"
    cp "$out" "$helpers/guesthouse-fsd"
    chmod +x "$helpers/guesthouse-fsd"
    share_sh=$repo/mac/host/src/install/guesthouse-share.sh
    share_svc=$repo/mac/host/src/install/guesthouse-share.service
    if [ -f "$share_sh" ] && [ -f "$share_svc" ]; then
        mkdir -p "$helpers/Resources/virtiofs"
        cp "$share_sh" "$share_svc" "$helpers/Resources/virtiofs/"
    fi
fi

echo "done: $out"
