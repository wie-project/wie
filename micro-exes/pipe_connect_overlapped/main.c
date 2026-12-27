/*
 * Micro-PE: overlapped ConnectNamedPipe on a completion-port handle.
 *
 * libuv's pipe server (node's net.Server on \\.\pipe\..., VS Code's
 * single-instance socket) arms ConnectNamedPipe with an OVERLAPPED and goes
 * back to its loop. The call must return FALSE / ERROR_IO_PENDING at once and
 * complete through the port when a client attaches; blocking in it hangs the
 * main thread of the process forever.
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes:
 *   0 — ok
 *   1 — setup failed (pipe, port, association)
 *   2 — ConnectNamedPipe did not report ERROR_IO_PENDING
 *   3 — a packet arrived before any client attached
 *   4 — the client could not open the pipe
 *   5 — no connect packet, or it named the wrong key / OVERLAPPED / status
 *   6 — the OVERLAPPED event was not signalled
 *   7 — CancelIo did not complete a pending connect with ERROR_OPERATION_ABORTED
 *   8 — GetQueuedCompletionStatusEx did not return a cancelled connect as a
 *       successful removal whose entry carries STATUS_CANCELLED
 */

#include <windows.h>

#define KEY_SERVER 0x51

static HANDLE make_server(const WCHAR *name) {
    return CreateNamedPipeW(name, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                            PIPE_UNLIMITED_INSTANCES, 4096, 4096, 0, NULL);
}

static int run(void) {
    static const WCHAR name[] = L"\\\\.\\pipe\\wie-connect-overlapped";
    static const WCHAR cancel_name[] = L"\\\\.\\pipe\\wie-connect-cancel";
    static const WCHAR ex_name[] = L"\\\\.\\pipe\\wie-connect-ex";
    OVERLAPPED ex_ov;
    OVERLAPPED_ENTRY entry;
    ULONG removed = 0;
    HANDLE ex_server;
    OVERLAPPED ov;
    OVERLAPPED cancel_ov;
    OVERLAPPED *got = NULL;
    ULONG_PTR key = 0;
    DWORD bytes = 0;
    HANDLE server;
    HANDLE port;
    HANDLE client;
    HANDLE cancel_server;
    BOOL ok;
    int i;

    server = make_server(name);
    if (server == INVALID_HANDLE_VALUE) return 1;
    port = CreateIoCompletionPort(server, NULL, KEY_SERVER, 0);
    if (port == NULL) return 1;

    for (i = 0; i < (int)sizeof(ov); i++) ((char *)&ov)[i] = 0;
    ov.hEvent = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (ov.hEvent == NULL) return 1;

    if (ConnectNamedPipe(server, &ov) || GetLastError() != ERROR_IO_PENDING) return 2;
    if (GetQueuedCompletionStatus(port, &bytes, &key, &got, 0) || GetLastError() != WAIT_TIMEOUT)
        return 3;

    client = CreateFileW(name, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
    if (client == INVALID_HANDLE_VALUE) return 4;

    got = NULL;
    ok = GetQueuedCompletionStatus(port, &bytes, &key, &got, 5000);
    if (!ok || key != KEY_SERVER || got != &ov || bytes != 0) return 5;
    if (WaitForSingleObject(ov.hEvent, 0) != WAIT_OBJECT_0) return 6;

    /* A pending connect that never sees a client is aborted by CancelIo. */
    cancel_server = make_server(cancel_name);
    if (cancel_server == INVALID_HANDLE_VALUE) return 1;
    if (CreateIoCompletionPort(cancel_server, port, KEY_SERVER + 1, 0) != port) return 1;
    for (i = 0; i < (int)sizeof(cancel_ov); i++) ((char *)&cancel_ov)[i] = 0;
    if (ConnectNamedPipe(cancel_server, &cancel_ov) || GetLastError() != ERROR_IO_PENDING) return 2;
    CancelIo(cancel_server);
    got = NULL;
    ok = GetQueuedCompletionStatus(port, &bytes, &key, &got, 5000);
    if (ok || GetLastError() != ERROR_OPERATION_ABORTED || got != &cancel_ov) return 7;

    /* The Ex form removes a failed packet like any other: TRUE, one entry,
     * the failure in the entry. libuv's poll loop aborts on FALSE here. */
    ex_server = make_server(ex_name);
    if (ex_server == INVALID_HANDLE_VALUE) return 1;
    if (CreateIoCompletionPort(ex_server, port, KEY_SERVER + 2, 0) != port) return 1;
    for (i = 0; i < (int)sizeof(ex_ov); i++) ((char *)&ex_ov)[i] = 0;
    if (ConnectNamedPipe(ex_server, &ex_ov) || GetLastError() != ERROR_IO_PENDING) return 2;
    CancelIo(ex_server);
    for (i = 0; i < (int)sizeof(entry); i++) ((char *)&entry)[i] = 0;
    if (!GetQueuedCompletionStatusEx(port, &entry, 1, &removed, 5000, FALSE)) return 8;
    if (removed != 1 || entry.lpOverlapped != &ex_ov) return 8;
    if (entry.lpCompletionKey != KEY_SERVER + 2 || entry.Internal != 0xC0000120) return 8;
    CloseHandle(ex_server);

    CloseHandle(client);
    CloseHandle(server);
    CloseHandle(cancel_server);
    return 0;
}

void entry(void) { ExitProcess((UINT)run()); }
