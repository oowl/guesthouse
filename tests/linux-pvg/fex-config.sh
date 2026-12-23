#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# kosm-mesa's "fex on|off" (guest/drivers/linux-pvg/package/kosm-pkg/fex) with
# its two folders moved into a temporary one: which Config.json it writes,
# takes for its own, and leaves alone.
set -eu
cd "$(dirname "$0")/../.."
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

conf=$t/usr/share/fex-emu/Config.json
icd=$t/opt/kosm-mesa/share/vulkan/icd.d
sed -e "s|/usr/share/fex-emu|$t&|" -e "s|/opt/kosm-mesa/share|$t&|g" \
	guest/drivers/linux-pvg/package/kosm-pkg/fex > "$t/fex"
new="{\"Config\":{\"Env\":\"VK_DRIVER_FILES=$icd/kosmickrisp_mesa_icd.x86_64.json:$icd/kosmickrisp_mesa_icd.aarch64.json\"}}"
old="{\"Config\":{\"Env\":\"VK_DRIVER_FILES=$icd\"}}"
own='{"Config":{"TSOEnabled":"0"}}'

fex() { sh "$t/fex" "$1" 2> "$t/said"; }
fail() { echo "fex-config: $*" >&2; exit 1; }
# has TEXT, or nothing for no file; and nothing else is left in the folder.
has() {
	if [ $# = 0 ]; then
		[ ! -e "$conf" ] || fail "$what: $conf is there"
	else
		[ "$(cat "$conf")" = "$1" ] || fail "$what: $(cat "$conf")"
	fi
	[ "$(find "$t/usr" ! -type d ! -name Config.json | wc -l)" -eq 0 ] || fail "$what: a file was left behind"
}

mkdir -p "$icd" "${conf%/*}"

what="without the x86-64 driver nothing is written"
fex on; has
what="and an older package's rule goes"
echo "$old" > "$conf"; fex on; has

: > "$icd/kosmickrisp_mesa_icd.x86_64.json"
what="on names both files"
fex on; has "$new"
case $(ls -l "$conf") in -rw-r--r--*) ;; *) fail "$what: not readable by everyone" ;; esac
what="on again changes nothing"
fex on; has "$new"
what="off takes it away"
fex off; has
what="a rule that names the folder is written anew"
echo "$old" > "$conf"; fex on; has "$new"
what="and off knows it too"
echo "$old" > "$conf"; fex off; has

what="another Config.json stays, and on says what to add"
echo "$own" > "$conf"
fex on; has "$own"
grep -q "is not ours and stays" "$t/said" || fail "$what: $(cat "$t/said")"
fex off; has "$own"

what="a link stays, also one to our rule"
echo "$new" > "$t/theirs"; rm "$conf"; ln -s "$t/theirs" "$conf"
fex on; fex off
[ -L "$conf" ] && [ "$(cat "$t/theirs")" = "$new" ] || fail "$what"

# A chmod that ends the script between writing the file and renaming it.
mkdir "$t/bin"
rm "$conf"
echo "$old" > "$conf"
for signal in HUP TERM; do
	what="$signal in the middle leaves the old file and nothing else"
	printf '#!/bin/sh\nkill -%s "$PPID"\n' "$signal" > "$t/bin/chmod"
	chmod 755 "$t/bin/chmod"
	if PATH="$t/bin:$PATH" fex on; then fail "$what: it went on"; fi
	has "$old"
done

echo "fex-config: ok"
