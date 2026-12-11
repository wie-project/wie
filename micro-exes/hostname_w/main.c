/*
 * Micro-PE: ws2_32!GetHostNameW resolved at run time.
 *
 * libuv looks GetHostNameW up with GetModuleHandle("ws2_32.dll") +
 * GetProcAddress when Winsock starts, and answers uv_os_gethostname (node's
 * os.hostname()) with ENOSYS when either comes back NULL; VS Code's main
 * process exits on that while opening its first window. ws2_32 is a static
 * import here, as in node, so GetModuleHandle must find it without a
 * LoadLibrary.
 *
 * Freestanding, kernel32 + ws2_32.
 *
 * Exit codes:
 *   0 — ok
 *   1 — GetModuleHandle missed the statically imported ws2_32.dll, or
 *       WSAStartup failed
 *   2 — GetProcAddress(ws2_32, "GetHostNameW") returned NULL
 *   3 — GetHostNameW failed or returned an empty name
 *   4 — the wide name differs from gethostname's
 *   5 — a too-small buffer did not fail with WSAEFAULT
 */

#include <winsock2.h>
#include <windows.h>

typedef int (WSAAPI *gethostnamew_fn)(PWSTR, int);

static int run(void) {
    WSADATA wsa;
    HMODULE ws2 = GetModuleHandleA("ws2_32.dll");
    gethostnamew_fn get_host_name_w;
    WCHAR wide[256];
    char narrow[256];
    int i;

    if (ws2 == NULL || WSAStartup(MAKEWORD(2, 2), &wsa) != 0) return 1;
    get_host_name_w = (gethostnamew_fn)GetProcAddress(ws2, "GetHostNameW");
    if (get_host_name_w == NULL) return 2;

    if (get_host_name_w(wide, 256) != 0 || wide[0] == 0) return 3;
    if (gethostname(narrow, sizeof(narrow)) != 0) return 4;
    for (i = 0; narrow[i] != 0 || wide[i] != 0; i++) {
        if ((WCHAR)(unsigned char)narrow[i] != wide[i]) return 4;
    }

    if (get_host_name_w(wide, 1) != SOCKET_ERROR || WSAGetLastError() != WSAEFAULT) return 5;
    WSACleanup();
    return 0;
}

void entry(void) { ExitProcess((UINT)run()); }
