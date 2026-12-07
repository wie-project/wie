// Phase-3 D3D9 GPU-path micro-test for WIE: textured, blended and
// alpha-tested quads.
//
// This is the fixture the `WIE_D3D9=cpu` vs `WIE_D3D9=gpu` comparison runs
// against: every draw is a triangle-list `DrawPrimitiveUP` with
// `XYZRHW | DIFFUSE | TEX1` (the pre-transformed path), so no vertex shader is
// bound and the whole frame is fixed-function — exactly what the GPU phase-3
// draw path models.
//
// The frame (one `BeginScene` … `EndScene` … `Present`):
//   - a 4x4 texture, red/green/blue/white checkerboard, POINT + WRAP;
//   - quad A (40,30)-(140,130), opaque, MODULATE(TEXTURE, DIFFUSE), white
//     diffuse — the plain textured path;
//   - quad B (110,90)-(210,190), 50 % white diffuse over quad A with
//     ALPHABLENDENABLE + SRCALPHA/INVSRCALPHA — the blend path;
//   - quad C (230,30)-(310,110) with a LINEAR-filtered sampler, so bilinear
//     texel weights are exercised;
//   - quad D (40,160)-(140,220) with ALPHATESTENABLE + ALPHAGREAT + ref 200
//     and a 0x40 alpha, so the whole quad is discarded (the background shows);
//   - quad E (160,160)-(260,220) with the same alpha test and a 0xFF alpha, so
//     it draws — the pair proves the alpha test is not just "off".
//
// Self-test (WIE_SELFTEST=1): every HRESULT is checked and the window quits
// after TIMER_TICKS WM_TIMER ticks. Distinct exit codes (101-149) name the
// first stage that failed; 0 is success. Interactive runs keep the window open.

#include <windows.h>
#include <d3d9.h>

#define BACKBUFFER_W 320
#define BACKBUFFER_H 240
#define TIMER_TICKS_MIN 3
#define TIMER_ID 1

typedef struct {
    float x, y, z, rhw;
    DWORD color;
    float u, v;
} RHW_TEX_VERTEX;

static HINSTANCE g_inst;
static HWND g_hwnd;
static IDirect3D9 *g_d3d;
static IDirect3DDevice9 *g_device;
static IDirect3DTexture9 *g_tex;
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

// A 4x4 checkerboard of red/green/blue/white texels, so a wrong uv, a flipped v
// axis and a transposed sample are all visible in the frame.
static int setup_texture(void) {
    HRESULT hr = IDirect3DDevice9_CreateTexture(
        g_device, 4, 4, 1, 0, D3DFMT_A8R8G8B8, D3DPOOL_MANAGED, &g_tex, NULL);
    if (FAILED(hr) || g_tex == NULL) {
        return 110;
    }
    IDirect3DSurface9 *surf = NULL;
    hr = IDirect3DTexture9_GetSurfaceLevel(g_tex, 0, &surf);
    if (FAILED(hr) || surf == NULL) {
        return 111;
    }
    D3DLOCKED_RECT lr;
    hr = IDirect3DSurface9_LockRect(surf, &lr, NULL, 0);
    if (FAILED(hr) || lr.pBits == NULL || lr.Pitch < 16) {
        return 112;
    }
    {
        DWORD *bits = (DWORD *)lr.pBits;
        for (int y = 0; y < 4; y++) {
            for (int x = 0; x < 4; x++) {
                DWORD c = (x & 1) == 0
                    ? ((y & 1) == 0 ? D3DCOLOR_XRGB(255, 0, 0)
                                    : D3DCOLOR_XRGB(0, 0, 255))
                    : ((y & 1) == 0 ? D3DCOLOR_XRGB(0, 255, 0)
                                    : D3DCOLOR_XRGB(255, 255, 255));
                bits[y * (lr.Pitch / 4) + x] = c;
            }
        }
    }
    hr = IDirect3DSurface9_UnlockRect(surf);
    if (FAILED(hr)) {
        return 113;
    }
    IDirect3DSurface9_Release(surf);
    hr = IDirect3DDevice9_SetTexture(g_device, 0, (IDirect3DBaseTexture9 *)g_tex);
    if (FAILED(hr)) {
        return 114;
    }
    // Stage 0: MODULATE(texel, diffuse) for colour and alpha — the fixed-function
    // combiner the GPU path generates a shader for.
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_COLOROP, D3DTOP_MODULATE))) {
        return 115;
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_COLORARG1, D3DTA_TEXTURE))) {
        return 116;
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_COLORARG2, D3DTA_DIFFUSE))) {
        return 117;
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_ALPHAOP, D3DTOP_MODULATE))) {
        return 118;
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_ALPHAARG1, D3DTA_TEXTURE))) {
        return 119;
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(
            g_device, 0, D3DTSS_ALPHAARG2, D3DTA_DIFFUSE))) {
        return 120;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_ADDRESSU, D3DTADDRESS_WRAP))) {
        return 121;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_ADDRESSV, D3DTADDRESS_WRAP))) {
        return 122;
    }
    return 0;
}

