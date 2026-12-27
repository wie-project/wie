/*
 * Freestanding (no-CRT) half of the Mojo named-pipe handshake micro.
 *
 * `main.c` + `child.c` are the CRT-linked version and are what the suite runs
 * normally. This pair exists because the same handshake has to be verifiable
 * when the guest heap itself is under repair: it allocates nothing, prints
 * nothing, and reports every step as an exit code, so a heap fault cannot mask
 * a pipe fault.
 *
 * Shape (Chromium's `channel_win.cc`):
 *   CreateNamedPipeW(duplex|overlapped, inheritable SA)
 *   CreateFileW(name, ...)                      → the client end
 *   SetHandleInformation(client, HANDLE_FLAG_INHERIT)
 *   CreateProcessW(child, "child <handle>", bInheritHandles = TRUE,
 *                  EXTENDED_STARTUPINFO_PRESENT, HANDLE_LIST = {client})
 *   CreateIoCompletionPort(server, port, 1) + overlapped write of the invitation
 *   overlapped read of the reply
 *
 * Exit codes: 1 CreateIoCompletionPort; 2 CreateNamedPipeW; 3 CreateFileW;
 * 4 SetHandleInformation; 5 InitializeProcThreadAttributeList;
 * 6 UpdateProcThreadAttribute; 7 CreateProcessW; 8 ConnectNamedPipe;
 * 9 associating the server end; 10 the invitation write did not report
 * ERROR_IO_PENDING; 11 GQCS(write); 12 the write completion is wrong;
 * 13 the reply read did not report ERROR_IO_PENDING; 14 GQCS(read);
 * 15 the reply byte count is wrong; 16 the reply text is wrong;
 * 17 DuplicateHandle on the pipe end; 18 the child did not exit 0.
 *
 * The suite stages `mojo_child_fs.exe` in the same bottle, at drive_c's root.
 *
 * Each step also emits an `OutputDebugStringA` marker (`mojo_fs: N …`), which
 * `RUST_LOG=debug` turns into a host log line. A fixture that prints nothing
 * and reports everything through exit codes is otherwise unreadable when it
 * stops between two steps, and this is the twin meant for exactly that.
 */

#include <windows.h>

#define MARK(x) OutputDebugStringA("mojo_fs: " x)

#define CHILD_PATH L"C:\\mojo_child_fs.exe"
#define PIPE_NAME L"\\\\.\\pipe\\wie-mojo-fs"

static const char INVITATION[] = "invitation: hello from the browser";
static const char REPLY[] = "reply: hello from the child";

/* Decimal handle value into `out` (no CRT), returns the next free slot. */
static wchar_t *append_decimal(wchar_t *out, unsigned long value) {
    wchar_t digits[24];
    int count = 0;
    int i;

    if (value == 0) {
        *out++ = L'0';
        return out;
    }
    while (value > 0 && count < 24) {
        digits[count++] = (wchar_t)(L'0' + (value % 10));
        value /= 10;
    }
    for (i = count - 1; i >= 0; i--) {
        *out++ = digits[i];
    }
    return out;
}

