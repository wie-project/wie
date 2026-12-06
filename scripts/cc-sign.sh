#!/bin/sh
# Linker for macOS builds (.cargo/config.toml): `cc`, then sign the `wie`
# executable with the hypervisor entitlement, without which `WIE_CPU=vm` fails
# with HV_DENIED (0xfae94007). Cargo has no post-build hook, so this is the one
# place every build goes through.
#
# The name must not read as a linker's: rustc picks the argument style from it.
set -eu

out=
previous=
for argument in "$@"; do
    [ "$previous" = -o ] && out=$argument
    previous=$argument
done

# `wie-<hash>` under target/<profile>/deps; plain `wie` under cargo's newer
# build-dir layout (target/<profile>/build/wie/<hash>/out/wie, Rust 1.100+).
case "${out##*/}" in
wie | wie-[0-9a-f]*) ;;
*) exec cc "$@" ;;
esac

# Release binaries are stripped here rather than by the profile: cargo's `strip`
# runs after the linker and re-signs without the entitlement.
case "$out" in
*/release/*) cc "$@" -Wl,-S,-x ;;
*) cc "$@" ;;
esac
codesign -f -s - --entitlements "$(dirname "$0")/../tools/hv-probe/hypervisor.plist" "$out" 2>/dev/null
