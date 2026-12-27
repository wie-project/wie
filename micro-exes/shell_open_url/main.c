// ShellExecute hands a web address to the program registered for its scheme,
// which WIE opens on the host (only logged when run with WIE_MAIL=capture).
//
// Exits 0 only when both entry points accept an address, from the first
// thread and from a worker, and an unknown scheme is refused.

#include <windows.h>
#include <shellapi.h>
#include <stdio.h>

static INT_PTR open_url(const wchar_t *url) {
    return (INT_PTR)ShellExecuteW(NULL, L"open", url, NULL, NULL, SW_SHOWNORMAL);
}

static DWORD WINAPI worker(void *unused) {
    (void)unused;
    CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    INT_PTR result = open_url(L"https://example.com/worker?a=1&b=2#part");
    CoUninitialize();
    return result > 32 ? 0 : 1;
}

int main(void) {
    INT_PTR plain = open_url(L"https://example.com/plain");
    printf("shell_open_url: ShellExecuteW -> %d\n", (int)plain);
    if (plain <= 32) {
        return 1;
    }

    SHELLEXECUTEINFOW info = {.cbSize = sizeof(info),
                              .fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
                              .lpFile = L"http://example.com/ex",
                              .nShow = SW_SHOWNORMAL};
    if (!ShellExecuteExW(&info)) {
        printf("shell_open_url: ShellExecuteExW failed, error %lu\n", GetLastError());
        return 2;
    }

    DWORD code = 1;
    HANDLE thread = CreateThread(NULL, 0, worker, NULL, 0, NULL);
    WaitForSingleObject(thread, INFINITE);
    GetExitCodeThread(thread, &code);
    if (code != 0) {
        printf("shell_open_url: the worker thread's call failed\n");
        return 3;
    }

    info.lpFile = L"wie-no-such-scheme://x";
    if (ShellExecuteExW(&info)) {
        printf("shell_open_url: an unknown scheme was accepted\n");
        return 4;
    }
    printf("shell_open_url: ok\n");
    return 0;
}
