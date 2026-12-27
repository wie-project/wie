/*
 * Live shared memory across guest processes, freestanding (no CRT) child half.
 *
 * Started by `xproc_share_fs.exe` with the parent's anonymous pipe as stdin,
 * which carries three numbers — the section and the two events the parent
 * duplicated into this table *after* the spawn:
 *
 *   <section> <ready event> <done event>
 *
 * The section's bytes the child must see are NOT on this pipe: they are in the
 * parent's live view, written before the spawn and never unmapped. Seeing them
 * here is the whole fixture — a snapshot leaks nothing, so a private copy of the
 * section has to read zeros.
 *
 * The child then leaves its own bytes in its view and keeps it mapped, so the
 * parent can check them the same way. `done` releases it.
 *
 * Exit codes: 40 ReadFile; 41 the hand-off line is malformed; 42 MapViewOfFile;
 * 43 the section does not carry the parent's live bytes; 45 SetEvent on `ready`;
 * 47 the parent never signalled `done`.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("xproc_share_child: " x)

static const char PARENT_BYTES[] = "from-parent";
static const char CHILD_BYTES[] = "from-child";
#define PARENT_LEN 11
#define CHILD_LEN 10
#define CHILD_OFFSET 32

/* Zero a struct without the CRT (`ZeroMemory` lowers to `memset`, a CRT
 * symbol, and this target is `-nostdlib`). */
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
    HANDLE section_handle;
    HANDLE ready_handle;
    HANDLE done_handle;
    unsigned long long first;
    unsigned long long second;
    unsigned long long third;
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
    third = next_number(&cursor);
    if (first == 0 || second == 0 || third == 0) {
        MARK("41 malformed hand-off");
        ExitProcess(41);
    }
    section_handle = (HANDLE)first;
    ready_handle = (HANDLE)second;
    done_handle = (HANDLE)third;

    /* The section the parent duplicated INTO this table, mapped while the
     * parent's own view is still mapped. */
    view = MapViewOfFile(section_handle, FILE_MAP_WRITE, 0, 0, 0);
    if (view == NULL) {
        MARK("42 MapViewOfFile");
        ExitProcess(42);
    }
    if (!bytes_equal((const char *)view, PARENT_BYTES, PARENT_LEN)) {
        MARK("43 the section does not carry the parent's live bytes");
        ExitProcess(43);
    }
    for (i = 0; i < CHILD_LEN; i++) {
        ((char *)view)[CHILD_OFFSET + i] = CHILD_BYTES[i];
    }
    /* Deliberately NO UnmapViewOfFile: the parent has to see these bytes while
     * this view is live, which is what sharing means. */
    if (!SetEvent(ready_handle)) {
        MARK("45 SetEvent ready");
        ExitProcess(45);
    }
    if (WaitForSingleObject(done_handle, 10000) != WAIT_OBJECT_0) {
        MARK("47 the parent never signalled done");
        ExitProcess(47);
    }

    MARK("ok: the child saw the parent's live bytes and left its own");
    ExitProcess(0);
}
