/*
 * Micro-PE: one SRWLOCK contended by four guest threads.
 *
 * Freestanding PE64. Each thread takes the lock exclusively — on even rounds
 * through TryAcquireSRWLockExclusive (the runtime's detached fast path), on odd
 * rounds and lost tries through AcquireSRWLockExclusive (the handler, which
 * parks) — and inside it
 * checks a plain "someone is inside" flag. Two threads inside at once is the
 * bug: the host updated the lock word with a read followed by a write, so two
 * threads could both see it free and both take it.
 *
 * Exit codes:
 *   0 — ok
 *   1 — CreateThread failed
 *   2 — Wait failed
 *   3 — two threads held the lock at once
 *   4 — counter mismatch (a lost update under the lock)
 */

#include <windows.h>

#define THREADS 4
#define ROUNDS 6000

static SRWLOCK g_lock = SRWLOCK_INIT;
static volatile LONG g_inside = 0;
static volatile LONG g_overlap = 0;
static volatile LONG g_count = 0;

static void critical(void) {
    LONG seen;
    int spin;
    if (g_inside != 0) {
        g_overlap = 1;
    }
    g_inside = 1;
    /* Read, pause, write back: a second owner in here loses an increment. */
    seen = g_count;
    for (spin = 0; spin < 16; spin++) {
        __asm__ volatile("pause");
    }
    g_count = seen + 1;
    g_inside = 0;
}

static DWORD WINAPI worker(LPVOID param) {
    int round;
    (void)param;
    for (round = 0; round < ROUNDS; round++) {
        /* Every host stop counts against the run's API budget, so a lost try
         * falls through to the parking acquire instead of spinning. */
        if ((round & 1) || !TryAcquireSRWLockExclusive(&g_lock)) {
            AcquireSRWLockExclusive(&g_lock);
        }
        critical();
        ReleaseSRWLockExclusive(&g_lock);
    }
    return 0;
}

void entry(void) {
    HANDLE threads[THREADS];
    int i;

    /* Workers only: the primary's own API calls count against the run's
     * host-API cap, a worker's do not. */
    for (i = 0; i < THREADS; i++) {
        threads[i] = CreateThread(NULL, 0, worker, NULL, 0, NULL);
        if (threads[i] == NULL || threads[i] == INVALID_HANDLE_VALUE) {
            ExitProcess(1);
        }
    }
    for (i = 0; i < THREADS; i++) {
        if (WaitForSingleObject(threads[i], INFINITE) != WAIT_OBJECT_0) {
            ExitProcess(2);
        }
        CloseHandle(threads[i]);
    }

    if (g_overlap != 0) {
        ExitProcess(3);
    }
    if (g_count != (LONG)(THREADS * ROUNDS)) {
        ExitProcess(4);
    }
    ExitProcess(0);
}
