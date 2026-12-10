/*
 * CreateProcessW from a WORKER thread micro: `CreateThread` a worker, let it
 * spawn `C:\child_proc.exe`, wait for the child, and assert its exit code is 42
 * (the child's sentinel). The main thread waits for the worker and checks it
 * succeeded.
 *
 * Chromium launches its child processes from worker threads, so the spawn path
 * must not be primary-only: a worker that hits the control signal and finds no
 * arm dies (and the guest sees a dead thread, not a FALSE return).
 *
 * CRT-linked Win64 console app. Exits 0 on success, nonzero with a printed
 * reason otherwise.
 *
 * The suite must stage child_proc.exe in the SAME bottle as this exe, at
 * the drive_c root (the spawn path is a compile-time `C:\child_proc.exe`).
 */

#include <windows.h>
#include <stdio.h>

/* Set by the worker: the child's observed exit code, or a failure sentinel. */
static volatile LONG g_child_exit_code = -1;

/* Set by main: the pid a worker thread must also report. Each guest thread
 * reads `GetCurrentProcessId` from its own TEB (`gs:[0x40]`), so a worker whose
 * TEB carried a different value would answer another process's pid. */
static volatile LONG g_main_pid = 0;

static DWORD WINAPI spawn_worker(LPVOID param) {
    PROCESS_INFORMATION pi;
    STARTUPINFOW si;
    DWORD exit_code = 0;
    (void)param;

    if ((LONG)GetCurrentProcessId() != g_main_pid) {
        printf("worker_spawn: worker pid %lu != main pid %ld\n",
               (unsigned long)GetCurrentProcessId(), (long)g_main_pid);
        return 15;
    }

    ZeroMemory(&pi, sizeof(pi));
    ZeroMemory(&si, sizeof(si));
    si.cb = sizeof(si);

    if (!CreateProcessW(
            L"C:\\child_proc.exe", /* lpApplicationName */
            NULL,                  /* lpCommandLine */
            NULL,                  /* lpProcessAttributes */
            NULL,                  /* lpThreadAttributes */
            FALSE,                 /* bInheritHandles */
            0,                     /* dwCreationFlags */
            NULL,                  /* lpEnvironment (inherit) */
            NULL,                  /* lpCurrentDirectory (inherit) */
            &si,                   /* lpStartupInfo */
            &pi)) {                /* lpProcessInformation */
        printf("worker_spawn: CreateProcessW failed on the worker: %u\n",
               (unsigned)GetLastError());
        return 10;
    }

    if (pi.hProcess == NULL || pi.dwProcessId == 0) {
        printf("worker_spawn: PROCESS_INFORMATION not filled\n");
        return 11;
    }

    if (WaitForSingleObject(pi.hProcess, INFINITE) != WAIT_OBJECT_0) {
        printf("worker_spawn: WaitForSingleObject did not signal\n");
        return 12;
    }

    if (!GetExitCodeProcess(pi.hProcess, &exit_code)) {
        printf("worker_spawn: GetExitCodeProcess failed\n");
        return 13;
    }
    printf("worker_spawn: child exit code = %u\n", (unsigned)exit_code);
    g_child_exit_code = (LONG)exit_code;

    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);

    if (exit_code != 42) {
        printf("worker_spawn: expected 42\n");
        return 14;
    }
    return 0;
}

int main(void) {
    HANDLE thread;
    DWORD tid = 0;
    DWORD wait_result;
    DWORD thread_code = 0;

    g_main_pid = (LONG)GetCurrentProcessId();
    thread = CreateThread(NULL, 0, spawn_worker, NULL, 0, &tid);
    if (thread == NULL || thread == INVALID_HANDLE_VALUE) {
        printf("worker_spawn: CreateThread failed: %u\n", (unsigned)GetLastError());
        return 1;
    }

    wait_result = WaitForSingleObject(thread, INFINITE);
    if (wait_result != WAIT_OBJECT_0) {
        printf("worker_spawn: WaitForSingleObject(thread) returned %u\n",
               (unsigned)wait_result);
        CloseHandle(thread);
        return 2;
    }
    if (!GetExitCodeThread(thread, &thread_code)) {
        printf("worker_spawn: GetExitCodeThread failed\n");
        CloseHandle(thread);
        return 3;
    }
    CloseHandle(thread);

    if (thread_code != 0) {
        printf("worker_spawn: worker exited %u\n", (unsigned)thread_code);
        return 4;
    }
    if (g_child_exit_code != 42) {
        printf("worker_spawn: child exit code not recorded (got %d)\n",
               (int)g_child_exit_code);
        return 5;
    }

    printf("worker_spawn: OK\n");
    return 0;
}
