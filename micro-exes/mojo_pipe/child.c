/*
 * The child half of the Mojo named-pipe handshake micro (see main.c).
 *
 * It is handed ONE number on its command line: the handle value the parent used
 * for the client end of an overlapped named pipe. Everything it needs follows
 * from that number being valid in *this* process and naming the *same* pipe -
 * which is exactly what the browser->child Mojo channel assumes and what
 * `--mojo-platform-channel-handle` carries.
 *
 * It associates the handle with its own completion port, reads the invitation
 * with an OVERLAPPED `ReadFile`, and answers with an OVERLAPPED `WriteFile` -
 * the same three calls `channel_win.cc` makes in the child.
 *
 * Exit codes: 1 no handle on the command line; 2 the inherited handle cannot be
 * associated with a completion port (so it is not a pipe end here);
 * 3 the overlapped read did not report ERROR_IO_PENDING; 4
 * GetQueuedCompletionStatus failed; 5 the invitation text is wrong; 6 the reply
 * write did not report ERROR_IO_PENDING; 7 the reply completion failed;
 * 8 ExitProcess reported a failure (unused, kept for the table above).
 */

#include <windows.h>
#include <stdio.h>
#include <wchar.h>

static const char INVITATION[] = "invitation: hello from the browser";
static const char REPLY[] = "reply: hello from the child";

#define FAIL(code, text)                                                       \
    do {                                                                       \
        printf("mojo_child: %s (error %u)\n", (text), (unsigned)GetLastError()); \
        ExitProcess((UINT)(code));                                             \
    } while (0)

int main(void) {
    HANDLE pipe_handle;
    HANDLE port;
    OVERLAPPED read_overlapped;
    OVERLAPPED write_overlapped;
    char invitation[128];
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *completed = NULL;
    const wchar_t *command_line;
    const wchar_t *argument;

    command_line = GetCommandLineW();
    /* Skip argv[0], quoted or bare (the parent passes it unquoted). */
    if (command_line != NULL && *command_line == L'"') {
        command_line = wcschr(command_line + 1, L'"');
        if (command_line != NULL) {
            command_line++;
        }
    } else if (command_line != NULL) {
        while (*command_line != L'\0' && *command_line != L' ') {
            command_line++;
        }
    }
    while (command_line != NULL && *command_line == L' ') {
        command_line++;
    }
    if (command_line == NULL) {
        FAIL(1, "no command line");
    }
    argument = command_line;
    if (*argument == L'\0') {
        FAIL(1, "no handle value on the command line");
    }
    pipe_handle = (HANDLE)(ULONG_PTR)wcstoul(argument, NULL, 10);

    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 1);
    if (port == NULL) {
        FAIL(2, "CreateIoCompletionPort failed");
    }
    /* This is the assertion that matters: an inherited handle only associates
     * if this session knows the value and it names a pipe end. */
    if (CreateIoCompletionPort(pipe_handle, port, 7, 1) == NULL) {
        FAIL(2, "the inherited handle is not a pipe end in this process");
    }

    ZeroMemory(invitation, sizeof(invitation));
    ZeroMemory(&read_overlapped, sizeof(read_overlapped));
    if (ReadFile(pipe_handle, invitation, (DWORD)sizeof(invitation) - 1, &bytes,
                 &read_overlapped)) {
        FAIL(3, "the overlapped read completed inline instead of pending");
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        FAIL(3, "the overlapped read did not report ERROR_IO_PENDING");
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 10000)) {
        FAIL(4, "GetQueuedCompletionStatus(read) failed");
    }
    if (completed != &read_overlapped || key != 7) {
        FAIL(4, "the read completion named the wrong OVERLAPPED or key");
    }
    if (bytes != (DWORD)sizeof(INVITATION) - 1) {
        FAIL(5, "the invitation is the wrong length");
    }
    invitation[sizeof(invitation) - 1] = '\0';
    if (lstrcmpA(invitation, INVITATION) != 0) {
        printf("mojo_child: invitation was '%s'\n", invitation);
        FAIL(5, "the invitation text is wrong");
    }

    ZeroMemory(&write_overlapped, sizeof(write_overlapped));
    if (WriteFile(pipe_handle, REPLY, (DWORD)sizeof(REPLY) - 1, &bytes,
                  &write_overlapped)) {
        FAIL(6, "the overlapped write completed inline instead of pending");
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        FAIL(6, "the reply write did not report ERROR_IO_PENDING");
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 10000)) {
        FAIL(7, "GetQueuedCompletionStatus(write) failed");
    }
    if (completed != &write_overlapped || key != 7 ||
        bytes != (DWORD)sizeof(REPLY) - 1) {
        FAIL(7, "the write completion named the wrong OVERLAPPED, key or length");
    }

    printf("mojo_child: ok\n");
    return 0;
}
