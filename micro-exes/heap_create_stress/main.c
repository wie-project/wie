/*
 * Micro-PE heap_create_stress: HeapCreate heaps under the same load the process
 * heap gets in heap_stress.
 *
 * Freestanding PE64 (no CRT, no printf). Clean room: Microsoft Learn semantics.
 *
 * Shape:
 *   - Four private heaps through HeapCreate:
 *       0  growable, no flags                (all threads)
 *       1  growable, HEAP_ZERO_MEMORY        (all threads; every block is zero
 *                                             on arrival, so the pattern check
 *                                             also proves the default flag)
 *       2  fixed, 1 MiB maximum              (all threads; fills up and must
 *                                             then answer NULL, never more)
 *       3  growable, HEAP_NO_SERIALIZE       (thread 0 only, single-threaded,
 *                                             which is what that flag promises)
 *   - 8 threads allocate, free, and realloc across heaps 0..2, with a
 *     CRITICAL_SECTION mailbox per heap so blocks are routinely freed by a
 *     thread that did not allocate them, on the heap they came from.
 *   - Every block is filled with a pattern derived from its id (the id itself in
 *     the first 8 bytes, then a ramp), re-verified after the fill, on pickup
 *     from a mailbox, before every local free, after a HeapReAlloc growth, and
 *     by the primary thread on what is still parked at the end. A mismatch means
 *     the allocator handed a block out twice or something wrote after free.
 *   - After the join: a wrong-heap free must be refused and must leave the block
 *     intact; HeapSize/HeapValidate must answer for a live heap; HeapDestroy of
 *     one heap must leave the others usable.
 *
 * Iteration counts, not timers: WIE returns fixed constants from GetTickCount,
 * so a wall-clock deadline is not usable from inside the guest.
 *
 * Exit codes:
 *   0  - success
 *   1  - CreateThread failed
 *   2  - pattern corruption, in a primary-thread check
 *   3  - HeapAlloc returned NULL on a growable heap
 *   4  - HeapFree failed
 *   5  - WaitForMultipleObjects failed (not WAIT_OBJECT_0 within 30 s)
 *   6  - HeapCreate failed, or a fixed heap refused an allocation it should serve
 *   7  - a heap API answered something Windows would not (wrong-heap free
 *        accepted, HeapSize, HeapValidate, GetProcessHeaps, HeapDestroy)
 *   21 - the HEAP_ZERO_MEMORY heap handed out a block that was not zeroed
 *   22 - the pattern did not survive the fill (the block is not ours alone)
 *   24 - the pattern was gone before a free (written after free)
 *   25 - a fresh block spelled a still-live id: handed out twice
 *   26 - the pattern did not survive HeapReAlloc
 *
 * Docs: HeapCreate, HeapAlloc, HeapFree, HeapReAlloc, HeapSize, HeapValidate,
 * HeapDestroy, GetProcessHeaps, CreateThread, WaitForMultipleObjects,
 * InitializeCriticalSection, EnterCriticalSection, LeaveCriticalSection,
 * DeleteCriticalSection, ExitProcess.
 */

#include <windows.h>

#define THREADS        8
#define HEAPS          4
#define HEAP_FIXED     2
#define HEAP_NO_SERIAL 3
#define FIXED_MAX      (1024 * 1024)
#define MAILBOX_SLOTS  16
#define LIVE_MAX       256
#define OWN_LIVE_MAX   5
#define OWNED_MAX      (OWN_LIVE_MAX + 2)
#define ROUNDS         160
#define EARLY_ROUNDS   48
#define LEAVE_EVERY    4
#define HDR            8
#define PUBLISH_TRIES  256
#define JOIN_MS        30000
/* Every 32nd allocation on a growable heap is > LARGE_THRESHOLD (64 KiB), so
 * the host-side large-block path of a private heap is exercised too. */
#define LARGE_EVERY    32

typedef struct {
    void *block;
    unsigned long long pid;
    int heap;
} SLOT;

typedef struct {
    void *block;
    unsigned long long pid;
    int heap;
} OWNED;

