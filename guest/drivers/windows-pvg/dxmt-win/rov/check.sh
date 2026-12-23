#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Checks on this Mac's GPU that airconv orders rasterizer ordered views: rov.hlsl's shaders are
# compiled (make.sh), converted by airconv with Direct3D 11's bindings and with Direct3D 12's
# descriptor table, root descriptors and directly indexed heap, and run (rovtest.swift).
#
# Usage: DXC=/path/to/dxc VKD3D=/path/to/vkd3d-compiler sh check.sh ROOT OUT
#   ROOT  the folder airconv-build.sh built airconv_mac in; its converter is used unless
#   CONVERT names another airconvtest (an older one has to fail)
#   Needs swiftc. About ten seconds after the first run.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$1
out=$2
convert=${CONVERT:-$root/.tools/airconv-mac/bin/airconvtest}
mkdir -p "$out"
[ -f "$out/shaders/k0.dxil" ] || sh "$here/make.sh" "$out/shaders"
for kind in table heap root; do python3 "$here/rootsig.py" "$out/$kind.rts" $kind; done
[ -n "$(find "$out/rovtest" -newer "$here/rovtest.swift" 2> /dev/null)" ] || xcrun swiftc -O "$here/rovtest.swift" -o "$out/rovtest"
lib=$out/libraries
rm -rf "$lib"
mkdir "$lib"
to() { # shader binding suffix
	"$convert" "$1" "$lib/$2-$(basename "$1" | tr . _).metallib" ps_main ${3:+"$3"} > /dev/null
}
for form in dxil dxbc; do
	"$convert" "$out/shaders/vertex.$form" "$lib/vertex_$form.metallib" vs_main > /dev/null
done
for shader in "$out"/shaders/k*.dxbc; do to "$shader" slots; done
for shader in "$out"/shaders/k*.*; do to "$shader" table "$out/table.rts"; done
for shader in "$out"/shaders/k[56]*.*; do to "$shader" root "$out/root.rts"; done
for shader in "$out"/shaders/h*.dxil; do to "$shader" heap "$out/heap.rts"; done
"$out/rovtest" "$lib"/*-*.metallib
