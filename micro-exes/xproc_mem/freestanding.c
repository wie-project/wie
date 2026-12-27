/*
 * Cross-process memory, freestanding (no CRT) parent half.
 *
 * Chromium's sandbox broker allocates the child's interception buffer with
 * `VirtualAllocEx` and fills it with `WriteProcessMemory` BEFORE the child
 * executes an instruction; `ReadProcessMemory` brings the child's answer back,
 * and `VirtualQueryEx` describes the child's page. Every one of those calls
 * names the CHILD's address space while one of its arguments or out-parameters
 * lives in the PARENT's, which is the shape this fixture exists to pin:
 *
 *   A) the parent allocates a page in the child and writes a fixed string into
 *      it with `WriteProcessMemory`;
 *   B) the child reads that string out of the address the parent told it and
 *      writes its own answer at an offset into the same page;
 *   C) the parent reads the answer back with `ReadProcessMemory`, sees the page
 *      as the child's committed memory with `VirtualQueryEx`, and releases it
 *      with `VirtualFreeEx`.
 *
 * Two inherited pipes carry the handshake, because the child's base is
 * per-process and known only after the allocation:
 *
 *   base pipe  (parent → child, the child's stdin): "<base> <ready handle>\n",
 *              then one byte ("D") when the parent is done reading the page;
 *   ready pipe (child → parent): one byte ("R") once the child's answer is in
 *              the page.
 *
 * The child cannot exit before C, and C cannot run before B: a terminated
 * process's address space is gone, so reading the page after the child exited
 * would prove nothing.
 *
 * No CRT, no heap, no printf: every step reports as an exit code and an
 * `OutputDebugStringA` marker, so a heap fault cannot mask a memory fault.
 *
 * Exit codes: 1 CreatePipe/SetHandleInformation; 2 CreateProcessW;
 * 3 VirtualAllocEx; 4 WriteProcessMemory; 5 the hand-off write; 6 the child
 * never reported; 7 ReadProcessMemory of the child's answer; 8 the child's
 * bytes are not what it wrote; 9 the parent's own bytes did not survive the
 * round trip; 10 VirtualQueryEx; 11 the queried page is not the child's
 * committed page; 12 VirtualFreeEx; 13 the child did not exit; 14 the child
 * exited non-zero (its code is in the marker).
 *
 * The suite stages `xproc_mem_child_fs.exe` at drive_c's root.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_mem: " x)

#define CHILD_PATH L"C:\\xproc_mem_child_fs.exe"

/* The page the parent allocates in the child. */
#define ALLOC_SIZE 4096u

/* What the parent writes into the child's page, and what the child writes back.
 * Fixed-size so no strlen is needed. The child's answer starts at
 * PARENT_LEN so the two ranges cannot overlap. */
