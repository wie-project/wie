/*
 * Child process for the CreateProcessW micro (spawn_child / worker_spawn).
 *
 * CRT-linked Win64 console app. Prints its identity, publishes it to
 * `C:\child_pid.txt` so the PARENT can compare it with the
 * `PROCESS_INFORMATION` it got back, then exits with the sentinel code 42.
 *
 * The identity checks are the point of this fixture: the parent allocated a
 * distinct pid for us, so every in-guest answer must be that pid — the host
 * handler, the in-guest stub (which reads the TEB slot directly), the TEB
 * itself and `NtQueryInformationProcess`. Chromium and Electron name mojo
 * channels and shared memory by pid and then cross-check the child's
 * `GetCurrentProcessId()` against the parent's `dwProcessId`, so a child that
 * answers its parent's pid never finds the channel the parent created for it.
 *
 * Exit codes: 42 success (the sentinel the parent asserts); otherwise
 *   43  GetCurrentProcessId returned 0
 *   44  GetProcessId(GetCurrentProcess()) disagrees with GetCurrentProcessId
 *   45  TEB.ClientId.UniqueProcess disagrees with GetCurrentProcessId
 *   46  PROCESS_BASIC_INFORMATION.UniqueProcessId disagrees
 *   47  InheritedFromUniqueProcessId is 0 or is our own pid
 *   48  the identity file could not be written
 *
 * The suite must stage this exe in the SAME bottle as spawn_child.exe, at
 * the drive_c root (the parent spawns `C:\child_proc.exe`).
 */

#include <windows.h>
#include <winternl.h>
#include <stdio.h>

#define CHILD_PID_FILE L"C:\\child_pid.txt"

/* `TEB.ClientId.UniqueProcess`: the slot WIE's `GetCurrentProcessId` stub reads
 * in-guest, and the one the session writes its pid into at init. */
static unsigned long long teb_client_process(void) {
    unsigned long long value = 0;
    __asm__ volatile("movq %%gs:0x40, %0" : "=r"(value));
    return value;
}

/* Publish "pid tid parent_pid" for the parent to read after it reaps us. */
static int publish_identity(DWORD pid, DWORD tid, DWORD parent_pid) {
    HANDLE file;
    DWORD written = 0;
    char line[96];
    int len;

    len = sprintf(line, "%lu %lu %lu\n",
                  (unsigned long)pid, (unsigned long)tid, (unsigned long)parent_pid);
    if (len <= 0) {
        return 0;
    }
    file = CreateFileW(CHILD_PID_FILE, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) {
        return 0;
    }
    if (!WriteFile(file, line, (DWORD)len, &written, NULL)) {
        CloseHandle(file);
        return 0;
    }
    CloseHandle(file);
    return written == (DWORD)len;
}

int main(int argc, char **argv) {
    DWORD pid;
    DWORD tid;
    DWORD parent_pid = 0;
    unsigned long long teb_pid;
    PROCESS_BASIC_INFORMATION pbi;
    NTSTATUS status;

    printf("child alive\n");
    if (argc >= 1 && argv[0] != NULL) {
        printf("child argv[0] = %s\n", argv[0]);
    } else {
        printf("child argv[0] = <missing>\n");
    }

    pid = GetCurrentProcessId();
    tid = GetCurrentThreadId();
    printf("child pid = %lu tid = %lu\n", (unsigned long)pid, (unsigned long)tid);
    /* Chromium's `--enable-logging=stderr` children log to stderr, not stdout:
     * the line has to reach WIE's own stderr, or a child's failure is silent. */
    fprintf(stderr, "child stderr pid = %lu\n", (unsigned long)pid);
    fflush(stderr);
    if (pid == 0) {
        printf("child: GetCurrentProcessId returned 0\n");
        fflush(stdout);
        ExitProcess(43);
    }

    if (GetProcessId(GetCurrentProcess()) != pid) {
        printf("child: GetProcessId(GetCurrentProcess) = %lu, pid = %lu\n",
               (unsigned long)GetProcessId(GetCurrentProcess()), (unsigned long)pid);
        fflush(stdout);
        ExitProcess(44);
    }

    teb_pid = teb_client_process();
    if (teb_pid != (unsigned long long)pid) {
        printf("child: TEB.ClientId.UniqueProcess = %llu, pid = %lu\n",
               teb_pid, (unsigned long)pid);
        fflush(stdout);
        ExitProcess(45);
    }

    ZeroMemory(&pbi, sizeof(pbi));
    status = NtQueryInformationProcess(GetCurrentProcess(), ProcessBasicInformation,
                                       &pbi, sizeof(pbi), NULL);
    if (status != 0) {
        printf("child: NtQueryInformationProcess failed: %ld\n", (long)status);
        fflush(stdout);
        ExitProcess(46);
    }
    if ((DWORD)(ULONG_PTR)pbi.UniqueProcessId != pid) {
        printf("child: PBI.UniqueProcessId = %lu, pid = %lu\n",
               (unsigned long)(ULONG_PTR)pbi.UniqueProcessId, (unsigned long)pid);
        fflush(stdout);
        ExitProcess(46);
    }

    parent_pid = (DWORD)pbi.InheritedFromUniqueProcessId;
    if (parent_pid == 0 || parent_pid == pid) {
        printf("child: InheritedFromUniqueProcessId = %lu (own pid = %lu)\n",
               (unsigned long)parent_pid, (unsigned long)pid);
        fflush(stdout);
        ExitProcess(47);
    }
    printf("child parent pid = %lu\n", (unsigned long)parent_pid);

    if (!publish_identity(pid, tid, parent_pid)) {
        printf("child: could not write %ls\n", CHILD_PID_FILE);
        fflush(stdout);
        ExitProcess(48);
    }

    fflush(stdout);
    ExitProcess(42);
}
