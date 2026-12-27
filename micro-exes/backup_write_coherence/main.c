/* backup_write_coherence: BackupWrite is WriteFile for restores — its stream
 * data must reach every other open handle of the same file, as WriteFile's
 * bytes do. Exit 0 = pass; the nonzero codes name the failing step below. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int fail(int code, const char *what) {
    printf("backup_write_coherence: step %d failed: %s (err %lu)\n", code, what, GetLastError());
    return code;
}

int main(void) {
    const wchar_t *path = L"C:\\bw.bin";
    unsigned char buf[4096];
    DWORD done = 0;

    /* 1. Seed the file with 4096 'A'. */
    HANDLE seed = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, NULL);
    if (seed == INVALID_HANDLE_VALUE) return fail(1, "create");
    memset(buf, 'A', sizeof(buf));
    if (!WriteFile(seed, buf, sizeof(buf), &done, NULL) || done != sizeof(buf))
        return fail(1, "seed write");
    CloseHandle(seed);

    /* 2. Two handles on the same file. */
    HANDLE h1 = CreateFileW(path, GENERIC_READ | GENERIC_WRITE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                            OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    HANDLE h2 = CreateFileW(path, GENERIC_READ | GENERIC_WRITE,
                            FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                            OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h1 == INVALID_HANDLE_VALUE || h2 == INVALID_HANDLE_VALUE)
        return fail(2, "reopen");

    /* 3. Restore 16 'B' through h1: a WIN32_STREAM_ID header (BACKUP_DATA,
     *    Size = 16, no name) followed by the data. Real Windows writes only
     *    the data, at the current file pointer (0 here). */
    unsigned char stream[20 + 16];
    DWORD stream_id = BACKUP_DATA;
    DWORD name_size = 0;
    LARGE_INTEGER size;
    size.QuadPart = 16;
    memcpy(stream, &stream_id, 4);
    memset(stream + 4, 0, 4);            /* dwStreamAttributes */
    memcpy(stream + 8, &size, 8);
    memcpy(stream + 16, &name_size, 4);
    memset(stream + 20, 'B', 16);
    DWORD written = 0;
    PVOID ctx = NULL;
    if (!BackupWrite(h1, stream, sizeof(stream), &written, FALSE, FALSE, &ctx))
        return fail(3, "BackupWrite");

    /* 4. The sibling handle must see the restored bytes at offset 0. */
    memset(buf, 0, 16);
    if (!ReadFile(h2, buf, 16, &done, NULL) || done != 16)
        return fail(4, "sibling read");
    if (buf[0] != 'B' || buf[15] != 'B')
        return fail(4, "sibling did not see the BackupWrite bytes");

    /* 5. The restore replaced bytes instead of appending: the size stays 4096
     *    and the byte after the restored run is still 'A'. */
    if (GetFileSize(h2, NULL) != 4096) return fail(5, "size changed");
    if (!ReadFile(h2, buf, 1, &done, NULL) || done != 1 || buf[0] != 'A')
        return fail(5, "byte after the restored run clobbered");

    CloseHandle(h1);
    CloseHandle(h2);
    printf("backup_write_coherence ok\n");
    return 0;
}