static const char PARENT_BYTES[] = "interception";
#define PARENT_LEN 12
static const char CHILD_BYTES[] = "child-was-here";
#define CHILD_LEN 14
#define CHILD_OFFSET PARENT_LEN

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
    HANDLE base_read = NULL;
    HANDLE base_write = NULL;
    HANDLE ready_read = NULL;
    HANDLE ready_write = NULL;
    void *child_page;
    char answer[CHILD_LEN + 1];
    char echo[PARENT_LEN + 1];
    char ready = 0;
    MEMORY_BASIC_INFORMATION mbi;
    SIZE_T moved = 0;
    DWORD written = 0;
    DWORD child_code = 0;
    wchar_t message[96];
    wchar_t *cursor;

    zero_bytes(&sa, sizeof(sa));
    zero_bytes(&si, sizeof(si));
    zero_bytes(&pi, sizeof(pi));
    zero_bytes(answer, sizeof(answer));
    zero_bytes(echo, sizeof(echo));
    zero_bytes(&mbi, sizeof(mbi));

    sa.nLength = sizeof(sa);
    sa.bInheritHandle = TRUE;
    sa.lpSecurityDescriptor = NULL;
    if (!CreatePipe(&base_read, &base_write, &sa, 0)) {
        MARK("1 CreatePipe base");
        ExitProcess(1);
    }
    if (!CreatePipe(&ready_read, &ready_write, &sa, 0)) {
        MARK("1 CreatePipe ready");
        ExitProcess(1);
    }
    /* Only the ends the child uses cross the spawn: its stdin, and the end it
     * writes the readiness byte on. The parent's own ends stay private, so the
     * child cannot see a writer on its own stdin pipe. */
    if (!SetHandleInformation(base_read, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) ||
        !SetHandleInformation(base_write, HANDLE_FLAG_INHERIT, 0) ||
        !SetHandleInformation(ready_write, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) ||
        !SetHandleInformation(ready_read, HANDLE_FLAG_INHERIT, 0)) {
        MARK("1 SetHandleInformation");
        ExitProcess(1);
    }

    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = base_read;
    si.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    if (!CreateProcessW(NULL, CHILD_PATH, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
        MARK("2 CreateProcessW");
        ExitProcess(2);
    }
    CloseHandle(base_read);
    CloseHandle(ready_write);

    /* A) allocate the child's page. `MEM_COMMIT | MEM_RESERVE`,
     * `PAGE_READWRITE`, no requested base: the base is the CHILD's to pick. */
    child_page = VirtualAllocEx(
        pi.hProcess, NULL, ALLOC_SIZE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if (child_page == NULL) {
        MARK("3 VirtualAllocEx");
        ExitProcess(3);
    }
    moved = 0;
    if (!WriteProcessMemory(pi.hProcess, child_page, PARENT_BYTES, PARENT_LEN, &moved) ||
        moved != PARENT_LEN) {
        MARK("4 WriteProcessMemory");
        ExitProcess(4);
    }

    /* The child's base (so it can read what the parent wrote) and the end it
     * reports readiness on. Inheritance keeps the parent's handle values, which
     * is what makes the number portable at all. */
    cursor = message;
    cursor = append_decimal(cursor, (unsigned long long)(size_t)child_page);
    *cursor++ = L' ';
    cursor = append_decimal(cursor, (unsigned long long)(size_t)ready_write);
    *cursor++ = L'\n';
    if (!WriteFile(
            base_write,
            message,
            (DWORD)((cursor - message) * sizeof(wchar_t)),
            &written,
            NULL)) {
        MARK("5 WriteFile hand-off");
        ExitProcess(5);
    }

    /* B until the child says it is done — the page is the child's, and a
     * terminated child's address space is gone. */
    if (!ReadFile(ready_read, &ready, 1, &written, NULL) || written != 1 ||
        ready != 'R') {
        MARK("6 the child never reported");
        ExitProcess(6);
    }

    /* C) the child's answer, read out of the CHILD's address space. */
    moved = 0;
    if (!ReadProcessMemory(
            pi.hProcess, (char *)child_page + CHILD_OFFSET, answer, CHILD_LEN, &moved) ||
        moved != CHILD_LEN) {
        MARK("7 ReadProcessMemory");
        ExitProcess(7);
    }
    if (!bytes_equal(answer, CHILD_BYTES, CHILD_LEN)) {
        MARK("8 the child's bytes are not what it wrote");
        ExitProcess(8);
    }
    /* And the parent's own bytes are still where it put them: one page, both
     * sides reading it. */
    moved = 0;
    if (!ReadProcessMemory(pi.hProcess, child_page, echo, PARENT_LEN, &moved) ||
        moved != PARENT_LEN ||
        !bytes_equal(echo, PARENT_BYTES, PARENT_LEN)) {
        MARK("9 the parent's own bytes did not survive the round trip");
        ExitProcess(9);
    }

    /* The page really is the child's committed private memory. */
    if (!VirtualQueryEx(pi.hProcess, child_page, &mbi, sizeof(mbi))) {
        MARK("10 VirtualQueryEx");
        ExitProcess(10);
    }
    if (mbi.State != MEM_COMMIT || mbi.Protect != PAGE_READWRITE ||
        mbi.BaseAddress != child_page) {
        MARK("11 the queried page is not the child's committed page");
        ExitProcess(11);
    }

    if (!VirtualFreeEx(pi.hProcess, child_page, 0, MEM_RELEASE)) {
        MARK("12 VirtualFreeEx");
        ExitProcess(12);
    }

    /* Release the child: it exits once it has this byte. */
    written = 0;
    if (!WriteFile(base_write, "D", 1, &written, NULL)) {
        MARK("13 WriteFile release");
        ExitProcess(13);
    }
    CloseHandle(base_write);
    CloseHandle(ready_read);

    if (WaitForSingleObject(pi.hProcess, 10000) != WAIT_OBJECT_0) {
        MARK("13 the child did not exit");
        ExitProcess(13);
    }
    if (!GetExitCodeProcess(pi.hProcess, &child_code) || child_code != 0) {
        wchar_t note[48];
        wchar_t *note_cursor = note;
        note_cursor = append_decimal(note_cursor, (unsigned long long)child_code);
        *note_cursor++ = L'\n';
        *note_cursor = 0;
        OutputDebugStringW(L"xproc_mem: 14 child exit code ");
        OutputDebugStringW(note);
        ExitProcess(14);
    }

    MARK("ok: VirtualAllocEx + WriteProcessMemory + ReadProcessMemory");
    ExitProcess(0);
}
