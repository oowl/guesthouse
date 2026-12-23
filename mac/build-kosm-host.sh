#!/bin/sh
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Builds libkosm_host.dylib, the Mac's half of Kosmodrom, and puts it in the helpers folder beside
# guesthouse-pvg-host, which loads it from its own folder (docs/mac-host.md, "Kosmodrom"). It is
# Mesa's code: src/kosmickrisp/bridge/remote/host/ and the Metal bridge's files it shares with
# KosmicKrisp. The script fetches ruxnlabs/mesa at the commit below, applies both guest patches
# and verifies the base and resulting Git trees.
# It runs Mesa's header generators and compiles the dylib with the Xcode command line tools.
#
#   sh mac/build-kosm-host.sh [--helpers FOLDER] [--work FOLDER]
#   sh mac/build-kosm-host.sh --source-tree MESA_REPO  # verified Git tree for guest builds/CI
#
# The dylib goes to target/mac-helpers and the work to target/kosm-mac unless told otherwise; the
# helpers folder also gets Resources/kosm/, with Mesa's licence and SOURCE.txt, which names the
# commit and tree. It needs git, Python 3.10 or later and the Xcode command line tools. The generators need
# Mako and PyYAML: they are installed at the versions below into a virtual environment in the work
# folder. The work folder takes about 400 MB.
set -eu

# The commit of ruxnlabs/mesa whose Kosmodrom this Guesthouse speaks.
# tests/kosm/check-protocol.sh checks both guest drivers' headers against this pin.
MESA_URL=https://github.com/ruxnlabs/mesa.git
MESA_COMMIT=4d9c92faf4e11952a807b7740d5ca63f6100d722
MESA_TREE=37b2af7fe44b3e76c83204d05b5ced642ebf3be0
MAKO=1.3.10
PYYAML=6.0.2

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
# The same verified tree for every consumer.
source_tree() (
    set -eu
    src=$1
    [ "$(git -C "$src" rev-parse --verify "$MESA_COMMIT^{tree}")" = "$MESA_TREE" ] || {
        echo "build-kosm-host.sh: Mesa tree differs from $MESA_TREE" >&2; exit 1;
    }
    echo "$MESA_TREE"
)

if [ "${1:-}" = --source-tree ]; then
    [ "$#" = 2 ] || { echo "usage: $0 --source-tree MESA_REPO" >&2; exit 2; }
    source_tree "$2"
    exit
fi
out=$repo/target/mac-helpers
work=$repo/target/kosm-mac
while [ $# -gt 0 ]; do
    case $1 in
        --helpers) out=${2:?--helpers wants a folder}; shift 2 ;;
        --work) work=${2:?--work wants a folder}; shift 2 ;;
        -h | --help) sed -n 3,18p "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "build-kosm-host.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done
[ "$(uname -s)" = Darwin ] || { echo "build-kosm-host.sh: the dylib builds on a Mac" >&2; exit 1; }
for tool in git python3 xcrun; do
    command -v "$tool" >/dev/null || { echo "build-kosm-host.sh: $tool is missing" >&2; exit 1; }
done
python3 -c 'import sys; sys.exit(sys.version_info < (3, 10))' \
    || { echo "build-kosm-host.sh: Mesa's generators want Python 3.10 or later" >&2; exit 1; }
mkdir -p "$work" "$out"
work=$(cd "$work" && pwd)
out=$(cd "$out" && pwd)
src=$work/mesa
gen=$work/gen
obj=$work/obj

# --- Fetch and check: only the one commit -----------------------------------------------------
[ -d "$src/.git" ] || git init -q "$src"
if [ "$(git -C "$src" rev-parse -q --verify "$MESA_COMMIT^{commit}" 2>/dev/null)" != "$MESA_COMMIT" ]; then
    echo "fetching Mesa $MESA_COMMIT from $MESA_URL"
    git -C "$src" fetch -q --depth 1 "$MESA_URL" "$MESA_COMMIT"
fi
tree=$(source_tree "$src")
git -C "$src" checkout -q -f --detach "$MESA_COMMIT"
git -C "$src" clean -q -fdx
git -C "$src" read-tree --reset -u "$tree"
echo "Mesa at $MESA_COMMIT, tree $tree checked"

# --- The generated headers --------------------------------------------------------------------
venv=$work/venv
if ! "$venv/bin/python3" -c "import mako, yaml" 2>/dev/null; then
    python3 -m venv "$venv"
    "$venv/bin/python3" -m pip install -q --disable-pip-version-check "mako==$MAKO" "pyyaml==$PYYAML"
fi
py=$venv/bin/python3
xml=$src/src/vulkan/registry/vk.xml
rm -rf "$gen" "$obj"
mkdir -p "$gen/src/util/format" "$gen/src/vulkan/util" "$obj"
"$py" "$src/src/util/format/u_format_table.py" "$src/src/util/format/u_format.yaml" --enums \
    >"$gen/src/util/format/u_format_gen.h"