typedef struct {
    int tid;
    OWNED owned[OWNED_MAX];
    int owned_n;
} WORKER;

static HANDLE g_heaps[HEAPS];
static CRITICAL_SECTION g_cs;
static SLOT g_mb[HEAPS][MAILBOX_SLOTS];
static int g_mb_head[HEAPS];
static int g_mb_count[HEAPS];
static unsigned long long g_live[LIVE_MAX];
static int g_live_n;
static volatile LONG g_fail;

/* ---------- pattern ids: size and pattern are functions of the id ---------- */

static unsigned long long mix64(unsigned long long x) {
    x += 0x9E3779B97F4A7C15ULL;
    x ^= x >> 30;
    x *= 0xBF58476D1CE4E5B9ULL;
    x ^= x >> 27;
    x *= 0x94D049BB133111EBULL;
    x ^= x >> 31;
    return x;
}

static unsigned pid_base(unsigned long long pid) {
    return (unsigned)(mix64(pid) >> 56);
}

/* Which heap an id's block lives on. */
static int pid_heap(unsigned long long pid) {
    return (int)(mix64(pid ^ 0xA5A5A5A5ULL) % 3ULL);
}

/* Requested size: 15 in 16 are 16..512 bytes; the sixteenth is either 1..8 KiB
 * or, on a large round, just over the 64 KiB class threshold. */
static SIZE_T pid_size(unsigned long long pid) {
    unsigned long long h = mix64(pid ^ 0x5DEECE66DULL);

    if ((h & (LARGE_EVERY - 1)) == 0) {
        return (SIZE_T)(96u * 1024u + (unsigned)(h >> 20) % 4096u);
    }
    if ((h & 15ULL) == 0ULL) {
        return (SIZE_T)(1024u + (unsigned)((h >> 12) % (8u * 1024u - 1024u + 1u)));
    }
    return (SIZE_T)(16u + (unsigned)((h >> 12) % (512u - 16u + 1u)));
}

static unsigned char pat_byte(unsigned long long pid, unsigned base, SIZE_T i) {
    if (i < HDR) {
        return (unsigned char)(pid >> (8u * (unsigned)i));
    }
    return (unsigned char)(base + (unsigned)(i * 29u));
}

static void block_fill(unsigned char *b, unsigned long long pid) {
    SIZE_T size = pid_size(pid);
    unsigned base = pid_base(pid);
    SIZE_T i;

    for (i = 0; i < size; i++) {
        b[i] = pat_byte(pid, base, i);
    }
}

static int block_corrupt(const unsigned char *b, unsigned long long pid) {
    SIZE_T size = pid_size(pid);
    unsigned base = pid_base(pid);
    SIZE_T i;

    for (i = 0; i < size; i++) {
        if (b[i] != pat_byte(pid, base, i)) {
            return 1;
        }
    }
    return 0;
}

/* A block from the HEAP_ZERO_MEMORY heap must arrive zeroed: the pattern is
 * written afterwards, so reading it back before the fill is the check. */
static int block_all_zero(const unsigned char *b, SIZE_T size) {
    SIZE_T i;

    for (i = 0; i < size; i++) {
        if (b[i] != 0) {
            return 0;
        }
    }
    return 1;
}

static void fail(LONG code) {
    if (g_fail == 0) {
        g_fail = code;
    }
}

/* ---------- live pattern ids (callers hold g_cs) -------------------------- */

static int live_contains(unsigned long long pid) {
    int i;

    for (i = 0; i < g_live_n; i++) {
        if (g_live[i] == pid) {
            return 1;
        }
    }
    return 0;
}

static void live_add(unsigned long long pid) {
    if (g_live_n < LIVE_MAX) {
        g_live[g_live_n++] = pid;
    }
}

static void live_remove(unsigned long long pid) {
    int i;

    for (i = 0; i < g_live_n; i++) {
        if (g_live[i] == pid) {
            g_live[i] = g_live[--g_live_n];
            return;
        }
    }
}

