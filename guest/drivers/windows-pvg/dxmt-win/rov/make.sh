#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Compiles rov.hlsl into OUT: k<KIND>.dxbc (shader model 5.0), k<KIND>.dxil (6.0) and h<KIND>.dxil
# (6.6, through ResourceDescriptorHeap), and the same names with "plain" from unordered views.
#
# The DXIL is marked for validator 1.8: Windows' runtime (10.0.26100) refuses a newer one's.
#
# Usage: DXC=/path/to/dxc VKD3D=/path/to/vkd3d-compiler sh make.sh OUT
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out=$1
mkdir -p "$out"
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
"$DXC" -validator-version 1.8 -T vs_6_0 -E main -DKIND=0 -DVERTEX -Fo "$out/vertex.dxil" "$here/rov.hlsl" > /dev/null
{ printf '#define DXBC\n#define KIND 0\n#define VERTEX\n'; cat "$here/rov.hlsl"; } > "$tmp"
"$VKD3D" -x hlsl -b dxbc-tpf -p vs_5_0 -e main -o "$out/vertex.dxbc" "$tmp"
for kind in 0 1 2 3 4 5 6 7 8 9 10 11 12; do
	for plain in "" plain; do
		def=${plain:+-DPLAIN}
		# shellcheck disable=SC2086
		"$DXC" -validator-version 1.8 -T ps_6_0 -E main -DKIND=$kind $def -Fo "$out/k$kind$plain.dxil" "$here/rov.hlsl" > /dev/null
		case $kind in 0 | 5 | 7)
			# shellcheck disable=SC2086
			"$DXC" -validator-version 1.8 -T ps_6_6 -E main -DKIND=$kind -DHEAP $def -Fo "$out/h$kind$plain.dxil" "$here/rov.hlsl" > /dev/null ;;
		esac
		[ $kind = 8 ] && continue	# vkd3d-compiler has no IncrementCounter
		{ printf '#define DXBC\n#define KIND %d\n' $kind; [ -z "$plain" ] || echo '#define PLAIN'
			cat "$here/rov.hlsl"; } > "$tmp"
		"$VKD3D" -x hlsl -b dxbc-tpf -p ps_5_0 -e main -o "$out/k$kind$plain.dxbc" "$tmp"
	done
done
