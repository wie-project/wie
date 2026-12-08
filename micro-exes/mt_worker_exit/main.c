/*
 * Micro-PE: a worker ends the process while the main thread waits for it to.
 *
 * Freestanding PE64, built twice: the main thread sleeps forever, or with
 * -DWAITS waits on the worker. The process must end, with the code the worker
 * passed to ExitProcess (0 here, so any other code is a failure).
 */

#include <windows.h>

static DWORD WINAPI ends_process(LPVOID parameter) {
    (void)parameter;
    Sleep(50);
    ExitProcess(0);
    return 0;
}

void entry(void) {
    HANDLE worker = CreateThread(NULL, 0, ends_process, NULL, 0, NULL);

    if (worker == NULL) {
        ExitProcess(2);
    }
#ifdef WAITS
    WaitForSingleObject(worker, INFINITE);
#else
    Sleep(INFINITE);
#endif
    ExitProcess(3);
}
