/*
 * Cross-process `DuplicateHandle`, freestanding (no CRT) parent half.
 *
 * Chromium's Mojo broker hands a peer the handles it needs with
 * `DuplicateHandle(hSourceProcess, hSource, hTargetProcess, …)` — the target
 * being a process handle from `CreateProcess`, and the source sometimes being
 * the *parent's* table rather than the caller's. This fixture proves both
 * directions, with an event for each so a single object cannot satisfy both
 * checks:
 *
 *   A) parent → child: the parent duplicates an event and a section INTO the
 *      child's handle table (`hTargetProcess = pi.hProcess`); the child signals
 *      the event it was given and writes into the section it was given.
 *   B) child → parent: the child opens the parent (`OpenProcess(ppid)`) and
 *      duplicates an event OUT of the parent's table
 *      (`hSourceProcess = the parent's handle`), then signals it.
 *
 * The values themselves travel over an inherited anonymous pipe (the child's
 * stdin), because a handle duplicated into a process is only usable there —
 * the number is per-process, and the parent learns it after the spawn.
 *
 * No CRT, no heap, no printf: every step reports as an exit code and an
 * `OutputDebugStringA` marker, so a heap fault cannot mask a handle fault.
 *
 * Exit codes: 1 CreateEventW; 2 CreateFileMappingW; 3 MapViewOfFile (the
 * parent's "from-parent" bytes); 4 CreatePipe/SetHandleInformation;
 * 5 CreateProcessW; 6 DuplicateHandle(event → child); 7 DuplicateHandle(section
 * → child); 8 the hand-off write; 9 the child did not exit; 10 the child exited
 * non-zero (its code is in the marker); 11 the event duplicated INTO the child
 * was not signalled; 12 the event pulled OUT of the parent was not signalled;
 * 13 the section does not carry the child's bytes; 14 the parent's second
 * MapViewOfFile.
 *
 * The suite stages `xproc_dup_child_fs.exe` at drive_c's root.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_dup: " x)

#define CHILD_PATH L"C:\\xproc_dup_child_fs.exe"

/* What the parent writes into the section before the child runs, and what the
 * child writes back. Fixed-size so no strlen is needed. */
static const char PARENT_BYTES[] = "from-parent";
static const char CHILD_BYTES[] = "from-child";
#define PARENT_LEN 11
#define CHILD_LEN 10
/* Where the child's bytes land, clear of the parent's. */
#define CHILD_OFFSET 32

/* Zero a struct without the CRT: `ZeroMemory` lowers to `memset`, which is a
 * CRT symbol and this target is `-nostdlib`. `volatile` keeps the compiler from
 * turning the loop back into a `memset` call. */
static void zero_bytes(void *target, unsigned long length) {
    volatile char *bytes = (volatile char *)target;
    unsigned long i;

    for (i = 0; i < length; i++) {
        bytes[i] = 0;
    }
}

/* Decimal digits into `out` (no CRT), returns the next free slot. */
static wchar_t *append_decimal(wchar_t *out, unsigned long long value) {
    wchar_t digits[24];
    int count = 0;
    int i;

    if (value == 0) {
        *out++ = L'0';
        return out;
    }
    while (value > 0 && count < 24) {
        digits[count++] = (wchar_t)(L'0' + (value % 10));
        value /= 10;
    }
    for (i = count - 1; i >= 0; i--) {
        *out++ = digits[i];
    }
    return out;
}

/* Byte-compare two fixed-size buffers (no CRT `memcmp`). */
static int bytes_equal(const char *left, const char *right, unsigned long length) {
    unsigned long i;

    for (i = 0; i < length; i++) {
        if (left[i] != right[i]) {
            return 0;
        }
    }
    return 1;
}