"$py" "$src/src/vulkan/util/vk_dispatch_table_gen.py" --xml "$xml" --beta \
    --out-c "$gen/src/vulkan/util/vk_dispatch_table.c" \
    --out-h "$gen/src/vulkan/util/vk_dispatch_table.h"
"$py" "$src/src/vulkan/util/gen_enum_to_str.py" --xml "$xml" --beta \
    --out-c "$gen/src/vulkan/util/vk_enum_to_str.c" \
    --out-h "$gen/src/vulkan/util/vk_enum_to_str.h" \
    --out-d "$gen/src/vulkan/util/vk_enum_defines.h"
"$py" "$src/src/vulkan/util/vk_extensions_gen.py" --xml "$xml" --beta \
    --out-c "$gen/src/vulkan/util/vk_extensions.c" \
    --out-h "$gen/src/vulkan/util/vk_extensions.h"
"$py" "$src/src/vulkan/util/vk_struct_type_cast_gen.py" --xml "$xml" --beta \
    --out "$gen/src/vulkan/util/vk_struct_type_cast.h"

# --- Compile and link -------------------------------------------------------------------------
# The same minimum as the app and the graphics process.
export MACOSX_DEPLOYMENT_TARGET=27.0
bridge=$src/src/kosmickrisp/bridge
host=$bridge/remote/host
set -- -arch arm64 -std=c11 -O2 -DNDEBUG -fvisibility=hidden -Wall -Wno-unguarded-availability-new \
    -DHAVE_PTHREAD -DUSE_GCC_ATOMIC_BUILTINS -DHAVE___BUILTIN_FFSLL -DHAVE_STRUCT_TIMESPEC -DVK_ENABLE_BETA_EXTENSIONS \
    -I"$host" -I"$bridge" -I"$src/src/kosmickrisp/vulkan" -I"$src/include" -I"$src/src" \
    -I"$src/src/vulkan/runtime" -I"$src/src/vulkan/util" -I"$gen/src" -I"$gen/src/vulkan/util" \
    -I"$gen/src/util" -I"$gen/src/util/format" -ffile-prefix-map="$src/=mesa/"
# The pipeline module is written for ARC; the rest is not.
xcrun clang "$@" -fobjc-arc -c "$host/kosm_host_pipeline.m" -o "$obj/kosm_host_pipeline.o"
for file in "$host/kosm_host_decode.c" "$host/kosm_host_extra.m" "$host/kosm_host_own.c" \
    "$host/kosm_host_pieces.c" "$host/kosm_host_ring.c" \
    "$host/kosm_host_surface.m" "$host/kosm_host_vdec.m" "$bridge/mtl_argument_table.m" "$bridge/mtl_bridge.m" \
    "$bridge/mtl_buffer.m" "$bridge/mtl_command_buffer.m" "$bridge/mtl_command_queue.m" \
    "$bridge/mtl_compiler.m" "$bridge/mtl_device.m" "$bridge/mtl_encoder.m" "$bridge/mtl_heap.m" \
    "$bridge/mtl_render_state.m" "$bridge/mtl_residency_set.m" "$bridge/mtl_sampler.m" \
    "$bridge/mtl_sync.m" "$bridge/mtl_texture.m" "$bridge/ns_process_info.m" \
    "$bridge/vk_to_mtl_map.c"; do
    name=$(basename "$file")
    xcrun clang "$@" -c "$file" -o "$obj/${name%.*}.o"
done
xcrun clang -arch arm64 -dynamiclib -install_name @rpath/libkosm_host.dylib \
    -framework Foundation -framework Metal -framework QuartzCore -framework IOSurface \
    "$obj"/*.o -o "$work/libkosm_host.dylib"

# What the graphics process looks up, and nothing it doesn't know.
for symbol in abi start kick stop stats gpu_busy_percent shown modes own_surface_texture; do
    nm -gU "$work/libkosm_host.dylib" | grep -q " _kosm_host_$symbol\$" \
        || { echo "build-kosm-host.sh: the dylib has no kosm_host_$symbol" >&2; exit 1; }
done
cp "$work/libkosm_host.dylib" "$out/"

# --- Licence and source -----------------------------------------------------------------------
mkdir -p "$out/Resources/kosm/licences"
cp "$src/docs/license.rst" "$out/Resources/kosm/licences/Mesa-license.rst"
{
    echo "libkosm_host.dylib (Contents/Helpers) is built from Mesa at commit"
    echo "$MESA_COMMIT of $MESA_URL (tree $tree):"
    echo "the files of src/kosmickrisp/bridge/remote/host/ and src/kosmickrisp/bridge/ that"
    echo "mac/build-kosm-host.sh of Guesthouse names, with headers made by Mesa's own generators from"
    echo "that commit. Those files are under the MIT licence; licences/Mesa-license.rst is Mesa's page"
    echo "on its licences."
} >"$out/Resources/kosm/SOURCE.txt"
echo "done: $out/libkosm_host.dylib"
