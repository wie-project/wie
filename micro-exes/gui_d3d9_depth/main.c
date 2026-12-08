// Phase-3 D3D9 GPU-path micro-test for WIE: a depth buffer and depth-tested
// triangles.
//
// The fixed-function transform path with a real depth attachment — the part of
// the GPU draw path that a 2D-only fixture cannot reach. Vertices are
// `XYZ | DIFFUSE` in NDC (world/view/projection stay the D3D9 identity
// defaults), so `z` is the depth the viewport maps straight through.
//
// The frame (one `BeginScene` … `EndScene` … `Present`):
//   - a depth-stencil surface bound by `SetDepthStencilSurface`;
//   - `Clear(TARGET | ZBUFFER)` to the background;
//   - `ZENABLE = TRUE`, `ZFUNC = LESSEQUAL`, `ZWRITEENABLE = TRUE`;
//   - the left half: the FAR triangle (z = 0.75, green) then the NEAR one
//     (z = 0.25, yellow) — the depth test must keep the near one;
//   - the right half: the NEAR triangle first, then the FAR one — the far one
//     must be rejected, which is what makes this a depth test and not draw
//     order;
//   - the bottom strip: `ZWRITEENABLE = FALSE` for a magenta triangle drawn
//     over a cyan one at a deeper z, so the cyan survives (no depth write) and
//     the depth buffer still holds the cyan value;
//   - `ZFUNC = GREATER` on a fresh depth clear, with a blue triangle at z = 0.9
//     over a red one at z = 0.4 — the opposite comparison passes.
//
// Self-test (WIE_SELFTEST=1): every HRESULT is checked and the window quits
// after TIMER_TICKS WM_TIMER ticks. Distinct exit codes (101-169) name the
// first stage that failed; 0 is success. Interactive runs keep the window open.

#include <windows.h>
#include <d3d9.h>

#define BACKBUFFER_W 320
#define BACKBUFFER_H 240
#define TIMER_TICKS_MIN 3
#define TIMER_ID 1

typedef struct {
    float x, y, z;
    DWORD color;
} XYZ_VERTEX;

static HINSTANCE g_inst;
static HWND g_hwnd;
static IDirect3D9 *g_d3d;
static IDirect3DDevice9 *g_device;
static IDirect3DSurface9 *g_depth;
static int g_selftest;
static int g_timer_count;

static int selftest_enabled(void) {
    char buf[16];
    DWORD n = GetEnvironmentVariableA("WIE_SELFTEST", buf, sizeof(buf));
    if (n == 1 && buf[0] >= '1' && buf[0] <= '2') {
        return buf[0] - '0';
    }
    return 0;
}

static void set_state(D3DRENDERSTATETYPE state, DWORD value) {
    IDirect3DDevice9_SetRenderState(g_device, state, value);
}

// A quad in NDC at depth `z`, as two triangles. NDC (x, y) with +y up; the
// viewport maps it onto the backbuffer, so a caller passes [0, 0.5] for the
// left half and [0.5, 1] for the right one.
static int draw_quad(float x0, float y0, float x1, float y1, float z, DWORD color) {
    XYZ_VERTEX v[4];
    if (FAILED(IDirect3DDevice9_SetFVF(g_device, D3DFVF_XYZ | D3DFVF_DIFFUSE))) {
        return 151;
    }
    v[0].x = x0; v[0].y = y0; v[0].z = z; v[0].color = color;
    v[1].x = x1; v[1].y = y0; v[1].z = z; v[1].color = color;
    v[2].x = x1; v[2].y = y1; v[2].z = z; v[2].color = color;
    v[3].x = x0; v[3].y = y1; v[3].z = z; v[3].color = color;
    static const WORD indices[6] = {0, 1, 2, 0, 2, 3};
    HRESULT hr = IDirect3DDevice9_DrawIndexedPrimitiveUP(
        g_device, D3DPT_TRIANGLELIST, 0, 4, 2, indices, D3DFMT_INDEX16, v,
        sizeof(XYZ_VERTEX));
    if (FAILED(hr)) {
        return 150;
    }
    return 0;
}

