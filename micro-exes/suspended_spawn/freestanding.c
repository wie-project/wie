/*
 * `CREATE_SUSPENDED`, freestanding parent half.
 *
 * Chromium's sandbox creates EVERY child suspended, sets it up from the outside
 * (`VirtualAllocEx` / `WriteProcessMemory` into its address space, a job object,
 * a thread token), and only then either resumes it or kills it. Both halves of
 * that contract are measured here, because neither works unless the child's
 * session exists without its primary thread having executed an instruction:
 *
 *   variant A — create suspended, allocate a page in the child, write a value
 *               there, hand the address over its inherited stdin, then
 *               `ResumeThread`. The child reports the value it read as its own
 *               exit code, so the code being right proves the write landed in
 *               the CHILD's address space before the child ran.
 *   variant B — create suspended, then `TerminateProcess` it. It must never
 *               run: the child writes `C:\spawn_sentinel.txt` as its very first
 *               action, and this half asserts the file does not exist.
 *               `WaitForSingleObject` on the process handle must signal, and
 *               `GetExitCodeProcess` must report the code the parent set.
 *
 * Variant A also checks the sentinel it DELETED first is there afterwards, so a
 * stale file cannot make variant B pass for the wrong reason.
 *
 * No CRT, no heap, no printf: every step reports as an exit code and an
 * `OutputDebugStringA` marker.
 *
 * Exit codes: 1 CreatePipe; 2 SetHandleInformation; 3 CreateProcessW
 * (suspended); 4 the suspended child was already running (GetExitCodeProcess
 * was not STILL_ACTIVE); 5 VirtualAllocEx; 6 WriteProcessMemory; 7 the hand-off
 * write; 8 ResumeThread did not report the previous count 1; 9
 * WaitForSingleObject timed out; 10 the child's exit code is not the value that
 * was written; 11 the sentinel is missing after the child ran (the child never
 * ran, so nothing here means anything); 12 the child never signalled
 * waitability while suspended; 13 TerminateProcess of the suspended child;
 * 14 WaitForSingleObject on the killed child timed out (a suspended child the
 * parent killed must signal); 15 GetExitCodeProcess is not the code
 * TerminateProcess was given; 16 the killed child RAN — its sentinel exists;
 * 17 CloseHandle of the process handle.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("suspended_spawn: " x)
#define CHILD L"C:\\suspended_spawn_child_fs.exe"
#define SENTINEL L"C:\\spawn_sentinel.txt"

/* The value variant A writes into the child and expects back as its exit code.
 * Anything but 0/1/STILL_ACTIVE, so a `main` that returned without reading the
 * page cannot produce it by accident. */
#define WRITTEN_VALUE 0x2A2Au

/* Zero a struct without the CRT (`memset` is a CRT symbol; `volatile` stops the
 * compiler from re-forming the call). */
static void zero_bytes(void *target, unsigned long length) {
    volatile char *bytes = (volatile char *)target;
    unsigned long i;

    for (i = 0; i < length; i++) {
        bytes[i] = 0;
    }
}

/* Render `value` as "<decimal>\n" for the child's stdin. Returns the length. */
static unsigned long decimal_line(wchar_t *out, unsigned long long value) {
    wchar_t digits[32];
    unsigned long count = 0;
    unsigned long i;

    do {
        digits[count++] = (wchar_t)(L'0' + (wchar_t)(value % 10));
        value /= 10;
    } while (value != 0 && count < sizeof(digits) / sizeof(digits[0]));
    for (i = 0; i < count; i++) {
        out[i] = digits[count - 1 - i];
    }
    out[count] = L'\n';
    return count + 1;
}

/* The full path for `lpApplicationName`/`lpCommandLine`, plus a writable copy
 * because `CreateProcessW` may modify the command line string. */
static void copy_string(wchar_t *out, const wchar_t *in, unsigned long capacity) {
    unsigned long i = 0;

    while (in[i] != 0 && i + 1 < capacity) {
        out[i] = in[i];
        i++;
    }
    out[i] = 0;
}

