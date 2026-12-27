/*
 * Micro-PE: ExitProcess while a worker spins in pure guest code.
 *
 * Freestanding PE64. The worker loops forever without an API call, so the only
 * way it learns the process is exiting is at a slice boundary. Before that
 * check existed the runtime joined it forever and the run hung instead of
 * exiting 0.
 *
 * Exit codes:
 *   0 — ok (the process exited)
 *   1 — CreateThread failed
 */

#include <windows.h>

static volatile LONG g_spinning = 0;
static volatile LONG g_never = 0;

static DWORD WINAPI spinner(LPVOID param) {
    (void)param;
    g_spinning = 1;
    while (!g_never) {
        __asm__ volatile("pause");
    }
    return 0;
}

void entry(void) {
    HANDLE thread = CreateThread(NULL, 0, spinner, NULL, 0, NULL);
    if (thread == NULL || thread == INVALID_HANDLE_VALUE) {
        ExitProcess(1);
    }
    while (!g_spinning) {
        __asm__ volatile("pause");
    }
    ExitProcess(0);
}
