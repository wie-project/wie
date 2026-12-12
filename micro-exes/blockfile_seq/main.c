/*
 * Micro-PE: Chromium net/disk_cache/blockfile BlockFiles::Init sequence.
 *
 * Reproduces the exact per-index sequence (verified against Chromium source,
 * block_files.cc + blockfile/file_win.cc + mapped_file_win.cc + base
 * file_win.cc):
 *
 *   for i in 0..4 {
 *     CreateBlockFile(i):
 *       CreateFileW(CREATE_ALWAYS, GENERIC_WRITE, share = FILE_SHARE_READ
 *                   (FLAG_WIN_EXCLUSIVE_WRITE clears FILE_SHARE_WRITE only));
 *       WriteFile 8192-byte header at offset 0 through OVERLAPPED{Offset=0}
 *       on the sync handle; CloseHandle.
 *     OpenBlockFile(i) -> MappedFile::Init(name, kBlockHeaderSize = 8192):
 *       CreateFileW(OPEN_EXISTING, GENERIC_READ|GENERIC_WRITE|DELETE,
 *                   share R|W|D, FILE_FLAG_OVERLAPPED)          (base_file_);
 *       CreateFileW(same access/share, 0 flags)                 (sync_base_file_);
 *       CreateIoCompletionPort(base_file, pump_port, key, 0)    (RegisterIOHandler);
 *       CreateFileMappingW(base_file (platform_file()), PAGE_READWRITE, 8192);
 *       MapViewOfFile(FILE_MAP_READ|FILE_MAP_WRITE, 0, 0, 8192);
 *       ReadFile 8192 at OVERLAPPED offset 0 on the sync handle;
 *       header magic check.
 *   }
 *   All handles, the section and the view stay open while the next files are
 *   processed (block_files_ keeps data_0..3 alive) — data_0 is open and mapped
 *   while data_1 is created and written.
 *
 * Plus the standalone property CreateFileMapping relies on: mapping 8192
 * bytes on a 0-byte file grows the file (a fresh block file is 0 bytes before
 * its header write lands).
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes — (step * 100) + file index + 1, so any nonzero code names both:
 *   101..104 — CreateBlockFile: CreateFileW(CREATE_ALWAYS) failed
 *   201..204 — CreateBlockFile: WriteFile header failed
 *   301..304 — CreateBlockFile: written count != 8192
 *   401..404 — OpenBlockFile: async CreateFileW(FILE_FLAG_OVERLAPPED) failed
 *   501..504 — OpenBlockFile: sync CreateFileW failed
 *   601..604 — OpenBlockFile: CreateIoCompletionPort registration failed
 *   701..704 — OpenBlockFile: CreateFileMappingW failed
 *   801..804 — OpenBlockFile: MapViewOfFile failed  (the "Failed to open
 *              data_N" step at block_files.cc:445)
 *   901..904 — OpenBlockFile: sync ReadFile of the header failed
 *   911..914 — OpenBlockFile: short read (count != 8192)
 *   921..924 — OpenBlockFile: header magic read back wrong
 *   931..934 — OpenBlockFile: file size below 8192 after the mapping
 *   950      — pump port creation failed
 *   951      — standalone: CREATE_ALWAYS setup failed
 *   952      — standalone: CreateFileMappingW(8192) on the 0-byte file failed
 *   953      — standalone: MapViewOfFile(8192) on the 0-byte section failed
 *   954      — standalone: ReadFile of the grown range failed
 *   955      — standalone: file was not grown to 8192 by the section mapping
 *   956      — standalone: the grown range did not read as zeros
 *    0       — full sequence ok
 */

#include <windows.h>

#define BLOCK_FILE_SIZE  8192
#define BLOCK_MAGIC      0xC4CAC5BEu

static void make_path(WCHAR *dst, const WCHAR *dir, WCHAR last) {
    const WCHAR *p = dir;
    while (*p) *dst++ = *p++;
    *dst++ = L'\\';
    *dst++ = L'd';
    *dst++ = L'a';
    *dst++ = L't';
    *dst++ = L'a';
    *dst++ = L'_';
    *dst++ = last;
    *dst = 0;
}

