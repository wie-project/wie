/*
 * Micro-PE: the synchronisation APIs a stub answers in the guest must keep one
 * protocol with the host handlers that take over under contention.
 *
 * Exit codes:
 *   0  ok
 *   1  a thread or event could not be made
 *   10 a free, held or left critical section has the wrong fields
 *   11 recursion is not counted
 *   12 TryEnterCriticalSection let two threads in, or refused the owner
 *   13 mutual exclusion failed under contention
 *   14 the section is not free after the contention
 *   20 a completed INIT_ONCE lost its context, or wrote past the BOOL
 *   30 CharUpperW / CharLowerW of one character
 *   40 WaitOnAddress reported a wake-up that never came
 *   41 WaitOnAddress ended early
 *   42 a wake-up was lost
 *   43 WakeByAddressAll left a thread behind
 */

#define _WIN32_WINNT 0x0A00
#include <windows.h>

#define THREADS 6
#define ROUNDS 20000
#define HANDOFFS 2000

static CRITICAL_SECTION g_cs;
static volatile LONG g_inside;
static volatile LONG g_broken;
static LONG g_count;
static volatile LONG g_turn;
static volatile LONG g_gate;
static volatile LONG g_through;

static void check(int ok, UINT code) {
    if (!ok) {
        ExitProcess(code);
    }
}

static DWORD WINAPI contend(LPVOID param) {
    int i;
    (void)param;
    for (i = 0; i < ROUNDS; i++) {
        if ((i & 7) != 0 || !TryEnterCriticalSection(&g_cs)) {
            EnterCriticalSection(&g_cs);
        }
        if ((i & 3) == 0) {
            EnterCriticalSection(&g_cs);
        }
        if (InterlockedIncrement(&g_inside) != 1) {
            g_broken = 1;
        }
        g_count++;
        /* Now and then hold it long enough for the others to park. */
        if ((i & 1023) == 0) {
            Sleep(1);
        }
        InterlockedDecrement(&g_inside);
        if ((i & 3) == 0) {
            LeaveCriticalSection(&g_cs);
        }
        LeaveCriticalSection(&g_cs);
    }
    return 0;
}

static DWORD WINAPI try_once(LPVOID param) {
    (void)param;
    return TryEnterCriticalSection(&g_cs) ? 1 : 0;
}

/* Two threads pass g_turn back and forth; each sleeps until it is its own. */
static void pass_turns(LONG mine, LONG next) {
    int i;
    for (i = 0; i < HANDOFFS; i++) {
        LONG seen;
        while ((seen = g_turn) != mine) {
            if (!WaitOnAddress(&g_turn, &seen, sizeof(seen), 10000)) {
                ExitProcess(42);
            }
        }
        InterlockedExchange(&g_turn, next);
        WakeByAddressSingle((PVOID)&g_turn);
    }
}

static DWORD WINAPI answer(LPVOID param) {
    (void)param;
    pass_turns(1, 0);
    return 0;
}

static DWORD WINAPI wait_at_gate(LPVOID param) {
    LONG closed = 0;
    (void)param;
    while (g_gate == closed) {
        if (!WaitOnAddress(&g_gate, &closed, sizeof(closed), 10000)) {
            return 1;
        }
    }
    InterlockedIncrement(&g_through);
    return 0;
}

static DWORD run(LPTHREAD_START_ROUTINE start) {
    DWORD code = 99;
    HANDLE thread = CreateThread(NULL, 0, start, NULL, 0, NULL);
    check(thread != NULL, 1);
    WaitForSingleObject(thread, INFINITE);
    GetExitCodeThread(thread, &code);
    CloseHandle(thread);
    return code;
}

static BOOL CALLBACK set_context(PINIT_ONCE once, PVOID param, PVOID *context) {
    (void)once;
    *context = param;
    return TRUE;
}

