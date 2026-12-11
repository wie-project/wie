/*
 * Micro-PE: GetProcAddress on the main executable's own exports.
 *
 * Node addons delay-load `node.exe`; their hook hands back
 * GetModuleHandle(NULL) and resolves each `napi_*` with GetProcAddress on it,
 * so an exe's export table must answer like a DLL's. A miss there surfaces as
 * the delay-load exception 0xC06D007F and ends VSCodium's main process.
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes:
 *   0 — ok
 *   1 — a by-name lookup of an exported function failed or pointed elsewhere
 *   2 — the second export (binary-search order) failed or pointed elsewhere
 *   3 — calling the resolved export returned the wrong value
 *   4 — a name the exe does not export resolved, or the error was not 127
 */

#include <windows.h>

__declspec(dllexport) int wie_exe_export_alpha(int x) { return x + 1; }
__declspec(dllexport) int wie_exe_export_zulu(int x) { return x * 3; }

typedef int (*unary_fn)(int);

static int run(void) {
    HMODULE self = GetModuleHandleA(NULL);
    FARPROC alpha = GetProcAddress(self, "wie_exe_export_alpha");
    FARPROC zulu = GetProcAddress(self, "wie_exe_export_zulu");

    if (alpha != (FARPROC)wie_exe_export_alpha) return 1;
    if (zulu != (FARPROC)wie_exe_export_zulu) return 2;
    if (((unary_fn)zulu)(((unary_fn)alpha)(4)) != 15) return 3;

    SetLastError(0);
    if (GetProcAddress(self, "wie_exe_export_missing") != NULL) return 4;
    if (GetLastError() != ERROR_PROC_NOT_FOUND) return 4;
    return 0;
}

void entry(void) { ExitProcess((UINT)run()); }
