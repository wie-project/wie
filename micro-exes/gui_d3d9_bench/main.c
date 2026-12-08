// D3D9 draw-throughput fixture for WIE's GPU path (`WIE_D3D9=gpu`).
//
// A game frame is hundreds of small draws, not one: this fixture issues
// BACKBUFFER_W x BACKBUFFER_H quads per frame as ~2000 separate draws with a
// render/sampler state change every ~10 of them, and measures one thing only —
// how long a frame costs. It asserts nothing about pixels (the `gui_d3d9*`
// fixtures are the correctness oracles); it exists so the per-frame renderer
// cost (passes, submits, uploads) can be timed before and after a change.
//
// The frame:
//   - 1600 `DrawIndexedPrimitiveUP` quads — a 4-vertex stream plus 6 u16 indices
//     per sprite, the shape a 2D batcher that does not share a buffer produces
//     (the "no object behind the bytes" path);
//   - 400 `DrawIndexedPrimitive` quads from a `D3DUSAGE_DYNAMIC` vertex buffer
//     and a `D3DUSAGE_DYNAMIC` index buffer, both re-locked once per frame and
//     drawn with a per-quad `BaseVertexIndex`/`StartIndex` (the "buffer object
//     the guest re-writes every frame" path);
//   - every 10 draws: `ALPHABLENDENABLE` toggles, the stage-0 texture alternates
//     between two, and the min/mag filter alternates LINEAR/POINT, so the frame
//     exercises pipeline, bind-group and sampler changes rather than one
//     repeated state.
//
// `WIE_D3D9_BENCH_FRAMES` sets the frame count (default 300). The guest exits as
// soon as the last `Present` returns, so a harness measures frames/s as
// `frames / wall` (run two frame counts and subtract to drop the startup cost).

#include <windows.h>
#include <d3d9.h>

#define BACKBUFFER_W 320
#define BACKBUFFER_H 240
#define DEFAULT_FRAMES 300
#define UP_DRAWS 1600
#define VB_DRAWS 400
#define STATE_EVERY 10
#define QUAD_SIZE 7.0f
#define TEX_SIZE 32

typedef struct {
    float x, y, z, rhw;
    DWORD color;
    float u, v;
} RHW_TEX_VERTEX;

#define FVF (D3DFVF_XYZRHW | D3DFVF_DIFFUSE | D3DFVF_TEX1)

static HINSTANCE g_inst;
static HWND g_hwnd;
static IDirect3D9 *g_d3d;
static IDirect3DDevice9 *g_device;
static IDirect3DTexture9 *g_tex[2];
static IDirect3DVertexBuffer9 *g_vb;
static IDirect3DIndexBuffer9 *g_ib;
static RHW_TEX_VERTEX g_up[4];
static WORD g_up_indices[6];

// The frame count from `WIE_D3D9_BENCH_FRAMES`, or DEFAULT_FRAMES.
static int frame_count(void) {
    char buf[16];
    DWORD n = GetEnvironmentVariableA("WIE_D3D9_BENCH_FRAMES", buf, sizeof(buf));
    if (n == 0 || n >= sizeof(buf)) {
        return DEFAULT_FRAMES;
    }
    int value = 0;
    for (DWORD i = 0; i < n; i++) {
        if (buf[i] < '0' || buf[i] > '9') {
            return DEFAULT_FRAMES;
        }
        value = value * 10 + (buf[i] - '0');
    }
    return value > 0 ? value : DEFAULT_FRAMES;
}

