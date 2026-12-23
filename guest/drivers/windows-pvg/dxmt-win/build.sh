#!/bin/sh
# SPDX-License-Identifier: MIT
#
# Builds DXMT's d3d11, d3d12 and dxgi for Windows on arm64 (ARM64X) and x86,
# under our own names ruxnd3d11.dll, ruxnd3d12.dll and ruxndxgi.dll, over our
# winemetal.dll (Kosmodrom's records, ruxnwddm's escapes, and airconv linked
# in), the test programs, and DXMT's parser checked on the Mac; then gathers
# the files for the stick.
#
# Usage: build.sh ROOT [--winemetal]
#   --winemetal  build the winemetal DLLs for an existing DXMT installation
#   ROOT     a build folder, with
#            llvm-mingw unpacked under .tools/llvm-mingw, DXMT's clone under
#            .tools/src/dxmt (at faa73e4), meson in .venv, and airconv and
#            LLVM 15 for Windows under .tools (airconv-build.sh); for the
#            stand-in also glslang under build/shader-tools and src/air's
#            airc under build/mesa-air
# The output goes to ROOT/build/dxmt-win/, the files for the stick to
# ROOT/build/dxmt-win/stick/.
#
# Nothing here is signed: Windows does not ask user-mode DLLs and programs
# for a signature (only the driver needs the test certificate).
set -eu

case "$#:${2:-}" in
	1:|2:--winemetal) ;;
	*) echo "usage: build.sh ROOT [--winemetal]" >&2; exit 2 ;;
esac
root=$1
winemetal_only=${2:-}
src=$(cd "$(dirname "$0")" && pwd)
# RUXN_STANDIN=0 builds winemetal.dll without the first slice's triangle
# stand-in (which needs glslang and the unpublished airc); CHECKS=0 leaves
# out the check that runs on the Mac (DXMT's parser reading the triangle's
# shaders). Both are on by default, as the lab has always built.
standin=${RUXN_STANDIN:-1}
checks=${CHECKS:-1}
arm64x=${RUXN_ARM64X:-1}
wow64=${RUXN_WOW64:-1}
lab_log_flag=
if [ "${RUXN_LAB_LOG:-0}" = 1 ]; then lab_log_flag=-DRUXN_LAB_LOG; fi
out=$root/build/dxmt-win
mingw=$root/.tools/llvm-mingw/bin
cc=$mingw/aarch64-w64-mingw32-clang
ec_cc=$mingw/arm64ec-w64-mingw32-clang
x64_cc=$mingw/x86_64-w64-mingw32-clang
x86_cc=$mingw/i686-w64-mingw32-clang
dxmt_clone=$root/.tools/src/dxmt
dxmt_commit=f9bff57

mkdir -p "$out/gen" "$out/obj" "$out/obj-ec" "$out/obj-x86" "$out/arm64x" "$out/host" "$out/stick"

# DXMT: a copy of the clone (never the clone itself) with our diff.
if [ ! -d "$out/src" ]; then
	test "$(git -C "$dxmt_clone" rev-parse --short=7 HEAD)" = "$dxmt_commit"
	cp -c -R "$dxmt_clone" "$out/src"
	for p in "$src/patches/dxmt-f9bff57/"*.diff "$src/patches/dxmt-windows-sharing.patch"; do
		git -C "$out/src" apply --intent-to-add "$p"
	done
fi
# Check the cached source against the pinned tree plus both patch sets.
# An independent index also covers files introduced by the original port.
(
	GIT_INDEX_FILE=$(mktemp "$out/index.XXXXXX")
	export GIT_INDEX_FILE
	trap 'rm -f "$GIT_INDEX_FILE"' EXIT
	git -C "$out/src" read-tree "$dxmt_commit"
	for p in "$src/patches/dxmt-f9bff57/"*.diff "$src/patches/dxmt-windows-sharing.patch"; do
		git -C "$out/src" apply --cached --whitespace=nowarn "$p"
	done
	git -C "$out/src" diff --exit-code > "$out/dxmt.diff.now" || {
		echo "build.sh: the DXMT copy differs from its patches (see $out/dxmt.diff.now)" >&2
		exit 1
	}
)

# Source overlays for the native Windows sharing path in the patched DXMT.
cp "$src"/pvg_shared_*.hpp "$src/../ruxnwddm/ruxnwddm_umd.h" "$out/src/src/d3d11/"

# The stand-in's two libraries, from the triangle's shaders (standin/):
# glslang and our airc, nothing of the host vendor's.
glslang=$root/build/shader-tools/glslang/StandAlone/glslangValidator
airc=$root/build/mesa-air/src/air/airc
standin_flag=
if [ "$standin" = 1 ]; then
	"$glslang" -V -o "$out/gen/triangle.vert.spv" "$src/standin/triangle.vert" > "$out/gen/glslang.log"
	"$glslang" -V -o "$out/gen/triangle.frag.spv" "$src/standin/triangle.frag" >> "$out/gen/glslang.log"
	"$airc" --flip-y -o "$out/gen/tri-vert.metallib" "$out/gen/triangle.vert.spv"
	"$airc" -o "$out/gen/tri-frag.metallib" "$out/gen/triangle.frag.spv"
	(cd "$out/gen" && xxd -i -n tri_vert_metallib tri-vert.metallib > libraries.h &&
		xxd -i -n tri_frag_metallib tri-frag.metallib >> libraries.h)
