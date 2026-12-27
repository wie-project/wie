/*
 * Micro-PE: a WORKER thread terminates the process it belongs to.
 *
 * `TerminateProcess(GetCurrentProcess(), code)` is how Chromium and everything
 * derived from it commits suicide (`Process::TerminateCurrentProcessImmediately`),
 * and on Windows the call does not return: the process is gone before the next
 * instruction. WIE used to set `process_dying` and return into the guest, which
 * then executed the `int3` the caller left behind as a backstop — a deliberate
 * exit reported as `[FAULT] exc=0x80000003` plus "unhandled exception", and a
 * parent that saw a crashed child instead of the code it was handed.
 *
 * Exit codes:
 *   7 — the code the worker asked for (the only pass)
 *   1 — CreateThread failed
 *   2 — the primary ran again after the worker's terminate (the call returned)
 */

#include <windows.h>

static DWORD WINAPI worker(LPVOID param) {
    (void)param;
    /* Must never return. The `return 0` below is dead code on Windows and is
     * exactly what a returning handler would let the guest reach. */
    TerminateProcess(GetCurrentProcess(), 7);
    return 0;
}

void entry(void) {
    HANDLE h;
    DWORD tid = 0;

    h = CreateThread(NULL, 0, worker, NULL, 0, &tid);
    if (h == NULL || h == INVALID_HANDLE_VALUE) {
        ExitProcess(1);
    }
    /* The process is gone by now. A bounded wait keeps a returning handler
     * from hanging the suite: the primary exits 2 so the failure is visible. */
    WaitForSingleObject(h, 5000);
    ExitProcess(2);
}