/*
 * Create the child suspended on a stdin pipe this process writes its hand-off
 * to. Returns TRUE with `*process` / `*thread` / `*hand_off` filled in.
 */
static BOOL spawn_suspended(HANDLE *process, HANDLE *thread, HANDLE *hand_off, DWORD *error) {
    SECURITY_ATTRIBUTES inherit;
    STARTUPINFOW startup;
    PROCESS_INFORMATION child;
    wchar_t app_name[128];
    wchar_t command_line[160];
    HANDLE child_stdin = INVALID_HANDLE_VALUE;
    HANDLE parent_write = INVALID_HANDLE_VALUE;
    DWORD exit_code = 0;

    zero_bytes(&inherit, sizeof(inherit));
    zero_bytes(&startup, sizeof(startup));
    zero_bytes(&child, sizeof(child));
    zero_bytes(app_name, sizeof(app_name));
    zero_bytes(command_line, sizeof(command_line));

    inherit.nLength = sizeof(inherit);
    inherit.bInheritHandle = TRUE;

    if (!CreatePipe(&child_stdin, &parent_write, &inherit, 0)) {
        *error = 1;
        return FALSE;
    }
    /* The child's end is inherited; this process's write end must not be, or the
     * child would hold the only other end of its own stdin. */
    if (!SetHandleInformation(parent_write, HANDLE_FLAG_INHERIT, 0)) {
        *error = 2;
        return FALSE;
    }

    startup.cb = sizeof(startup);
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = child_stdin;
    startup.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);

    copy_string(app_name, CHILD, sizeof(app_name) / sizeof(app_name[0]));
    copy_string(command_line, CHILD, sizeof(command_line) / sizeof(command_line[0]));

    if (!CreateProcessW(app_name, command_line, NULL, NULL, TRUE, CREATE_SUSPENDED, NULL, NULL,
                        &startup, &child)) {
        MARK("3 CreateProcessW(CREATE_SUSPENDED)");
        *error = 3;
        CloseHandle(child_stdin);
        CloseHandle(parent_write);
        return FALSE;
    }
    CloseHandle(child_stdin);

    /* The child exists but has not run: its exit code is still STILL_ACTIVE. */
    if (!GetExitCodeProcess(child.hProcess, &exit_code) || exit_code != STILL_ACTIVE) {
        MARK("4 the suspended child was already running");
        TerminateProcess(child.hProcess, 1);
        CloseHandle(child.hThread);
        CloseHandle(child.hProcess);
        CloseHandle(parent_write);
        *error = 4;
        return FALSE;
    }

    *process = child.hProcess;
    *thread = child.hThread;
    *hand_off = parent_write;
    return TRUE;
}

/* Variant A: set the suspended child up, hand it the address, resume it, and
 * read the value back as its exit code. */
