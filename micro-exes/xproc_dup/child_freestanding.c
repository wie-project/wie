/*
 * Cross-process `DuplicateHandle`, freestanding (no CRT) child half.
 *
 * Started by `xproc_dup_fs.exe` with the parent's anonymous pipe as stdin. The
 * pipe carries four decimal numbers, which is the only channel a WIE guest child
 * has for values the parent learned *after* the spawn:
 *
 *   <event duplicated into me> <section duplicated into me> <parent pid> \
 *       <parent-side event handle I must pull>
 *
 * Then it does the two things this fixture exists for:
 *
 *   A) uses the handles the PARENT duplicated into this table — signals the
 *      event, maps the section, checks the parent's bytes are visible and
 *      leaves its own;
 *   B) duplicates an event OUT of the parent's table (`OpenProcess(ppid)` as
 *      `hSourceProcess`), which is the direction Chromium's renderer uses.
 *
 * Exit codes: 40 ReadFile; 41 the hand-off line is malformed; 42 MapViewOfFile;
 * 43 the section does not carry the parent's bytes; 44 UnmapViewOfFile;
 * 45 SetEvent on the handle the parent duplicated in; 46 OpenProcess;
 * 47 DuplicateHandle out of the parent; 48 SetEvent on the pulled handle.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_child: " x)

static const char PARENT_BYTES[] = "from-parent";
static const char CHILD_BYTES[] = "from-child";
#define PARENT_LEN 11
#define CHILD_LEN 10
#define CHILD_OFFSET 32

/* `PROCESS_ALL_ACCESS` as an x64 guest asks for it. */
#define ALL_ACCESS 0x001FFFFFu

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
    DWORD bytes = 0;
    DWORD i;
    HANDLE stdin_handle;
    HANDLE parent;
    HANDLE pulled = NULL;
    HANDLE event_handle;
    HANDLE section_handle;
    unsigned long long parent_pid;
    unsigned long long parent_event;
    unsigned long long first;
    unsigned long long second;
    void *view;

    zero_bytes(buffer, sizeof(buffer));

    stdin_handle = GetStdHandle(STD_INPUT_HANDLE);
    if (!ReadFile(stdin_handle, buffer, sizeof(buffer) - sizeof(wchar_t), &bytes, NULL) ||
        bytes == 0) {
        MARK("40 ReadFile");
        ExitProcess(40);
    }
    cursor = buffer;
    first = next_number(&cursor);
    second = next_number(&cursor);
    parent_pid = next_number(&cursor);
    parent_event = next_number(&cursor);
    if (first == 0 || second == 0 || parent_pid == 0 || parent_event == 0) {
        MARK("41 malformed hand-off");
        ExitProcess(41);
    }
    event_handle = (HANDLE)first;
    section_handle = (HANDLE)second;

    /* A) the handles the parent duplicated INTO this table. */
    view = MapViewOfFile(section_handle, FILE_MAP_WRITE, 0, 0, 0);
    if (view == NULL) {
        MARK("42 MapViewOfFile");
        ExitProcess(42);
    }
    if (!bytes_equal((const char *)view, PARENT_BYTES, PARENT_LEN)) {
        MARK("43 the section does not carry the parent's bytes");
        ExitProcess(43);
    }
    for (i = 0; i < CHILD_LEN; i++) {
        ((char *)view)[CHILD_OFFSET + i] = CHILD_BYTES[i];
    }
    if (!UnmapViewOfFile(view)) {
        MARK("44 UnmapViewOfFile");
        ExitProcess(44);
    }
    if (!SetEvent(event_handle)) {
        MARK("45 SetEvent on the inherited copy");
        ExitProcess(45);
    }

    /* B) duplicate an event OUT of the parent's table. */
    parent = OpenProcess(ALL_ACCESS, FALSE, (DWORD)parent_pid);
    if (parent == NULL) {
        MARK("46 OpenProcess");
        ExitProcess(46);
    }
    if (!DuplicateHandle(
            parent, (HANDLE)parent_event, GetCurrentProcess(), &pulled, 0, FALSE, 0)) {
        MARK("47 DuplicateHandle out of the parent");
        ExitProcess(47);
    }
    if (!SetEvent(pulled)) {
        MARK("48 SetEvent on the pulled handle");
        ExitProcess(48);
    }

    MARK("ok: used an inherited copy and pulled one out of the parent");
    ExitProcess(0);
}