else
	standin_flag=-DRUXN_NO_STANDIN
fi

# The shaders as DXBC, and DXMT's own parser reading them on the Mac.
python3 "$src/make_dxbc.py" "$out/gen"
mingw_include=$root/.tools/llvm-mingw/aarch64-w64-mingw32/include
if [ "$checks" = 1 ]; then
clang++ -std=c++20 -O1 -I"$out/src/include" -I"$out/src/libs" -I"$out/src/libs/DXBCParser" \
	-I"$out/src/include/native/windows" -idirafter "$mingw_include" \
	-Wno-unknown-pragmas -Wno-extern-c-compat \
	"$src/dxbccheck.cpp" "$out/src/libs/DXBCParser/"*.cpp -o "$out/host/dxbccheck"
"$out/host/dxbccheck" "$out/gen/triangle-vs.dxbc" > "$out/host/dxbccheck.txt"
"$out/host/dxbccheck" "$out/gen/triangle-ps.dxbc" >> "$out/host/dxbccheck.txt"
fi

# Our winemetal.dll, with stubs for the rest of winemetal.h.
# DXMT's helper functions we have, written as AIR (helpers/*.ll), each made
# into a library by our own air2metallib (airconv's library writer, on the
# Mac) and carried in winemetal as bytes (gen/helper_libraries.h).
llvm_mac=$root/.tools/llvm15-mac
if [ ! -x "$out/host/air2metallib" ]; then
	# shellcheck disable=SC2046
	clang++ -std=c++17 -O1 -w -I"$llvm_mac/include" -I"$root/.tools/airconv-src/src/airconv" \
		"$src/helpers/air2metallib.cpp" "$root/.tools/airconv-mac/lib/libairconv.a" -L"$llvm_mac/lib" \
		$("$llvm_mac/bin/llvm-config" --libs irreader bitwriter core support asmparser bitreader) \
		-lz -lcurses -lm -o "$out/host/air2metallib"
fi
helper_names=
for helper in "$src"/helpers/*.ll; do
	"$out/host/air2metallib" "$helper" "$out/gen/$(basename "$helper" .ll).metallib"
	helper_names="$helper_names $(basename "$helper" .ll)"
done
# The rest of DXMT's own helper library (dxmt_command.metal), compiled by
# Xcode's Metal compiler as DXMT's meson does, each function made into a
# library of its own. Ours above win where both have a name. Left out:
# tile_barrier (tile shading) and the mesh path's two draw-argument
# marshals (no mesh stage on the device); they stay placeholders.
dxmt_metal=$out/src/src/dxmt/dxmt_command.metal
if xcrun -sdk macosx metal --version >/dev/null 2>&1; then
	xcrun -sdk macosx metal -std=metal3.1 --target=air64-apple-macos14.0 -c "$dxmt_metal" \
		-o "$out/gen/dxmt_command.air"
	for name in $(grep -oE '^\[\[(kernel|vertex|fragment)\]\] *[a-z_0-9]+ +[a-z_0-9]+ *\(' "$dxmt_metal" |
			sed -E 's/.* ([a-z_0-9]+) *\($/\1/'); do
		case " $helper_names tile_barrier gs_draw_arguments_marshal ts_draw_arguments_marshal " in
		*" $name "*) continue ;;
		esac
		"$out/host/air2metallib" "$out/gen/dxmt_command.air" "$out/gen/$name.metallib" "$name"
		helper_names="$helper_names $name"
	done
	# Our own helpers written in Metal (helpers/*.metal), split the same way.
	for metal in "$src"/helpers/*.metal; do
		air="$out/gen/$(basename "$metal" .metal).air"
		xcrun -sdk macosx metal -std=metal3.1 --target=air64-apple-macos14.0 -c "$metal" -o "$air"
		for name in $(grep -oE '^\[\[kernel\]\] *[a-z_0-9]+ +[a-z_0-9]+ *\(' "$metal" |
				sed -E 's/.* ([a-z_0-9]+) *\($/\1/'); do
			"$out/host/air2metallib" "$air" "$out/gen/$name.metallib" "$name"
			helper_names="$helper_names $name"
		done
	done
else
	echo "WARNING: xcrun metal is not available: DXMT's own helper library is NOT built;" >&2
	echo "WARNING: its functions other than helpers/*.ll stay placeholders that FAIL when used." >&2
fi
# shellcheck disable=SC2086
python3 - "$out/gen" $helper_names <<'PY'
import os, sys
gen, names = sys.argv[1], sys.argv[2:]
lines = ["/* Made by build.sh: helpers (.ll) and DXMT's dxmt_command.metal, through air2metallib. */", ""]
for i, n in enumerate(names):
    data = open(os.path.join(gen, n + ".metallib"), "rb").read()
    lines.append("static const unsigned char helper_%d[%d] = {%s};" % (i, len(data), ",".join(str(b) for b in data)))
lines.append("#define HELPER_COUNT %d" % len(names))
lines.append("static const char *const helper_names[HELPER_COUNT] = {%s};" % ",".join('"%s"' % n for n in names))
lines.append("static const unsigned char *const helper_bytes[HELPER_COUNT] = {%s};" % ",".join("helper_%d" % i for i in range(len(names))))
lines.append("static const unsigned long helper_sizes[HELPER_COUNT] = {%s};" % ",".join("sizeof(helper_%d)" % i for i in range(len(names))))
open(os.path.join(gen, "helper_libraries.h"), "w").write("\n".join(lines) + "\n")
PY

