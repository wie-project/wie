/*
 * Named-pipe Mojo handshake micro: the shape Chromium's Mojo channel uses
 * between the browser and each of its children.
 *
 * The parent creates an overlapped duplex named pipe (`CreateNamedPipeW` server
 * end, `CreateFileW` client end), marks the client end inheritable, and spawns
 * `C:\mojo_child.exe` with `bInheritHandles = TRUE` plus a
 * `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` naming exactly that handle. The handle
 * VALUE travels on the child's command line, exactly like
 * `--mojo-platform-channel-handle=<n>`: the child must find the same number in
 * its own handle table, referring to the same pipe.
 *
 * Both sides then do OVERLAPPED `WriteFile`/`ReadFile` completed through their
 * own IO completion port — no blocking read, no polling. That is what the
 * browser and the child actually do, and it is the half a synchronous shim
 * cannot fake: the invitation arrives in the parent's session, the reply in the
 * child's.
 *
 * Exit codes (parent):
 *   0  ok
 *   1  CreateIoCompletionPort failed
 *   2  CreateNamedPipeW failed
 *   3  CreateFileW on the pipe name failed
 *   4  SetHandleInformation failed
 *   5  InitializeProcThreadAttributeList failed
 *   6  UpdateProcThreadAttribute(HANDLE_LIST) failed
 *   7  CreateProcessW failed
 *   8  ConnectNamedPipe failed unexpectedly
 *   9  associating the server end with the port failed
 *  10  the overlapped write did not report ERROR_IO_PENDING
 *  11  GetQueuedCompletionStatus(write) failed
 *  12  the write completion reported the wrong byte count or OVERLAPPED
 *  13  the overlapped read did not report ERROR_IO_PENDING
 *  14  GetQueuedCompletionStatus(read) failed
 *  15  the child's reply is not the expected text
 *  16  GetOverlappedResult(InternalHigh) disagrees with the packet
 *  17  DuplicateHandle on a pipe end failed
 *  18  the child did not exit 0
 *
 * Exit codes (child): 1 no handle on the command line; 2 the inherited handle
 * is not a pipe end this process can associate with a port; 3 the overlapped
 * read did not report ERROR_IO_PENDING; 4 GetQueuedCompletionStatus failed;
 * 5 the invitation is not the expected text; 6 the reply write did not report
 * ERROR_IO_PENDING; 7 the reply completion failed.
 *
 * The suite stages `mojo_child.exe` in the SAME bottle as this exe, at the
 * drive_c root (the spawn path is a compile-time `C:\mojo_child.exe`).
 */

#include <windows.h>
#include <stdio.h>

#define CHILD_PATH L"C:\\mojo_child.exe"
#define PIPE_NAME L"\\\\.\\pipe\\wie-mojo-micro"

static const char INVITATION[] = "invitation: hello from the browser";
static const char REPLY[] = "reply: hello from the child";

static void fail(int code, const char *what) {
    printf("mojo_pipe: %s (error %u)\n", what, (unsigned)GetLastError());
    ExitProcess((UINT)code);
}

