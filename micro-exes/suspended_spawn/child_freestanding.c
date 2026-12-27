/*
 * Cross-process suspended spawn, freestanding CHILD half.
 *
 * Driven by `suspended_spawn_fs.exe`, which creates this process with
 * `CREATE_SUSPENDED`, sets it up from the outside, and then either resumes it or
 * kills it. Which of the two happened is visible from here, in this order:
 *
 *   1) BEFORE anything else, create `C:\spawn_sentinel.txt`. The parent deletes
 *      that file, creates this process suspended, and — in the variant that kills
 *      it — asserts the file never appears. So the first thing a started child
 *      does has to be observable: a sentinel written later could be missed
 *      because the child died on the way to it.
 *   2) Read the hand-off from this process's stdin: the decimal guest address the
 *      parent filled with `WriteProcessMemory` while this process was suspended.
 *   3) Read that address and EXIT WITH THE VALUE THE PARENT WROTE. The exit code
 *      is the proof: it can only be there if `VirtualAllocEx` +
 *      `WriteProcessMemory` landed in THIS address space before this process ran
 *      a single instruction.
 *
 * No CRT, no heap, no printf: every step reports as an exit code and an
 * `OutputDebugStringA` marker, so a heap fault cannot mask a memory fault.
 *
 * Exit codes: 40 stdin read; 41 malformed hand-off; 42 the sentinel file could
 * not be created; 43 the page the parent allocated is not readable here (the
 * allocation went to the wrong process).
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("suspended_spawn_child: " x)

/* The one file whose existence tells the parent whether this process ran. */
static const wchar_t SENTINEL[] = L"C:\\spawn_sentinel.txt";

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

/* The next space/newline-terminated decimal, or 0 at the end (no CRT). */
static unsigned long long next_number(const wchar_t **cursor) {
    const wchar_t *p = *cursor;
    unsigned long long value = 0;
    int seen = 0;

    while (*p == L' ' || *p == L'\n' || *p == L'\r') {
        p++;
    }
    while (*p >= L'0' && *p <= L'9') {
        value = value * 10 + (unsigned long long)(*p - L'0');
        p++;
        seen = 1;
    }
    *cursor = p;
    return seen ? value : 0;
}

void entry(void) {
    wchar_t buffer[128];
    const wchar_t *cursor;
    char *page;
    DWORD bytes = 0;
    unsigned long long base;
    unsigned int value = 0;
    unsigned long i;
    HANDLE sentinel;

    zero_bytes(buffer, sizeof(buffer));

    /* 1) The sentinel, before anything that can fail. */
    sentinel = CreateFileW(SENTINEL, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                           FILE_ATTRIBUTE_NORMAL, NULL);
    if (sentinel == INVALID_HANDLE_VALUE) {
        MARK("42 sentinel file");
        ExitProcess(42);
    }
    CloseHandle(sentinel);

    /* 2) The hand-off: the address the parent filled while this process was
     * suspended. */
    if (!ReadFile(GetStdHandle(STD_INPUT_HANDLE), buffer, sizeof(buffer) - sizeof(wchar_t),
                  &bytes, NULL) ||
        bytes == 0) {
        MARK("40 ReadFile");
        ExitProcess(40);
    }
    cursor = buffer;
    base = next_number(&cursor);
    if (base == 0) {
        MARK("41 malformed hand-off");
        ExitProcess(41);
    }
    page = (char *)(size_t)base;

    /* The page has to exist HERE: `VirtualAllocEx` in the parent is the only
     * thing that made it, and the parent did that while this process had not
     * started. */
    if (IsBadReadPtr(page, 4)) {
        MARK("43 the page the parent allocated is not readable here");
        ExitProcess(43);
    }

    /* 3) The parent's value becomes this process's exit code. */
    for (i = 0; i < 4; i++) {
        value |= (unsigned int)(unsigned char)page[i] << (8 * i);
    }
    MARK("ok: read the parent's value out of the page it allocated here");
    ExitProcess(value);
}