wm_parts="winemetal_pvg wm_objects wm_resources wm_views wm_pipelines wm_commands wm_residency wm_heap"
# shellcheck disable=SC2086,SC2046
python3 "$src/gen_stubs.py" "$out/src/src/winemetal/winemetal.h" "$out/gen/stubs.c" \
	$(for part in $wm_parts; do echo "$src/$part.c"; done)
include="-I$src -I$src/../ruxnwddm -I$out/gen -I$out/src/src/winemetal -I$out/src/src/airconv"
wm_objs=
wm_ec_objs=
wm_x86_objs=
for file in "$src/winemetal_pvg.c" "$src/wm_objects.c" "$src/wm_resources.c" "$src/wm_views.c" "$src/wm_pipelines.c" \
		"$src/wm_commands.c" "$src/wm_residency.c" "$src/wm_heap.c" "$src/pvg_kmt.c" "$src/wm_shader.c" \
		"$src/wm_aircache.c" "$src/wm_surface.c" "$src/wm_trace.c" "$src/wm_kosm.c" "$src/wm_kosm_ids.c" "$src/wm_kosm_res.c" \
		"$src/wm_kosm_state.c" "$src/wm_kosm_cb.c" "$src/wm_kosm_enc.c" "$src/wm_kosm_enc_bc.c" "$src/wm_gaps.c" \
		"$out/gen/stubs.c"; do
	base=$(basename "$file" .c)
	# shellcheck disable=SC2086
	"$cc" -O2 -std=gnu11 -Wall -Wextra -Werror -Wno-unused-parameter $standin_flag $lab_log_flag $include -c "$file" \
		-o "$out/obj/$base.o"
	wm_objs="$wm_objs $out/obj/$base.o"
	if [ "$arm64x" = 1 ]; then
		# shellcheck disable=SC2086
		"$ec_cc" -O2 -std=gnu11 -Wall -Wextra -Werror -Wno-unused-parameter $standin_flag $lab_log_flag $include -c "$file" \
			-o "$out/obj-ec/$base.o"
		wm_ec_objs="$wm_ec_objs $out/obj-ec/$base.o"
	fi
	if [ "$wow64" = 1 ]; then
		# shellcheck disable=SC2086
		"$x86_cc" -O2 -std=gnu11 -Wall -Wextra -Werror -Wno-unused-parameter $standin_flag $lab_log_flag $include -c "$file" \
			-o "$out/obj-x86/$base.o"
		wm_x86_objs="$wm_x86_objs $out/obj-x86/$base.o"
	fi
done
# airconv, with its SM50* functions renamed airconv_SM50* so that
# wm_shader.c's exports can stand in front of them.
airconv_lib=$root/.tools/airconv-win-arm64/lib/libairconv.a
llvm_lib=$root/.tools/llvm15-win-arm64/lib
renames=
for name in Initialize InitializeFoldedVertex InitializeFoldedVertexEx Destroy Compile GetCompiledBitcode DestroyBitcode GetErrorMessage FreeError \
		CompileTessellationPipelineHull CompileTessellationPipelineDomain \
		CompileGeometryPipelineVertex CompileGeometryPipelineGeometry GetArgumentsInfo \
		CompileGeometryPipelineComputeVertex CompileGeometryPipelineComputeGeometry CompileGeometryPipelineDrawVertex \
		GetGeometryComputeLayout CompileTessellationPipelineHullKernel \
		CompileTessellationPipelineDomainPostTessellation GetTessellationKernelLayout CompileFoldedVertexDXBC \
		CompileConservativeRasterObject CompileConservativeRasterMesh CompileConservativeRasterFragment; do
	renames="$renames --redefine-sym SM50$name=airconv_SM50$name"
done
# shellcheck disable=SC2086
"$mingw/llvm-objcopy" $renames "$airconv_lib" "$out/obj/libairconv-renamed.a"
# The LLVM libraries airconv needs, as DXMT's src/airconv/meson.build lists them.
llvm_lib_names="LLVMPasses LLVMTarget LLVMObjCARCOpts LLVMCoroutines LLVMipo
	LLVMInstrumentation LLVMVectorize LLVMLinker LLVMIRReader LLVMAsmParser LLVMFrontendOpenMP
	LLVMScalarOpts LLVMInstCombine LLVMAggressiveInstCombine LLVMTransformUtils LLVMBitWriter
	LLVMAnalysis LLVMProfileData LLVMSymbolize LLVMDebugInfoPDB LLVMDebugInfoMSF
	LLVMDebugInfoDWARF LLVMObject LLVMTextAPI LLVMMCParser LLVMMC LLVMDebugInfoCodeView
	LLVMBitReader LLVMCore LLVMRemarks LLVMBitstreamReader LLVMBinaryFormat LLVMSupport
	LLVMDemangle"
