/*
 * Micro-PE: the Interlocked* *API* racing inline locked instructions.
 *
 * Freestanding PE64. One thread calls InterlockedIncrement / ...Increment64
 * through GetProcAddress, so each call is a host handler, while two workers
 * increment the same words with inline `lock` instructions. The API caller is
 * a worker, not the primary, so its calls stay off the run's host-API cap. A host handler that
 * updates the word with a read followed by a write loses the workers' updates
 * that land in between, and the totals come up short.
 *
 * The 32-bit counter shares its aligned 8-byte word with a neighbour only the
 * workers touch, so a host update of the counter must also leave the other half
 * exactly as the workers left it.
 *
 * Exit codes:
 *   0 — every total is exact
 *   1 — CreateThread failed
 *   2 — Wait failed
 *   3 — 32-bit counter lost an update
 *   4 — the neighbour half of the 32-bit counter's word lost an update
 *   5 — 64-bit counter lost an update
 *   6 — GetProcAddress failed
 */

#include <windows.h>

#define WORKERS 2
#define API_ROUNDS 8000

typedef LONG(WINAPI *PFN_Inc)(LONG volatile *);
typedef LONGLONG(WINAPI *PFN_Inc64)(LONGLONG volatile *);

/* counter in one half of an aligned 8-byte word, neighbour in the other */
static volatile LONG g_pair[2] __attribute__((aligned(8)));
static volatile LONGLONG g_wide __attribute__((aligned(8)));
static volatile LONG g_stop = 0;
static LONGLONG g_done[WORKERS];
static PFN_Inc g_inc;
static PFN_Inc64 g_inc64;

static DWORD WINAPI worker(LPVOID param) {
    LONGLONG n = 0;
    while (!g_stop) {
        __atomic_fetch_add(&g_pair[0], 1, __ATOMIC_SEQ_CST);
        __atomic_fetch_add(&g_pair[1], 1, __ATOMIC_SEQ_CST);
        __atomic_fetch_add(&g_wide, 1, __ATOMIC_SEQ_CST);
        n++;
    }
    g_done[(ULONG_PTR)param] = n;
    return 0;
}

static DWORD WINAPI api_caller(LPVOID param) {
    int i;
    (void)param;
    for (i = 0; i < API_ROUNDS; i++) {
        g_inc(&g_pair[0]);
        g_inc64(&g_wide);
    }
    g_stop = 1;
    return 0;
}

void entry(void) {
    HANDLE threads[WORKERS + 1];
    HMODULE k = GetModuleHandleA("KERNEL32.dll");
    g_inc = (PFN_Inc)GetProcAddress(k, "InterlockedIncrement");
    g_inc64 = (PFN_Inc64)GetProcAddress(k, "InterlockedIncrement64");
    /* 64-bit: the workers spin for as long as the host calls take */
    LONGLONG worker_total = 0;
    int i;

    if (g_inc == NULL || g_inc64 == NULL) {
        ExitProcess(6);
    }
    for (i = 0; i < WORKERS; i++) {
        threads[i] = CreateThread(NULL, 0, worker, (LPVOID)(ULONG_PTR)i, 0, NULL);
        if (threads[i] == NULL || threads[i] == INVALID_HANDLE_VALUE) {
            ExitProcess(1);
        }
    }
    threads[WORKERS] = CreateThread(NULL, 0, api_caller, NULL, 0, NULL);
    if (threads[WORKERS] == NULL || threads[WORKERS] == INVALID_HANDLE_VALUE) {
        ExitProcess(1);
    }
    for (i = 0; i <= WORKERS; i++) {
        if (WaitForSingleObject(threads[i], INFINITE) != WAIT_OBJECT_0) {
            ExitProcess(2);
        }
        CloseHandle(threads[i]);
    }
    for (i = 0; i < WORKERS; i++) {
        worker_total += g_done[i];
    }

    if (g_pair[0] != (LONG)(API_ROUNDS + worker_total)) {
        ExitProcess(3);
    }
    if (g_pair[1] != (LONG)worker_total) {
        ExitProcess(4);
    }
    if (g_wide != API_ROUNDS + worker_total) {
        ExitProcess(5);
    }
    ExitProcess(0);
}
