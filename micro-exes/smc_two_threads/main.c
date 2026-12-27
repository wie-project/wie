/*
 * Micro-PE: one thread rewrites a function while another keeps calling it.
 *
 * Freestanding PE64. The function is `mov eax, imm32; ret` in an RWX page. Each
 * round the writer patches the immediate twice — 0, a short varying pause, then
 * the round number — publishes the round and waits for the caller to see it.
 * The first store faults and makes the caller retranslate; the second lands on
 * the page that fault made writable. A caller still getting an old value once
 * the writer has gone quiet is a stale translation: the `vm` backend read the
 * bytes before it write-protected the page, so the second store neither
 * faulted nor dropped the unit (V8's JIT patching code under a running thread).
 *
 * Exit codes:
 *   0 — ok
 *   1 — VirtualAlloc or CreateThread failed
 *   2 — Wait failed
 *   3 — a published round kept returning another value: a stale translation
 *   4 — after the writer finished, the function did not return its last value
 */

#include <windows.h>

#ifndef ROUNDS
#define ROUNDS 5000
#endif
#define STALE_LIMIT 2000000

typedef int (*value_fn)(void);

static volatile unsigned char *g_code;
static volatile LONG g_published = 0;
static volatile LONG g_seen = 0;
static volatile LONG g_done = 0;

static DWORD WINAPI writer(LPVOID param) {
    LONG n;
    (void)param;
    for (n = 1; n <= ROUNDS; n++) {
        int spin;
        *(volatile LONG *)(g_code + 1) = 0;
        for (spin = 0; spin < (n & 255); spin++) {
            __asm__ volatile("pause");
        }
        *(volatile LONG *)(g_code + 1) = n;
        g_published = n;
        while (g_seen != n && !g_done) {
            __asm__ volatile("pause");
        }
    }
    g_done = 1;
    return 0;
}

static int call_code(void) {
    return ((value_fn)(void *)g_code)();
}

/* On a worker, not the primary: the primary would spend the whole run in guest
 * code without one API call, and the runtime stops a primary that does that. */
static DWORD WINAPI reader(LPVOID param) {
    int stale = 0;
    (void)param;
    while (!g_done) {
        /* Called every pass, mid-patch included: those calls are the ones that
         * retranslate while the writer's second store is on its way. Only a
         * round published and not yet seen is judged, because until the caller
         * acknowledges it the writer leaves the bytes alone. */
        LONG round = g_published;
        int value = call_code();
        if (round == g_seen) {
            continue;
        }
        if (value == round) {
            stale = 0;
            g_seen = round;
        } else if (++stale >= STALE_LIMIT) {
            g_done = 1;
            return 3;
        }
    }
    return call_code() == ROUNDS ? 0 : 4;
}

void entry(void) {
    HANDLE threads[2];
    DWORD code;

    g_code = VirtualAlloc(NULL, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    if (g_code == NULL) {
        ExitProcess(1);
    }
    g_code[0] = 0xb8; /* mov eax, imm32 */
    *(volatile LONG *)(g_code + 1) = 0;
    g_code[5] = 0xc3; /* ret */

    threads[0] = CreateThread(NULL, 0, writer, NULL, 0, NULL);
    threads[1] = CreateThread(NULL, 0, reader, NULL, 0, NULL);
    if (threads[0] == NULL || threads[1] == NULL) {
        ExitProcess(1);
    }
    if (WaitForMultipleObjects(2, threads, TRUE, INFINITE) != WAIT_OBJECT_0) {
        ExitProcess(2);
    }
    if (!GetExitCodeThread(threads[1], &code)) {
        ExitProcess(2);
    }
    ExitProcess(code);
}
