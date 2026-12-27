/* vcpu_yield: more guest threads than Hypervisor.framework vCPUs (64).
 * Child processes share the parent's VM, so the parent spawns two copies of
 * itself (argv[1] == "child") with THREADS workers each. Each thread computes, parks on a manual-reset event and computes again.
 * Threads past the budget only get a vCPU when parked ones lend theirs, and
 * values held in callee-saved GPR/XMM registers across the wait must survive
 * the vCPU being destroyed and recreated.
 * Exit 0 = pass; 2 = not all threads reached the wait; 3 = wrong result;
 * 4 = spawning a child failed; 5 = a child failed. */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

#define THREADS 45
#define CHILDREN 2

static HANDLE go;
static volatile LONG ready;
static volatile LONG bad;
static volatile int iters = 20000;
static volatile unsigned long long mul = 0x9E3779B97F4A7C15ull;

__attribute__((noinline)) static double spin(double x, int n) {
    for (int i = 0; i < n; i++) x = x * 1.0000001 + 0.5;
    return x;
}

static DWORD WINAPI worker(LPVOID arg) {
    int id = (int)(INT_PTR)arg;
    double a = spin((double)id, iters);
    unsigned long long k = (unsigned long long)id * mul;
    InterlockedIncrement(&ready);
    WaitForSingleObject(go, INFINITE);
    double b = spin((double)id, iters);
    if (a != b || k != (unsigned long long)id * mul)
        InterlockedIncrement(&bad);
    return (DWORD)id;
}

static int run_threads(void) {
    HANDLE th[THREADS];
    /* Named so every child waits on the same event: the parent sets it only
     * once all children have every thread parked, so no child can finish and
     * hand its vCPUs to the next one. */
    go = CreateEventW(NULL, TRUE, FALSE, L"vcpu_yield_go");
    HANDLE parked = CreateSemaphoreW(NULL, 0, CHILDREN, L"vcpu_yield_parked");
    if (!go || !parked) { printf("named objects failed\n"); return 1; }
    for (int i = 0; i < THREADS; i++) {
        th[i] = CreateThread(NULL, 0, worker, (LPVOID)(INT_PTR)i, 0, NULL);
        if (!th[i]) { printf("CreateThread %d failed\n", i); return 1; }
    }
    for (int t = 0; t < 3000 && ready < THREADS; t++) Sleep(10);
    if (ready < THREADS) { printf("only %ld/%d threads reached the wait\n", ready, THREADS); return 2; }
    ReleaseSemaphore(parked, 1, NULL);
    for (int i = 0; i < THREADS; i++) {
        WaitForSingleObject(th[i], INFINITE);
        DWORD code = 0;
        GetExitCodeThread(th[i], &code);
        if (code != (DWORD)i) { printf("thread %d exit %lu\n", i, code); return 3; }
        CloseHandle(th[i]);
    }
    if (bad) { printf("%ld threads lost register state\n", bad); return 3; }
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "child") == 0) return run_threads();
    /* The suite stages a copy of this exe at the bottle's drive_c root. */
    const WCHAR *self = L"C:\\vcpu_yield.exe";
    WCHAR cmd[MAX_PATH + 16];
    swprintf(cmd, MAX_PATH + 16, L"\"%ls\" child", self);
    HANDLE go_all = CreateEventW(NULL, TRUE, FALSE, L"vcpu_yield_go");
    HANDLE parked = CreateSemaphoreW(NULL, 0, CHILDREN, L"vcpu_yield_parked");
    if (!go_all || !parked) { printf("named objects failed\n"); return 1; }
    PROCESS_INFORMATION pi[CHILDREN];
    for (int i = 0; i < CHILDREN; i++) {
        STARTUPINFOW si = { sizeof(si) };
        if (!CreateProcessW(self, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi[i])) {
            printf("CreateProcessW failed: %lu\n", GetLastError());
            return 4;
        }
    }
    for (int i = 0; i < CHILDREN; i++) {
        if (WaitForSingleObject(parked, 60000) != WAIT_OBJECT_0) {
            printf("children did not all park\n");
            SetEvent(go_all);
            return 2;
        }
    }
    SetEvent(go_all);
    int rc = 0;
    for (int i = 0; i < CHILDREN; i++) {
        DWORD code = 99;
        WaitForSingleObject(pi[i].hProcess, INFINITE);
        GetExitCodeProcess(pi[i].hProcess, &code);
        if (code != 0) { printf("child %d exit %lu\n", i, code); rc = 5; }
    }
    if (rc == 0) printf("vcpu_yield ok: %d processes x %d threads\n", CHILDREN, THREADS);
    return rc;
}
