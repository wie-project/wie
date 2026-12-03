/*
 * Micro-PE: LOCK CMPXCHG16B, single-threaded semantics then three threads at once.
 * Freestanding PE64.
 *
 * CMPXCHG16B compares RDX:RAX with the 16-byte operand. On a match it stores
 * RCX:RBX and sets ZF; otherwise it loads the operand into RDX:RAX and clears ZF.
 * It changes no other flag and, on success, leaves RAX and RDX alone.
 *
 * Exit codes:
 *   0 — everything holds
 *   1 — a successful exchange stored the wrong value or disturbed RAX:RDX
 *   2 — a failed exchange did not load the operand, or wrote it
 *   3 — ZF wrong, or a flag other than ZF changed
 *   4 — a lost update in the contended counter
 *   5 — a torn 16-byte snapshot (hi != 3 * lo)
 *   6 — a thread was not created
 */
#include <windows.h>

#define THREADS 3
#define ROUNDS 100000

typedef struct { unsigned long long lo, hi; } u128 __attribute__((aligned(16)));

static u128 g_cell;
static volatile LONG g_torn;

/* Returns ZF; on failure *exp becomes the operand. CF is forced on beforehand and
 * must still be on afterwards: only ZF may change. */
static inline int cas128(u128 *p, u128 *exp, unsigned long long nlo, unsigned long long nhi,
                         int *cf_after) {
    unsigned char zf, cf;
    __asm__ volatile("stc\n\t"
                     "lock cmpxchg16b %[m]\n\t"
                     "setz %[zf]\n\t"
                     "setc %[cf]"
                     : [m] "+m"(*p), "+a"(exp->lo), "+d"(exp->hi), [zf] "=q"(zf), [cf] "=q"(cf)
                     : "b"(nlo), "c"(nhi)
                     : "cc", "memory");
    *cf_after = cf;
    return zf;
}

static DWORD WINAPI worker(LPVOID arg) {
    int reader = (int)(ULONG_PTR)arg == 0;
    for (int i = 0; i < ROUNDS; i++) {
        u128 seen = { 0, 0 };
        int cf;
        /* A compare against {0,0} loads the cell atomically whether it matches or not. */
        cas128(&g_cell, &seen, 0, 0, &cf);
        if (seen.hi != 3 * seen.lo) InterlockedIncrement(&g_torn);
        if (reader) continue;
        for (;;) {
            u128 want = seen;
            if (cas128(&g_cell, &want, seen.lo + 1, seen.hi + 3, &cf)) break;
            seen = want;
        }
    }
    return 0;
}

void entry(void) {
    u128 cell = { 0x1111, 0x2222 };
    u128 exp;
    int cf;

    /* Success: operand matches RDX:RAX. */
    exp.lo = 0x1111; exp.hi = 0x2222;
    int zf = cas128(&cell, &exp, 0xAAAA, 0xBBBB, &cf);
    if (cell.lo != 0xAAAA || cell.hi != 0xBBBB) ExitProcess(1);
    if (exp.lo != 0x1111 || exp.hi != 0x2222) ExitProcess(1);
    if (!zf || !cf) ExitProcess(3);

    /* Failure by the low half, then by the high half: either mismatch must fail. */
    exp.lo = 0x1112; exp.hi = 0xBBBB;
    zf = cas128(&cell, &exp, 1, 2, &cf);
    if (cell.lo != 0xAAAA || cell.hi != 0xBBBB) ExitProcess(2);
    if (exp.lo != 0xAAAA || exp.hi != 0xBBBB) ExitProcess(2);
    if (zf || !cf) ExitProcess(3);

    exp.lo = 0xAAAA; exp.hi = 0xBBBC;
    zf = cas128(&cell, &exp, 1, 2, &cf);
    if (cell.lo != 0xAAAA || cell.hi != 0xBBBB) ExitProcess(2);
    if (exp.lo != 0xAAAA || exp.hi != 0xBBBB) ExitProcess(2);
    if (zf || !cf) ExitProcess(3);

    HANDLE threads[THREADS];
    for (int i = 0; i < THREADS; i++) {
        threads[i] = CreateThread(0, 0, worker, (LPVOID)(ULONG_PTR)i, 0, 0);
        if (!threads[i]) ExitProcess(6);
    }
    for (int i = 0; i < THREADS; i++) WaitForSingleObject(threads[i], INFINITE);

    /* Thread 0 only reads; threads 1 and 2 add. */
    const unsigned long long total = (THREADS - 1) * (unsigned long long)ROUNDS;
    if (g_cell.lo != total || g_cell.hi != 3 * total) ExitProcess(4);
    if (g_torn) ExitProcess(5);
    ExitProcess(0);
}
