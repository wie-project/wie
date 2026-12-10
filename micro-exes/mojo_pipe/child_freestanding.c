/*
 * Freestanding child half of the Mojo named-pipe handshake micro (see
 * `freestanding.c`). No CRT, no heap, no printf: every failure is an exit code.
 *
 * Exit codes: 1 no handle value on the command line; 2 the inherited handle is
 * not a pipe end this process can associate with a completion port; 3 the
 * overlapped read did not report ERROR_IO_PENDING; 4 GQCS(read) failed;
 * 5 the invitation text is wrong; 6 the reply write did not report
 * ERROR_IO_PENDING; 7 the reply completion failed.
 */

#include <windows.h>

static const char INVITATION[] = "invitation: hello from the browser";
static const char REPLY[] = "reply: hello from the child";

/* First decimal word after argv[0], or 0 when there is none. */
static unsigned long parse_handle(const wchar_t *command_line) {
    unsigned long value = 0;
    int seen_digit = 0;

    if (command_line == 0) {
        return 0;
    }
    /* Skip argv[0]: quoted, or a bare run of non-space characters. */
    if (*command_line == L'"') {
        command_line++;
        while (*command_line != L'\0' && *command_line != L'"') {
            command_line++;
        }
        if (*command_line == L'"') {
            command_line++;
        }
    } else {
        while (*command_line != L'\0' && *command_line != L' ') {
            command_line++;
        }
    }
    while (*command_line == L' ') {
        command_line++;
    }
    while (*command_line >= L'0' && *command_line <= L'9') {
        value = value * 10 + (unsigned long)(*command_line - L'0');
        seen_digit = 1;
        command_line++;
    }
    return seen_digit ? value : 0;
}

void entry(void) {
    HANDLE pipe_handle;
    HANDLE port;
    OVERLAPPED read_overlapped;
    OVERLAPPED write_overlapped;
    char invitation[128];
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *completed = 0;
    DWORD index = 0;

    pipe_handle = (HANDLE)(ULONG_PTR)parse_handle(GetCommandLineW());
    if ((ULONG_PTR)pipe_handle == 0) {
        ExitProcess(1);
    }

    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, 0, 0, 1);
    if (port == 0) {
        ExitProcess(2);
    }
    /* Only a handle this session knows, naming a pipe end, associates. */
    if (CreateIoCompletionPort(pipe_handle, port, 7, 1) == 0) {
        ExitProcess(2);
    }

    read_overlapped.Internal = 0;
    read_overlapped.InternalHigh = 0;
    read_overlapped.Offset = 0;
    read_overlapped.OffsetHigh = 0;
    read_overlapped.hEvent = 0;
    read_overlapped.Pointer = 0;
    if (ReadFile(pipe_handle, invitation, (DWORD)sizeof(invitation), &bytes,
                 &read_overlapped)) {
        ExitProcess(3);
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        ExitProcess(3);
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 10000)) {
        ExitProcess(4);
    }
    if (completed != &read_overlapped || key != 7) {
        ExitProcess(4);
    }
    if (bytes != (DWORD)sizeof(INVITATION) - 1) {
        ExitProcess(5);
    }
    while (index < bytes) {
        if (invitation[index] != INVITATION[index]) {
            ExitProcess(5);
        }
        index++;
    }

    write_overlapped.Internal = 0;
    write_overlapped.InternalHigh = 0;
    write_overlapped.Offset = 0;
    write_overlapped.OffsetHigh = 0;
    write_overlapped.hEvent = 0;
    write_overlapped.Pointer = 0;
    if (WriteFile(pipe_handle, REPLY, (DWORD)sizeof(REPLY) - 1, &bytes,
                  &write_overlapped)) {
        ExitProcess(6);
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        ExitProcess(6);
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 10000)) {
        ExitProcess(7);
    }
    if (completed != &write_overlapped || key != 7 ||
        bytes != (DWORD)sizeof(REPLY) - 1) {
        ExitProcess(7);
    }

    ExitProcess(0);
}