if [ "$arm64x" = 1 ]; then
	airconv_ec_lib=$root/.tools/airconv-win-arm64ec/lib/libairconv.a
	llvm_lib_ec=$root/.tools/llvm15-win-arm64ec/lib
	ec_renames=$renames
	for name in Initialize InitializeFoldedVertex InitializeFoldedVertexEx Destroy Compile GetCompiledBitcode DestroyBitcode GetErrorMessage FreeError \
			CompileTessellationPipelineHull CompileTessellationPipelineDomain \
			CompileGeometryPipelineVertex CompileGeometryPipelineGeometry GetArgumentsInfo \
		CompileGeometryPipelineComputeVertex CompileGeometryPipelineComputeGeometry CompileGeometryPipelineDrawVertex \
		GetGeometryComputeLayout CompileTessellationPipelineHullKernel \
		CompileTessellationPipelineDomainPostTessellation GetTessellationKernelLayout CompileFoldedVertexDXBC \
		CompileConservativeRasterObject CompileConservativeRasterMesh CompileConservativeRasterFragment; do
		ec_renames="$ec_renames --redefine-sym #SM50$name=#airconv_SM50$name"
	done
	# shellcheck disable=SC2086
	"$mingw/llvm-objcopy" $ec_renames "$airconv_ec_lib" "$out/obj-ec/libairconv-renamed.a"
	llvm_libs_arm64=$(for l in $llvm_lib_names; do printf ' %s' "$llvm_lib/lib$l.a"; done)
	llvm_libs_arm64ec=$(for l in $llvm_lib_names; do printf ' %s' "$llvm_lib_ec/lib$l.a"; done)
	# shellcheck disable=SC2086
	"$cc++" -shared -static -s -Wl,-m,arm64xpe -Wl,--file-alignment=4096 \
		-o "$out/obj/winemetal.dll" $wm_objs $wm_ec_objs \
		"$out/obj/libairconv-renamed.a" "$out/obj-ec/libairconv-renamed.a" \
		-Wl,--start-group $llvm_libs_arm64 $llvm_libs_arm64ec -Wl,--end-group \
		-lpsapi -lshell32 -lole32 -luuid -ladvapi32 -lntdll \
		-Wl,--out-implib,"$out/obj/libwinemetal.dll.a"
else
	llvm_libs=$(for l in $llvm_lib_names; do printf ' -l%s' "$l"; done)
	# shellcheck disable=SC2086
	"$cc++" -shared -static -s -o "$out/obj/winemetal.dll" $wm_objs \
		"$out/obj/libairconv-renamed.a" -L"$llvm_lib" $llvm_libs -lpsapi -lshell32 -lole32 -luuid -ladvapi32 \
		-lntdll -Wl,--out-implib,"$out/obj/libwinemetal.dll.a"
fi
if [ "$wow64" = 1 ]; then
	airconv_x86_lib=$root/.tools/airconv-win-x86/lib/libairconv.a
	llvm_lib_x86=$root/.tools/llvm15-win-x86/lib
	x86_renames=
	for name in Initialize InitializeFoldedVertex InitializeFoldedVertexEx Destroy Compile GetCompiledBitcode DestroyBitcode GetErrorMessage FreeError \
			CompileTessellationPipelineHull CompileTessellationPipelineDomain \
			CompileGeometryPipelineVertex CompileGeometryPipelineGeometry GetArgumentsInfo \
		CompileGeometryPipelineComputeVertex CompileGeometryPipelineComputeGeometry CompileGeometryPipelineDrawVertex \
		GetGeometryComputeLayout CompileTessellationPipelineHullKernel \
		CompileTessellationPipelineDomainPostTessellation GetTessellationKernelLayout CompileFoldedVertexDXBC \
		CompileConservativeRasterObject CompileConservativeRasterMesh CompileConservativeRasterFragment; do
		x86_renames="$x86_renames --redefine-sym _SM50$name=_airconv_SM50$name"
	done
	# shellcheck disable=SC2086
	"$mingw/llvm-objcopy" $x86_renames "$airconv_x86_lib" "$out/obj-x86/libairconv-renamed.a"
	llvm_libs_x86=$(for l in $llvm_lib_names; do printf ' %s' "$llvm_lib_x86/lib$l.a"; done)
	# shellcheck disable=SC2086
	"${x86_cc}++" -shared -static -s -Wl,--kill-at -Wl,--file-alignment=4096 \
		-o "$out/obj-x86/winemetal32.dll" $wm_x86_objs "$out/obj-x86/libairconv-renamed.a" \
		-Wl,--start-group $llvm_libs_x86 -Wl,--end-group \
		-lpsapi -lshell32 -lole32 -luuid -ladvapi32 -lntdll \
		-Wl,--out-implib,"$out/obj-x86/libwinemetal32.dll.a"
fi

if [ "$winemetal_only" = --winemetal ]; then
	exit 0
fi

# DXMT's d3d11.dll, d3d12.dll and dxgi.dll, linked against it.
meson_path=$mingw:$root/.venv/bin:$PATH
if [ ! -f "$out/meson/build.ninja" ]; then
	(cd "$out/src" && PATH=$meson_path "$root/.venv/bin/meson" setup "$out/meson" \
		--cross-file build-aarch64-llvm-mingw.txt --buildtype release \
		-Dpvg_winemetal="$out/obj/libwinemetal.dll.a" -Dwine_builtin_dll=false -Denable_d3d12=true)
elif ! grep -q "ruxnd3d12\.dll" "$out/meson/build.ninja"; then
	PATH=$meson_path "$root/.venv/bin/meson" configure "$out/meson" -Denable_d3d12=true
fi
if grep -q xcrun "$out/meson/build.ninja"; then
	echo "build.sh: the build would run Xcode's shader compiler" >&2
	exit 1
fi
PATH=$meson_path ninja -C "$out/meson" src/d3d11/ruxnd3d11.dll src/d3d12/ruxnd3d12.dll src/dxgi/ruxndxgi.dll

