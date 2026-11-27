#!/usr/bin/env bash
# Build, ad-hoc sign and run the Hypervisor.framework probes (no developer account).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT
clang -O2 -Wall "$here/probe.c" "$here/guest.s" -framework Hypervisor -o "$out/probe"
codesign -f -s - --entitlements "$here/hypervisor.plist" "$out/probe" 2>/dev/null
"$out/probe"
"$out/probe" 4k
