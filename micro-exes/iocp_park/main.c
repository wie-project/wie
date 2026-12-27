/*
 * Micro-PE sync: a worker parked in GetQueuedCompletionStatus(INFINITE) is
 * woken by a PostQueuedCompletionStatus from another thread.
 *
 * The worker blocks on the port BEFORE the packet exists, so the post has to
 * wake a park that is already in place — the runtime must block it on the
 * port's wake queue, not retry the handler on a timer. A lost wake shows up as
 * the handshake timeout below, never as a hang.
 *
 * Exit codes:
 *   0 — ok
 *   1 — CreateIoCompletionPort failed
 *   2 — CreateEvent failed
 *   3 — CreateThread failed
 *   4 — PostQueuedCompletionStatus failed
 *   5 — the parked worker was never woken (handshake timeout)
 *   6 — the worker's GetQueuedCompletionStatus failed
 *   7 — the packet the worker dequeued is not the one that was posted
 *   8 — the worker thread did not exit
 */

#include <windows.h>

static HANDLE g_port;
static HANDLE g_done;
static volatile LONG g_worker_status = -1;
static volatile LONG g_bytes = -1;
static volatile LONG g_key = -1;

static DWORD WINAPI worker(LPVOID param) {
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *overlapped = NULL;
    (void)param;

    if (!GetQueuedCompletionStatus(g_port, &bytes, &key, &overlapped, INFINITE)) {
        g_worker_status = 6;
    } else {
        g_bytes = (LONG)bytes;
        g_key = (LONG)key;
        g_worker_status = 0;
    }
    SetEvent(g_done);
    ExitThread(0);
    return 0;
}

void entry(void) {
    HANDLE thread;
    DWORD wait;

    g_port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 1);
    if (g_port == NULL || g_port == INVALID_HANDLE_VALUE) {
        ExitProcess(1);
    }
    g_done = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (g_done == NULL) {
        ExitProcess(2);
    }
    thread = CreateThread(NULL, 0, worker, NULL, 0, NULL);
    if (thread == NULL || thread == INVALID_HANDLE_VALUE) {
        ExitProcess(3);
    }

    /* Long enough that the worker is already parked when the packet lands:
       posting after it blocks is the point of the test. */
    Sleep(100);

    if (!PostQueuedCompletionStatus(g_port, 7, 0x1234, NULL)) {
        ExitProcess(4);
    }

    /* A worker whose wake was lost never sets the event; cap the wait so the
       run fails instead of hanging. */
    wait = WaitForSingleObject(g_done, 5000);
    if (wait != WAIT_OBJECT_0) {
        ExitProcess(5);
    }
    if (g_worker_status != 0) {
        ExitProcess(6);
    }
    if (g_bytes != 7 || g_key != 0x1234) {
        ExitProcess(7);
    }

    wait = WaitForSingleObject(thread, 5000);
    if (wait != WAIT_OBJECT_0) {
        ExitProcess(8);
    }
    CloseHandle(thread);
    CloseHandle(g_done);
    CloseHandle(g_port);
    ExitProcess(0);
}