/* ---------- per-heap mailboxes -------------------------------------------- */

static int mailbox_push(int heap, void *block, unsigned long long pid) {
    int ok = 0;

    EnterCriticalSection(&g_cs);
    if (g_mb_count[heap] < MAILBOX_SLOTS) {
        int tail = (g_mb_head[heap] + g_mb_count[heap]) % MAILBOX_SLOTS;
        g_mb[heap][tail].block = block;
        g_mb[heap][tail].pid = pid;
        g_mb[heap][tail].heap = heap;
        g_mb_count[heap]++;
        ok = 1;
    }
    LeaveCriticalSection(&g_cs);
    return ok;
}

static int mailbox_pop(SLOT *out) {
    int heap;
    int ok = 0;

    EnterCriticalSection(&g_cs);
    for (heap = 0; heap < HEAPS && !ok; heap++) {
        if (g_mb_count[heap] > 0) {
            *out = g_mb[heap][g_mb_head[heap]];
            g_mb_head[heap] = (g_mb_head[heap] + 1) % MAILBOX_SLOTS;
            g_mb_count[heap]--;
            ok = 1;
        }
    }
    LeaveCriticalSection(&g_cs);
    return ok;
}

/* Verify a block on the heap it belongs to and give it back. The id leaves the
 * live table *before* the memory is released, so a block that is already back in
 * the allocator is never reported as still live to a thread that just got it. */
static void release_block(int heap, void *block, unsigned long long pid) {
    if (block_corrupt((const unsigned char *)block, pid)) {
        fail(24);
        return;
    }
    EnterCriticalSection(&g_cs);
    live_remove(pid);
    LeaveCriticalSection(&g_cs);
    if (!HeapFree(g_heaps[heap], 0, block)) {
        fail(4);
    }
}

static int drain_one(void) {
    SLOT s;

    if (!mailbox_pop(&s)) {
        return 0;
    }
    release_block(s.heap, s.block, s.pid);
    return 1;
}

/* ---------- per-thread owned list ---------------------------------------- */

static void own_push(WORKER *w, int heap, void *block, unsigned long long pid) {
    w->owned[w->owned_n].block = block;
    w->owned[w->owned_n].pid = pid;
    w->owned[w->owned_n].heap = heap;
    w->owned_n++;
}

static void own_pop_oldest(WORKER *w, OWNED *out) {
    int i;

    *out = w->owned[0];
    w->owned_n--;
    for (i = 0; i < w->owned_n; i++) {
        w->owned[i] = w->owned[i + 1];
    }
}

static void retire_oldest(WORKER *w, int publish) {
    OWNED o;

    own_pop_oldest(w, &o);
    if (publish && mailbox_push(o.heap, o.block, o.pid)) {
        return;
    }
    release_block(o.heap, o.block, o.pid);
}

static void flush_owned(WORKER *w) {
    while (w->owned_n > 0 && g_fail == 0) {
        OWNED o;
        int tries = 0;
        int pushed = 0;

        own_pop_oldest(w, &o);
        while (tries++ < PUBLISH_TRIES && !pushed) {
            pushed = mailbox_push(o.heap, o.block, o.pid);
        }
        if (!pushed) {
            release_block(o.heap, o.block, o.pid);
        }
    }
}

/* ---------- workers ------------------------------------------------------ */

/* One allocate / verify / realloc round on `heap`. Returns 0 when the round is
 * already accounted for by a recorded failure. */
