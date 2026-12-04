/*
 * DLL test: a program without the C runtime loads a DLL that needs it, so the
 * runtime is mapped, bound and initialised by LoadLibrary.
 *
 * Exit codes:
 *   0 — ok
 *   1, 2 — the DLL's runtime calls failed (see dll.c)
 *   3 — LoadLibrary failed
 *   4 — GetProcAddress failed
 */

#include <windows.h>

typedef int (*run_fn)(void);

void entry(void) {
    HMODULE dll;
    run_fn run;

    dll = LoadLibraryA("dll_crt_funcs.dll");
    if (dll == NULL) {
        ExitProcess(3);
    }

    run = (run_fn)(void*)GetProcAddress(dll, "run");
    if (run == NULL) {
        ExitProcess(4);
    }

    ExitProcess((UINT)run());
}
