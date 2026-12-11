/*
 * Micro-PE: LoadLibraryExW on a `\\?\`-prefixed full path.
 *
 * Node's `dlopen` (libuv `uv_dlopen`) names every native addon as
 * `\\?\C:\...\addon.node` with LOAD_WITH_ALTERED_SEARCH_PATH. VSCodium's main
 * process exits during startup when that load fails, so the prefix must name
 * the same file as the plain path. The DLL is shlwapi.dll from the system
 * directory: every bottle has it, and nothing here loads it before this call.
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes:
 *   0 — ok
 *   1 — GetSystemDirectoryW failed or the path does not fit
 *   2 — the `\\?\` load failed
 *   3 — the plain-path load returned a different module
 *   4 — a missing DLL did not fail with ERROR_MOD_NOT_FOUND
 */

#include <windows.h>

static const WCHAR kName[] = L"\\shlwapi.dll";

/* `prefix` + system directory + `\shlwapi.dll` into `out`, without the CRT. */
static int system_dll_path(WCHAR *out, DWORD capacity, const WCHAR *prefix) {
    DWORD at = 0;
    DWORD len;
    DWORD i;

    while (prefix[at] != 0) {
        out[at] = prefix[at];
        at++;
    }
    len = GetSystemDirectoryW(out + at, capacity - at);
    if (len == 0 || len >= capacity - at) {
        return 0;
    }
    at += len;
    for (i = 0; kName[i] != 0; i++) {
        if (at + 1 >= capacity) {
            return 0;
        }
        out[at++] = kName[i];
    }
    out[at] = 0;
    return 1;
}

void entry(void) {
    WCHAR extended_path[MAX_PATH + 8];
    WCHAR plain_path[MAX_PATH + 8];
    HMODULE extended;
    HMODULE plain;

    if (!system_dll_path(extended_path, MAX_PATH + 8, L"\\\\?\\") ||
        !system_dll_path(plain_path, MAX_PATH + 8, L"")) {
        ExitProcess(1);
    }
    extended = LoadLibraryExW(extended_path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
    if (extended == NULL) {
        ExitProcess(2);
    }
    plain = LoadLibraryExW(plain_path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH);
    if (plain != extended) {
        ExitProcess(3);
    }

    /* the failure path still reports why: libuv prints "no error" for 0 */
    SetLastError(0);
    if (LoadLibraryExW(L"\\\\?\\C:\\nope\\missing.dll", NULL, LOAD_WITH_ALTERED_SEARCH_PATH) != NULL ||
        GetLastError() != ERROR_MOD_NOT_FOUND) {
        ExitProcess(4);
    }

    FreeLibrary(plain);
    FreeLibrary(extended);
    ExitProcess(0);
}