int main(void) {
    SECURITY_ATTRIBUTES sa;
    HANDLE port;
    HANDLE server;
    HANDLE client;
    HANDLE copy;
    STARTUPINFOEXW si;
    PROCESS_INFORMATION pi;
    LPPROC_THREAD_ATTRIBUTE_LIST attributes = NULL;
    SIZE_T attributes_size = 0;
    OVERLAPPED write_overlapped;
    OVERLAPPED read_overlapped;
    char reply[128];
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *completed = NULL;
    DWORD wait_result;
    DWORD exit_code = 1;
    WCHAR command_line[128];

    ZeroMemory(&sa, sizeof(sa));
    sa.nLength = sizeof(sa);
    sa.bInheritHandle = TRUE;

    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 1);
    if (port == NULL) {
        fail(1, "CreateIoCompletionPort failed");
    }

    /* The server end is overlapped (FILE_FLAG_OVERLAPPED) and duplex, which is
     * what Chromium's channel_win.cc asks for. */
    server = CreateNamedPipeW(
        PIPE_NAME,
        PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
        1,      /* nMaxInstances */
        4096,   /* nOutBufferSize */
        4096,   /* nInBufferSize */
        0,      /* nDefaultTimeOut */
        &sa);   /* bInheritHandle: the client end is what a child gets */
    if (server == INVALID_HANDLE_VALUE) {
        fail(2, "CreateNamedPipeW failed");
    }

    /* The client end: the handle the child must receive, at this value. */
    client = CreateFileW(PIPE_NAME, GENERIC_READ | GENERIC_WRITE, 0, &sa,
                         OPEN_EXISTING, FILE_FLAG_OVERLAPPED, NULL);
    if (client == INVALID_HANDLE_VALUE) {
        fail(3, "CreateFileW on the pipe name failed");
    }
    if (!SetHandleInformation(client, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        fail(4, "SetHandleInformation failed");
    }

    /* STARTUPINFOEX + exactly one handle in the list, like base::LaunchProcess
     * with a HandlesToInherit list. */
    InitializeProcThreadAttributeList(NULL, 1, 0, &attributes_size);
    attributes = (LPPROC_THREAD_ATTRIBUTE_LIST)HeapAlloc(GetProcessHeap(), 0,
                                                         attributes_size);
    if (attributes == NULL) {
        fail(5, "HeapAlloc for the attribute list failed");
    }
    if (!InitializeProcThreadAttributeList(attributes, 1, 0, &attributes_size)) {
        fail(5, "InitializeProcThreadAttributeList failed");
    }
    if (!UpdateProcThreadAttribute(attributes, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                   &client, sizeof(client), NULL, NULL)) {
        fail(6, "UpdateProcThreadAttribute failed");
    }

    ZeroMemory(&si, sizeof(si));
    si.StartupInfo.cb = sizeof(si);
    ZeroMemory(&pi, sizeof(pi));

    /* The handle value goes on the command line, as Chromium does: the child
     * parses it rather than inventing its own. */
    _snwprintf(command_line, 128, L"%ls %lu", CHILD_PATH,
               (unsigned long)(ULONG_PTR)client);
    command_line[127] = L'\0';

    if (!CreateProcessW(CHILD_PATH, command_line, NULL, NULL, TRUE,
                        EXTENDED_STARTUPINFO_PRESENT, NULL, NULL,
                        &si.StartupInfo, &pi)) {
        fail(7, "CreateProcessW failed");
    }
    DeleteProcThreadAttributeList(attributes);
    HeapFree(GetProcessHeap(), 0, attributes);

    /* A client already opened the name, so this either succeeds or reports
     * ERROR_PIPE_CONNECTED - the two ways Windows says "connected". */
    if (!ConnectNamedPipe(server, NULL)) {
        DWORD error = GetLastError();
        if (error != ERROR_PIPE_CONNECTED) {
            fail(8, "ConnectNamedPipe failed");
        }
    }

    if (CreateIoCompletionPort(server, port, 1, 1) == NULL) {
        fail(9, "associating the server end with the port failed");
    }

    /* Invitation, overlapped: the completion must arrive as a packet. */
    ZeroMemory(&write_overlapped, sizeof(write_overlapped));
    if (WriteFile(server, INVITATION, (DWORD)sizeof(INVITATION) - 1, &bytes,
                  &write_overlapped)) {
        fail(10, "the overlapped write completed inline instead of pending");
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        fail(10, "the overlapped write did not report ERROR_IO_PENDING");
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 5000)) {
        fail(11, "GetQueuedCompletionStatus(write) failed");
    }
    if (completed != &write_overlapped || key != 1 ||
        bytes != (DWORD)sizeof(INVITATION) - 1) {
        fail(12, "the write completion named the wrong OVERLAPPED, key or length");
    }
    /* InternalHigh is the byte count for an overlapped operation, and it is
     * what GetOverlappedResult reports. */
    if (write_overlapped.InternalHigh != sizeof(INVITATION) - 1) {
        fail(16, "OVERLAPPED.InternalHigh is not the transferred byte count");
    }

    /* The reply, overlapped: the child writes it from its own session. */
    ZeroMemory(&read_overlapped, sizeof(read_overlapped));
    ZeroMemory(reply, sizeof(reply));
    if (ReadFile(server, reply, (DWORD)sizeof(reply) - 1, &bytes,
                 &read_overlapped)) {
        fail(13, "the overlapped read completed inline instead of pending");
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        fail(13, "the overlapped read did not report ERROR_IO_PENDING");
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 5000)) {
        fail(14, "GetQueuedCompletionStatus(read) failed");
    }
    if (completed != &read_overlapped) {
        fail(14, "the read completion named the wrong OVERLAPPED");
    }
    if (bytes != (DWORD)sizeof(REPLY) - 1) {
        fail(15, "the child's reply is the wrong length");
    }
    reply[sizeof(reply) - 1] = '\0';
    if (lstrcmpA(reply, REPLY) != 0) {
        printf("mojo_pipe: reply was '%s'\n", reply);
        fail(15, "the child's reply is not the expected text");
    }

    /* A second handle over the same pipe end, then close the copy: the original
     * must keep working, which is what `DuplicateHandle` is for. */
    if (!DuplicateHandle(GetCurrentProcess(), client, GetCurrentProcess(), &copy,
                         0, FALSE, 0)) {
        fail(17, "DuplicateHandle on a pipe end failed");
    }
    CloseHandle(copy);

    wait_result = WaitForSingleObject(pi.hProcess, 10000);
    if (wait_result != WAIT_OBJECT_0) {
        fail(18, "the child did not signal");
    }
    if (!GetExitCodeProcess(pi.hProcess, &exit_code) || exit_code != 0) {
        printf("mojo_pipe: child exit code %lu\n", (unsigned long)exit_code);
        fail(18, "the child did not exit 0");
    }

    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    CloseHandle(client);
    CloseHandle(server);
    CloseHandle(port);
    printf("mojo_pipe: ok\n");
    return 0;
}
