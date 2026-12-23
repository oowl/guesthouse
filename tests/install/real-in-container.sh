#!/bin/sh
# A real install and uninstall of a release on the distro this runs on, as a user whose only right is
# sudo. It's meant for a throwaway container, and real-in-containers.sh starts those. Only curl is a
# stand-in.
#
# Usage: real-in-container.sh plan|run REPO RELEASE_FOLDER
# `plan` shows what root must do. `run` does it, through the installer's own sudo, and reads two
# answers from the terminal.
set -eu

step=$1
repo=$2
release=$3
here=$repo/tests/install
T=/tmp/guesthouse-test
H=$T/home
HELPER=/usr/local/libexec/guesthouse/qemu-bridge-helper
VM_SECONDS=8
APP_SECONDS=10
APP_WINDOW_SECONDS=6
X_DISPLAY=:5

fail() {
    printf 'FAILED: %s\n' "$*"
    exit 1
}

set_up() {
    mkdir -p "$H" "$T/bin" "$T/runtime" "$T/app-home"
    ln -sf "$here/stand-ins/curl" "$T/bin/curl"
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -n 1)
    payload=guesthouse-$version-x86_64.tar.xz
    mkdir -p "$T/releases/v$version"
    ln -sf "$release/$payload" "$T/releases/v$version/$payload"
    wanted=$(sed -n "s/  $payload\$//p" "$release/SHA256SUMS")
    sed -e "s/^RELEASE_VERSION=.*/RELEASE_VERSION=\"$version\"/" -e "s/^PAYLOAD_SHA256=.*/PAYLOAD_SHA256=\"$wanted\"/" \
        "$repo/install.sh" >"$T/install.sh"
    HOME=$H
    PATH=$T/bin:$PATH
    STAND_IN_LOG=$T/log
    FAKE_RELEASES=$T/releases
    XDG_RUNTIME_DIR=$T/runtime
    export HOME PATH STAND_IN_LOG FAKE_RELEASES XDG_RUNTIME_DIR
}

listing() {
    (cd "$H" && find . -printf '%y %m %p %l\n' | sort)
}

# Which of the two screens this GTK must get, and whether it did. The app has no GTK in it.
check_app() {
    tar -xJf "$release/$payload" -C "$T" --wildcards '*/guesthouse-screen'
    program=guesthouse-screen
    have=$(sha256sum <"$current/$program")
    [ "$have" = "$(sha256sum <"$T/guesthouse-$version-x86_64/$program")" ] || fail "the screen isn't the release's"
    [ ! -e "$current/$program-no-hdr" ] || fail "a second $program is there"
    printf 'the screen is the release'"'"'s\n'
}

# -r also resolves every symbol, so a library that's here but too old shows too.
check_libraries() {
    for program in guesthouse guesthouse-screen guesthouse-check guesthouse-daemon guesthouse-jail guesthouse-share guesthouse-task guesthouse-partitions guesthouse-remote-view guesthouse-plugin-host guesthouse-clock-helper guesthouse-fsd \
        guesthouse-vmm guesthouse-kosm-helper guesthouse-virgl-worker \
        qemu/build/qemu-system-x86_64 qemu/build/nvfwd-sensord qemu/build/qemu-bridge-helper; do
        [ -e "$current/$program" ] || fail "$program isn't there"
        ldd -r "$current/$program" >"$T/ldd" 2>&1 || true
        if grep -E 'not found|undefined symbol|version .* not' "$T/ldd"; then
            fail "$program doesn't resolve"
        fi
        printf 'resolves: %s (%s libraries)\n' "$program" "$(grep -c '=>' "$T/ldd")"
    done
}

check_programs() {
    qemu=$current/qemu/build/qemu-system-x86_64
    "$qemu" -version | head -n 1
    "$qemu" -device help >"$T/devices"
    grep -E 'gpupv|nvfwd' "$T/devices" | cut -d , -f 1
    "$qemu" -display help | grep -qx dbus || fail "QEMU has no D-Bus display"
    echo "QEMU has its D-Bus display"
    "$current/guesthouse" --help | head -n 2
}

# Root put it there, so it has to be root's, setuid, and the release's.
check_helper() {
    [ -u "$HELPER" ] || fail "the bridge helper isn't there, or isn't setuid"
    [ "$(stat -c %u:%g "$HELPER")" = 0:0 ] || fail "the bridge helper isn't root's"
    want=$(sha256sum "$current/qemu/build/qemu-bridge-helper" | cut -d ' ' -f 1)
    [ "$(sha256sum "$HELPER" | cut -d ' ' -f 1)" = "$want" ] || fail "the bridge helper isn't the release's"
    printf 'the bridge helper is root'"'"'s, setuid, and the release'"'"'s: %s\n' "$want"
}

