#!/usr/bin/env bash
# Build, ad-hoc sign and run the VM translator harness (no developer account).
#   ./scripts/vm.sh check             translated code vs the iced interpreter
#   ./scripts/vm.sh compare [rounds]  VM vs Rosetta 2 on rosetta_bench kernels
# compare needs Rosetta, clang and x86_64-w64-mingw32-gcc.
set -euo pipefail
repo="$(cd "$(dirname "$0")/.." && pwd)"
src="$repo/micro-exes/rosetta_bench"
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT

cd "$repo"
cargo build -q --release -p wie-cpu --example vm
cp "$repo/target/release/examples/vm" "$out/vm"
codesign -f -s - --entitlements "$repo/tools/hv-probe/hypervisor.plist" "$out/vm" 2>/dev/null

case "${1:-}" in
check) "$out/vm" check ;;
compare)
    rounds="${2:-5}"
    # Same compiler flags as rosetta-compare.sh, so the machine code matches.
    x86_64-w64-mingw32-gcc -O2 -fno-tree-vectorize -fno-jump-tables \
        -fno-asynchronous-unwind-tables -fno-stack-protector -S "$src/kernels.c" -o "$out/kernels.s"
    python3 -I "$src/macho_asm.py" "$out/kernels.s" "$out/kernels_mac.s"
    x86_64-w64-mingw32-gcc -c "$out/kernels.s" -o "$out/k_win.o"
    x86_64-w64-mingw32-objcopy -O binary -j .text "$out/k_win.o" "$out/text.bin"
    clang -arch x86_64 -c "$out/kernels_mac.s" -o "$out/k_mac.o"
    clang -arch x86_64 -O2 "$src/main.c" "$out/k_mac.o" -o "$out/bench_mac"
    for kernel in alu sib fib; do
        offset="$(x86_64-w64-mingw32-nm "$out/k_win.o" | awk -v s="k_$kernel" '$3 == s { print $1 }')"
        for _ in $(seq 1 "$rounds"); do
            arch -x86_64 "$out/bench_mac" "$kernel" >>"$out/rosetta.txt"
            "$out/vm" bench "$out/text.bin" "$kernel" "$offset" >>"$out/vm.txt" 2>"$out/vm.err"
        done
        cat "$out/vm.err"
    done
    python3 -I - "$out/rosetta.txt" "$out/vm.txt" <<'PY'
import statistics, sys

def load(path):
    rows = {}
    for line in open(path):
        name, which, ms, result = line.split()
        rows.setdefault((name, which), []).append((float(ms), result))
    return rows

rosetta, vm = map(load, sys.argv[1:3])
print(f"{'kernel':7}{'pass':6}{'rosetta ms':>11}{'vm ms':>9}{'vm/ros':>8}{'vm min..max':>18} result")
for key, a in rosetta.items():
    b = vm[key]
    x, y = (statistics.median(ms for ms, _ in rows) for rows in (a, b))
    times = [ms for ms, _ in b]
    same = {r for _, r in a} == {r for _, r in b} and len({r for _, r in a}) == 1
    print(f"{key[0]:7}{key[1]:6}{x:11.2f}{y:9.2f}{y / x:7.2f}x{min(times):9.1f}..{max(times):<7.1f} "
          f"{'same' if same else 'DIFF'}")
PY
    ;;
*)
    echo "usage: $0 check | compare [rounds]" >&2
    exit 2
    ;;
esac