// A TEX_SIZE x TEX_SIZE checkerboard: two colours per texture, so the two
// textures are distinguishable and the filter state is visible.
static int setup_texture(int slot, DWORD a, DWORD b) {
    HRESULT hr = IDirect3DDevice9_CreateTexture(g_device, TEX_SIZE, TEX_SIZE, 1, 0,
                                                D3DFMT_A8R8G8B8, D3DPOOL_MANAGED,
                                                &g_tex[slot], NULL);
    if (FAILED(hr) || g_tex[slot] == NULL) {
        return 110;
    }
    IDirect3DSurface9 *surf = NULL;
    hr = IDirect3DTexture9_GetSurfaceLevel(g_tex[slot], 0, &surf);
    if (FAILED(hr) || surf == NULL) {
        return 111;
    }
    D3DLOCKED_RECT lr;
    hr = IDirect3DSurface9_LockRect(surf, &lr, NULL, 0);
    if (FAILED(hr) || lr.pBits == NULL) {
        return 112;
    }
    {
        DWORD *bits = (DWORD *)lr.pBits;
        for (int y = 0; y < TEX_SIZE; y++) {
            for (int x = 0; x < TEX_SIZE; x++) {
                bits[y * (lr.Pitch / 4) + x] = ((x ^ y) & 1) ? a : b;
            }
        }
    }
    if (FAILED(IDirect3DSurface9_UnlockRect(surf))) {
        IDirect3DSurface9_Release(surf);
        return 113;
    }
    IDirect3DSurface9_Release(surf);
    return 0;
}

static void set_state(D3DRENDERSTATETYPE state, DWORD value) {
    IDirect3DDevice9_SetRenderState(g_device, state, value);
}

// One quad inside `g_up`, positioned on a QUAD_SIZE grid over the backbuffer.
static void up_quad(int index, DWORD color) {
    int columns = (int)(BACKBUFFER_W / QUAD_SIZE);
    float x0 = (float)((index % columns) * (int)QUAD_SIZE);
    float y0 = (float)(((index / columns) % (int)(BACKBUFFER_H / QUAD_SIZE)) *
                       (int)QUAD_SIZE);
    float x1 = x0 + QUAD_SIZE;
    float y1 = y0 + QUAD_SIZE;
    RHW_TEX_VERTEX *v = g_up;
    v[0].x = x0; v[0].y = y0; v[0].color = color; v[0].u = 0.0f; v[0].v = 0.0f;
    v[1].x = x1; v[1].y = y0; v[1].color = color; v[1].u = 1.0f; v[1].v = 0.0f;
    v[2].x = x1; v[2].y = y1; v[2].color = color; v[2].u = 1.0f; v[2].v = 1.0f;
    v[3].x = x0; v[3].y = y1; v[3].color = color; v[3].u = 0.0f; v[3].v = 1.0f;
    for (int i = 0; i < 4; i++) {
        v[i].z = 0.0f;
        v[i].rhw = 1.0f;
    }
}

// Fill the dynamic vertex/index buffers with VB_DRAWS quads.
static int fill_buffers(void) {
    void *raw = NULL;
    if (FAILED(IDirect3DVertexBuffer9_Lock(g_vb, 0, 0, &raw, 0)) || raw == NULL) {
        return 160;
    }
    {
        RHW_TEX_VERTEX *verts = (RHW_TEX_VERTEX *)raw;
        for (int q = 0; q < VB_DRAWS; q++) {
            int columns = (int)(BACKBUFFER_W / QUAD_SIZE);
            float x0 = (float)((q % columns) * (int)QUAD_SIZE);
            float y0 = (float)(((q / columns) % (int)(BACKBUFFER_H / QUAD_SIZE)) *
                               (int)QUAD_SIZE);
            float x1 = x0 + QUAD_SIZE;
            float y1 = y0 + QUAD_SIZE;
            RHW_TEX_VERTEX *v = verts + q * 4;
            v[0].x = x0; v[0].y = y0; v[0].z = 0.0f; v[0].rhw = 1.0f;
            v[0].color = D3DCOLOR_XRGB(180, 200, 220); v[0].u = 0.0f; v[0].v = 0.0f;
            v[1].x = x1; v[1].y = y0; v[1].z = 0.0f; v[1].rhw = 1.0f;
            v[1].color = D3DCOLOR_XRGB(180, 200, 220); v[1].u = 1.0f; v[1].v = 0.0f;
            v[2].x = x1; v[2].y = y1; v[2].z = 0.0f; v[2].rhw = 1.0f;
            v[2].color = D3DCOLOR_XRGB(180, 200, 220); v[2].u = 1.0f; v[2].v = 1.0f;
            v[3].x = x0; v[3].y = y1; v[3].z = 0.0f; v[3].rhw = 1.0f;
            v[3].color = D3DCOLOR_XRGB(180, 200, 220); v[3].u = 0.0f; v[3].v = 1.0f;
        }
    }
    if (FAILED(IDirect3DVertexBuffer9_Unlock(g_vb))) {
        return 161;
    }
    raw = NULL;
    if (FAILED(IDirect3DIndexBuffer9_Lock(g_ib, 0, 0, &raw, 0)) || raw == NULL) {
        return 162;
    }
    {
        WORD *indices = (WORD *)raw;
        for (int q = 0; q < VB_DRAWS; q++) {
            WORD *dst = indices + q * 6;
            WORD base = (WORD)(q * 4);
            dst[0] = base;
            dst[1] = (WORD)(base + 1);
            dst[2] = (WORD)(base + 2);
            dst[3] = base;
            dst[4] = (WORD)(base + 2);
            dst[5] = (WORD)(base + 3);
        }
    }
    if (FAILED(IDirect3DIndexBuffer9_Unlock(g_ib))) {
        return 163;
    }
    return 0;
}