// One textured quad. `filter` picks the min/mag filter, so a LINEAR quad
// exercises the bilinear weights the CPU renderer implements.
static int draw_quad(float x0, float y0, float x1, float y1, DWORD color,
                     DWORD filter, float u0, float v0, float u1, float v1) {
    RHW_TEX_VERTEX v[4];
    if (FAILED(IDirect3DDevice9_SetFVF(
            g_device, D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_TEX1))) {
        return 133;
    }
    v[0].x = x0; v[0].y = y0; v[0].z = 0.0f; v[0].rhw = 1.0f; v[0].color = color;
    v[0].u = u0; v[0].v = v0;
    v[1].x = x1; v[1].y = y0; v[1].z = 0.0f; v[1].rhw = 1.0f; v[1].color = color;
    v[1].u = u1; v[1].v = v0;
    v[2].x = x1; v[2].y = y1; v[2].z = 0.0f; v[2].rhw = 1.0f; v[2].color = color;
    v[2].u = u1; v[2].v = v1;
    v[3].x = x0; v[3].y = y1; v[3].z = 0.0f; v[3].rhw = 1.0f; v[3].color = color;
    v[3].u = u0; v[3].v = v1;
    if (FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_MAGFILTER, filter))) {
        return 130;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_MINFILTER, filter))) {
        return 131;
    }
    // The quad's two triangles, as an explicit index list: the same
    // DrawIndexedPrimitiveUP form a textured sprite batcher uses.
    static const WORD indices[6] = {0, 1, 2, 0, 2, 3};
    HRESULT hr = IDirect3DDevice9_DrawIndexedPrimitiveUP(
        g_device, D3DPT_TRIANGLELIST, 0, 4, 2, indices, D3DFMT_INDEX16, v,
        sizeof(RHW_TEX_VERTEX));
    if (FAILED(hr)) {
        return 132;
    }
    return 0;
}

static void set_state(D3DRENDERSTATETYPE state, DWORD value) {
    IDirect3DDevice9_SetRenderState(g_device, state, value);
}

