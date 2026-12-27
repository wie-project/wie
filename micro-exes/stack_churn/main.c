/*
 * Micro-PE: thread-stack allocation churn.
 *
 * Chromium hands every worker thread an 8 MiB stack with
 * `STACK_SIZE_PARAM_IS_A_RESERVATION` and then churns those threads for the
 * life of the process. Under the old fixed-stride stack cursor every thread
 * kept its whole stack reservation forever, so the 224 MiB slot region held
 * ~28 of them and later threads were scattered to any free VA — host memory
 * that never came back.
 *
 * This exe is the shape of that workload, and asserts what the guest can see:
 *
 *  - `GetCurrentThreadStackLimits` reports the stack the caller actually got:
 *    it contains the frame the thread is running in;
 *  - a thread can use ~6 MiB of that stack (deep recursion), so the whole
 *    reservation is really committed and mapped, not just its top page;
 *  - the TEB agrees with it: `StackBase`/`StackLimit` (gs:[0x8]/gs:[0x10]) are
 *    exactly those two values, and `DeallocationStack` (gs:[0x1478]) sits at or
 *    below `StackLimit`, with the guard gap between them;
 *  - 500 create/join cycles in waves of 16 all succeed, which only holds if a
 *    finished thread's stack comes back to the allocator.
 *
 * Exit codes:
 *   0   ok
 *   1   CreateThread failed (the resource this exe exists to check)
 *   2   WaitForSingleObject failed
 *   3   GetCurrentThreadStackLimits named a stack that cannot hold this frame
 *   4   the TEB's stack fields disagree with GetCurrentThreadStackLimits
 *   5   a worker's frames did not survive the deep recursion
 *   6   VirtualQuery on the caller's own frame did not report its stack
 */

#include <windows.h>

#define ARRAY_LEN(a) (sizeof(a) / sizeof((a)[0]))
#define WAVE 16
#define THREADS 500
#define STACK_BYTES (8 * 1024 * 1024)
/* ~1 KiB of frame per level, so this is ~6 MiB of stack in use. */
#define DEPTH 5600

static void puts_ascii(const char *text) {
    DWORD written = 0;
    HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
    if (out == NULL || out == INVALID_HANDLE_VALUE) {
        OutputDebugStringA(text);
        return;
    }
    const char *end = text;
    while (*end) {
        end++;
    }
    WriteFile(out, text, (DWORD)(end - text), &written, NULL);
}

static void put_u32(unsigned long value) {
    char buf[16];
    int at = (int)sizeof(buf);
    buf[--at] = 0;
    if (value == 0) {
        buf[--at] = '0';
    }
    while (value != 0) {
        buf[--at] = (char)('0' + (value % 10));
        value /= 10;
    }
    puts_ascii(&buf[at]);
}

/* Read a qword from this thread's TEB. Written as inline asm rather than
 * `__readgsqword` so the freestanding build needs no intrinsic header; it is
 * also the exact access shape the Wine DLLs use. */
static unsigned long long teb_qword(unsigned long offset) {
    unsigned long long value = 0;
    __asm__ volatile("movq %%gs:(%1), %0" : "=r"(value) : "r"(offset));
    return value;
}

/* Touched in the deepest frame, so the recursion cannot be elided. */
static volatile unsigned long g_sink;

/* ~1 KiB of frame per level; `depth` levels put roughly `depth` KiB into the
 * stack, which is what proves the reservation is committed end to end. */
__attribute__((noinline)) static unsigned long dive(unsigned long depth) {
    volatile unsigned char frame[1024];
    frame[0] = (unsigned char)depth;
    frame[ARRAY_LEN(frame) - 1] = (unsigned char)(depth >> 8);
    unsigned long total = (unsigned long)frame[0] + (unsigned long)frame[ARRAY_LEN(frame) - 1];
    if (depth == 0) {
        g_sink = total;
        return total;
    }
    total += dive(depth - 1);
    /* This frame's own bytes must still be here: a neighbouring stack
     * overwriting us shows up right here. */
    if (frame[0] != (unsigned char)depth) {
        return ~0UL;
    }
    return total;
}

