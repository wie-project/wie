#!/usr/bin/env python3
"""Preflight analyzer for Wine PE modules before adding them to WIE.

Inspects a directory of x86_64-windows PE modules (`.dll`, `.drv`, `.cpl`,
`.ocx`, `.acm`, `.ax`, `.tlb`, `.exe`) using x86_64-w64-mingw32-objdump:
  1. Classifies each module as pure-PE vs unixlib-backed (references
     __wine_unix_call_dispatcher / __wine_unix_call_funcs).
  2. Computes the import closure against the directory and WIE's host builtins.
  3. Lists every host-floor (kernel32/kernelbase/ntdll/advapi32/user32/gdi32/
     winmm/ws2_32/...) function imported by the set, for diffing against WIE.

Usage:
  ./scripts/wine-dll-preflight.py [dir] [--filter dll1,dll2,...] [--exports]
"""

import argparse
import collections
import glob
import os
import re
import subprocess
import sys

HOST_BUILTINS = {
    "kernel32.dll",
    "kernelbase.dll",
    "ntdll.dll",
    "advapi32.dll",
    "user32.dll",
    "gdi32.dll",
    "winmm.dll",
    "ws2_32.dll",
    "wininet.dll",
    "winhttp.dll",
    "imm32.dll",
    "dinput8.dll",
    "cfgmgr32.dll",
    "d3d9.dll",
    "opengl32.dll",
    "iphlpapi.dll",
    "nsi.dll",
    "icmp.dll",
    "dnsapi.dll",
    "secur32.dll",
    "sspicli.dll",
    "schannel.dll",
    "netapi32.dll",
    "winspool.drv",
    "mmdevapi.dll",
    "audioses.dll",
    "avrt.dll",
    "dsound.dll",
    "wlanapi.dll",
    "bluetoothapis.dll",
    "winscard.dll",
    "odbc32.dll",
    "ctapi32.dll",
    "dxcore.dll",
    "msv1_0.dll",
    "kerberos.dll",
    "qcap.dll",
    "graphicscapture.dll",
    "localspl.dll",
    "wpcap.dll",
    "dcomp.dll",
    "opencl.dll",
    "d3dcompiler_47.dll",
}

UNIXLIB_MARKERS = (
    b"__wine_unix_call_dispatcher",
    b"__wine_unix_call_funcs",
)

# The suffixes Wine installs as PE modules. Not every one is a `.dll`: the ACM
# codecs and DirectShow filters keep the extension their import table uses, and
# the loader hands them back by that name.
PE_EXTENSIONS = ("dll", "drv", "cpl", "ocx", "acm", "ax", "tlb", "exe")

# One import line of `objdump -p` (binutils 2.47):
#   \t000245d0 <none>  00cc  DisableThreadLibraryCalls
# vma, ordinal-or-<none>, hint, name. Ordinal-only imports read `<none>` where
# the name goes.
IMPORT_LINE = re.compile(r"^\s+[0-9a-fA-F]+\s+(?:<none>|[0-9a-fA-F]+)\s+[0-9a-fA-F]+\s+(\S+)\s*$")


def has_unixlib(path: str) -> bool:
    with open(path, "rb") as f:
        data = f.read()
    return any(marker in data for marker in UNIXLIB_MARKERS)


def parse_imports(path: str) -> dict[str, list[str]]:
    out = subprocess.check_output(
        ["x86_64-w64-mingw32-objdump", "-p", path],
        text=True,
        errors="ignore",
    )
    imports: dict[str, list[str]] = collections.defaultdict(list)
    cur_dll = None
    in_import_table = False
    for line in out.splitlines():
        if "The Import Tables" in line:
            in_import_table = True
            continue
        if in_import_table and line.startswith("The ") and "Table" in line:
            in_import_table = False
            cur_dll = None
            continue
        if not in_import_table:
            continue
        m_dll = re.search(r"DLL Name:\s+(\S+)", line)
        if m_dll:
            cur_dll = m_dll.group(1).lower()
            imports.setdefault(cur_dll, [])
            continue
        if cur_dll is not None:
            m_fn = IMPORT_LINE.match(line)
            if m_fn:
                fn = m_fn.group(1)
                if fn != "<none>":
                    imports[cur_dll].append(fn)
    return imports


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("dir", nargs="?", default="guest-dlls/wine")
    parser.add_argument("--filter", help="Comma-separated list of module basenames to inspect")
    parser.add_argument("--exports", action="store_true", help="Print host-floor imported symbols")
    args = parser.parse_args()

    paths = sorted(
        path
        for ext in PE_EXTENSIONS
        for path in glob.glob(os.path.join(args.dir, f"*.{ext}"))
    )
    if not paths:
        print(f"No PE modules found in {args.dir}", file=sys.stderr)
        return 1

    all_present = {os.path.basename(p).lower() for p in paths}
    if args.filter:
        wanted = {x.strip().lower() for x in args.filter.split(",") if x.strip()}
        paths = [p for p in paths if os.path.basename(p).lower() in wanted]

    unixlib_dlls = []
    pure_dlls = []
    missing_deps: dict[str, set[str]] = collections.defaultdict(set)
    host_symbols: dict[str, set[str]] = collections.defaultdict(set)

    for path in paths:
        name = os.path.basename(path).lower()
        if has_unixlib(path):
            unixlib_dlls.append(name)
        else:
            pure_dlls.append(name)
        imps = parse_imports(path)
        for dep, fns in imps.items():
            if dep in HOST_BUILTINS or dep.startswith(("api-ms-win-", "ext-ms-win-")):
                host_symbols[dep].update(fns)
            elif dep not in all_present:
                missing_deps[dep].add(name)

    print(f"Inspected {len(paths)} PE modules in {args.dir}:")
    print(f"  Pure-PE:        {len(pure_dlls)}")
    print(f"  Unixlib-backed: {len(unixlib_dlls)}")
    if unixlib_dlls:
        print("  Unixlib DLLs:   " + ", ".join(unixlib_dlls))
    if missing_deps:
        print("\nMissing non-host DLL dependencies:")
        for dep in sorted(missing_deps):
            print(f"  {dep:28} <- {', '.join(sorted(missing_deps[dep]))}")
    else:
        print("\nAll non-host DLL dependencies are satisfied.")

    if args.exports:
        print("\nHost-floor imported symbols:")
        for dep in sorted(host_symbols):
            print(f"  [{dep}] ({len(host_symbols[dep])} symbols)")
            for fn in sorted(host_symbols[dep]):
                print(f"    {fn}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