static int render_frame(void) {
    D3DCOLOR clear = D3DCOLOR_XRGB(24, 32, 48);
    int rc = 0;
    HRESULT hr = IDirect3DDevice9_Clear(g_device, 0, NULL, D3DCLEAR_TARGET, clear, 1.0f, 0);
    if (FAILED(hr)) {
        return 140;
    }
    hr = IDirect3DDevice9_BeginScene(g_device);
    if (FAILED(hr)) {
        return 141;
    }

    // A: the plain textured path — 1.9 texels of the 4x4 checkerboard.
    set_state(D3DRS_ALPHABLENDENABLE, FALSE);
    set_state(D3DRS_ALPHATESTENABLE, FALSE);
    rc = draw_quad(40.0f, 30.0f, 141.0f, 131.0f, D3DCOLOR_XRGB(255, 255, 255),
                   D3DTEXF_POINT, 0.05f, 0.05f, 1.95f, 1.95f);
    if (rc != 0) {
        return rc;
    }

    // B: 50 % over A — the blend path.
    set_state(D3DRS_ALPHABLENDENABLE, TRUE);
    set_state(D3DRS_SRCBLEND, D3DBLEND_SRCALPHA);
    set_state(D3DRS_DESTBLEND, D3DBLEND_INVSRCALPHA);
    // The uv span is 1.9 texels rather than a round 1 or 2 on purpose: a point
    // sample exactly on a texel boundary is a tie, and the CPU (which floors an
    // f32) and the GPU (which interpolates with its own rounding) may pick either
    // texel. A span of 1.9 puts every pixel centre off a boundary, so the two
    // paths must agree on every pixel.
    rc = draw_quad(110.0f, 90.0f, 211.0f, 191.0f, D3DCOLOR_ARGB(128, 255, 255, 255),
                   D3DTEXF_POINT, 0.05f, 0.05f, 1.95f, 1.95f);
    if (rc != 0) {
        return rc;
    }
    set_state(D3DRS_ALPHABLENDENABLE, FALSE);

    // C: a bilinear-filtered quad (2x uv over the 4x4 texture).
    rc = draw_quad(230.0f, 30.0f, 311.0f, 111.0f, D3DCOLOR_XRGB(255, 255, 255),
                   D3DTEXF_LINEAR, 0.05f, 0.05f, 1.95f, 1.95f);
    if (rc != 0) {
        return rc;
    }

    // D/E: the alpha test pair — 0x40 alpha is discarded, 0xFF draws.
    set_state(D3DRS_ALPHATESTENABLE, TRUE);
    set_state(D3DRS_ALPHAFUNC, D3DCMP_GREATER);
    set_state(D3DRS_ALPHAREF, 200);
    rc = draw_quad(40.0f, 160.0f, 141.0f, 221.0f, D3DCOLOR_ARGB(0x40, 255, 128, 0),
                   D3DTEXF_POINT, 0.05f, 0.05f, 1.95f, 1.95f);
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(160.0f, 160.0f, 261.0f, 221.0f, D3DCOLOR_ARGB(0xFF, 255, 128, 0),
                   D3DTEXF_POINT, 0.05f, 0.05f, 1.95f, 1.95f);
    if (rc != 0) {
        return rc;
    }
    set_state(D3DRS_ALPHATESTENABLE, FALSE);

    hr = IDirect3DDevice9_EndScene(g_device);
    if (FAILED(hr)) {
        return 142;
    }
    hr = IDirect3DDevice9_Present(g_device, NULL, NULL, NULL, NULL);
    if (FAILED(hr)) {
        return 143;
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
        if (g_tex) {
            IDirect3DDevice9_SetTexture(g_device, 0, NULL);
            IDirect3DTexture9_Release(g_tex);
            g_tex = NULL;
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
    wc.lpszClassName = "GuiD3D9TexClass";
    wc.hIconSm       = NULL;
    if (RegisterClassExA(&wc) == 0) {
        ExitProcess(100);
    }
    g_hwnd = CreateWindowExA(
        0, "GuiD3D9TexClass", "WIE GUI D3D9 texture",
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
    pp.EnableAutoDepthStencil = FALSE;
    if (FAILED(IDirect3D9_CreateDevice(
            g_d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL, g_hwnd,
            D3DCREATE_SOFTWARE_VERTEXPROCESSING, &pp, &g_device))) {
        ExitProcess(103);
    }
    {
        int rc = setup_texture();
        if (rc != 0) {
            ExitProcess(rc);
        }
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