if [ "$arm64x" = 1 ]; then
	cat > "$out/build-arm64ec-llvm-mingw.txt" <<'EOF_CROSS'
[binaries]
c = 'arm64ec-w64-mingw32-clang'
cpp = 'arm64ec-w64-mingw32-clang++'
ar = 'llvm-ar'
strip = 'llvm-strip'
windres = 'arm64ec-w64-mingw32-windres'

[built-in options]
c_args = ['-D_M_ARM64EC=1', '-D_ARM64EC_=1']
cpp_args = ['-D_M_ARM64EC=1', '-D_ARM64EC_=1']

[properties]
needs_exe_wrapper = true

[host_machine]
system = 'windows'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'
EOF_CROSS
	if [ ! -f "$out/meson-ec/build.ninja" ]; then
		(cd "$out/src" && PATH=$meson_path "$root/.venv/bin/meson" setup "$out/meson-ec" \
			--cross-file "$out/build-arm64ec-llvm-mingw.txt" --buildtype release \
			-Dpvg_winemetal="$out/obj/libwinemetal.dll.a" -Dwine_builtin_dll=false -Denable_d3d12=true)
	elif ! grep -q "ruxnd3d12\.dll" "$out/meson-ec/build.ninja"; then
		PATH=$meson_path "$root/.venv/bin/meson" configure "$out/meson-ec" -Denable_d3d12=true
	fi
	PATH=$meson_path ninja -C "$out/meson-ec" src/d3d11/ruxnd3d11.dll src/d3d12/ruxnd3d12.dll src/dxgi/ruxndxgi.dll
	# Link ARM64 and ARM64EC objects + static archives into ARM64X ruxndxgi.dll and ruxnd3d11.dll.
	PATH=$meson_path python3 - "$out" "$cc++" <<'PY_LINK'
import json, os, shlex, subprocess, sys

out, cxx = sys.argv[1], sys.argv[2]
src_root = os.path.join(out, "src")

def collect(build_dir, dll_name):
    targets = json.load(open(os.path.join(build_dir, "meson-info", "intro-targets.json")))
    target = next(t for t in targets if t["name"] == dll_name and t["type"] == "shared library")
    rel_out = os.path.relpath(target["filename"][0], build_dir)
    lines = open(os.path.join(build_dir, "build.ninja")).read().splitlines()
    inputs = []
    link_args = []
    in_block = False
    buf = ""
    for line in lines:
        if buf:
            buf += line.lstrip()
            if buf.endswith("$"):
                buf = buf[:-1]
                continue
            full = buf
            buf = ""
        elif line.startswith(f"build {rel_out}:"):
            if line.endswith("$"):
                buf = line[:-1]
                continue
            full = line
        else:
            if in_block:
                if line.startswith(" LINK_ARGS = "):
                    link_args = shlex.split(line.split(" = ", 1)[1])
                    break
                if line and not line.startswith(" "):
                    in_block = False
            continue
        in_block = True
        rhs = full.split(":", 1)[1].strip()
        parts = rhs.split(" | ")[0].split(" || ")[0]
        toks = shlex.split(parts)[1:]
        inputs = [os.path.join(build_dir, t) if not os.path.isabs(t) else t for t in toks]
    assert inputs, f"no inputs found for {rel_out} in {build_dir}"
    archives = [
        os.path.join(build_dir, a)
        for a in link_args
        if not os.path.isabs(a) and a.endswith(".a") and not a.endswith(".dll.a")
    ]
    return inputs, archives, link_args

def filter_args(args, skip_implibs):
    res = []
    skip_next = False
    for a in args:
        if skip_next:
            skip_next = False
            continue
        if a in ("-Wl,--out-implib", "-o"):
            skip_next = True
            continue
        if (
            a.startswith("-Wl,--out-implib=")
            or a.endswith(".def")
            or a.startswith("-Wl,--version-script")
            or a in ("-shared", "-static", "-Wl,--start-group", "-Wl,--end-group", "-Wl,--file-alignment=4096", "-Lsystem32")
        ):
            continue
        if not os.path.isabs(a) and a.endswith(".a"):
            continue
        if any(s in a for s in skip_implibs):
            continue
        res.append(a)
    return res

def drop_res(objs):
    return [p for p in objs if not os.path.basename(p).endswith(("version.o", ".rc.o", ".res"))]

dxgi_a64, dxgi_a64_libs, dxgi_args = collect(os.path.join(out, "meson"), "ruxndxgi")
dxgi_ec, dxgi_ec_libs, _ = collect(os.path.join(out, "meson-ec"), "ruxndxgi")
dxgi_def = os.path.join(src_root, "src", "dxgi", "dxgi.def")
dxgi_implib = os.path.join(out, "arm64x", "libruxndxgi.dll.a")
dxgi_out = os.path.join(out, "arm64x", "ruxndxgi.dll")
dxgi_cmd = [
    cxx, "-shared", "-static", "-s", "-Wl,-m,arm64xpe", "-Wl,--file-alignment=4096",
    "-o", dxgi_out,
    "-Wl,--start-group", *dxgi_a64, *drop_res(dxgi_ec), *dxgi_a64_libs, *dxgi_ec_libs, "-Wl,--end-group",
    dxgi_def, *filter_args(dxgi_args, ()),
    f"-Wl,--out-implib,{dxgi_implib}",
]
subprocess.check_call(dxgi_cmd)

