#!/usr/bin/env python3
"""Throughput of the same fixed guest work on both engines, timed on the host.

The guest's own clock is not usable for this: it only advances at host-API
stops, so a kernel that never calls the host measures 0.00 on the VM and its
real time under iced (`docs/architecture/redesign-plan.md` §12). What is
compared here is therefore host wall time around `wie run`, and the *work* is
pinned by the checksum the guest prints: a `DIFF` row means the two arms did
different work and the timings mean nothing.

    scripts/throughput.py [rounds]        (default 3)

Needs `x86_64-w64-mingw32-gcc` and Rosetta-free: it only runs WIE.
"""

import os
import pathlib
import subprocess
import sys
import tempfile
import time

REPO = pathlib.Path(__file__).resolve().parent.parent
WIE = REPO / "target/release/wie"
KERNELS = ["alu", "sib", "fib", "indirect", "branch", "fp", "bytes", "chase"]
ENTITLEMENTS = REPO / "tools/hv-probe/hypervisor.plist"


def build(out: pathlib.Path) -> None:
    subprocess.run(
        ["cargo", "build", "-q", "--release", "-p", "wie-cli"], cwd=REPO, check=True
    )
    subprocess.run(
        ["codesign", "-f", "-s", "-", "--entitlements", str(ENTITLEMENTS), str(WIE)],
        capture_output=True,
    )
    src = REPO / "micro-exes/rosetta_bench"
    flags = [
        "-O2",
        "-fno-tree-vectorize",
        "-fno-jump-tables",
        "-fno-asynchronous-unwind-tables",
        "-fno-stack-protector",
    ]
    subprocess.run(
        ["x86_64-w64-mingw32-gcc", *flags, "-S", str(src / "kernels.c"),
         "-o", str(out / "kernels.s")],
        check=True,
    )
    subprocess.run(
        ["x86_64-w64-mingw32-gcc", "-c", str(out / "kernels.s"), "-o", str(out / "k_win.o")],
        check=True,
    )
    subprocess.run(
        ["x86_64-w64-mingw32-gcc", "-O2", str(src / "main.c"), str(out / "k_win.o"),
         "-o", str(out / "bench.exe")],
        check=True,
    )


def run(out: pathlib.Path, engine: str, kernel: str) -> tuple[float, list[list[str]]]:
    env = dict(os.environ, WIE_CPU=engine)
    started = time.perf_counter()
    done = subprocess.run(
        [
            str(WIE), "run", "--max-api", "5000000",
            "--root", str(out / "root"), "bench.exe", kernel,
        ],
        capture_output=True, env=env, cwd=out, timeout=900,
    )
    ms = (time.perf_counter() - started) * 1e3
    rows = [
        line.split()
        for line in done.stdout.decode(errors="replace").splitlines()
        if line.startswith(kernel + " ")
    ]
    return ms, rows


def main() -> int:
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 3
    with tempfile.TemporaryDirectory() as tmp:
        out = pathlib.Path(tmp)
        build(out)
        print(
            f"{'kernel':9}{'iced ms':>10}{'vm ms':>10}{'vm/iced':>9}"
            f"{'guest says iced/vm':>21}  work"
        )
        failures = 0
        for kernel in KERNELS:
            times: dict[str, list[float]] = {"iced": [], "vm": []}
            checks: dict[str, list[dict[str, str]]] = {"iced": [], "vm": []}
            guest: dict[str, list[str]] = {"iced": [], "vm": []}
            for engine in ("iced", "vm"):
                for _ in range(rounds):
                    ms, rows = run(out, engine, kernel)
                    times[engine].append(ms)
                    # name pass <guest clock> <checksum>; a kernel may not be
                    # idempotent (`sib` writes through its own inputs), so the
                    # checksums are compared per pass index.
                    checks[engine].append({row[1]: row[3] for row in rows})
                    guest[engine].append("/".join(row[2] for row in rows))
            iced, vm = min(times["iced"]), min(times["vm"])
            same = checks["iced"][0] == checks["vm"][0] and all(
                run_checks == checks[engine][0]
                for engine in ("iced", "vm")
                for run_checks in checks[engine]
            )
            failures += 0 if same else 1
            said = "/".join(guest[engine][0] for engine in ("iced", "vm"))
            print(
                f"{kernel:9}{iced:10.0f}{vm:10.0f}{vm / iced:8.2f}x{said:>21}  "
                f"{'same' if same else 'DIFF'}"
            )
        print(
            "guest says: the guest's own clock. The VM reads 0.00 — it only ticks on"
            " host-API stops —\nso the two timing columns are host wall time, and a DIFF"
            " row is a different workload."
        )
        return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