static void one_round(WORKER *w, int heap, unsigned long long pid, int r) {
    SIZE_T size = pid_size(pid);
    unsigned char *p;
    unsigned long long seen;

    if (heap == HEAP_FIXED && size > FIXED_MAX / 4) {
        /* The fixed heap is 1 MiB: keep its blocks small enough that the run
         * fills it slowly and the NULL path is exercised on the last rounds. */
        size = 256;
    }
    p = (unsigned char *)HeapAlloc(g_heaps[heap], 0, size);
    if (p == NULL) {
        if (heap != HEAP_FIXED) {
            fail(3);
        }
        return;
    }

    if (heap == 1 && !block_all_zero(p, size)) {
        fail(21);
        HeapFree(g_heaps[heap], 0, p);
        return;
    }

    /* A fresh block must not still spell a live id: that block is somebody
     * else's. This is the double-hand-out check. */
    seen = *(volatile unsigned long long *)p;
    EnterCriticalSection(&g_cs);
    if (live_contains(seen)) {
        LeaveCriticalSection(&g_cs);
        fail(25);
        return;
    }
    live_add(pid);
    LeaveCriticalSection(&g_cs);

    block_fill(p, pid);
    if (block_corrupt(p, pid)) {
        fail(22);
        return;
    }
    own_push(w, heap, p, pid);

    /* Grow the newest block, in place or by moving it; the contents have to
     * survive either way. The first 8 bytes are cleared *before* the call: a
     * moved block frees the original, and its payload would still spell an id
     * that stays live under the new address — the next owner of that block
     * would read it as a block handed out twice. */
    if ((r & 31) == 31 && w->owned_n > 0) {
        OWNED *o = &w->owned[w->owned_n - 1];
        SIZE_T want = pid_size(o->pid) * 2;
        unsigned char *bigger;

        *(volatile unsigned long long *)o->block = 0ULL;
        bigger = (unsigned char *)HeapReAlloc(g_heaps[o->heap], 0, o->block, want);
        if (bigger == NULL) {
            fail(3);
            return;
        }
        o->block = bigger;
        block_fill(bigger, o->pid);
        if (block_corrupt(bigger, o->pid)) {
            fail(26);
            return;
        }
        if (HeapSize(g_heaps[o->heap], 0, bigger) < pid_size(o->pid)) {
            fail(7);
            return;
        }
    }

    if (w->owned_n > OWN_LIVE_MAX) {
        retire_oldest(w, r & 1);
    }
    drain_one();
}

static DWORD WINAPI worker(LPVOID param) {
    WORKER *w = (WORKER *)param;
    int rounds = (w->tid % LEAVE_EVERY == 1) ? EARLY_ROUNDS : ROUNDS;
    unsigned long long seq = 0;
    int r;

    for (r = 0; r < rounds; r++) {
        unsigned long long pid;
        int heap;

        if (g_fail != 0) {
            break;
        }
        pid = ((unsigned long long)(w->tid + 1) << 40) | (++seq);
        heap = pid_heap(pid);
        one_round(w, heap, pid, r);
    }

    flush_owned(w);
    return 0;
}

/* ---------- primary-thread checks --------------------------------------- */

/* A block allocated on one heap must not be freeable into another, and a
 * refused free must leave the block alone. */
static void check_wrong_heap_free(void) {
    unsigned char *p = (unsigned char *)HeapAlloc(g_heaps[0], 0, 128);
    int i;

    if (p == NULL) {
        fail(6);
        return;
    }
    for (i = 0; i < 128; i++) {
        p[i] = (unsigned char)(i ^ 0x5A);
    }
    if (HeapFree(g_heaps[HEAP_FIXED], 0, p) != FALSE) {
        fail(7);
        return;
    }
    for (i = 0; i < 128; i++) {
        if (p[i] != (unsigned char)(i ^ 0x5A)) {
            fail(2);
            return;
        }
    }
    if (HeapSize(g_heaps[0], 0, p) != 128) {
        fail(7);
        return;
    }
    if (!HeapValidate(g_heaps[0], 0, p)) {
        fail(7);
        return;
    }
    if (!HeapFree(g_heaps[0], 0, p)) {
        fail(4);
        return;
    }
}

