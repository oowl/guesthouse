#!/bin/sh
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Builds the Rust core for macOS on Apple silicon and wraps it as an XCFramework that Swift
# imports as `GuesthouseCore`. Run from anywhere; the output is build/GuesthouseCore.xcframework.
set -e
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    case $CARGO_TARGET_DIR in /*) ;; *) export CARGO_TARGET_DIR="$PWD/$CARGO_TARGET_DIR" ;; esac
fi
here="$(cd "$(dirname "$0")" && pwd)"
cd "$here"
export PATH="$HOME/.cargo/bin:$PATH"
# The same minimum as the app, so the linker has nothing to warn about.
export MACOSX_DEPLOYMENT_TARGET=27.0
target=aarch64-apple-darwin
# Keep the builder's home folder out of the paths a panic message carries.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=~"

out=build/GuesthouseCore.xcframework
headers=build/core-headers
rm -rf "$out" "$headers"
mkdir -p "$headers"
cp host/include/guesthouse_core.h "$headers/"
cat > "$headers/module.modulemap" <<EOF
module GuesthouseCore {
    header "guesthouse_core.h"
    export *
}
EOF

# The remote-view crate's sentences, as data, from the pinned crate: the app and its tests read them.
manifest=host/Cargo.toml
cargo metadata --format-version 1 --manifest-path "$manifest" \
    | python3 -c 'import json,sys,os; m=json.load(sys.stdin); p=[x for x in m["packages"] if x["name"]=="guesthouse-remote-view-core"][0]; print(os.path.join(os.path.dirname(p["manifest_path"]),"wording.json"))' \
    > build/wording.path
cp "$(cat build/wording.path)" build/wording.json
rm build/wording.path

cargo_target="${CARGO_TARGET_DIR:-../target}"

cargo build --release --manifest-path ../Cargo.toml --target "$target" -p guesthouse-app-mac --bin Guesthouse -p guesthouse-screen-mac --bin guesthouse-screen \
    -p guesthouse-vdec-mac --bin guesthouse-vdec -p guesthouse-vmm --bin guesthouse-vmm
cp "$cargo_target/$target/release/Guesthouse" build/Guesthouse
chmod +x build/Guesthouse
cp "$cargo_target/$target/release/guesthouse-screen" build/guesthouse-screen
chmod +x build/guesthouse-screen
codesign --force --options runtime --entitlements Nightly/entitlements/guesthouse-screen.entitlements --sign - build/guesthouse-screen
cp "$cargo_target/$target/release/guesthouse-vmm" build/guesthouse-vmm
chmod +x build/guesthouse-vmm
codesign --force --options runtime --identifier com.ruxn.guesthouse.vmm \
    --entitlements ../shared/vmm/entitlements.plist --sign - build/guesthouse-vmm
rm -f build/guesthouse-kosm-helper
cargo build --release --manifest-path ../Cargo.toml --target "$target" \
    -p guesthouse-kosm-bus-host --bin guesthouse-kosm-helper
cp "$cargo_target/$target/release/guesthouse-kosm-helper" build/guesthouse-kosm-helper
chmod +x build/guesthouse-kosm-helper
# Zero entitlements: the sandboxed Kosm-Bus helper must never carry hypervisor or restricted entitlements.
codesign --force --options runtime --identifier com.ruxn.guesthouse.kosm-helper \
    --sign - build/guesthouse-kosm-helper
sh ./fsd/build.sh --out build/guesthouse-fsd

cargo build --release --manifest-path host/Cargo.toml --target "$target" --lib --bin guesthouse-share --bin guesthouse-vm
cp "$cargo_target/$target/release/guesthouse-share" build/guesthouse-share
chmod +x build/guesthouse-share
cp "$cargo_target/$target/release/guesthouse-vm" build/guesthouse-vm
chmod +x build/guesthouse-vm
clang -O2 -Wall -Wextra -Irmframes \
    rmframes/rmf_snap.c rmframes/rmframes_sub.c rmframes/rmframes_peer.c \
    -framework CoreFoundation -framework IOSurface -framework Security \
    -o build/guesthouse-frame-snap
chmod +x build/guesthouse-frame-snap
# The decoder that puts itself in its sandbox; vdec/build.sh builds the same decoder without one.
cp "$cargo_target/$target/release/guesthouse-vdec" build/guesthouse-vdec
chmod +x build/guesthouse-vdec
xcodebuild -create-xcframework \
    -library "$cargo_target/$target/release/libguesthouse_core.a" -headers "$headers" \
    -output "$out"
