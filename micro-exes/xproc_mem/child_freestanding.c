/*
 * Cross-process memory, freestanding (no CRT) child half.
 *
 * Started by `xproc_mem_fs.exe` with the parent's base pipe as stdin. The pipe
 * carries one line — the base of the page the PARENT allocated in THIS address
 * space with `VirtualAllocEx`, and the inherited handle to report readiness on
 * — because the base is per-process and the parent learns it after the spawn.
 *
 * Then it does the things this fixture exists for:
 *
 *   A) reads the string the parent wrote into that page with
 *      `WriteProcessMemory`. This is the load-bearing check: a write that
 *      landed in the parent's own pages leaves zeroes (or a fault) here;
 *   B) writes its own answer at an offset into the same page and reports
 *      readiness, so the parent can read the answer back with
 *      `ReadProcessMemory` while this address space still exists;
 *   C) exits once the parent says it is done.
 *
 * Exit codes: 40 ReadFile of the hand-off; 41 the hand-off line is malformed;
 * 42 the page the parent allocated is not readable here; 43 it does not carry
 * the parent's bytes; 44 the readiness write; 45 the release read.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_mem_child: " x)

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
    wchar_t buffer[128];
    const wchar_t *cursor;
    char *page;
    char echo[PARENT_LEN + 1];
    char release = 0;
    DWORD bytes = 0;
    unsigned long long base;
    unsigned long long ready_handle;
    unsigned long i;

    zero_bytes(buffer, sizeof(buffer));
    zero_bytes(echo, sizeof(echo));

    if (!ReadFile(
            GetStdHandle(STD_INPUT_HANDLE),
            buffer,
            sizeof(buffer) - sizeof(wchar_t),
            &bytes,
            NULL) ||
        bytes == 0) {
        MARK("40 ReadFile");
        ExitProcess(40);
    }
    cursor = buffer;
    base = next_number(&cursor);
    ready_handle = next_number(&cursor);
    if (base == 0 || ready_handle == 0) {
        MARK("41 malformed hand-off");
        ExitProcess(41);
    }
    page = (char *)(size_t)base;

    /* The page has to exist HERE: `VirtualAllocEx` from the parent is the only
     * thing that made it, so an unmapped address means the allocation went to
     * the wrong process — reported rather than faulted, because an access
     * violation would say nothing about why. */
    if (IsBadReadPtr(page, PARENT_LEN)) {
        MARK("42 the page the parent allocated is not readable here");
        ExitProcess(42);
    }

    /* A) the bytes the parent wrote into THIS address space. */
    for (i = 0; i < PARENT_LEN; i++) {
        echo[i] = page[i];
    }
    if (!bytes_equal(echo, PARENT_BYTES, PARENT_LEN)) {
        MARK("43 the parent's bytes are not in this address space");
        ExitProcess(43);
    }

    /* B) the answer the parent reads back. */
    for (i = 0; i < CHILD_LEN; i++) {
        page[CHILD_OFFSET + i] = CHILD_BYTES[i];
    }
    bytes = 0;
    if (!WriteFile((HANDLE)(size_t)ready_handle, "R", 1, &bytes, NULL) || bytes != 1) {
        MARK("44 the readiness write");
        ExitProcess(44);
    }

    /* C) stay alive until the parent has finished reading this address space. */
    bytes = 0;
    if (!ReadFile(GetStdHandle(STD_INPUT_HANDLE), &release, 1, &bytes, NULL) ||
        bytes != 1) {
        MARK("45 the release read");
        ExitProcess(45);
    }

    MARK("ok: read the parent's bytes out of the page it allocated here");
    ExitProcess(0);
}