d3d_a64, d3d_a64_libs, d3d_args = collect(os.path.join(out, "meson"), "ruxnd3d11")
d3d_ec, d3d_ec_libs, _ = collect(os.path.join(out, "meson-ec"), "ruxnd3d11")
d3d_def = os.path.join(src_root, "src", "d3d11", "d3d11.def")
d3d_out = os.path.join(out, "arm64x", "ruxnd3d11.dll")
d3d_cmd = [
    cxx, "-shared", "-static", "-s", "-Wl,-m,arm64xpe", "-Wl,--file-alignment=4096",
    "-o", d3d_out,
    "-Wl,--start-group", *d3d_a64, *drop_res(d3d_ec), *d3d_a64_libs, *d3d_ec_libs, "-Wl,--end-group",
    d3d_def, dxgi_implib, *filter_args(d3d_args, ("ruxndxgi.dll.a",)),
]
subprocess.check_call(d3d_cmd)

d12_a64, d12_a64_libs, d12_args = collect(os.path.join(out, "meson"), "ruxnd3d12")
d12_ec, d12_ec_libs, _ = collect(os.path.join(out, "meson-ec"), "ruxnd3d12")
d12_def = os.path.join(src_root, "src", "d3d12", "d3d12.def")
d12_out = os.path.join(out, "arm64x", "ruxnd3d12.dll")
d12_cmd = [
    cxx, "-shared", "-static", "-s", "-Wl,-m,arm64xpe", "-Wl,--file-alignment=4096",
    "-o", d12_out,
    "-Wl,--start-group", *d12_a64, *drop_res(d12_ec), *d12_a64_libs, *d12_ec_libs, "-Wl,--end-group",
    d12_def, dxgi_implib, *filter_args(d12_args, ("ruxndxgi.dll.a",)),
]
subprocess.check_call(d12_cmd)
PY_LINK
	dxgi_dll=$out/arm64x/ruxndxgi.dll
	d3d11_dll=$out/arm64x/ruxnd3d11.dll
	d3d12_dll=$out/arm64x/ruxnd3d12.dll
else
	dxgi_dll=$out/meson/src/dxgi/ruxndxgi.dll
	d3d11_dll=$out/meson/src/d3d11/ruxnd3d11.dll
	d3d12_dll=$out/meson/src/d3d12/ruxnd3d12.dll
fi
"$mingw/llvm-readobj" --file-headers --coff-exports --coff-imports "$d3d12_dll" | tr -d '\r' > "$out/gen/ruxnd3d12.dll-inspect.txt"
grep -q "D3D12CreateDevice" "$out/gen/ruxnd3d12.dll-inspect.txt"
grep -q "D3D12SerializeVersionedRootSignature" "$out/gen/ruxnd3d12.dll-inspect.txt"

if [ "$wow64" = 1 ]; then
	cat > "$out/build-i686-llvm-mingw.txt" <<'EOF_X86_CROSS'
[binaries]
c = 'i686-w64-mingw32-clang'
cpp = 'i686-w64-mingw32-clang++'
ar = 'llvm-ar'
strip = 'llvm-strip'
windres = 'i686-w64-mingw32-windres'

[properties]
needs_exe_wrapper = true

[host_machine]
system = 'windows'
cpu_family = 'x86'
cpu = 'i686'
endian = 'little'
EOF_X86_CROSS
	if [ ! -f "$out/meson-x86/build.ninja" ]; then
		(cd "$out/src" && PATH=$meson_path "$root/.venv/bin/meson" setup "$out/meson-x86" \
			--cross-file "$out/build-i686-llvm-mingw.txt" --buildtype release \
			-Dpvg_winemetal="$out/obj-x86/libwinemetal32.dll.a" -Dwine_builtin_dll=false -Denable_d3d12=true)
	elif ! grep -q "ruxnd3d12_32\.dll" "$out/meson-x86/build.ninja"; then
		PATH=$meson_path "$root/.venv/bin/meson" configure "$out/meson-x86" -Denable_d3d12=true
	fi
	PATH=$meson_path ninja -C "$out/meson-x86" src/d3d11/ruxnd3d11_32.dll src/d3d12/ruxnd3d12_32.dll src/dxgi/ruxndxgi32.dll
	winemetal32_dll=$out/obj-x86/winemetal32.dll
	dxgi32_dll=$out/meson-x86/src/dxgi/ruxndxgi32.dll
	d3d11_32_dll=$out/meson-x86/src/d3d11/ruxnd3d11_32.dll
	d3d12_32_dll=$out/meson-x86/src/d3d12/ruxnd3d12_32.dll
	for dll in "$winemetal32_dll" "$dxgi32_dll" "$d3d11_32_dll" "$d3d12_32_dll"; do
		"$mingw/llvm-readobj" --file-headers --coff-exports --coff-imports "$dll" | tr -d '\r' > "$out/gen/$(basename "$dll")-inspect.txt"
		grep -q "IMAGE_FILE_MACHINE_I386" "$out/gen/$(basename "$dll")-inspect.txt"
		if grep -qiE 'Name: (libc\+\+|libunwind|libwinpthread)' "$out/gen/$(basename "$dll")-inspect.txt"; then
			echo "error: $dll imports non-system runtime DLL" >&2
			exit 1
		fi
	done
	grep -q "Name: RuxnSurfaceNext$" "$out/gen/winemetal32.dll-inspect.txt"
	grep -q "Name: WMTCopyAllDevices$" "$out/gen/winemetal32.dll-inspect.txt"
	grep -q "Name: SM50Initialize$" "$out/gen/winemetal32.dll-inspect.txt"
	grep -q "Name: CreateDXGIFactory1$" "$out/gen/ruxndxgi32.dll-inspect.txt"
	grep -q "Name: winemetal32.dll$" "$out/gen/ruxndxgi32.dll-inspect.txt"
	grep -q "Name: D3D11CreateDevice$" "$out/gen/ruxnd3d11_32.dll-inspect.txt"
	grep -q "Name: ruxndxgi32.dll$" "$out/gen/ruxnd3d11_32.dll-inspect.txt"
	grep -q "Name: winemetal32.dll$" "$out/gen/ruxnd3d11_32.dll-inspect.txt"
	grep -q "Name: D3D12CreateDevice$" "$out/gen/ruxnd3d12_32.dll-inspect.txt"
	grep -q "Name: D3D12SerializeVersionedRootSignature$" "$out/gen/ruxnd3d12_32.dll-inspect.txt"
	grep -q "Name: ruxndxgi32.dll$" "$out/gen/ruxnd3d12_32.dll-inspect.txt"
	grep -q "Name: winemetal32.dll$" "$out/gen/ruxnd3d12_32.dll-inspect.txt"
