/*
 * Small answers that desktop programs depend on: each check is one that made a
 * real program (HandBrake, VLC, WinRAR, Notepad++) fail when it was wrong.
 *
 * Exit code: 0, or the number of the first check that failed.
 */

#include <windows.h>
#include <stdio.h>
#include <string.h>

static int checks;
static int first_failure;

static void check(int ok, const char *what) {
    ++checks;
    if (!ok) {
        printf("  %d FAILED: %s (error %lu)\n", checks, what, GetLastError());
        if (first_failure == 0) {
            first_failure = checks;
        }
    }
}

static int hook_calls;
static HHOOK hook;

/* A WH_GETMESSAGE hook sees a message before the program does, and may change it. */
static LRESULT CALLBACK on_message(int code, WPARAM removed, LPARAM message) {
    MSG *msg = (MSG *)message;
    if (code == HC_ACTION && msg->message == WM_APP) {
        ++hook_calls;
        msg->message = WM_APP + 1;
    }
    return CallNextHookEx(hook, code, removed, message);
}

static HWND window(const wchar_t *class_name, HWND parent, DWORD style) {
    return CreateWindowExW(0, class_name, L"", style, 0, 0, 100, 100, parent, NULL,
                           GetModuleHandleW(NULL), NULL);
}

static void windows(void) {
    WNDCLASSW wc;
    wchar_t *menu = HeapAlloc(GetProcessHeap(), 0, 64);
    HWND top, outer, inner;
    MSG msg;

    /* The class keeps its own copy of the menu name. */
    lstrcpyW(menu, L"NoSuchMenu");
    memset(&wc, 0, sizeof(wc));
    wc.lpfnWndProc = DefWindowProcW;
    wc.hInstance = GetModuleHandleW(NULL);
    wc.lpszClassName = L"WIEDetails";
    wc.lpszMenuName = menu;
    check(RegisterClassW(&wc) != 0, "RegisterClass");
    memset(menu, 0xCC, 64);
    HeapFree(GetProcessHeap(), 0, menu);
    top = window(L"WIEDetails", NULL, WS_OVERLAPPEDWINDOW);
    check(top != NULL, "a window of a class whose menu name was freed");

    /* A window cannot move into one of its own children. */
    outer = window(L"WIEDetails", top, WS_CHILD);
    inner = window(L"WIEDetails", outer, WS_CHILD);
    check(SetParent(outer, inner) == NULL, "SetParent into a child");
    check(GetParent(outer) == top, "the parent stays after that");

    hook = SetWindowsHookExW(WH_GETMESSAGE, on_message, NULL, GetCurrentThreadId());
    check(hook != NULL, "SetWindowsHookEx(WH_GETMESSAGE)");
    PostMessageW(top, WM_APP, 1, 2);
    check(PeekMessageW(&msg, top, WM_APP, WM_APP + 1, PM_REMOVE), "PeekMessage");
    check(hook_calls == 1 && msg.message == WM_APP + 1, "the hook changes the message");
    check(UnhookWindowsHookEx(hook), "UnhookWindowsHookEx");
    PostMessageW(top, WM_APP, 1, 2);
    check(PeekMessageW(&msg, top, WM_APP, WM_APP + 1, PM_REMOVE) && msg.message == WM_APP
              && hook_calls == 1,
          "no call after unhooking");
    DestroyWindow(top);
}

static void drawing(void) {
    HDC dc = CreateCompatibleDC(NULL);
    BITMAPINFO info = {{sizeof(BITMAPINFOHEADER), 8, 8, 1, 32, BI_RGB, 0, 0, 0, 0, 0}, {{0}}};
    DWORD *pixels = NULL;
    HBITMAP bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, (void **)&pixels, NULL, 0);
    RECT rect = {0, 0, 8, 8};
    LOGFONTW font;
    LOGBRUSH brush;
    HBRUSH red = CreateSolidBrush(RGB(255, 0, 0));

    SelectObject(dc, bitmap);
    check(GetObjectW(GetStockObject(DEFAULT_GUI_FONT), sizeof(font), &font) == sizeof(font)
              && font.lfHeight != 0,
          "GetObject of a stock font");
    check(GetObjectW(red, sizeof(brush), &brush) == sizeof(brush)
              && brush.lbColor == RGB(255, 0, 0),
          "GetObject of a brush");
    SetDCBrushColor(dc, RGB(1, 2, 3));
    FillRect(dc, &rect, GetStockObject(DC_BRUSH));
    check(pixels != NULL && (pixels[4] & 0xFFFFFF) == 0x010203, "FillRect with DC_BRUSH");
    check(SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT)) == GetStockObject(SYSTEM_FONT),
          "a DC begins with the system font");
    DeleteDC(dc);
    DeleteObject(bitmap);
    DeleteObject(red);
}

static void registry(void) {
    HKEY key, child;
    DWORD count = 0, longest = 0;
    wchar_t name[32];

    RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\WIEDetails\\One\\Deep", 0, NULL, 0,
                    KEY_ALL_ACCESS, NULL, &child, NULL);
    RegCloseKey(child);
    RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\WIEDetails\\Second", 0, NULL, 0,
                    KEY_ALL_ACCESS, NULL, &child, NULL);
    RegCloseKey(child);
    check(RegOpenKeyExW(HKEY_CURRENT_USER, L"Software\\WIEDetails", 0, KEY_READ, &key) == 0,
          "RegOpenKeyEx");
    /* Closed subkeys count as well, each once. */
    check(RegQueryInfoKeyW(key, NULL, NULL, NULL, &count, &longest, NULL, NULL, NULL, NULL,
                           NULL, NULL) == 0
              && count == 2 && longest == 6,
          "RegQueryInfoKey counts the subkeys");
    check(RegEnumKeyW(key, 1, name, 32) == 0 && RegEnumKeyW(key, 2, name, 32) != 0,
          "RegEnumKey lists as many");
    RegCloseKey(key);
    RegDeleteTreeW(HKEY_CURRENT_USER, L"Software\\WIEDetails");
}

static void modules(void) {
    HMODULE base = GetModuleHandleW(L"kernelbase.dll");
    HMODULE kernel = GetModuleHandleW(L"kernel32.dll");
    wchar_t path[MAX_PATH];
    BOOL on = 7;

    check(base != NULL && base != kernel, "kernelbase is a module of its own");
    check(GetProcAddress(base, "WaitOnAddress") != NULL, "kernelbase has WaitOnAddress");
    check(GetProcAddress(kernel, "WaitOnAddress") == NULL, "kernel32 has not");
    check(GetModuleFileNameW(base, path, MAX_PATH) != 0
              && lstrcmpiW(path + lstrlenW(path) - 14, L"kernelbase.dll") == 0,
          "GetModuleFileName of kernelbase");
    check(SystemParametersInfoW(SPI_GETDRAGFULLWINDOWS, 0, &on, 0) && on == TRUE,
          "SystemParametersInfo");
}

int main(void) {
    windows();
    drawing();
    registry();
    modules();
    printf("desktop_details: %d checks, first failure %d\n", checks, first_failure);
    return first_failure;
}