boot_plain_vm() {
    if [ ! -w /dev/kvm ]; then
        echo "no KVM in this container, so no VM"
        return
    fi
    # Whatever the app itself would boot on this distro.
    "$current/guesthouse-check" --firmware >"$T/firmware"
    code=$(cut -f 2 "$T/firmware")
    vars=$(cut -f 3 "$T/firmware")
    format=$(cut -f 4 "$T/firmware")
    [ -f "$code" ] && [ -f "$vars" ] || fail "the app's firmware isn't here: $code $vars"
    printf 'firmware the app picks: %s, %s, %s\n' "$code" "$vars" "$format"
    cp "$vars" "$T/vars.fd"
    qemu-img create -f qcow2 "$T/throwaway.qcow2" 64M >/dev/null
    status=0
        # shellcheck disable=SC2140 # the quotes around each path are on purpose
    timeout "$VM_SECONDS" "$qemu" -L "$current/qemu/pc-bios" -machine q35,accel=kvm,smm=on -m 256 \
        -display none -monitor none -nodefaults -serial file:"$T/serial.txt" \
        -global driver=cfi.pflash01,property=secure,value=on \
        -drive if=pflash,format="$format",unit=0,readonly=on,file="$code" \
        -drive if=pflash,format="$format",unit=1,file="$T/vars.fd" \
        -drive file="$T/throwaway.qcow2",if=virtio || status=$?
    # timeout's own code, which means QEMU was still running when it ended it.
    [ "$status" -eq 124 ] || fail "the VM stopped by itself, with $status"
    printf 'the VM ran %s seconds, and its serial port says:\n' "$VM_SECONDS"
    tr -cd '[:print:]\n' <"$T/serial.txt" | grep . | head -n 4 | cut -c 1-100
}

# The app's window is GPUI's, on Vulkan: here an X server with no screen (Xvfb) and Mesa's software
# Vulkan (lavapipe, in the mesa-vulkan-drivers install.sh added), so it really opens its window on
# this distro's libraries with no GPU. The window has to be there, by X's own list of windows, and the
# app still up. It has a HOME of its own, as what it writes is the app's, and the install's HOME has
# to come back untouched.
start_the_app() {
    Xvfb "$X_DISPLAY" -screen 0 1280x800x24 -nolisten tcp >"$T/xvfb.log" 2>&1 &
    server=$!
    sleep 1
    status=0
    env -u WAYLAND_DISPLAY HOME="$T/app-home" DISPLAY="$X_DISPLAY" \
        timeout "$APP_SECONDS" "$current/guesthouse" >"$T/app.log" 2>&1 &
    app=$!
    sleep "$APP_WINDOW_SECONDS"
    DISPLAY=$X_DISPLAY xwininfo -root -tree >"$T/windows" 2>&1 || true
    wait "$app" || status=$?
    kill "$server"
    # timeout's own code, which means the app was still up when it ended it.
    if [ "$status" -ne 124 ]; then
        cat "$T/app.log"
        fail "the app stopped by itself, with $status"
    fi
    grep -q '"Guesthouse' "$T/windows" || {
        cat "$T/windows" "$T/app.log"
        fail "the app's window isn't among X's windows"
    }
    printf 'the app opened its window on Xvfb and lavapipe and stayed up for %s seconds:\n' "$APP_SECONDS"
    grep '"Guesthouse' "$T/windows" | head -n 2 | sed 's/^ *//' | cut -c 1-140
}

set_up
current=$H/.local/lib/guesthouse/current

if [ "$step" = plan ]; then
    sed -n 2p /etc/os-release
    ldd --version | head -n 1
    sh "$T/install.sh" --dry-run </dev/null
    exit 0
fi

listing >"$T/before"
sh "$T/install.sh" </dev/null
export GUESTHOUSE_PROGRAM="$current"
check_helper
check_app
check_libraries
check_programs
start_the_app
boot_plain_vm
unset GUESTHOUSE_PROGRAM
sh "$current/uninstall.sh" </dev/null
[ ! -e "${HELPER%/*}" ] || fail "the uninstall left ${HELPER%/*}"
echo "the uninstall removed the bridge helper and its folder"
[ "$(listing)" = "$(cat "$T/before")" ] || fail "HOME isn't what it was"
echo "HOME is as it began"