fi

# The test programs.
build_d3d12more() {
	"$1" -O2 -Wall -Wextra -Werror -mconsole -I"$src" -I"$out/gen" \
		"$src/d3d12more.c" "$src/d3d12more_sync.c" "$src/d3d12more_occlusion.c" \
		"$src/d3d12more_visibility.c" "$src/d3d12more_layered.c" "$src/d3d12more_draws.c" \
		"$src/d3d12more_textures.c" "$src/d3d12more_placed.c" "$src/d3d12more_pool.c" \
		"$src/d3d12more_bufva.c" "$src/d3d12more_route.c" "$src/d3d12more_churn.c" \
		"$src/d3d12more_pipechurn.c" "$src/d3d12more_present.c" "$src/d3d12more_zero.c" \
		"$src/d3d12more_tess.c" "$src/d3d12more_fence.c" \
		-o "$out/obj/d3d12more$2.exe" -ldxgi -ld3d12 -ldxguid
}

"$cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d11tri.c" "$src/d3d11occl.c" -o "$out/obj/d3d11tri.exe" \
	-ldxgi -ld3d11 -ldxguid
"$x64_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d11tri.c" "$src/d3d11occl.c" -o "$out/obj/d3d11tri-x64.exe" \
	-ldxgi -ld3d11 -ldxguid
"$cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d12tri.c" -o "$out/obj/d3d12tri.exe" \
	-ldxgi -ld3d12 -ldxguid -luser32
"$x64_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d12tri.c" -o "$out/obj/d3d12tri-x64.exe" \
	-ldxgi -ld3d12 -ldxguid -luser32
# Feature level 12_0 and shader model 6.0 (DXIL from sm6/sm6_shaders.h).
for arch in arm64 x64; do
	if [ "$arch" = arm64 ]; then arch_cc=$cc; suffix=; else arch_cc=$x64_cc; suffix=-x64; fi
	"${arch_cc}++" -std=c++17 -O2 -static -municode "$src/d3d11share.cpp" -o "$out/obj/d3d11share$suffix.exe" -ld3d11 -ldxgi -ldxguid
	"$arch_cc" -std=c11 -O2 -Wall -Wextra -Werror -mconsole "$src/d3d12multi.c" \
		-o "$out/obj/d3d12multi$suffix.exe" -ld3d12 -ldxgi -ldxguid -ld3dcompiler_47
	"$arch_cc" -O2 -Wall -Wextra -Werror -mconsole "$src/d3d12caps.c" -o "$out/obj/d3d12caps$suffix.exe" \
		-ldxgi -ld3d12 -ldxguid
	"$arch_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$src" "$src/d3d12sm6.c" "$src/d3d12sm6_66.c" -o "$out/obj/d3d12sm6$suffix.exe" \
		-ldxgi -ld3d12 -ldxguid
	[ "$arch" != arm64 ] || "$arch_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$src" "$src/d3d12cs.c" -o "$out/obj/d3d12cs.exe" \
		-ldxgi -ld3d12 -ldxguid
	"$arch_cc" -std=c11 -O2 -Wall -Wextra -Werror -mconsole "$src/d3d12logic.c" \
		-o "$out/obj/d3d12logic$suffix.exe" -ld3d12 -ldxgi -ldxguid -ld3dcompiler_47
	"$arch_cc" -std=gnu11 -O2 -Wall -Wextra -Werror -mconsole "$src/d3d12conservative.c" \
		-o "$out/obj/d3d12conservative$suffix.exe" -ld3d12 -ldxgi -ldxguid -ld3dcompiler_47
	build_d3d12more "$arch_cc" "$suffix"
done
"$cc" -O2 -Wall -Wextra -Werror -mconsole "$src/d3d9tri.c" -o "$out/obj/d3d9tri.exe" \
	-ld3d9 -lgdi32 -luser32
"$x64_cc" -O2 -Wall -Wextra -Werror -mconsole "$src/d3d9tri.c" -o "$out/obj/d3d9tri-x64.exe" \
	-ld3d9 -lgdi32 -luser32
