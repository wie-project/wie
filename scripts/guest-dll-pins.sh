#!/usr/bin/env bash
# Print the `GUEST_DLLS` rows of crates/wie-winapi/src/vfs/guest_dlls.rs for the
# DLLs in a folder (default: guest-dlls/wine, from `./scripts/fetch.sh wine`).
#
# Those exact files are what the guest-dll release must carry: upload them
# byte for byte. A re-strip with another binutils changes the bytes, and the
# pins with them. Dependencies are the import-table entries that are themselves
# in the set. Requires: x86_64-w64-mingw32-objdump (Homebrew mingw-w64).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${1:-$ROOT/guest-dlls/wine}"

shopt -s nullglob
dlls=("$DIR"/*.dll)
if (( ${#dlls[@]} == 0 )); then
  echo "no DLLs in $DIR (run ./scripts/fetch.sh wine)" >&2
  exit 1
fi
names=()
for path in "${dlls[@]}"; do names+=("$(basename "$path")"); done

for path in "${dlls[@]}"; do
  name="$(basename "$path")"
  size="$(stat -f %z "$path")"
  sha="$(shasum -a 256 "$path" | cut -d' ' -f1)"
  deps=()
  while read -r dep; do
    for known in "${names[@]}"; do
      [[ "$dep" == "$known" && "$dep" != "$name" ]] && deps+=("\"$dep\"")
    done
  done < <(x86_64-w64-mingw32-objdump -p "$path" | awk '/DLL Name:/ { print tolower($3) }' | sort -u)
  printf '    dll("%s", %s, "%s", &[%s]),\n' "$name" "$size" "$sha" "$(IFS=,; echo "${deps[*]-}" | sed 's/,/, /g')"
done
