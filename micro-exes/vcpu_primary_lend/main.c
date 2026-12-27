/* vcpu_primary_lend: the primary thread lends its vCPU while it waits.
 * A child process (argv[1] == "hog") keeps HOGS of the VM's 64 vCPUs busy,
 * so the parent's primary plus its WORKERS threads need one vCPU more than is
 * left. Every worker parks on an event, the primary releases them and blocks
 * in WaitForMultipleObjects, and the workers then spin at a barrier that only
 * opens once all of them run at once — which needs the primary's vCPU.
 * Exit 0 = pass; 2 = the barrier timed out; 3 = spawning the hog failed. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define WORKERS 62
#define HOGS 2 /* WORKERS + HOGS = the VM's 64 vCPUs */

static HANDLE go;
static volatile LONG arrived;
static volatile LONG timed_out;

static DWORD WINAPI worker(LPVOID arg) {
    (void)arg;
    WaitForSingleObject(go, INFINITE);
    InterlockedIncrement(&arrived);
    DWORD start = GetTickCount();
    while (arrived < WORKERS) {
        if (GetTickCount() - start > 20000) {
            InterlockedExchange(&timed_out, 1);
            return 1;
        }
        YieldProcessor();
    }
    return 0;
}

static HANDLE hog_done;
static volatile LONG hogs_up;

/* Spin, never park: this vCPU stays taken. */
static DWORD WINAPI hog_spin(LPVOID arg) {
    (void)arg;
    InterlockedIncrement(&hogs_up);
    while (WaitForSingleObject(hog_done, 0) == WAIT_TIMEOUT) {
        for (volatile int i = 0; i < 100000; i++) {}
    }
    return 0;
}

static int hog(void) {
    hog_done = OpenEventW(SYNCHRONIZE, FALSE, L"vcpu_primary_lend_done");
    HANDLE up = OpenEventW(EVENT_MODIFY_STATE, FALSE, L"vcpu_primary_lend_up");
    if (!hog_done || !up) return 1;
    for (int i = 1; i < HOGS; i++)
        if (!CreateThread(NULL, 0, hog_spin, NULL, 0, NULL)) return 1;
    InterlockedIncrement(&hogs_up);
    while (hogs_up < HOGS) YieldProcessor();
    SetEvent(up);
    while (WaitForSingleObject(hog_done, 0) == WAIT_TIMEOUT) {
        for (volatile int i = 0; i < 100000; i++) {}
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "hog") == 0) return hog();

    HANDLE done = CreateEventW(NULL, TRUE, FALSE, L"vcpu_primary_lend_done");
    HANDLE up = CreateEventW(NULL, TRUE, FALSE, L"vcpu_primary_lend_up");
    go = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!done || !up || !go) return 1;

    wchar_t self[MAX_PATH], cmd[MAX_PATH + 16];
    GetModuleFileNameW(NULL, self, MAX_PATH);
    swprintf(cmd, MAX_PATH + 16, L"\"%ls\" hog", self);
    STARTUPINFOW si = { sizeof si };
    PROCESS_INFORMATION pi;
    if (!CreateProcessW(NULL, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) { printf("CreateProcess failed: %lu\n", GetLastError()); return 3; }
    if (WaitForSingleObject(up, 20000) != WAIT_OBJECT_0) { printf("hog never came up\n"); return 3; }

    HANDLE threads[WORKERS];
    for (int i = 0; i < WORKERS; i++) {
        threads[i] = CreateThread(NULL, 0, worker, NULL, 0, NULL);
        if (!threads[i]) {
            printf("CreateThread %d failed: %lu\n", i, GetLastError());
            return 1;
        }
    }
    Sleep(200); /* let every worker reach its park */
    SetEvent(go);
    WaitForMultipleObjects(WORKERS, threads, TRUE, INFINITE);
    SetEvent(done);
    WaitForSingleObject(pi.hProcess, 20000);
    if (timed_out) {
        printf("vcpu_primary_lend: barrier timed out (%ld/%d arrived)\n", arrived, WORKERS);
        return 2;
    }
    printf("vcpu_primary_lend ok\n");
    return 0;
}
