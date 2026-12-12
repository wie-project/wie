/* rename_coherence: renaming a file must move the name, not the open file.
 * Handles left open across MoveFileExW / SetFileInformationByHandle(FileRenameInfo)
 * must follow the file to its new name: they see each other's writes, their
 * name queries report the new name, and a flush of a dirty handle lands at the
 * new path instead of dropping its bytes or resurrecting the old name.
 * Exit 0 = pass; the nonzero codes name the failing step below. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int fail(int code, const char *what) {
    printf("rename_coherence: step %d failed: %s (err %lu)\n", code, what, GetLastError());
    return code;
}

/* Whether the handle's FileNameInfo is the volume-relative name `want`. */
static int name_is(HANDLE h, const wchar_t *want) {
    unsigned char buf[512];
    FILE_NAME_INFO *info = (FILE_NAME_INFO *)buf;
    if (!GetFileInformationByHandleEx(h, FileNameInfo, buf, sizeof(buf))) return 0;
    wchar_t name[260];
    DWORD units = info->FileNameLength / sizeof(WCHAR);
    if (units >= 260) units = 259;
    memcpy(name, info->FileName, units * sizeof(WCHAR));
    name[units] = 0;
    return wcscmp(name, want) == 0;
}

/* One rename round: seed C:\rc_a.bin, open two handles, rename, write NEW
 * through h1, expect h2 to see it and report the new name, flush, close, and
 * expect only the new name on disk with NEW inside. Returns 0 or a step code
 * from `base`. */
static int round_trip(int base, int via_rename_info) {
    const wchar_t *old_path = L"C:\\rc_a.bin";
    const wchar_t *new_path = L"C:\\rc_b.bin";

    /* Seed the file with 64 'O'. */
    HANDLE seed = CreateFileW(old_path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, NULL);
    if (seed == INVALID_HANDLE_VALUE) return base;
    unsigned char buf[64];
    memset(buf, 'O', sizeof(buf));
    DWORD done = 0;
    if (!WriteFile(seed, buf, sizeof(buf), &done, NULL) || done != sizeof(buf))
        return base + 1;
    CloseHandle(seed);

    /* Two handles that share everything, including delete. */
    HANDLE h1 = CreateFileW(old_path, GENERIC_READ | GENERIC_WRITE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    HANDLE h2 = CreateFileW(old_path, GENERIC_READ | GENERIC_WRITE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                            NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h1 == INVALID_HANDLE_VALUE || h2 == INVALID_HANDLE_VALUE)
        return base + 2;

    /* Rename the file out from under both handles. */
    if (!via_rename_info) {
        if (!MoveFileExW(old_path, new_path, MOVEFILE_REPLACE_EXISTING))
            return base + 3;
    } else {
        unsigned char info_raw[sizeof(FILE_RENAME_INFO) + 32 * sizeof(WCHAR)];
        memset(info_raw, 0, sizeof(info_raw));
        FILE_RENAME_INFO *info = (FILE_RENAME_INFO *)info_raw;
        info->ReplaceIfExists = TRUE;
        info->RootDirectory = NULL;
        DWORD name_bytes = 0;
        while (new_path[name_bytes / sizeof(WCHAR)]) name_bytes += sizeof(WCHAR);
        info->FileNameLength = name_bytes;
        memcpy(info->FileName, new_path, name_bytes + sizeof(WCHAR));
        if (!SetFileInformationByHandle(h1, FileRenameInfo, info,
                                        sizeof(info_raw)))
            return base + 3;
    }

    /* h2 — which did not do the rename — reports the new name. */
    if (!name_is(h2, L"\\rc_b.bin")) return base + 4;

    /* Write NEW through h1 at offset 0. */
    if (SetFilePointer(h1, 0, NULL, FILE_BEGIN) == INVALID_SET_FILE_POINTER) return base + 5;
    memcpy(buf, "NEW", 3);
    if (!WriteFile(h1, buf, 3, &done, NULL) || done != 3) return base + 5;

    /* h2 reads the new bytes at offset 0. */
    if (SetFilePointer(h2, 0, NULL, FILE_BEGIN) == INVALID_SET_FILE_POINTER) return base + 6;
    memset(buf, 0, sizeof(buf));
    if (!ReadFile(h2, buf, 3, &done, NULL) || done != 3) return base + 6;
    if (memcmp(buf, "NEW", 3) != 0) return base + 6;

    if (!FlushFileBuffers(h1)) return base + 7;
    CloseHandle(h1);
    CloseHandle(h2);

    /* The old name is gone, and the new name holds the flush. */
    if (GetFileAttributesW(old_path) != INVALID_FILE_ATTRIBUTES)
        return base + 8;
    HANDLE check = CreateFileW(new_path, GENERIC_READ, FILE_SHARE_READ, NULL,
                               OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (check == INVALID_HANDLE_VALUE) return base + 9;
    memset(buf, 0, sizeof(buf));
    if (!ReadFile(check, buf, sizeof(buf), &done, NULL) || done != sizeof(buf))
        return base + 9;
    CloseHandle(check);
    if (memcmp(buf, "NEW", 3) != 0)
        return base + 9;
    return 0;
}

int main(void) {
    int result = round_trip(1, 0); /* steps: MoveFileExW, codes 1..9 */
    if (result) return result;
    result = round_trip(11, 1);    /* steps: FileRenameInfo, codes 11..19 */
    if (result) return result;
    printf("rename_coherence ok\n");
    return 0;
}