static int run(void) {
    static const WCHAR dir[] = L"C:\\wie_blockfile_seq";
    static unsigned char header[BLOCK_FILE_SIZE];
    static unsigned char back[BLOCK_FILE_SIZE];
    OVERLAPPED ol;
    HANDLE port;
    int i;

    CreateDirectoryW(dir, NULL);

    header[0] = 0xBE; header[1] = 0xC5; header[2] = 0xCA; header[3] = 0xC4;
    header[4] = 0x01; header[5] = 0x00; header[6] = 0x03; header[7] = 0x00;

    /* MessagePumpForIO's completion port (CreateNewIoPort). */
    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 2);
    if (port == NULL) return 950;

    for (i = 0; i < 4; i++) {
        WCHAR path[64];
        HANDLE h, h_async, h_sync, h_map, view;
        DWORD written = 0;
        LARGE_INTEGER size;

        make_path(path, dir, (WCHAR)(L'0' + i));

        /* ---- CreateBlockFile(i) ---- */
        h = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL, NULL);
        if (h == INVALID_HANDLE_VALUE) return 101 + i;

        __builtin_memset(&ol, 0, sizeof(ol));
        if (!WriteFile(h, header, BLOCK_FILE_SIZE, &written, &ol)) return 201 + i;
        if (written != BLOCK_FILE_SIZE) return 301 + i;
        if (!CloseHandle(h)) return 351 + i;
        h = INVALID_HANDLE_VALUE;

        /* ---- OpenBlockFile(i) -> MappedFile::Init(name, 8192) ---- */
        h_async = CreateFileW(path, GENERIC_READ | GENERIC_WRITE | DELETE,
                              FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                              NULL, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
        if (h_async == INVALID_HANDLE_VALUE) return 401 + i;

        h_sync = CreateFileW(path, GENERIC_READ | GENERIC_WRITE | DELETE,
                             FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                             NULL, OPEN_EXISTING, 0, NULL);
        if (h_sync == INVALID_HANDLE_VALUE) return 501 + i;

        if (!CreateIoCompletionPort(h_async, port, (ULONG_PTR)0x1234, 0)) return 601 + i;

        h_map = CreateFileMappingW(h_async, NULL, PAGE_READWRITE, 0, BLOCK_FILE_SIZE, NULL);
        if (h_map == NULL) return 701 + i;

        view = MapViewOfFile(h_map, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, BLOCK_FILE_SIZE);
        if (view == NULL) return 801 + i;

        __builtin_memset(&ol, 0, sizeof(ol));
        if (!ReadFile(h_sync, back, BLOCK_FILE_SIZE, &written, &ol)) return 901 + i;
        if (written != BLOCK_FILE_SIZE) return 911 + i;
        if (back[0] != 0xBE || back[1] != 0xC5 || back[2] != 0xCA || back[3] != 0xC4) {
            return 921 + i;
        }
        if (!GetFileSizeEx(h_async, &size) || size.QuadPart < BLOCK_FILE_SIZE) {
            return 931 + i;
        }

        /* Everything stays open: block_files_ holds data_0..3 alive. */
    }

    /* ---- standalone: CreateFileMapping of 8192 on a 0-byte file ----
     * A fresh block file starts 0 bytes; Windows grows the file when the
     * section is created/mapped. */
    {
        WCHAR path[64];
        HANDLE h, h_map, view;
        DWORD written = 0;
        LARGE_INTEGER size;

        make_path(path, dir, L's');
        h = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL, NULL);
        if (h == INVALID_HANDLE_VALUE) return 951;
        CloseHandle(h);

        h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                        NULL, OPEN_EXISTING, 0, NULL);
        if (h == INVALID_HANDLE_VALUE) return 951;

        h_map = CreateFileMappingW(h, NULL, PAGE_READWRITE, 0, BLOCK_FILE_SIZE, NULL);
        if (h_map == NULL) return 952;

        view = MapViewOfFile(h_map, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, BLOCK_FILE_SIZE);
        if (view == NULL) {
            DWORD err = GetLastError();
            if (err == ERROR_NOT_ENOUGH_MEMORY) return 1455; /* the Win32 error the guest saw */
            return 953;
        }

        if (!GetFileSizeEx(h, &size) || size.QuadPart != BLOCK_FILE_SIZE) return 955;

        /* The grown range reads as zeros through a plain ReadFile too. */
        if (!ReadFile(h, back, 4, &written, NULL) || written != 4) return 954;
        if (back[0] != 0) return 956;

        UnmapViewOfFile(view);
        CloseHandle(h_map);
        CloseHandle(h);
    }

    return 0;
}

void entry(void) { ExitProcess((UINT)run()); }