static int render_frame(void) {
    int rc = 0;
    D3DCOLOR clear = D3DCOLOR_XRGB(16, 24, 40);
    HRESULT hr = IDirect3DDevice9_Clear(
        g_device, 0, NULL, D3DCLEAR_TARGET | D3DCLEAR_ZBUFFER, clear, 1.0f, 0);
    if (FAILED(hr)) {
        return 140;
    }
    hr = IDirect3DDevice9_BeginScene(g_device);
    if (FAILED(hr)) {
        return 141;
    }
    set_state(D3DRS_ZENABLE, D3DZB_TRUE);
    set_state(D3DRS_ZWRITEENABLE, TRUE);
    set_state(D3DRS_ZFUNC, D3DCMP_LESSEQUAL);
    set_state(D3DRS_ALPHABLENDENABLE, FALSE);

    // Left half: far first, near second.
    rc = draw_quad(-0.95f, -0.55f, -0.05f, 0.85f, 0.75f, D3DCOLOR_XRGB(0, 200, 0));
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(-0.75f, -0.35f, -0.25f, 0.55f, 0.25f, D3DCOLOR_XRGB(240, 220, 40));
    if (rc != 0) {
        return rc;
    }

    // Right half: near first, far second — the far one must lose.
    rc = draw_quad(0.05f, -0.55f, 0.95f, 0.85f, 0.25f, D3DCOLOR_XRGB(240, 220, 40));
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(0.25f, -0.35f, 0.75f, 0.55f, 0.75f, D3DCOLOR_XRGB(0, 200, 0));
    if (rc != 0) {
        return rc;
    }

    // No depth write: the cyan (z = 0.3) must survive the magenta (z = 0.6).
    set_state(D3DRS_ZWRITEENABLE, FALSE);
    rc = draw_quad(-0.95f, -0.95f, -0.05f, -0.65f, 0.30f, D3DCOLOR_XRGB(0, 220, 220));
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(-0.95f, -0.95f, -0.05f, -0.65f, 0.60f, D3DCOLOR_XRGB(220, 0, 220));
    if (rc != 0) {
        return rc;
    }
    set_state(D3DRS_ZWRITEENABLE, TRUE);

    // The opposite comparison, on a fresh depth buffer.
    hr = IDirect3DDevice9_Clear(g_device, 0, NULL, D3DCLEAR_ZBUFFER, clear, 1.0f, 0);
    if (FAILED(hr)) {
        return 142;
    }
    set_state(D3DRS_ZFUNC, D3DCMP_GREATER);
    rc = draw_quad(0.05f, -0.95f, 0.95f, -0.65f, 0.40f, D3DCOLOR_XRGB(220, 40, 40));
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(0.05f, -0.95f, 0.95f, -0.65f, 0.90f, D3DCOLOR_XRGB(40, 80, 240));
    if (rc != 0) {
        return rc;
    }
    set_state(D3DRS_ZFUNC, D3DCMP_LESSEQUAL);

    hr = IDirect3DDevice9_EndScene(g_device);
    if (FAILED(hr)) {
        return 143;
    }
    hr = IDirect3DDevice9_Present(g_device, NULL, NULL, NULL, NULL);
    if (FAILED(hr)) {
        return 144;
    }
    return 0;
}

static LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    switch (msg) {
    case WM_PAINT: {
        PAINTSTRUCT ps;
        BeginPaint(hwnd, &ps);
        {
            int rc = render_frame();
            if (rc != 0) {
                ExitProcess(rc);
            }
        }
        EndPaint(hwnd, &ps);
        return 0;
    }
    case WM_TIMER:
        if (!g_selftest) {
            return 0;
        }
        g_timer_count++;
        InvalidateRect(hwnd, NULL, FALSE);
        if (g_selftest == 1 && g_timer_count >= TIMER_TICKS_MIN) {
            PostQuitMessage(0);
        }
        return 0;
    case WM_CHAR:
        if (wParam == 'q' || wParam == 'Q') {
            DestroyWindow(hwnd);
        }
        return 0;
    case WM_DESTROY:
        if (g_device) {
            IDirect3DDevice9_SetDepthStencilSurface(g_device, NULL);
        }
        if (g_depth) {
            IDirect3DSurface9_Release(g_depth);
            g_depth = NULL;
        }
        if (g_device) {
            IDirect3DDevice9_Release(g_device);
            g_device = NULL;
        }
        if (g_d3d) {
            IDirect3D9_Release(g_d3d);
            g_d3d = NULL;
        }
        PostQuitMessage(g_selftest && g_timer_count < TIMER_TICKS_MIN ? 120 : 0);
        return 0;
    }
    return DefWindowProcA(hwnd, msg, wParam, lParam);
}

void entry(void) {
    MSG msg;
    D3DPRESENT_PARAMETERS pp;
    g_inst = GetModuleHandleA(NULL);
    g_selftest = selftest_enabled();

    WNDCLASSEXA wc;
    wc.cbSize        = sizeof(WNDCLASSEXA);
    wc.style         = CS_HREDRAW | CS_VREDRAW;
    wc.lpfnWndProc   = WndProc;
    wc.cbClsExtra    = 0;
    wc.cbWndExtra    = 0;
    wc.hInstance     = g_inst;
    wc.hIcon         = NULL;
    wc.hCursor       = NULL;
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszMenuName  = NULL;
    wc.lpszClassName = "GuiD3D9DepthClass";
    wc.hIconSm       = NULL;
    if (RegisterClassExA(&wc) == 0) {
        ExitProcess(100);
    }
    g_hwnd = CreateWindowExA(
        0, "GuiD3D9DepthClass", "WIE GUI D3D9 depth",
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, BACKBUFFER_W, BACKBUFFER_H,
        NULL, NULL, g_inst, NULL);
    if (g_hwnd == NULL) {
        ExitProcess(101);
    }
    g_d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (g_d3d == NULL) {
        ExitProcess(102);
    }
    // No CRT (`-nostdlib`): the fields are assigned individually rather than
    // through `ZeroMemory`, whose `memset` the guest has no libc for.
    pp.BackBufferWidth  = BACKBUFFER_W;
    pp.BackBufferHeight = BACKBUFFER_H;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount  = 1;
    pp.MultiSampleType  = D3DMULTISAMPLE_NONE;
    pp.SwapEffect       = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow    = g_hwnd;
    pp.Windowed         = TRUE;
    pp.PresentationInterval = 0;
    // The automatic depth-stencil is off: the fixture creates and binds its own,
    // which is the form a depth-testing app uses.
    pp.EnableAutoDepthStencil = FALSE;
    if (FAILED(IDirect3D9_CreateDevice(
            g_d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, g_hwnd,
            D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &g_device))) {
        ExitProcess(103);
    }
    if (FAILED(IDirect3DDevice9_CreateDepthStencilSurface(
            g_device, BACKBUFFER_W, BACKBUFFER_H, D3DFMT_D24S8,
            D3DMULTISAMPLE_NONE, 0, TRUE, &g_depth, NULL))) {
        ExitProcess(105);
    }
    if (FAILED(IDirect3DDevice9_SetDepthStencilSurface(g_device, g_depth))) {
        ExitProcess(106);
    }
    if (SetTimer(g_hwnd, TIMER_ID, 50, NULL) == 0) {
        ExitProcess(104);
    }
    while (GetMessageA(&msg, NULL, 0, 0)) {
        TranslateMessage(&msg);
        DispatchMessageA(&msg);
    }
    ExitProcess(msg.wParam == 0 ? 0 : 1);
}