struct worker_args {
    unsigned long index;
    unsigned long failure; /* 0 = ok, else one of the exit codes above */
};

static DWORD WINAPI worker_main(LPVOID parameter) {
    struct worker_args *args = (struct worker_args *)parameter;

    /* Stack bounds from the API... */
    ULONG_PTR low = 0;
    ULONG_PTR high = 0;
    GetCurrentThreadStackLimits(&low, &high);

    /* ...and the frame this thread is running in. */
    unsigned char probe = 0;
    ULONG_PTR here = (ULONG_PTR)&probe;
    if (here < low || here >= high) {
        args->failure = 3;
        return 0;
    }

    /* ...and the same two values as the TEB holds them. */
    unsigned long long stack_base = teb_qword(0x08);
    unsigned long long stack_limit = teb_qword(0x10);
    unsigned long long deallocation = teb_qword(0x1478);
    if (stack_base != (unsigned long long)high || stack_limit != (unsigned long long)low) {
        args->failure = 4;
        return 0;
    }
    /* The allocation base is at or below the committed limit, and the gap
     * between them is the guard region this thread never runs in. */
    if (!(deallocation <= stack_limit && stack_limit < stack_base)) {
        args->failure = 4;
        return 0;
    }
    if (here < stack_limit) {
        args->failure = 3;
        return 0;
    }

    /* ...and `VirtualQuery` on a page the thread is running in must report the
     * same allocation, committed, readable and writable. */
    MEMORY_BASIC_INFORMATION info;
    if (VirtualQuery((LPCVOID)here, &info, sizeof(info)) == 0) {
        args->failure = 6;
        return 0;
    }
    if (info.AllocationBase != (PVOID)(ULONG_PTR)deallocation ||
        info.State != MEM_COMMIT ||
        info.Protect != PAGE_READWRITE ||
        info.Type != MEM_PRIVATE) {
        args->failure = 6;
        return 0;
    }

    if (dive(DEPTH) == ~0UL) {
        args->failure = 5;
        return 0;
    }
    return 0;
}

void entry(void) {
    puts_ascii("stack_churn: 8 MiB stacks, waves of 16, 500 threads\n");

    static struct worker_args args[WAVE];
    HANDLE handles[WAVE];
    unsigned long created = 0;
    unsigned long waves = 0;

    while (created < THREADS) {
        unsigned long batch = THREADS - created;
        if (batch > WAVE) {
            batch = WAVE;
        }
        for (unsigned long i = 0; i < batch; i++) {
            args[i].index = created + i;
            args[i].failure = 0;
            DWORD tid = 0;
            handles[i] = CreateThread(NULL, STACK_BYTES, worker_main, &args[i],
                                      STACK_SIZE_PARAM_IS_A_RESERVATION, &tid);
            if (handles[i] == NULL || handles[i] == INVALID_HANDLE_VALUE) {
                puts_ascii("FAIL: CreateThread #");
                put_u32(created + i);
                puts_ascii(" failed, GetLastError=");
                put_u32(GetLastError());
                puts_ascii("\n");
                ExitProcess(1);
            }
        }
        for (unsigned long i = 0; i < batch; i++) {
            if (WaitForSingleObject(handles[i], INFINITE) != WAIT_OBJECT_0) {
                puts_ascii("FAIL: WaitForSingleObject\n");
                ExitProcess(2);
            }
            if (args[i].failure != 0) {
                puts_ascii("FAIL: worker #");
                put_u32(args[i].index);
                puts_ascii(" failure=");
                put_u32(args[i].failure);
                puts_ascii("\n");
                ExitProcess(args[i].failure);
            }
            CloseHandle(handles[i]);
        }
        created += batch;
        waves++;
    }

    puts_ascii("stack_churn: ok, threads=");
    put_u32(created);
    puts_ascii(" waves=");
    put_u32(waves);
    puts_ascii("\n");
    ExitProcess(0);
}
