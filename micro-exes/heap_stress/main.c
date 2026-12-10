/*
 * Micro-PE heap_stress: 8 guest threads hammering the shared process heap with
 * interleaved HeapAlloc/HeapFree, including frees of blocks another thread
 * allocated.
 *
 * Freestanding PE64 (no CRT, no printf). Clean room: Microsoft Learn semantics.
 *
 * Shape:
 *   - 8 threads via CreateThread, all allocating from GetProcessHeap().
 *   - Mixed sizes: 15 allocations in 16 are 16..512 bytes, the sixteenth is
 *     1..8 KiB. The requested size is a pure function of the pattern id (see
 *     pid_size), so a mailbox slot only has to carry {block pointer, pattern
 *     id}: whichever thread picks the slot up recomputes the length and the
 *     expected contents from the id alone.
 *   - A CRITICAL_SECTION-protected mailbox of SLOTs moves blocks between
 *     threads, so a block is routinely freed by a thread that did not allocate
 *     it. Blocks a thread still owns when it leaves mid-run are published the
 *     same way (per-thread cache flush at thread exit) and freed by the
 *     survivors; WaitForMultipleObjects(bWaitAll) then joins every thread.
 *   - Every byte of the requested size is filled with the pattern of its id:
 *     bytes 0..7 spell the id itself, byte i >= 8 is base(id) + 29*i. The
 *     pattern is re-verified right after the fill, again when the block is
 *     picked up from the mailbox, again before a local free, and by the primary
 *     thread on whatever is still parked in the mailbox at the end. A mismatch
 *     means a block was handed out twice or written after free.
 *   - Still-live pattern ids are tracked in a table. A fresh block whose first
 *     8 bytes spell an id that is still live is memory that already belongs to
 *     somebody else: the allocator handed the same block out twice.
 *
 * Iteration counts, not timers: WIE returns fixed constants from GetTickCount,
 * so a wall-clock deadline is not usable from inside the guest. ROUNDS and
 * EARLY_ROUNDS are sized to keep a native run well under 5 seconds.
 *
 * Exit codes:
 *   0 - success
 *   1 - CreateThread failed
 *   2 - pattern corruption (a block was handed out twice, or written after free)
 *   3 - HeapAlloc returned NULL unexpectedly (also: GetProcessHeap returned NULL)
 *   4 - HeapFree failed
 *   5 - WaitForMultipleObjects failed (not WAIT_OBJECT_0 within 30 s)
 *
 * Assumptions:
 *   - HeapAlloc returns 8-byte aligned memory, so the pattern id in the first 8
 *     bytes is read and written as one 64-bit word (Win64 heap: 16-byte aligned).
 *   - A worker records a failure in a sticky code and returns; the primary
 *     thread exits with that code, so no thread calls ExitProcess holding g_cs.
 *     The first code recorded wins, which makes a single-fault run report that
 *     fault; a run that breaks several ways may report any of them.
 *
 * Docs: CreateThread, WaitForMultipleObjects, CloseHandle, GetProcessHeap,
 * HeapAlloc, HeapFree, InitializeCriticalSection, EnterCriticalSection,
 * LeaveCriticalSection, DeleteCriticalSection, ExitProcess.
 */

#include <windows.h>

#define THREADS        8
#define MAILBOX_SLOTS  64
/* Ids alive at once: 8 threads * OWN_LIVE_MAX owned, plus a full mailbox. */
#define LIVE_MAX       256
#define OWN_LIVE_MAX   6
#define OWNED_MAX      (OWN_LIVE_MAX + 2)
#define ROUNDS         256
#define EARLY_ROUNDS   96
#define LEAVE_EVERY    4  /* tid % LEAVE_EVERY == 1 leaves mid-run */
#define HDR            8  /* pattern id occupies the first 8 bytes */
#define PUBLISH_TRIES  256
#define JOIN_MS        30000

typedef struct {
    void *block;
    unsigned long long pid;
} SLOT;

typedef struct {
    void *block;
    unsigned long long pid;
} OWNED;

typedef struct {
    int tid;
    HANDLE heap;
    OWNED owned[OWNED_MAX];
    int owned_n;
} WORKER;

static CRITICAL_SECTION g_cs;
static SLOT g_mb[MAILBOX_SLOTS];
static int g_mb_head;
static int g_mb_count;
static unsigned long long g_live[LIVE_MAX];
static int g_live_n;
static HANDLE g_heap;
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

/* Base byte of the ramp half of an id's pattern. */
static unsigned pid_base(unsigned long long pid) {
    return (unsigned)(mix64(pid) >> 56);
}

/* Requested size: 15 in 16 are 16..512 bytes, 1 in 16 is 1..8 KiB. */
static SIZE_T pid_size(unsigned long long pid) {
    unsigned long long h = mix64(pid ^ 0x5DEECE66DULL);

    if ((h & 15ULL) == 0ULL) {
        return (SIZE_T)(1024u + (unsigned)((h >> 12) % (8u * 1024u - 1024u + 1u)));
    }
    return (SIZE_T)(16u + (unsigned)((h >> 12) % (512u - 16u + 1u)));
}

/* Byte i of a pattern: the id itself, then a ramp off base(id). */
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

/* Non-zero when the block no longer holds its own pattern. */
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