void entry(void) {
    SECURITY_ATTRIBUTES sa;
    HANDLE port;
    HANDLE server;
    HANDLE client;
    HANDLE copy;
    STARTUPINFOEXW si;
    PROCESS_INFORMATION pi;
    LPPROC_THREAD_ATTRIBUTE_LIST attributes;
    SIZE_T attributes_size = 0;
    OVERLAPPED write_overlapped;
    OVERLAPPED read_overlapped;
    char reply[128];
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    OVERLAPPED *completed = 0;
    DWORD exit_code = 0;
    wchar_t command_line[96];
    wchar_t *cursor;
    const wchar_t *source;
    unsigned long handle_value;

    sa.nLength = sizeof(sa);
    sa.lpSecurityDescriptor = 0;
    sa.bInheritHandle = TRUE;

    port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, 0, 0, 1);
    MARK("1 start");
    if (port == 0) {
        ExitProcess(1);
    }
    server = CreateNamedPipeW(PIPE_NAME, PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                              PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT, 1,
                              4096, 4096, 0, &sa);
    MARK("2 server");
    if (server == INVALID_HANDLE_VALUE) {
        ExitProcess(2);
    }
    client = CreateFileW(PIPE_NAME, GENERIC_READ | GENERIC_WRITE, 0, &sa,
                         OPEN_EXISTING, FILE_FLAG_OVERLAPPED, 0);
    MARK("3 client");
    if (client == INVALID_HANDLE_VALUE) {
        ExitProcess(3);
    }
    MARK("4 inherit");
    if (!SetHandleInformation(client, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        ExitProcess(4);
    }

    /* The attribute list is the one heap user here, and it is the API's own
     * allocator (RtlAllocateHeap through the host), not the guest CRT. */
    InitializeProcThreadAttributeList(0, 1, 0, &attributes_size);
    attributes = (LPPROC_THREAD_ATTRIBUTE_LIST)HeapAlloc(GetProcessHeap(), 0,
                                                        attributes_size);
    if (attributes == 0) {
        ExitProcess(5);
    }
    if (!InitializeProcThreadAttributeList(attributes, 1, 0, &attributes_size)) {
        ExitProcess(5);
    }
    if (!UpdateProcThreadAttribute(attributes, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                   &client, sizeof(client), 0, 0)) {
        ExitProcess(6);
    }

    MARK("5 attrs");
    si.StartupInfo.cb = sizeof(si);
    si.StartupInfo.lpReserved = 0;
    si.StartupInfo.lpDesktop = 0;
    si.StartupInfo.lpTitle = 0;
    si.StartupInfo.dwX = 0;
    si.StartupInfo.dwY = 0;
    si.StartupInfo.dwXSize = 0;
    si.StartupInfo.dwYSize = 0;
    si.StartupInfo.dwXCountChars = 0;
    si.StartupInfo.dwYCountChars = 0;
    si.StartupInfo.dwFillAttribute = 0;
    si.StartupInfo.dwFlags = 0;
    si.StartupInfo.wShowWindow = 0;
    si.StartupInfo.cbReserved2 = 0;
    si.StartupInfo.lpReserved2 = 0;
    si.StartupInfo.hStdInput = 0;
    si.StartupInfo.hStdOutput = 0;
    si.StartupInfo.hStdError = 0;
    si.lpAttributeList = attributes;

    /* `C:\mojo_child_fs.exe <handle>` — argv[0] and the value, unquoted. */
    cursor = command_line;
    for (source = CHILD_PATH; *source != L'\0' && cursor < command_line + 80; source++) {
        *cursor++ = *source;
    }
    *cursor++ = L' ';
    handle_value = (unsigned long)(ULONG_PTR)client;
    cursor = append_decimal(cursor, handle_value);
    *cursor = L'\0';

    pi.hProcess = 0;
    pi.hThread = 0;
    pi.dwProcessId = 0;
    pi.dwThreadId = 0;
    MARK("6 spawn");
    if (!CreateProcessW(CHILD_PATH, command_line, 0, 0, TRUE,
                        EXTENDED_STARTUPINFO_PRESENT, 0, 0, &si.StartupInfo, &pi)) {
        ExitProcess(7);
    }

    MARK("7 connect");
    if (!ConnectNamedPipe(server, 0)) {
        DWORD error = GetLastError();
        if (error != ERROR_PIPE_CONNECTED) {
            ExitProcess(8);
        }
    }
    MARK("8 assoc");
    if (CreateIoCompletionPort(server, port, 1, 1) == 0) {
        ExitProcess(9);
    }

    write_overlapped.Internal = 0;
    write_overlapped.InternalHigh = 0;
    write_overlapped.Offset = 0;
    write_overlapped.OffsetHigh = 0;
    write_overlapped.hEvent = 0;
    write_overlapped.Pointer = 0;
    if (WriteFile(server, INVITATION, (DWORD)sizeof(INVITATION) - 1, &bytes,
                  &write_overlapped)) {
        ExitProcess(10);
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        ExitProcess(10);
    }
    MARK("9 write-armed");
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 5000)) {
        ExitProcess(11);
    }
    if (completed != &write_overlapped || key != 1 ||
        bytes != (DWORD)sizeof(INVITATION) - 1) {
        ExitProcess(12);
    }

    read_overlapped.Internal = 0;
    read_overlapped.InternalHigh = 0;
    read_overlapped.Offset = 0;
    MARK("10 write-ok");
    read_overlapped.OffsetHigh = 0;
    read_overlapped.hEvent = 0;
    MARK("11 read-armed");
    read_overlapped.Pointer = 0;
    if (ReadFile(server, reply, (DWORD)sizeof(reply), &bytes, &read_overlapped)) {
        ExitProcess(13);
    }
    if (GetLastError() != ERROR_IO_PENDING) {
        ExitProcess(13);
    }
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &completed, 5000)) {
        ExitProcess(14);
    }
    MARK("12 read-done");
    if (completed != &read_overlapped || key != 1) {
        ExitProcess(14);
    }
    if (bytes != (DWORD)sizeof(REPLY) - 1) {
        ExitProcess(15);
    }
    {
        DWORD index = 0;
        const char *want = REPLY;
        while (index < bytes) {
            if (reply[index] != want[index]) {
                ExitProcess(16);
            }
            index++;
        }
    }

    if (!DuplicateHandle(GetCurrentProcess(), client, GetCurrentProcess(), &copy, 0,
                         FALSE, 0)) {
        ExitProcess(17);
    }
    CloseHandle(copy);
    MARK("13 wait-child");

    if (WaitForSingleObject(pi.hProcess, 10000) != WAIT_OBJECT_0) {
        ExitProcess(18);
    }
    if (!GetExitCodeProcess(pi.hProcess, &exit_code) || exit_code != 0) {
        ExitProcess(18);
    }

    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    MARK("14 ok");
    CloseHandle(client);
    CloseHandle(server);
    CloseHandle(port);
    ExitProcess(0);
}
