#!/usr/bin/env bash
# Does guest memory survive the host running short of it? Runs guest.c under
# each given wie at once, while hog.c takes the host's memory. This slows the
# whole Mac down, and swap grows by several GB while it runs.
#
#   tools/memory-pressure/run.sh <wie>...
#   MIB=1536 SECONDS_LONG=150 HOG_MIB=8192 LEAST_DISK_GB=20 …
#
# The run proves nothing unless the `compressed` column reaches a good part of
# the guest's memory. Needs clang and x86_64-w64-mingw32-gcc.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
mib="${MIB:-1536}" long="${SECONDS_LONG:-150}"
tmp="$(mktemp -d)"
pids=() hog=
stop() {
  kill "$hog" "${pids[@]}" 2>/dev/null || true
  rm -rf "$tmp"
}
trap stop EXIT
x86_64-w64-mingw32-gcc -O2 "$here/guest.c" -o "$tmp/guest.exe"
clang -O2 "$here/hog.c" -o "$tmp/hog"

n=0
for wie in "$@"; do
  "$wie" run --max-api 100000000 "$tmp/guest.exe" -- "$mib" "$long" >"$tmp/$n.log" 2>&1 </dev/null &
  pids+=($!)
  n=$((n + 1))
done
sleep 10 # every guest has filled its memory
"$tmp/hog" "${HOG_MIB:-8192}" "$long" "${LEAST_DISK_GB:-20}" &
hog=$!
while kill -0 "$hog" 2>/dev/null; do
  sleep 5
  echo "level $(sysctl -n kern.memorystatus_vm_pressure_level), swap $(sysctl -n vm.swapusage | awk '{print $6}')," \
    "disk $(df -g /System/Volumes/VM | awk 'NR == 2 {print $4}') GB free, compressed" \
    "$(for p in "${pids[@]}"; do top -l 1 -pid "$p" -stats cmprs | tail -1; done | tr -s '\n ' ' ')"
done
rc=0
for i in "${!pids[@]}"; do
  code=0
  wait "${pids[$i]}" || code=$?
  echo "== $i: exit $code"
  grep BAD "$tmp/$i.log" || true
  grep round "$tmp/$i.log" | tail -1 || true
  [[ $code == 0 ]] || { rc=1; tail -3 "$tmp/$i.log"; }
done
exit "$rc"
