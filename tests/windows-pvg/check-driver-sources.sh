#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Checks of the Windows graphics driver's sources that need no Windows kit.
#
# 1. After the preprocessor, no source of the user-mode driver, winemetal or
#    the test programs names the C:\ruxnlog folder: no build writes there.
# 2. The ALLOCATIONS escape asks caller_is_admin() before it fills its
#    answer.
#
# 3. INFO and PVG_INFO answer only an administrator with their counters, and
#    UMD_NOTE records the caller's own process id.
#
# 4. Shared heaps respect alignment, retirement, pressure and pool limits.
#
# 5. A Direct3D 12 command allocator's GPU heap grows, and running out of
#    memory fails the list without writing over recorded commands.
#
# Usage: check-driver-sources.sh
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
drv=$root/guest/drivers/windows-pvg
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

# Exercise the driver's actual allocator, object lifetime and buffer offsets.
# Omit Windows-only dependencies and supply the platform calls in shared-heaps.c.
wm="$drv/dxmt-win"
sed -n '/^enum wm_kosm_subkind {/,/^};/p; /^struct wm_kosm_slab;$/p; /^struct wm_kosm_obj {/,/^};/p' \
	"$wm/wm_kosm.h" > "$work/pool-types.inc"
{
	sed -n '/^#ifdef _WIN64$/,/^struct stage_entry {/p; /^struct stage_entry {/q' "$wm/wm_kosm.c" | sed '$d'
	sed -n '/^static struct wm_kosm_slab slabs/,/^static uint64_t retire_earliest/p
		/^static ULONG64 align_up_u64(/,/^}/p
		/^uint64_t wm_kosm_last_commit(/,/^uint32_t wm_kosm_vs_table(/ { /^uint32_t wm_kosm_vs_table(/!p; }' "$wm/wm_kosm.c"
	cat "$wm/wm_kosm_slabs.inc"
	cat "$wm/wm_kosm_placed.inc"
	sed -n '/^static ULONG64 align_up(/,/^}/p' "$wm/wm_kosm_res.c"
	sed -n '/^obj_handle_t wm_kosm_new_heap(/,/^}/p
		/^obj_handle_t wm_kosm_heap_new_buffer(/,/^}/p' "$wm/wm_kosm_heaps.inc"
	sed -n '/^obj_handle_t wm_kosm_destroy_object(/,/^}/p' "$wm/wm_kosm_state.c"
	sed -n '/^bool wm_kosm_buf_info(/,/^}/p' "$wm/wm_kosm_cb.c"
} > "$work/pool.inc"
cc -std=c17 -Wall -Wextra -Werror -I "$work" "$root/tests/windows-pvg/shared-heaps.c" -o "$work/shared-heaps"
"$work/shared-heaps"

# Headers the sources include that are not in the repo (Windows', the C
# library's) become empty files, so that the preprocessor can run without
# the kit. Only the text of the sources' own code is looked at.
sources=$(find "$drv/ruxnwddm" "$drv/dxmt-win" -name '*.c' -o -name '*.cpp' | sort)

mkdir "$work/stubs"
headers=$(find "$drv/ruxnwddm" "$drv/dxmt-win" -name '*.h' | sort)
# shellcheck disable=SC2086
grep -h '^[[:space:]]*#[[:space:]]*include' $sources $headers |
	sed 's/^[^<"]*[<"]\([^>"]*\)[>"].*/\1/' | sort -u | while read -r header; do
	[ -n "$header" ] || continue
	mkdir -p "$work/stubs/$(dirname "$header")"
	[ -e "$work/stubs/$header" ] || : > "$work/stubs/$header"
done

for file in $sources; do
	if ! cc -E -P -x c -nostdinc -I "$drv/ruxnwddm" -I "$drv/dxmt-win" -I "$work/stubs" \
		"$file" > "$work/pre.txt" 2> "$work/err.txt"; then
		echo "FAIL: cannot preprocess ${file#"$root"/}"
		head -3 "$work/err.txt"
		fail=1
	elif grep -qi 'ruxnlog' "$work/pre.txt"; then
		echo "FAIL: ${file#"$root"/} still names C:\\ruxnlog"
		fail=1
	fi
done

# The case's lines, up to the next case.
body=$(awk '/case RUXNWDDM_ESCAPE_ALLOCATIONS:/ {on = 1; next} on && /case RUXNWDDM_ESCAPE_/ {exit} on' \
	"$drv/ruxnwddm/escape.c")
admin=$(printf '%s\n' "$body" | grep -n 'caller_is_admin' | head -1 | cut -d: -f1)
fill=$(printf '%s\n' "$body" | grep -n 'ruxnwddm_alloc_list_fill' | head -1 | cut -d: -f1)
if [ -z "$admin" ] || [ -z "$fill" ] || [ "$admin" -ge "$fill" ]; then
	echo "FAIL: the ALLOCATIONS escape does not check for an administrator before it answers"
	fail=1
fi

# INFO and PVG_INFO fill their counters only for an administrator, and the
# user-mode driver's notes carry the caller's own process id.
for name in INFO PVG_INFO; do
	body=$(awk -v key="case RUXNWDDM_ESCAPE_$name:" 'index($0, "\t" key) == 1 {on = 1; next} on && /^\tcase RUXNWDDM_ESCAPE_/ {exit} on' \
		"$drv/ruxnwddm/escape.c")
	if ! printf '%s\n' "$body" | grep -q 'caller_is_admin'; then
		echo "FAIL: the $name escape does not ask for an administrator before it fills its counters"
		fail=1
	fi
done
if ! grep -q 'PsGetCurrentProcessId' "$drv/ruxnwddm/escape.c" ||
	grep -q 'umd_process\[what\] = note->process' "$drv/ruxnwddm/escape.c"; then
	echo "FAIL: a note from the user-mode driver does not take the caller's own process id"
	fail=1
fi

# A task control's lengths are read once from the escape's buffer.
if [ "$(grep -c 'esc->in_length' "$drv/ruxnwddm/pvg_client.c")" != 1 ]; then
	echo "FAIL: pvg_escape reads the escape's input length more than once"
	fail=1
fi

# Only an initial contiguous allocation failure can select the smaller context.
for win64 in -D_WIN64 -U_WIN64; do
	cc -std=c11 -Wall -Wextra -Werror "$win64" -I "$drv/ruxnwddm" -I "$drv/dxmt-win" \
		-idirafter "$work/stubs" "$root/tests/windows-pvg/open-context.c" -o "$work/open-context"
	"$work/open-context"
done

# Client coordinates, monitor coverage and transform failure recovery.
c++ -std=c++17 -Wall -Wextra -Werror -I "$drv/ruxnwddm" \
	"$root/tests/windows-pvg/compose-client.cpp" -o "$work/compose-client"
"$work/compose-client"

# A command allocator's GPU heap, from DXMT's patches.
mkdir -p "$work/dxmt"
(cd "$work/dxmt" && git init -q . && git apply --include=src/d3d12/d3d12_gpu_heap.hpp \
	"$drv/dxmt-win/patches/dxmt-f9bff57/16.diff")
c++ -std=c++20 -g -O1 -fsanitize=address,undefined -Wall -Wextra -Werror -I "$work/dxmt/src/d3d12" \
	"$root/tests/windows-pvg/gpu-heap.cpp" -o "$work/gpu-heap"
"$work/gpu-heap"

[ "$fail" = 0 ] && echo "ok"
exit "$fail"
