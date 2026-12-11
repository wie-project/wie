/*
 * Live shared memory across guest processes, freestanding (no CRT) parent half.
 *
 * `xproc_dup_fs.exe` proves that a section handle crosses a process boundary and
 * that bytes travel — but it unmaps its view before the child runs and remaps
 * afterwards, so it passes on a *snapshot*: WIE copies a section into a private
 * guest allocation at `MapViewOfFile` and copies it back at `UnmapViewOfFile`.
 * Windows semantics are different: two views of one section are the same
 * physical pages, live, while both are mapped.
 *
 * Chromium's ipcz (Mojo) depends on the live kind. A `NodeLinkMemory` block is
 * an anonymous pagefile-backed section: the browser maps it, writes a message
 * into it, and the peer — which received the section by `DuplicateHandle` —
 * reads the bytes out of *its* view without either side ever unmapping. Under
 * the snapshot model each session keeps a private copy, so the peer reads zeros
 * and both sides wait on each other until Chromium's 15 s connection timeout
 * kills the child (`content/child/child_thread_impl.cc` `kConnectionTimeoutS`).
 *
 * This fixture holds both views open for the whole exchange:
 *
 *   1. the parent creates an anonymous section, maps it, and writes
 *      "from-parent" into its view;
 *   2. it spawns the child, and only THEN duplicates the section (and two
 *      events) into the child's table — after the spawn, so nothing the spawn
 *      does on the parent's behalf can push the parent's bytes across;
 *   3. the child maps the section and must see "from-parent";
 *   4. the child writes "from-child" at offset 32 and signals `ready`, keeping
 *      its own view mapped;
 *   5. the parent must see "from-child" in its own view, then signals `done`.
 *
 * Both checks are live-visibility checks: step 3 covers browser→child (the
 * message that never arrives) and step 5 covers child→browser.
 *
 * No CRT, no heap, no printf: every step reports as an exit code and an
 * `OutputDebugStringA` marker, so a heap fault cannot mask a section fault.
 *
 * Exit codes: 1 CreateEventW (x2); 2 CreateFileMappingW; 3 the parent's
 * MapViewOfFile; 4 CreatePipe/SetHandleInformation; 5 CreateProcessW;
 * 6 DuplicateHandle(section → child); 7 DuplicateHandle(ready → child);
 * 8 DuplicateHandle(done → child); 9 the hand-off write; 10 the child did not
 * exit; 11 the child exited non-zero (its code is in the marker);
 * 12 the parent's view does not carry the child's live write; 13 the parent's
 * own bytes vanished from its view; 14 the parent's second MapViewOfFile.
 *
 * The suite stages `xproc_share_child_fs.exe` at drive_c's root.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_share: " x)

#define CHILD_PATH L"C:\\xproc_share_child_fs.exe"

/* What the parent writes into its view, and what the child writes back. Fixed
 * size so no strlen is needed. */
