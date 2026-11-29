/*
 * Micro-PE: locked instructions from three threads at once. Freestanding PE64.
 *
 * A translator that drops the LOCK prefix, or xchg's implicit one, loses
 * updates here; a single-threaded differential test cannot see that.
 *
 * Exit codes:
 *   0 — every count is exact
 *   1 — lock inc / dec / add / adc
 *   2 — lock cmpxchg
 *   3 — lock xadd
 *   4 — the xchg spinlock let two threads in
 *   5 — a locked operand that is not naturally aligned
 *   6 — a thread was not created
 */
#include <windows.h>

#define THREADS 3
#define ROUNDS 200000

static volatile LONG g_inc, g_cas, g_xadd, g_spin, g_guarded;
static volatile LONGLONG g_add;
/* Straddles a 16-byte boundary: x86 allows it, one ARM64 atomic does not. */
static volatile char g_raw[32] __attribute__((aligned(16)));
#define G_SPLIT (*(volatile LONG *)(g_raw + 14))

static DWORD WINAPI worker(LPVOID unused) {
    (void)unused;
    for (int i = 0; i < ROUNDS; i++) {
        LONG old, seen, one = 1;
        __asm__ volatile("lock incl %0\n\tlock incl %0\n\tlock decl %0" : "+m"(g_inc));
        /* A carry out of the low half, into the high one. */
        __asm__ volatile("lock addq %1, %0" : "+m"(g_add) : "r"(0x80000000ull));
        do {
            old = g_cas;
            __asm__ volatile("lock cmpxchgl %2, %1"
                             : "=a"(seen), "+m"(g_cas)
                             : "r"(old + 1), "0"(old));
        } while (seen != old);
        __asm__ volatile("lock xaddl %0, %1" : "+r"(one), "+m"(g_xadd));
        do {
            one = 1;
            __asm__ volatile("xchgl %0, %1" : "+r"(one), "+m"(g_spin));
        } while (one);
        g_guarded++;
        __asm__ volatile("" ::: "memory");
        g_spin = 0;
        if (i % 64 == 0) {
            __asm__ volatile("lock incl %0" : "+m"(G_SPLIT));
        }
    }
    return 0;
}

void entry(void) {
    HANDLE threads[THREADS];
    for (int i = 0; i < THREADS; i++) {
        threads[i] = CreateThread(0, 0, worker, 0, 0, 0);
        if (!threads[i]) ExitProcess(6);
    }
    for (int i = 0; i < THREADS; i++) WaitForSingleObject(threads[i], INFINITE);

    const LONG total = THREADS * ROUNDS;
    if (g_inc != total || g_add != (LONGLONG)total * 0x80000000ll) ExitProcess(1);
    if (g_cas != total) ExitProcess(2);
    if (g_xadd != total) ExitProcess(3);
    if (g_guarded != total) ExitProcess(4);
    if (G_SPLIT != THREADS * ((ROUNDS + 63) / 64)) ExitProcess(5);
    ExitProcess(0);
}