static DWORD resume_variant(void) {
    HANDLE process = INVALID_HANDLE_VALUE;
    HANDLE thread = INVALID_HANDLE_VALUE;
    HANDLE hand_off = INVALID_HANDLE_VALUE;
    unsigned int written_value = WRITTEN_VALUE;
    wchar_t line[32];
    unsigned long line_length;
    unsigned long long page;
    DWORD written = 0;
    DWORD exit_code = 0;
    DWORD resumed;
    DWORD error = 0;

    zero_bytes(line, sizeof(line));

    /* A stale sentinel from an earlier run would make variant B pass for the
     * wrong reason. */
    DeleteFileW(SENTINEL);

    if (!spawn_suspended(&process, &thread, &hand_off, &error)) {
        return error;
    }

    /* The page is allocated in the CHILD's address space, and filled before the
     * child has executed anything — the sequence the sandbox broker runs. */
    page = (unsigned long long)(size_t)VirtualAllocEx(process, NULL, 4096, MEM_COMMIT | MEM_RESERVE,
                                                     PAGE_READWRITE);
    if (page == 0) {
        MARK("5 VirtualAllocEx");
        TerminateProcess(process, 1);
        return 5;
    }
    if (!WriteProcessMemory(process, (void *)(size_t)page, &written_value,
                            sizeof(written_value), NULL)) {
        MARK("6 WriteProcessMemory");
        TerminateProcess(process, 1);
        return 6;
    }

    line_length = decimal_line(line, page);
    if (!WriteFile(hand_off, line, line_length * sizeof(wchar_t), &written, NULL) ||
        written != line_length * sizeof(wchar_t)) {
        MARK("7 the hand-off write");
        TerminateProcess(process, 1);
        return 7;
    }

    /* The contract: one resume takes the CREATE_SUSPENDED thread from 1 to 0. */
    resumed = ResumeThread(thread);
    if (resumed != 1) {
        MARK("8 ResumeThread did not report the previous count 1");
        TerminateProcess(process, 1);
        return 8;
    }

    if (WaitForSingleObject(process, 20000) != WAIT_OBJECT_0) {
        MARK("9 WaitForSingleObject timed out");
        TerminateProcess(process, 1);
        return 9;
    }
    if (!GetExitCodeProcess(process, &exit_code) || exit_code != WRITTEN_VALUE) {
        MARK("10 the child's exit code is not the value written into it");
        return 10;
    }
    /* Positive control: this child DID run, so variant B's absent sentinel means
     * "it never ran" rather than "nothing writes that file". */
    if (GetFileAttributesW(SENTINEL) == INVALID_FILE_ATTRIBUTES) {
        MARK("11 the sentinel is missing after a resumed child exited");
        return 11;
    }
    DeleteFileW(SENTINEL);

    if (!CloseHandle(thread)) {
        return 17;
    }
    if (!CloseHandle(process)) {
        return 17;
    }
    MARK("ok: a suspended child ran only after ResumeThread, with the parent's bytes in it");
    return 0;
}

/* Variant B: kill the suspended child. It must never run. */
static DWORD terminate_variant(void) {
    HANDLE process = INVALID_HANDLE_VALUE;
    HANDLE thread = INVALID_HANDLE_VALUE;
    HANDLE hand_off = INVALID_HANDLE_VALUE;
    DWORD exit_code = 0;
    DWORD error = 0;

    DeleteFileW(SENTINEL);

    if (!spawn_suspended(&process, &thread, &hand_off, &error)) {
        return error;
    }
    /* Closing the write end of the child's stdin cannot matter: the child never
     * reads it, because it never runs. Keeping it open risks nothing either, but
     * closing it keeps this half from holding a handle the child would block on
     * if the emulator ever did start it. */
    CloseHandle(hand_off);

    if (!TerminateProcess(process, 7)) {
        MARK("13 TerminateProcess of the suspended child");
        return 13;
    }
    /* The wait a guest relies on to reap a failed launch. It must not wait for a
     * child that has to run first, and it must not hang. */
    if (WaitForSingleObject(process, 20000) != WAIT_OBJECT_0) {
        MARK("14 WaitForSingleObject on the killed suspended child timed out");
        return 14;
    }
    if (!GetExitCodeProcess(process, &exit_code) || exit_code != 7) {
        MARK("15 GetExitCodeProcess is not the code TerminateProcess was given");
        return 15;
    }
    /* THE regression assertion: before `CREATE_SUSPENDED` was honoured, this
     * child ran to its own exit and left the sentinel behind — one orphan GPU
     * process per failed launch. */
    if (GetFileAttributesW(SENTINEL) != INVALID_FILE_ATTRIBUTES) {
        MARK("16 the killed child RAN: its sentinel exists");
        DeleteFileW(SENTINEL);
        return 16;
    }

    CloseHandle(thread);
    if (!CloseHandle(process)) {
        return 17;
    }
    MARK("ok: a terminated suspended child never executed an instruction");
    return 0;
}

void entry(void) {
    DWORD status;

    status = resume_variant();
    if (status != 0) {
        ExitProcess(status);
    }
    status = terminate_variant();
    if (status != 0) {
        ExitProcess(status);
    }
    MARK("ok: both suspended-spawn variants");
    ExitProcess(0);
}