static void critical_sections(void) {
    HANDLE threads[THREADS];
    HANDLE self = (HANDLE)(ULONG_PTR)GetCurrentThreadId();
    int i;

    InitializeCriticalSection(&g_cs);
    check(g_cs.LockCount == -1 && g_cs.RecursionCount == 0 && g_cs.OwningThread == NULL, 10);
    EnterCriticalSection(&g_cs);
    check(g_cs.RecursionCount == 1 && g_cs.OwningThread == self, 10);
    EnterCriticalSection(&g_cs);
    check(TryEnterCriticalSection(&g_cs), 12);
    check(g_cs.RecursionCount == 3 && g_cs.OwningThread == self, 11);
    check(run(try_once) == 0, 12);
    LeaveCriticalSection(&g_cs);
    LeaveCriticalSection(&g_cs);
    check(g_cs.RecursionCount == 1 && g_cs.OwningThread == self, 11);
    check(run(try_once) == 0, 12);
    LeaveCriticalSection(&g_cs);
    check(g_cs.LockCount == -1 && g_cs.RecursionCount == 0 && g_cs.OwningThread == NULL, 10);

    for (i = 0; i < THREADS; i++) {
        threads[i] = CreateThread(NULL, 0, contend, NULL, 0, NULL);
        check(threads[i] != NULL, 1);
    }
    for (i = 0; i < THREADS; i++) {
        check(WaitForSingleObject(threads[i], 60000) == WAIT_OBJECT_0, 13);
        CloseHandle(threads[i]);
    }
    check(!g_broken && g_count == THREADS * ROUNDS, 13);
    check(g_cs.LockCount == -1 && g_cs.RecursionCount == 0 && g_cs.OwningThread == NULL, 14);
    DeleteCriticalSection(&g_cs);
}

static void init_once(void) {
    static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
    PVOID context = NULL;
    struct {
        BOOL pending;
        DWORD guard;
    } out = {TRUE, 0xfeedbeef};
    int i;

    for (i = 0; i < 3; i++) {
        context = NULL;
        check(InitOnceExecuteOnce(&once, set_context, (PVOID)0x1230, &context), 20);
        check(context == (PVOID)0x1230, 20);
    }
    check(InitOnceExecuteOnce(&once, set_context, NULL, NULL), 20);
    context = NULL;
    check(InitOnceBeginInitialize(&once, 0, &out.pending, &context), 20);
    check(!out.pending && out.guard == 0xfeedbeef && context == (PVOID)0x1230, 20);
}

static ULONG_PTR upper(ULONG_PTR c) { return (ULONG_PTR)CharUpperW((LPWSTR)c); }
static ULONG_PTR lower(ULONG_PTR c) { return (ULONG_PTR)CharLowerW((LPWSTR)c); }

static void characters(void) {
    WCHAR text[] = L"aZ-9z";
    check(upper('a') == 'A' && upper('z') == 'Z' && upper('Q') == 'Q', 30);
    check(upper('`') == '`' && upper('{') == '{' && upper(0) == 0, 30);
    check(lower('A') == 'a' && lower('Z') == 'z' && lower('q') == 'q', 30);
    check(lower('@') == '@' && lower('[') == '[' && lower(0xffff) == 0xffff, 30);
    check(CharUpperW(text) == text && text[0] == 'A' && text[4] == 'Z' && text[2] == '-', 30);
}

static void address_waits(void) {
    HANDLE threads[THREADS];
    LONG value = 7, same = 7, other = 8;
    DWORD code;
    ULONGLONG start;
    int i;

    check(WaitOnAddress(&value, &other, sizeof(value), INFINITE), 41);
    SetLastError(0);
    check(!WaitOnAddress(&value, &same, sizeof(value), 0) && GetLastError() == ERROR_TIMEOUT, 40);
    SetLastError(0);
    start = GetTickCount64();
    check(!WaitOnAddress(&value, &same, sizeof(value), 60) && GetLastError() == ERROR_TIMEOUT, 40);
    check(GetTickCount64() - start >= 45, 41);

    threads[0] = CreateThread(NULL, 0, answer, NULL, 0, NULL);
    check(threads[0] != NULL, 1);
    pass_turns(0, 1);
    check(WaitForSingleObject(threads[0], 20000) == WAIT_OBJECT_0, 42);
    CloseHandle(threads[0]);

    for (i = 0; i < THREADS; i++) {
        threads[i] = CreateThread(NULL, 0, wait_at_gate, NULL, 0, NULL);
        check(threads[i] != NULL, 1);
    }
    Sleep(50);
    InterlockedExchange(&g_gate, 1);
    WakeByAddressAll((PVOID)&g_gate);
    for (i = 0; i < THREADS; i++) {
        check(WaitForSingleObject(threads[i], 5000) == WAIT_OBJECT_0, 43);
        check(GetExitCodeThread(threads[i], &code) && code == 0, 43);
        CloseHandle(threads[i]);
    }
    check(g_through == THREADS, 43);
}

void entry(void) {
    characters();
    init_once();
    critical_sections();
    address_waits();
    ExitProcess(0);
}