static const char PARENT_BYTES[] = "from-parent";
static const char CHILD_BYTES[] = "from-child";
#define PARENT_LEN 11
#define CHILD_LEN 10
/* Where the child's bytes land, clear of the parent's. */
#define CHILD_OFFSET 32
/* One page: what `base::UnsafeSharedMemoryRegion` rounds every region up to. */
#define SECTION_LEN 4096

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
    HANDLE section = NULL;
    HANDLE ready = NULL;
    HANDLE done = NULL;
    HANDLE child_section = NULL;
    HANDLE child_ready = NULL;
    HANDLE child_done = NULL;
    void *view;
    wchar_t message[128];
    wchar_t *cursor;
    DWORD written = 0;
    DWORD child_code = 0;
    DWORD i;

    zero_bytes(&sa, sizeof(sa));
    zero_bytes(&si, sizeof(si));
    zero_bytes(&pi, sizeof(pi));

    /* `ready`: child → parent, "my bytes are in the section".
     * `done`:  parent → child, "I have looked, you may exit". Both are manual
     * reset and both are duplicated into the child below. */
    ready = CreateEventW(NULL, TRUE, FALSE, NULL);
    done = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (ready == NULL || done == NULL) {
        MARK("1 CreateEventW");
        ExitProcess(1);
    }

    /* An ANONYMOUS pagefile-backed section: what ipcz's `DriverMemory::Allocate`
     * creates on Windows for every Mojo memory block. */
    section = CreateFileMappingW(INVALID_HANDLE_VALUE, NULL, PAGE_READWRITE, 0, SECTION_LEN, NULL);
    if (section == NULL) {
        MARK("2 CreateFileMappingW");
        ExitProcess(2);
    }
    view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 0);
    if (view == NULL) {
        MARK("3 MapViewOfFile");
        ExitProcess(3);
    }
    /* Written into the VIEW and deliberately never unmapped: this is the write
     * the child has to be able to see. */
    for (i = 0; i < PARENT_LEN; i++) {
        ((char *)view)[i] = PARENT_BYTES[i];
    }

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
    /* `bInheritHandles = TRUE` only for the pipe that carries the values. The
     * section travels by duplication, and only AFTER this returns — which is
     * the point: a spawn-time flush cannot be what makes the child see bytes. */
    if (!CreateProcessW(NULL, CHILD_PATH, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        MARK("5 CreateProcessW");
        ExitProcess(5);
    }
    CloseHandle(read_end);

    if (!DuplicateHandle(
            GetCurrentProcess(), section, pi.hProcess, &child_section, 0, FALSE, 0)) {
        MARK("6 DuplicateHandle section into child");
        ExitProcess(6);
    }
    if (!DuplicateHandle(GetCurrentProcess(), ready, pi.hProcess, &child_ready, 0, FALSE, 0)) {
        MARK("7 DuplicateHandle ready into child");
        ExitProcess(7);
    }
    if (!DuplicateHandle(GetCurrentProcess(), done, pi.hProcess, &child_done, 0, FALSE, 0)) {
        MARK("8 DuplicateHandle done into child");
        ExitProcess(8);
    }

    cursor = message;
    cursor = append_decimal(cursor, (unsigned long long)child_section);
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)child_ready);
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)child_done);
    *cursor++ = L'\n';
    if (!WriteFile(
            write_end,
            message,
            (DWORD)((cursor - message) * sizeof(wchar_t)),
            &written,
            NULL)) {
        MARK("9 WriteFile hand-off");
        ExitProcess(9);
    }
    CloseHandle(write_end);

    /* The child has mapped the section, written its bytes and signalled
     * `ready`; its view is still mapped. */
    if (WaitForSingleObject(ready, 10000) != WAIT_OBJECT_0) {
        MARK("10 child never signalled ready");
        ExitProcess(10);
    }

    /* Child → parent, live: the bytes the child wrote into ITS view must be in
     * the parent's view while both are mapped. */
    if (!bytes_equal((const char *)view + CHILD_OFFSET, CHILD_BYTES, CHILD_LEN)) {
        MARK("12 the parent's view does not carry the child's live write");
        ExitProcess(12);
    }
    /* And the parent's own bytes are still where it put them. */
    if (!bytes_equal((const char *)view, PARENT_BYTES, PARENT_LEN)) {
        MARK("13 the parent's own bytes vanished from its view");
        ExitProcess(13);
    }

    SetEvent(done);

    if (WaitForSingleObject(pi.hProcess, 10000) != WAIT_OBJECT_0) {
        MARK("10 child did not exit");
        ExitProcess(10);
    }
    if (!GetExitCodeProcess(pi.hProcess, &child_code) || child_code != 0) {
        wchar_t note[48];
        wchar_t *note_cursor = note;
        note_cursor = append_decimal(note_cursor, (unsigned long long)child_code);
        *note_cursor++ = L'\n';
        *note_cursor = 0;
        OutputDebugStringW(L"xproc_share: 11 child exit code ");
        OutputDebugStringW(note);
        ExitProcess(11);
    }

    /* A second view of the same section, taken after both sides have written:
     * still the same bytes (the snapshot path passes the FIRST check only if
     * the parent's view was unmapped, which is exactly what this fixture does
     * not do). */
    if (!UnmapViewOfFile(view)) {
        MARK("14 UnmapViewOfFile");
        ExitProcess(14);
    }
    view = MapViewOfFile(section, FILE_MAP_READ, 0, 0, 0);
    if (view == NULL) {
        MARK("14 MapViewOfFile");
        ExitProcess(14);
    }
    if (!bytes_equal((const char *)view, PARENT_BYTES, PARENT_LEN) ||
        !bytes_equal((const char *)view + CHILD_OFFSET, CHILD_BYTES, CHILD_LEN)) {
        MARK("14 the section lost a side's bytes between the two maps");
        ExitProcess(14);
    }
    UnmapViewOfFile(view);

    MARK("ok: one section, two live views, both visible");
    ExitProcess(0);
}