if [ "$wow64" = 1 ]; then
	"${x86_cc}++" -std=c++17 -O2 -static -municode "$src/d3d11share.cpp" -o "$out/obj/d3d11share-x86.exe" -ld3d11 -ldxgi -ldxguid
	"$x86_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d11tri.c" "$src/d3d11occl.c" -o "$out/obj/d3d11tri-x86.exe" \
		-ldxgi -ld3d11 -ldxguid
	"$x86_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$out/gen" "$src/d3d12tri.c" -o "$out/obj/d3d12tri-x86.exe" \
		-ldxgi -ld3d12 -ldxguid -luser32
	"$x86_cc" -O2 -Wall -Wextra -Werror -mconsole "$src/d3d12caps.c" -o "$out/obj/d3d12caps-x86.exe" \
		-ldxgi -ld3d12 -ldxguid
	"$x86_cc" -O2 -Wall -Wextra -Werror -mconsole -I"$src" "$src/d3d12sm6.c" "$src/d3d12sm6_66.c" \
		-o "$out/obj/d3d12sm6-x86.exe" -ldxgi -ld3d12 -ldxguid
	build_d3d12more "$x86_cc" -x86
	"$x86_cc" -O2 -Wall -Wextra -Werror -mconsole "$src/d3d9tri.c" -o "$out/obj/d3d9tri-x86.exe" \
		-ld3d9 -lgdi32 -luser32
fi
"$cc" -O2 -Wall -Wextra -Werror -mconsole "$src/spin.c" -o "$out/obj/spin.exe" -ldxgi -ld3d11 -ldxguid -luser32
"$cc" -O2 -Wall -Wextra -Werror -mconsole "$src/bltwin.c" -o "$out/obj/bltwin.exe" \
	-ld3d11 -ldxguid -luser32 -lgdi32
"$cc" -O2 -Wall -Wextra -Werror -I"$src/../ruxnwddm" -c "$src/pvg_kmt.c" -o "$out/obj/memgrow_kmt.o"
# shellcheck disable=SC2086
"${cc}++" -O2 -Wall -Wextra -Werror $lab_log_flag -mconsole -I"$src/../ruxnwddm" "$src/memgrow.cpp" "$out/obj/memgrow_kmt.o" \
	-o "$out/obj/memgrow.exe" -ld3d11 -ldxguid
"${cc}++" -O2 -Wall -Wextra -Werror -mconsole "$src/videoprobe.cpp" -o "$out/obj/videoprobe.exe" -ld3d11 -ldxguid
"${cc}++" -O2 -Wall -Wextra -Werror -mconsole "$src/outprobe.cpp" -o "$out/obj/outprobe.exe" -ldxgi -ld3d11 -ldxguid -luser32
# kmtprobe: d3dkmthk.h from the SDK's shared headers, searched after llvm-mingw's own.
"${cc}++" -O2 -Wall -Wextra -Werror -mconsole -idirafter "$root/.tools/wdk/microsoft.windows.sdk.cpp/c/Include/10.0.28000.0/shared" \
	"$src/kmtprobe.cpp" -o "$out/obj/kmtprobe.exe" -ldxgi -ld3d11 -ldxguid -luser32 -lgdi32

cp "$d3d11_dll" "$d3d12_dll" "$dxgi_dll" "$out/obj/winemetal.dll" \
	"$out/obj/d3d11share.exe" "$out/obj/d3d11share-x64.exe" "$out/obj/d3d11tri.exe" "$out/obj/d3d11tri-x64.exe" "$out/obj/d3d12tri.exe" "$out/obj/d3d12tri-x64.exe" \
	"$out/obj/d3d12caps.exe" "$out/obj/d3d12caps-x64.exe" "$out/obj/d3d12cs.exe" "$out/obj/d3d12sm6.exe" "$out/obj/d3d12sm6-x64.exe" \
	"$out/obj/d3d12logic.exe" "$out/obj/d3d12logic-x64.exe" \
	"$out/obj/d3d12conservative.exe" "$out/obj/d3d12conservative-x64.exe" \
	"$out/obj/d3d12more.exe" "$out/obj/d3d12more-x64.exe" \
	"$out/obj/d3d9tri.exe" "$out/obj/d3d9tri-x64.exe" \
	"$out/obj/d3d12multi.exe" "$out/obj/d3d12multi-x64.exe" \
	"$out/obj/spin.exe" "$out/obj/bltwin.exe" "$out/obj/memgrow.exe" "$out/obj/videoprobe.exe" "$out/obj/outprobe.exe" "$out/obj/kmtprobe.exe" \
	"$out/stick/"
if [ "$wow64" = 1 ]; then
	cp "$winemetal32_dll" "$dxgi32_dll" "$d3d11_32_dll" "$d3d12_32_dll" \
		"$out/obj/d3d11share-x86.exe" "$out/obj/d3d11tri-x86.exe" "$out/obj/d3d12tri-x86.exe" "$out/obj/d3d9tri-x86.exe" \
		"$out/obj/d3d12caps-x86.exe" "$out/obj/d3d12sm6-x86.exe" "$out/obj/d3d12more-x86.exe" "$out/stick/"
fi
# The lab's run step for the stick, where the tree has one.
if [ -f "$src/dxmttri.cmd" ]; then cp "$src/dxmttri.cmd" "$out/stick/"; fi
if [ "$checks" = 1 ]; then
	grep -c "parsed to the end" "$out/host/dxbccheck.txt" | sed 's/^/dxbccheck: shaders parsed: /'
fi
echo "built; for the stick: $out/stick/"
