/*
 * CreateProcessW micro: spawn `C:\child_proc.exe` in-process, wait for it,
 * assert its exit code is 42 (the child's sentinel), and check that parent and
 * child agree on the child's identity.
 *
 * CRT-linked Win64 console app. Exercises the full process-wait surface:
 * CreateProcessW → WaitForSingleObject(process) → GetExitCodeProcess →
 * CloseHandle(both). Exits 0 on success, nonzero with a printed reason
 * otherwise.
 *
 * The identity half is what a multi-process guest depends on (Chromium,
 * Electron): the child's own `GetCurrentProcessId()` must equal the
 * `dwProcessId` this parent got back, `OpenProcess(dwProcessId)` must reach it,
 * `GetProcessId` must round-trip, `K32EnumProcesses` must list it, and the
 * child's `InheritedFromUniqueProcessId` must be this parent's pid. The child
 * publishes its view through `C:\child_pid.txt` because a guest child's stdout
 * belongs to the child's own session.
 *
 * Exit codes: 0 success; otherwise
 *   1  CreateProcessW failed
 *   2  PROCESS_INFORMATION not filled
 *   3  WaitForSingleObject did not signal
 *   4  GetExitCodeProcess failed
 *   5  the child's exit code was not 42
 *   6  the child reports this parent's pid
 *   7  GetProcessId(pi.hProcess) is not pi.dwProcessId
 *   8  OpenProcess(pi.dwProcessId) failed
 *   9  GetProcessId(OpenProcess(child)) is not pi.dwProcessId
 *  10  K32EnumProcesses does not list the child
 *  11  the child's published pid is not pi.dwProcessId
 *  12  the child's parent pid is not this process's pid
 *
 * The suite must stage child_proc.exe in the SAME bottle as this exe, at
 * the drive_c root (the spawn path is a compile-time `C:\child_proc.exe`).
 */

#include <windows.h>
#include <psapi.h>
#include <stdio.h>

#define CHILD_PID_FILE L"C:\\child_pid.txt"

/* Read the child's published "pid tid parent_pid" line. */
static int read_child_identity(DWORD *pid, DWORD *tid, DWORD *parent_pid) {
    HANDLE file;
    char line[96];
    DWORD read = 0;
    unsigned long a = 0, b = 0, c = 0;

    ZeroMemory(line, sizeof(line));
    file = CreateFileW(CHILD_PID_FILE, GENERIC_READ, FILE_SHARE_READ, NULL,
                       OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) {
        printf("spawn_child: child did not publish %ls (error %u)\n",
               CHILD_PID_FILE, (unsigned)GetLastError());
        return 0;
    }
    if (!ReadFile(file, line, sizeof(line) - 1, &read, NULL)) {
        CloseHandle(file);
        return 0;
    }
    CloseHandle(file);
    if (read == 0) {
        return 0;
    }
    if (sscanf(line, "%lu %lu %lu", &a, &b, &c) != 3) {
        printf("spawn_child: could not parse '%s'\n", line);
        return 0;
    }
    *pid = (DWORD)a;
    *tid = (DWORD)b;
    *parent_pid = (DWORD)c;
    return 1;
}

/* Whether `wanted` is in the pid list K32EnumProcesses reports. */
static int enumerated(DWORD wanted) {
    DWORD pids[32];
    DWORD needed = 0;
    DWORD count;
    DWORD i;

    ZeroMemory(pids, sizeof(pids));
    if (!K32EnumProcesses(pids, sizeof(pids), &needed)) {
        printf("spawn_child: K32EnumProcesses failed: %u\n", (unsigned)GetLastError());
        return 0;
    }
    count = needed / (DWORD)sizeof(DWORD);
    for (i = 0; i < count && i < 32; i++) {
        if (pids[i] == wanted) {
            return 1;
        }
    }
    printf("spawn_child: pid %lu not in the %lu enumerated pids\n",
           (unsigned long)wanted, (unsigned long)count);
    return 0;
}

int main(void) {
    PROCESS_INFORMATION pi;
    STARTUPINFOW si;
    DWORD wait_result;
    DWORD exit_code = 0;
    DWORD self_pid;
    DWORD child_pid = 0;
    DWORD child_tid = 0;
    DWORD child_parent = 0;
    HANDLE opened;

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
        printf("spawn_child: CreateProcessW failed: %u\n",
               (unsigned)GetLastError());
        return 1;
    }

    if (pi.hProcess == NULL || pi.dwProcessId == 0) {
        printf("spawn_child: PROCESS_INFORMATION not filled\n");
        return 2;
    }

    self_pid = GetCurrentProcessId();
    printf("spawn_child: self pid = %lu, child pid = %lu, child tid = %lu\n",
           (unsigned long)self_pid, (unsigned long)pi.dwProcessId,
           (unsigned long)pi.dwThreadId);
    if (pi.dwProcessId == self_pid) {
        printf("spawn_child: the child reports the PARENT's pid %lu\n",
               (unsigned long)self_pid);
        return 6;
    }

    if (GetProcessId(pi.hProcess) != pi.dwProcessId) {
        printf("spawn_child: GetProcessId(hProcess) = %lu, dwProcessId = %lu\n",
               (unsigned long)GetProcessId(pi.hProcess),
               (unsigned long)pi.dwProcessId);
        return 7;
    }

    /* OpenProcess by pid is how a parent addresses a process it did not create
     * (a sibling, a grandchild): it must resolve to the same pid back. */
    opened = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pi.dwProcessId);
    if (opened == NULL) {
        printf("spawn_child: OpenProcess(%lu) failed: %u\n",
               (unsigned long)pi.dwProcessId, (unsigned)GetLastError());
        return 8;
    }
    if (GetProcessId(opened) != pi.dwProcessId) {
        printf("spawn_child: GetProcessId(OpenProcess) = %lu, dwProcessId = %lu\n",
               (unsigned long)GetProcessId(opened), (unsigned long)pi.dwProcessId);
        CloseHandle(opened);
        return 9;
    }
    CloseHandle(opened);

    if (!enumerated(pi.dwProcessId)) {
        return 10;
    }

    wait_result = WaitForSingleObject(pi.hProcess, INFINITE);
    if (wait_result != WAIT_OBJECT_0) {
        printf("spawn_child: WaitForSingleObject returned %u\n",
               (unsigned)wait_result);
        return 3;
    }

    if (!GetExitCodeProcess(pi.hProcess, &exit_code)) {
        printf("spawn_child: GetExitCodeProcess failed\n");
        return 4;
    }
    printf("spawn_child: child exit code = %u\n", (unsigned)exit_code);
    if (exit_code != 42) {
        printf("spawn_child: expected 42\n");
        return 5;
    }

    if (!read_child_identity(&child_pid, &child_tid, &child_parent)) {
        return 11;
    }
    printf("spawn_child: child reported pid = %lu, tid = %lu, parent pid = %lu\n",
           (unsigned long)child_pid, (unsigned long)child_tid,
           (unsigned long)child_parent);
    if (child_pid != pi.dwProcessId) {
        printf("spawn_child: the child's own pid %lu != dwProcessId %lu\n",
               (unsigned long)child_pid, (unsigned long)pi.dwProcessId);
        return 11;
    }
    if (child_parent != self_pid) {
        printf("spawn_child: the child's parent pid %lu != our pid %lu\n",
               (unsigned long)child_parent, (unsigned long)self_pid);
        return 12;
    }

    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    printf("spawn_child: OK\n");
    return 0;
}
