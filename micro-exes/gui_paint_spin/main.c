// A guest that publishes a frame but never blocks in GetMessage.
//
// The headless (--screenshot) capture used to return only on
// WaitingForMessage — the guest blocking in GetMessage — so a guest that
// drains its queue with PeekMessage (the shape of every Qt app) never
// returned and no frame was ever taken. This fixture reproduces exactly
// that shape: paint one deterministic frame, then spin on PeekMessage
// forever. A capture driver that stops at the first published frame gets
// out; one that waits for GetMessage spins here until the host stops it.

#include <windows.h>

static HDC     g_dc;
static HBITMAP g_dib;
static void   *g_bits;
static int     g_width  = 320;
static int     g_height = 200;

static void recreate_dib(HWND hwnd) {
    if (g_dib) DeleteObject(g_dib);
    if (g_dc)  DeleteDC(g_dc);

    BITMAPINFO bmi;
    bmi.bmiHeader.biSize        = sizeof(BITMAPINFOHEADER);
    bmi.bmiHeader.biWidth       = g_width;
    bmi.bmiHeader.biHeight      = -g_height;
    bmi.bmiHeader.biPlanes      = 1;
    bmi.bmiHeader.biBitCount    = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    g_dc = CreateCompatibleDC(NULL);
    g_dib = CreateDIBSection(g_dc, &bmi, DIB_RGB_COLORS, &g_bits, NULL, 0);
    if (!g_dib) {
        ExitProcess(101);
    }
    SelectObject(g_dc, g_dib);

    unsigned int *pixels = (unsigned int *)g_bits;
    for (int y = 0; y < g_height; y++) {
        for (int x = 0; x < g_width; x++) {
            unsigned char r = (unsigned char)((x * 255) / g_width);
            unsigned char g = (unsigned char)((y * 255) / g_height);
            unsigned char b = (unsigned char)(((x + y) * 127) / (g_width + g_height));
            pixels[y * g_width + x] = b | (g << 8) | (r << 16) | (0xFFu << 24);
        }
    }

    InvalidateRect(hwnd, NULL, FALSE);
}

static LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    switch (msg) {
    case WM_CREATE:
        recreate_dib(hwnd);
        return 0;

    case WM_PAINT: {
        PAINTSTRUCT ps;
        HDC hdc = BeginPaint(hwnd, &ps);
        if (g_dib) {
            HDC hdcMem = CreateCompatibleDC(hdc);
            SelectObject(hdcMem, g_dib);
            BitBlt(hdc, 0, 0, g_width, g_height, hdcMem, 0, 0, SRCCOPY);
            DeleteDC(hdcMem);
        }
        EndPaint(hwnd, &ps);
        return 0;
    }

    case WM_DESTROY:
        PostQuitMessage(0);
        if (g_dib) DeleteObject(g_dib);
        if (g_dc)  DeleteDC(g_dc);
        return 0;
    }
    return DefWindowProcA(hwnd, msg, wParam, lParam);
}

void entry(void) {
    WNDCLASSEXA wc;
    wc.cbSize        = sizeof(WNDCLASSEXA);
    wc.style         = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc   = WndProc;
    wc.cbClsExtra    = 0;
    wc.cbWndExtra    = 0;
    wc.hInstance     = GetModuleHandleA(NULL);
    wc.hIcon         = NULL;
    wc.hCursor       = NULL;
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszMenuName  = NULL;
    wc.lpszClassName = "PaintSpinWnd";
    wc.hIconSm       = NULL;
    if (!RegisterClassExA(&wc)) {
        ExitProcess(102);
    }

    HWND hwnd = CreateWindowExA(0, "PaintSpinWnd", "PaintSpin",
                                WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT,
                                g_width, g_height, NULL, NULL, wc.hInstance, NULL);
    if (!hwnd) {
        ExitProcess(103);
    }

    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);

    // The point of the fixture: drain the queue with PeekMessage and keep
    // spinning — GetMessage would park the thread and hand the headless
    // loop a WaitingForMessage return, which is the path under test.
    for (;;) {
        MSG msg;
        while (PeekMessageA(&msg, NULL, 0, 0, PM_REMOVE)) {
            if (msg.message == WM_QUIT) {
                ExitProcess((int)msg.wParam);
            }
            TranslateMessage(&msg);
            DispatchMessageA(&msg);
        }
    }
}
