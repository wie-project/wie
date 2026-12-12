/* exit_flush: file data a process never closes still reaches the disk.
 * A child opens a small existing file (a buffered handle), maps it, writes
 * through the view and through the handle, then ends without unmapping or
 * closing: once by returning from main (ExitProcess), once by
 * TerminateProcess(GetCurrentProcess()). Windows' cache manager writes both
 * back; the parent reads the file after each child is gone.
 * The suite stages this exe at the bottle's drive_c root. Exit 0 = pass. */
#include <windows.h>
#include <stdio.h>
#include <string.h>

#define SIZE 8192
static const WCHAR *SELF = L"C:\\exit_flush.exe";
static const WCHAR *DATA = L"C:\\exit_flush.bin";

static int child(int terminate) {
    static char buf[SIZE];
    HANDLE h = CreateFileW(DATA, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                           NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) return 10;
    HANDLE sec = CreateFileMappingW(h, NULL, PAGE_READWRITE, 0, 0, NULL);
    if (!sec) return 11;
    char *view = (char *)MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, 0);
    if (!view) return 12;
    memset(view, 'V', 16);
    memset(buf, 'W', 16);
    DWORD done = 0;
    OVERLAPPED ov = {0};
    ov.Offset = 4096;
    if (!WriteFile(h, buf, 16, &done, &ov) || done != 16) return 13;
    if (terminate) TerminateProcess(GetCurrentProcess(), 0);
    return 0; /* CRT exit -> ExitProcess, handles and view still open */
}

static int round_trip(const char *mode) {
    static char buf[SIZE];
    HANDLE h = CreateFileW(DATA, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) return 1;
    memset(buf, 'A', SIZE);
    DWORD done = 0;
    if (!WriteFile(h, buf, SIZE, &done, NULL) || done != SIZE) return 1;
    CloseHandle(h);

    WCHAR cmd[MAX_PATH + 32];
    swprintf(cmd, MAX_PATH + 32, L"\"%ls\" %hs", SELF, mode);
    STARTUPINFOW si = {sizeof(si)};
    PROCESS_INFORMATION pi;
    if (!CreateProcessW(SELF, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 2;
    WaitForSingleObject(pi.hProcess, 60000);
    DWORD code = 99;
    GetExitCodeProcess(pi.hProcess, &code);
    if (code != 0) {
        printf("exit_flush: %s child exited %lu\n", mode, code);
        return 3;
    }

    h = CreateFileW(DATA, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    if (h == INVALID_HANDLE_VALUE) return 4;
    memset(buf, 0, SIZE);
    if (!ReadFile(h, buf, SIZE, &done, NULL) || done != SIZE) return 4;
    CloseHandle(h);
    if (buf[0] != 'V' || buf[15] != 'V') {
        printf("exit_flush: %s lost the view write\n", mode);
        return 5;
    }
    if (buf[4096] != 'W' || buf[4111] != 'W') {
        printf("exit_flush: %s lost the handle write\n", mode);
        return 6;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "exit") == 0) return child(0);
    if (argc > 1 && strcmp(argv[1], "terminate") == 0) return child(1);
    int rc = round_trip("exit");
    if (rc == 0) {
        rc = round_trip("terminate");
        if (rc != 0) rc += 20; /* 2x = the TerminateProcess round */
    }
    if (rc == 0) printf("exit_flush ok\n");
    return rc;
}