static void apply_state(int draw_index) {
    int slot = draw_index / STATE_EVERY;
    int blend = slot & 1;
    DWORD filter = (slot & 2) ? D3DTEXF_LINEAR : D3DTEXF_POINT;
    set_state(D3DRS_ALPHABLENDENABLE, blend ? TRUE : FALSE);
    if (blend) {
        set_state(D3DRS_SRCBLEND, D3DBLEND_SRCALPHA);
        set_state(D3DRS_DESTBLEND, D3DBLEND_INVSRCALPHA);
    }
    IDirect3DDevice9_SetTexture(g_device, 0, (IDirect3DBaseTexture9 *)g_tex[slot & 1]);
    IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_MINFILTER, filter);
    IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_MAGFILTER, filter);
}

static int render_frame(void) {
    if (FAILED(IDirect3DDevice9_Clear(g_device, 0, NULL, D3DCLEAR_TARGET,
                                      D3DCOLOR_XRGB(8, 12, 20), 1.0f, 0))) {
        return 140;
    }
    if (FAILED(IDirect3DDevice9_BeginScene(g_device))) {
        return 141;
    }
    if (FAILED(IDirect3DDevice9_SetFVF(g_device, FVF))) {
        return 142;
    }
    for (int i = 0; i < UP_DRAWS; i++) {
        if (i % STATE_EVERY == 0) {
            apply_state(i);
        }
        up_quad(i, D3DCOLOR_ARGB(0xC0, 200, 120, 60));
        if (FAILED(IDirect3DDevice9_DrawIndexedPrimitiveUP(
                g_device, D3DPT_TRIANGLELIST, 0, 4, 2, g_up_indices, D3DFMT_INDEX16,
                g_up, sizeof(RHW_TEX_VERTEX)))) {
            return 143;
        }
    }
    // The dynamic-buffer half: one re-locked vertex/index pair per frame, one
    // draw per quad.
    {
        int rc = fill_buffers();
        if (rc != 0) {
            return rc;
        }
    }
    if (FAILED(IDirect3DDevice9_SetStreamSource(g_device, 0, g_vb, 0,
                                               sizeof(RHW_TEX_VERTEX))) ||
        FAILED(IDirect3DDevice9_SetIndices(g_device, g_ib))) {
        return 144;
    }
    for (int q = 0; q < VB_DRAWS; q++) {
        if ((UP_DRAWS + q) % STATE_EVERY == 0) {
            apply_state(UP_DRAWS + q);
        }
        if (FAILED(IDirect3DDevice9_DrawIndexedPrimitive(
                g_device, D3DPT_TRIANGLELIST, q * 4, 0, 4, q * 6, 2))) {
            return 145;
        }
    }
    if (FAILED(IDirect3DDevice9_SetStreamSource(g_device, 0, NULL, 0, 0)) ||
        FAILED(IDirect3DDevice9_SetIndices(g_device, NULL))) {
        return 146;
    }
    if (FAILED(IDirect3DDevice9_EndScene(g_device))) {
        return 147;
    }
    if (FAILED(IDirect3DDevice9_Present(g_device, NULL, NULL, NULL, NULL))) {
        return 148;
    }
    return 0;
}

static LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    switch (msg) {
    case WM_PAINT: {
        PAINTSTRUCT ps;
        BeginPaint(hwnd, &ps);
        EndPaint(hwnd, &ps);
        return 0;
    }
    case WM_CHAR:
        if (wParam == 'q' || wParam == 'Q') {
            DestroyWindow(hwnd);
        }
        return 0;
    case WM_DESTROY:
        PostQuitMessage(0);
        return 0;
    }
    return DefWindowProcA(hwnd, msg, wParam, lParam);
}

void entry(void) {
    D3DPRESENT_PARAMETERS pp;
    g_inst = GetModuleHandleA(NULL);
    g_up_indices[0] = 0;
    g_up_indices[1] = 1;
    g_up_indices[2] = 2;
    g_up_indices[3] = 0;
    g_up_indices[4] = 2;
    g_up_indices[5] = 3;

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
    wc.lpszClassName = "GuiD3D9BenchClass";
    wc.hIconSm       = NULL;
    if (RegisterClassExA(&wc) == 0) {
        ExitProcess(100);
    }
    g_hwnd = CreateWindowExA(0, "GuiD3D9BenchClass", "WIE GUI D3D9 draw bench",
                             WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT,
                             BACKBUFFER_W, BACKBUFFER_H, NULL, NULL, g_inst, NULL);
    if (g_hwnd == NULL) {
        ExitProcess(101);
    }
    g_d3d = Direct3DCreate9(D3D_SDK_VERSION);
    if (g_d3d == NULL) {
        ExitProcess(102);
    }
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
    if (FAILED(IDirect3D9_CreateDevice(g_d3d, D3DADAPTER_DEFAULT, D3DDEVTYPE_HAL,
                                       g_hwnd, D3DCREATE_SOFTWARE_VERTEXPROCESSING,
                                       &pp, &g_device))) {
        ExitProcess(103);
    }
    if (setup_texture(0, D3DCOLOR_XRGB(255, 0, 0), D3DCOLOR_XRGB(0, 255, 0)) != 0 ||
        setup_texture(1, D3DCOLOR_XRGB(0, 0, 255), D3DCOLOR_XRGB(255, 255, 255)) != 0) {
        ExitProcess(104);
    }
    if (FAILED(IDirect3DDevice9_SetTextureStageState(g_device, 0, D3DTSS_COLOROP,
                                                     D3DTOP_MODULATE)) ||
        FAILED(IDirect3DDevice9_SetTextureStageState(g_device, 0, D3DTSS_COLORARG1,
                                                     D3DTA_TEXTURE)) ||
        FAILED(IDirect3DDevice9_SetTextureStageState(g_device, 0, D3DTSS_COLORARG2,
                                                     D3DTA_DIFFUSE)) ||
        FAILED(IDirect3DDevice9_SetTextureStageState(g_device, 0, D3DTSS_ALPHAOP,
                                                     D3DTOP_SELECTARG2)) ||
        FAILED(IDirect3DDevice9_SetTextureStageState(g_device, 0, D3DTSS_ALPHAARG2,
                                                     D3DTA_DIFFUSE)) ||
        FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_ADDRESSU,
                                                D3DTADDRESS_WRAP)) ||
        FAILED(IDirect3DDevice9_SetSamplerState(g_device, 0, D3DSAMP_ADDRESSV,
                                                D3DTADDRESS_WRAP))) {
        ExitProcess(105);
    }
    if (FAILED(IDirect3DDevice9_CreateVertexBuffer(
            g_device, VB_DRAWS * 4 * sizeof(RHW_TEX_VERTEX),
            D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY, FVF, D3DPOOL_DEFAULT, &g_vb, NULL)) ||
        g_vb == NULL) {
        ExitProcess(106);
    }
    if (FAILED(IDirect3DDevice9_CreateIndexBuffer(
            g_device, VB_DRAWS * 6 * sizeof(WORD),
            D3DUSAGE_DYNAMIC | D3DUSAGE_WRITEONLY, D3DFMT_INDEX16, D3DPOOL_DEFAULT,
            &g_ib, NULL)) ||
        g_ib == NULL) {
        ExitProcess(107);
    }

    {
        int frames = frame_count();
        for (int i = 0; i < frames; i++) {
            int rc = render_frame();
            if (rc != 0) {
                ExitProcess(rc);
            }
        }
    }
    ExitProcess(0);
}