/* ---------- mailbox ------------------------------------------------------ */

static int mailbox_push(void *block, unsigned long long pid) {
    int ok = 0;

    EnterCriticalSection(&g_cs);
    if (g_mb_count < MAILBOX_SLOTS) {
        int tail = (g_mb_head + g_mb_count) % MAILBOX_SLOTS;
        g_mb[tail].block = block;
        g_mb[tail].pid = pid;
        g_mb_count++;
        ok = 1;
    }
    LeaveCriticalSection(&g_cs);
    return ok;
}

static int mailbox_pop(SLOT *out) {
    int ok = 0;

    EnterCriticalSection(&g_cs);
    if (g_mb_count > 0) {
        *out = g_mb[g_mb_head];
        g_mb_head = (g_mb_head + 1) % MAILBOX_SLOTS;
        g_mb_count--;
        ok = 1;
    }
    LeaveCriticalSection(&g_cs);
    return ok;
}

/*
 * Verify a block and give it back. The id leaves the live table *before* the
 * memory is released: a block that is already back in the allocator must never
 * be reported as "still live" to a thread that just got it handed out again.
 */
static void release_block(void *block, unsigned long long pid) {
    if (block_corrupt((const unsigned char *)block, pid)) {
        fail(2);
        return;
    }
    EnterCriticalSection(&g_cs);
    live_remove(pid);
    LeaveCriticalSection(&g_cs);
    if (!HeapFree(g_heap, 0, block)) {
        fail(4);
    }
}

/* Free one block that another thread allocated, if one is waiting. */
static int drain_one(void) {
    SLOT s;

    if (!mailbox_pop(&s)) {
        return 0;
    }
    release_block(s.block, s.pid);
    return 1;
}

/* ---------- per-thread owned list ---------------------------------------- */

static void own_push(WORKER *w, void *block, unsigned long long pid) {
    w->owned[w->owned_n].block = block;
    w->owned[w->owned_n].pid = pid;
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

/* Hand the oldest block over to the mailbox, or free it locally. */
static void retire_oldest(WORKER *w, int publish) {
    OWNED o;

    own_pop_oldest(w, &o);
    if (publish && mailbox_push(o.block, o.pid)) {
        return;
    }
    release_block(o.block, o.pid);
}

/* Thread exit: push the per-thread cache out, fall back to a local free. */
static void flush_owned(WORKER *w) {
    while (w->owned_n > 0 && g_fail == 0) {
        OWNED o;
        int tries = 0;
        int pushed = 0;

        own_pop_oldest(w, &o);
        while (tries++ < PUBLISH_TRIES && !pushed) {
            pushed = mailbox_push(o.block, o.pid);
        }
        if (!pushed) {
            release_block(o.block, o.pid);
        }
    }
}

/* ---------- workers ------------------------------------------------------ */

static DWORD WINAPI worker(LPVOID param) {
    WORKER *w = (WORKER *)param;
    int rounds = (w->tid % LEAVE_EVERY == 1) ? EARLY_ROUNDS : ROUNDS;
    unsigned long long seq = 0;
    int r;

    for (r = 0; r < rounds; r++) {
        unsigned long long pid;
        SIZE_T size;
        unsigned char *p;
        unsigned long long seen;

        if (g_fail != 0) {
            break;
        }

        pid = ((unsigned long long)(w->tid + 1) << 40) | (++seq);
        size = pid_size(pid);
        p = (unsigned char *)HeapAlloc(w->heap, 0, size);
        if (p == NULL) {
            fail(3);
            break;
        }

        /* A fresh block must not still spell a live id: that block is somebody
         * else's. This is the double-hand-out check. */
        seen = *(volatile unsigned long long *)p;
        EnterCriticalSection(&g_cs);
        if (live_contains(seen)) {
            LeaveCriticalSection(&g_cs);
            fail(2);
            break;
        }
        live_add(pid);
        LeaveCriticalSection(&g_cs);

        block_fill(p, pid);
        if (block_corrupt(p, pid)) {
            fail(2);
            break;
        }
        own_push(w, p, pid);

        if (w->owned_n > OWN_LIVE_MAX) {
            retire_oldest(w, r & 1);
        }
        drain_one();
        if ((r & 7) == 7 && w->owned_n > 1) {
            retire_oldest(w, 1);
        }
    }

    /* Early leavers return from here while the other threads keep allocating. */
    flush_owned(w);
    return 0;
}

void entry(void) {
    WORKER workers[THREADS];
    HANDLE threads[THREADS];
    DWORD wait;
    int i;

    g_heap = GetProcessHeap();
    if (g_heap == NULL) {
        ExitProcess(3);
    }

    InitializeCriticalSection(&g_cs);

    for (i = 0; i < THREADS; i++) {
        workers[i].tid = i;
        workers[i].heap = g_heap;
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

    /* Whatever a leaving thread parked in the mailbox is ours to free now. */
    for (i = 0; i < MAILBOX_SLOTS; i++) {
        if (g_fail != 0 || !drain_one()) {
            break;
        }
    }

    for (i = 0; i < THREADS; i++) {
        CloseHandle(threads[i]);
    }
    DeleteCriticalSection(&g_cs);

    ExitProcess((DWORD)g_fail);
}
