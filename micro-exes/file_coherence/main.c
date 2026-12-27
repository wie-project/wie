/* file_coherence: two handles and a mapped view of one file are one file.
 * Chromium's disk cache opens each block file twice (async + sync handle),
 * keeps the 8 KiB header in a mapped view, writes blocks through one handle and
 * reads them back through the other. Every window must see every write, and
 * the view's changes must reach the disk on FlushViewOfFile / UnmapViewOfFile.
 * Exit 0 = pass; the nonzero codes name the failing step below. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define HDR 8192

static HANDLE open_rw(const wchar_t *path, DWORD disposition) {
    return CreateFileW(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                       NULL, disposition, FILE_ATTRIBUTE_NORMAL, NULL);
}

static BOOL write_at(HANDLE h, DWORD off, const void *buf, DWORD len) {
    DWORD done = 0;
    OVERLAPPED ov = {0};
    ov.Offset = off;
    return WriteFile(h, buf, len, &done, &ov) && done == len;
}

static BOOL read_at(HANDLE h, DWORD off, void *buf, DWORD len) {
    DWORD done = 0;
    OVERLAPPED ov = {0};
    ov.Offset = off;
    return ReadFile(h, buf, len, &done, &ov) && done == len;
}

static int fail(int code, const char *what) {
    printf("file_coherence: step %d failed: %s (err %lu)\n", code, what, GetLastError());
    return code;
}

int main(void) {
    const wchar_t *path = L"C:\\coherence.bin";
    static unsigned char buf[HDR + 512];

    /* 1. Create the file and write its header, as CreateBlockFile does. */
    HANDLE a = open_rw(path, CREATE_ALWAYS);
    if (a == INVALID_HANDLE_VALUE) return fail(1, "create");
    memset(buf, 'H', HDR);
    if (!write_at(a, 0, buf, HDR)) return fail(1, "header write");
    CloseHandle(a);

    /* 2. Two handles and a view of the header, as MappedFile::Init does. */
    HANDLE b1 = open_rw(path, OPEN_EXISTING), b2 = open_rw(path, OPEN_EXISTING);
    if (b1 == INVALID_HANDLE_VALUE || b2 == INVALID_HANDLE_VALUE) return fail(2, "reopen");
    HANDLE sec = CreateFileMappingW(b1, NULL, PAGE_READWRITE, 0, HDR, NULL);
    unsigned char *view = sec ? MapViewOfFile(sec, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, HDR) : NULL;
    if (!view) return fail(2, "map");

    /* 3. A block written through one handle is read back through the other. */
    memset(buf, 'D', 256);
    if (!write_at(b2, HDR, buf, 256)) return fail(3, "block write");
    memset(buf, 0, 256);
    if (!read_at(b1, HDR, buf, 256) || buf[0] != 'D' || buf[255] != 'D')
        return fail(3, "sibling handle did not see the block");

    /* 4. A header change in the view reaches the handles after a flush. */
    view[16] = 0xAB;
    if (!FlushViewOfFile(view, 0)) return fail(4, "FlushViewOfFile");
    if (!read_at(b2, 16, buf, 1) || buf[0] != 0xAB) return fail(4, "handle did not see the view");

    /* 5. A handle write inside the view's range shows up in the view. */
    buf[0] = 'W';
    if (!write_at(b2, 100, buf, 1)) return fail(5, "write under view");
    if (view[100] != 'W') return fail(5, "view did not see the handle write");

    /* 6. Unmapping persists the view; a fresh open sees everything. */
    view[200] = 0xCD;
    UnmapViewOfFile(view);
    CloseHandle(sec);
    CloseHandle(b1);
    CloseHandle(b2);
    HANDLE c = open_rw(path, OPEN_EXISTING);
    if (c == INVALID_HANDLE_VALUE) return fail(6, "final open");
    if (GetFileSize(c, NULL) != HDR + 256) return fail(6, "final size");
    if (!read_at(c, 0, buf, HDR + 256)) return fail(6, "final read");
    if (buf[16] != 0xAB || buf[100] != 'W' || buf[200] != 0xCD || buf[HDR] != 'D' || buf[1] != 'H')
        return fail(6, "content lost on disk");
    CloseHandle(c);

    /* 7. Mapping an empty file grows it for the sibling handle too: the
     *    header read through the other handle must get all 8 KiB. */
    HANDLE e = open_rw(L"C:\\coherence_empty.bin", CREATE_ALWAYS);
    CloseHandle(e);
    b1 = open_rw(L"C:\\coherence_empty.bin", OPEN_EXISTING);
    b2 = open_rw(L"C:\\coherence_empty.bin", OPEN_EXISTING);
    sec = CreateFileMappingW(b1, NULL, PAGE_READWRITE, 0, HDR, NULL);
    if (!sec) return fail(7, "map empty file");
    if (!read_at(b2, 0, buf, HDR)) return fail(7, "sibling read of the grown file");
    CloseHandle(sec);

    /* 8. disk_cache::File::SetLength: SetFilePointer, then SetEndOfFile. The
     *    seek may never leave the guest, so the truncation point must be the
     *    pointer the guest set, and the sibling must see the new size. A plain
     *    WriteFile after a seek lands at the sought offset. */
    if (SetFilePointer(b1, HDR + 1024, NULL, FILE_BEGIN) == INVALID_SET_FILE_POINTER ||
        !SetEndOfFile(b1))
        return fail(8, "seek + SetEndOfFile");
    if (GetFileSize(b1, NULL) != HDR + 1024) return fail(8, "own size after SetEndOfFile");
    if (GetFileSize(b2, NULL) != HDR + 1024) return fail(8, "sibling size after SetEndOfFile");
    DWORD done = 0;
    if (SetFilePointer(b2, HDR + 512, NULL, FILE_BEGIN) == INVALID_SET_FILE_POINTER ||
        !WriteFile(b2, "S", 1, &done, NULL))
        return fail(8, "seek + write");
    if (!read_at(b1, HDR + 512, buf, 1) || buf[0] != 'S') return fail(8, "write after seek misplaced");

    CloseHandle(b1);
    CloseHandle(b2);

    /* 9. Truncating on open empties the file for the handles already on it,
     *    including ones opened while it still had bytes. */
    HANDLE t = open_rw(L"C:\\coherence_trunc.bin", CREATE_ALWAYS);
    if (t == INVALID_HANDLE_VALUE || !write_at(t, 0, buf, 4096)) return fail(9, "seed file");
    CloseHandle(t);
    b1 = open_rw(L"C:\\coherence_trunc.bin", OPEN_EXISTING);
    if (b1 == INVALID_HANDLE_VALUE || GetFileSize(b1, NULL) != 4096) return fail(9, "open seeded file");
    t = open_rw(L"C:\\coherence_trunc.bin", TRUNCATE_EXISTING);
    if (t == INVALID_HANDLE_VALUE) return fail(9, "TRUNCATE_EXISTING open");
    if (GetFileSize(b1, NULL) != 0) return fail(9, "sibling size after truncating open");
    CloseHandle(t);
    CloseHandle(b1);

    printf("file_coherence ok\n");
    return 0;
}