void entry(void) {
    SECURITY_ATTRIBUTES sa;
    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    HANDLE read_end = NULL;
    HANDLE write_end = NULL;
    HANDLE into_child = NULL;
    HANDLE pulled_by_child = NULL;
    HANDLE section = NULL;
    HANDLE child_event = NULL;
    HANDLE child_section = NULL;
    void *view;
    wchar_t message[128];
    wchar_t *cursor;
    DWORD written = 0;
    DWORD child_code = 0;
    DWORD i;

    zero_bytes(&sa, sizeof(sa));
    zero_bytes(&si, sizeof(si));
    zero_bytes(&pi, sizeof(pi));

    /* A) the event the parent duplicates INTO the child. */
    into_child = CreateEventW(NULL, TRUE, FALSE, NULL);
    /* B) the event the child pulls OUT of the parent's table. */
    pulled_by_child = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (into_child == NULL || pulled_by_child == NULL) {
        MARK("1 CreateEventW");
        ExitProcess(1);
    }

    /* An ANONYMOUS pagefile-backed section: what
     * base::UnsafeSharedMemoryRegion creates on Windows. */
    section = CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, 4096, NULL);
    if (section == NULL) {
        MARK("2 CreateFileMappingW");
        ExitProcess(2);
    }
    view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0);
    if (view == NULL) {
        MARK("3 MapViewOfFile");
        ExitProcess(3);
    }
    for (i = 0; i < PARENT_LEN; i++) {
        ((char *)view)[i] = PARENT_BYTES[i];
    }
    UnmapViewOfFile(view);

    sa.nLength = sizeof(sa);
    sa.bInheritHandle = TRUE;
    sa.lpSecurityDescriptor = NULL;
    if (!CreatePipe(&read_end, &write_end, &sa, 0)) {
        MARK("4 CreatePipe");
        ExitProcess(4);
    }
    if (!SetHandleInformation(read_end, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        MARK("4 SetHandleInformation");
        ExitProcess(4);
    }

    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = read_end;
    si.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    /* bInheritHandles = TRUE is only for the pipe that carries the values; the
     * handles themselves travel by duplication, which is the point. */
    if (!CreateProcessW(NULL, CHILD_PATH, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        MARK("5 CreateProcessW");
        ExitProcess(5);
    }
    CloseHandle(read_end);

    /* Direction A: copy into the child's table. */
    if (!DuplicateHandle(
            GetCurrentProcess(), into_child, pi.hProcess, &child_event, 0, FALSE, 0)) {
        MARK("6 DuplicateHandle event into child");
        ExitProcess(6);
    }
    if (!DuplicateHandle(
            GetCurrentProcess(), section, pi.hProcess, &child_section, 0, FALSE, 0)) {
        MARK("7 DuplicateHandle section into child");
        ExitProcess(7);
    }

    /* The child's own values, the parent's pid (so it can `OpenProcess` us) and
     * the parent-side handle it has to pull. */
    cursor = message;
    cursor = append_decimal(cursor, (unsigned long long)child_event);
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)child_section);
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)GetCurrentProcessId());
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)pulled_by_child);
    *cursor++ = L'\n';
    if (!WriteFile(
            write_end,
            message,
            (DWORD)((cursor - message) * sizeof(wchar_t)),
            &written,
            NULL)) {
        MARK("8 WriteFile hand-off");
        ExitProcess(8);
    }
    CloseHandle(write_end);

    if (WaitForSingleObject(pi.hProcess, 10000) != WAIT_OBJECT_0) {
        MARK("9 child did not exit");
        ExitProcess(9);
    }
    if (!GetExitCodeProcess(pi.hProcess, &child_code) || child_code != 0) {
        wchar_t note[48];
        wchar_t *note_cursor = note;
        note_cursor = append_decimal(note_cursor, (unsigned long long)child_code);
        *note_cursor++ = L'\n';
        *note_cursor = 0;
        OutputDebugStringW(L"xproc_dup: 10 child exit code ");
        OutputDebugStringW(note);
        ExitProcess(10);
    }

    if (WaitForSingleObject(into_child, 0) != WAIT_OBJECT_0) {
        MARK("11 event duplicated into the child was not signalled");
        ExitProcess(11);
    }
    if (WaitForSingleObject(pulled_by_child, 0) != WAIT_OBJECT_0) {
        MARK("12 event pulled out of the parent was not signalled");
        ExitProcess(12);
    }

    view = MapViewOfFile(section, FILE_MAP_READ, 0, 0, 0);
    if (view == NULL) {
        MARK("14 MapViewOfFile");
        ExitProcess(14);
    }
    /* The parent's own bytes are still there, and the child's landed where it
     * said it would: one section, two processes, no inheritance. */
    if (!bytes_equal((const char *)view, PARENT_BYTES, PARENT_LEN) ||
        !bytes_equal((const char *)view + CHILD_OFFSET, CHILD_BYTES, CHILD_LEN)) {
        MARK("13 the section does not carry the child's bytes");
        ExitProcess(13);
    }
    UnmapViewOfFile(view);

    MARK("ok: both directions of DuplicateHandle");
    ExitProcess(0);
}