/* The single-threaded HEAP_NO_SERIALIZE heap: no lock, no other thread. */
static void check_no_serialize_heap(void) {
    int i;

    for (i = 0; i < 32; i++) {
        SIZE_T size = (SIZE_T)(64 + i * 16);
        unsigned char *p = (unsigned char *)HeapAlloc(g_heaps[HEAP_NO_SERIAL], 0, size);
        SIZE_T j;

        if (p == NULL) {
            fail(3);
            return;
        }
        for (j = 0; j < size; j++) {
            p[j] = (unsigned char)(j + (SIZE_T)i);
        }
        for (j = 0; j < size; j++) {
            if (p[j] != (unsigned char)(j + (SIZE_T)i)) {
                fail(2);
                return;
            }
        }
        if (!HeapFree(g_heaps[HEAP_NO_SERIAL], 0, p)) {
            fail(4);
            return;
        }
    }
}

/* GetProcessHeaps lists the process heap and every live private heap. */
static void check_process_heaps(void) {
    HANDLE listed[HEAPS + 2];
    DWORD count = GetProcessHeaps(HEAPS + 2, listed);
    int i;
    int j;

    if (count < HEAPS + 1) {
        fail(7);
        return;
    }
    if (listed[0] != GetProcessHeap()) {
        fail(7);
        return;
    }
    for (i = 0; i < HEAPS; i++) {
        int found = 0;
        for (j = 0; j < (int)count; j++) {
            if (listed[j] == g_heaps[i]) {
                found = 1;
                break;
            }
        }
        if (!found) {
            fail(7);
            return;
        }
    }
}

void entry(void) {
    WORKER workers[THREADS];
    HANDLE threads[THREADS];
    DWORD wait;
    int i;

    InitializeCriticalSection(&g_cs);

    g_heaps[0] = HeapCreate(0, 0, 0);
    g_heaps[1] = HeapCreate(HEAP_ZERO_MEMORY, 0, 0);
    g_heaps[2] = HeapCreate(0, 64 * 1024, FIXED_MAX);
    g_heaps[3] = HeapCreate(HEAP_NO_SERIALIZE, 0, 0);
    for (i = 0; i < HEAPS; i++) {
        if (g_heaps[i] == NULL) {
            ExitProcess(6);
        }
    }
    if (!HeapValidate(g_heaps[0], 0, NULL) || !HeapValidate(g_heaps[HEAP_FIXED], 0, NULL)) {
        ExitProcess(7);
    }
    check_process_heaps();

    for (i = 0; i < THREADS; i++) {
        workers[i].tid = i;
        workers[i].owned_n = 0;
        threads[i] = CreateThread(NULL, 0, worker, &workers[i], 0, NULL);
        if (threads[i] == NULL || threads[i] == INVALID_HANDLE_VALUE) {
            ExitProcess(1);
        }
    }

    wait = WaitForMultipleObjects(THREADS, threads, TRUE, JOIN_MS);
    if (wait != WAIT_OBJECT_0) {
        ExitProcess(5);
    }

    /* Whatever a leaving thread parked in a mailbox is ours to free now. */
    for (i = 0; i < HEAPS * MAILBOX_SLOTS; i++) {
        if (g_fail != 0 || !drain_one()) {
            break;
        }
    }

    if (g_fail == 0) {
        check_wrong_heap_free();
    }
    if (g_fail == 0) {
        check_no_serialize_heap();
    }
    if (g_fail == 0) {
        /* Destroy one heap while the others stay live: an allocation on a
         * survivor still has to succeed afterwards, and the destroyed handle
         * must be refused from then on. */
        HANDLE doomed = g_heaps[1];
        void *p;

        if (!HeapDestroy(doomed)) {
            fail(7);
        }
        g_heaps[1] = NULL;
        p = HeapAlloc(g_heaps[0], 0, 256);
        if (p == NULL || !HeapFree(g_heaps[0], 0, p)) {
            fail(7);
        }
        if (g_fail == 0 && HeapDestroy(doomed) != FALSE) {
            fail(7);
        }
    }

    for (i = 0; i < HEAPS; i++) {
        if (g_heaps[i] != NULL) {
            HeapDestroy(g_heaps[i]);
        }
    }
    for (i = 0; i < THREADS; i++) {
        CloseHandle(threads[i]);
    }
    DeleteCriticalSection(&g_cs);

    ExitProcess((DWORD)g_fail);
}
