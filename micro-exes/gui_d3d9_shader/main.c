// Phase-3c D3D9 GPU-path micro-test for WIE: a programmable vertex + pixel
// shader scene.
//
// This is the fixture the `WIE_D3D9=cpu` vs `WIE_D3D9=gpu` comparison runs
// against for the *programmable* stages: every draw binds a vs_2_0 vertex shader
// and a ps_2_0 pixel shader, so the GPU path has to translate the bytecode to
// WGSL instead of falling back to the CPU renderer.
//
// There is no d3dx/fxc here (the guests are mingw-built freestanding PEs), so the
// shader bytecode ships as pre-assembled `DWORD` arrays. The encodings are the
// D3D9 ABI the tokenizer in `crates/wie-winapi/src/d3d9_shader.rs` documents: a
// version token, then one token per instruction with register-type bits at 28-30
// and 11-12, a write mask at 16-19, a destination modifier at 20-22, and the
// source swizzle/modifier at 16-23 / 24-27.
//
// The frame (one `BeginScene` … `EndScene` … `Present`):
//   - a 4x4 texture, red/green/blue/white checkerboard, POINT + WRAP;
//   - quad A (left): vs_2_0 `m4x4 oPos, v0, c0` + `mov oT0, v5` + `mov oD0, c4`,
//     with ps_2_0 `texld r0, t0, s0` + `mul r0, r0, v0` — textured × diffuse;
//   - quad B (middle): the same vertex shader with a different `c4`, and the
//     "lit" ps_2_0 that adds a constant light term and saturates
//     (`texld`/`mul`/`add`/`mov_sat`);
//   - quad C (right): the "looped" ps_2_0 that accumulates the texel three times
//     in a `loop i0, c2` block and scales by `c3` — the flow-control path;
//   - the same texture bound to stage 0 for all three, with the per-draw
//     constants uploaded through `SetVertexShaderConstantF` /
//     `SetPixelShaderConstantF`.
//
// `ps_1_x` is *not* a renderable path on either renderer: the device rejects a
// ps_1_1 shader with `D3DERR_INVALIDCALL` because the interpreter implements the
// ps_2_x opcode set only. The self-test asserts exactly that, so the fixture also
// pins the agreement on the version gate.
//
// Self-test (WIE_SELFTEST=1): every HRESULT is checked and the window quits after
// TIMER_TICKS WM_TIMER ticks. Distinct exit codes (101-149) name the first stage
// that failed; 0 is success. Interactive runs keep the window open.

#include <windows.h>
#include <d3d9.h>

#define BACKBUFFER_W 320
#define BACKBUFFER_H 240
#define TIMER_TICKS_MIN 3
#define TIMER_ID 1

typedef struct {
    float x, y, z;
    DWORD color;
    float u, v;
} XYZ_TEX_VERTEX;

// vs_2_0
//   m4x4  oPos, v0, c0      ; the position through the constant transform
//   mov   oT0,  v5          ; the FVF texture coordinates
//   mov   oD0,  c4          ; the per-draw diffuse colour
//   end
static const DWORD VS_2_0_TEXLIT[] = {
    0xFFFE0200, 0x00000014, 0x000F0000, 0x10E40000,
    0x20E40000, 0x00000001, 0x400F0000, 0x00E40000,
    0x00000001, 0x600F0000, 0x10E40005, 0x00000001,
    0x500F0000, 0x20E40004, 0x0000FFFF,
};

// ps_2_0
//   texld r0, t0, s0        ; the stage-0 texel
//   mul   r0, r0, v0        ; modulated by the interpolated diffuse
//   mov   oC0, r0
//   end
static const DWORD PS_2_0_TEXTURED[] = {
    0xFFFF0200, 0x00000042, 0x000F0000, 0x30E40000,
    0x20E40800, 0x00000005, 0x000F0000, 0x00E40000,
    0x10E40000, 0x00000001, 0x000F0800, 0x00E40000,
    0x0000FFFF,
};

// ps_2_0
//   texld   r0, t0, s0
//   mul     r1, r0, v0
//   add     r1, r1, c0      ; the constant light term
//   mov_sat oC0, r1
//   end
static const DWORD PS_2_0_LIT[] = {
    0xFFFF0200, 0x00000042, 0x000F0000, 0x30E40000,
    0x20E40800, 0x00000005, 0x000F0001, 0x00E40000,
    0x10E40000, 0x00000002, 0x000F0001, 0x00E40001,
    0x20E40000, 0x00000001, 0x001F0800, 0x00E40001,
    0x0000FFFF,
};

// ps_2_0
//   texld r0, t0, s0
//   loop  i0, c2            ; c2 = (aL, aU, aD, aC) = (0, 3, 1, 0)
//     add r1, r1, r0
//   endloop
//   mul   oC0, r1, c3       ; c3 = 1/3, so the frame is the plain texel
//   end
static const DWORD PS_2_0_LOOPED[] = {
    0xFFFF0200, 0x00000042, 0x000F0000, 0x30E40000,
    0x20E40800, 0x0000001B, 0x700F0800, 0x20E40002,
    0x00000002, 0x000F0001, 0x00E40001, 0x00E40000,
    0x0000001D, 0x00000005, 0x000F0800, 0x00E40001,
    0x20E40003, 0x0000FFFF,
};

// ps_1_1 — rejected by the device on both renderers (`D3DERR_INVALIDCALL`).
static const DWORD PS_1_1_UNSUPPORTED[] = {0xFFFF0101, 0x0000FFFF};

static HINSTANCE g_inst;
static HWND g_hwnd;
static IDirect3D9 *g_d3d;
static IDirect3DDevice9 *g_device;
static IDirect3DTexture9 *g_tex;
static IDirect3DVertexShader9 *g_vs;
static IDirect3DPixelShader9 *g_ps_textured;
static IDirect3DPixelShader9 *g_ps_lit;
static IDirect3DPixelShader9 *g_ps_looped;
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
        int y;
        int x;
        for (y = 0; y < 4; y++) {
            for (x = 0; x < 4; x++) {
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
    // The sampler state is all the pixel shader's `texld` reads: a bound pixel
    // shader replaces the fixed-function colour/alpha ops.
    if (FAILED(IDirect3DDevice9_SetSamplerState(
            g_device, 0, D3DSAMP_ADDRESSU, D3DTADDRESS_WRAP))) {
        return 115;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(
            g_device, 0, D3DSAMP_ADDRESSV, D3DTADDRESS_WRAP))) {
        return 116;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(
            g_device, 0, D3DSAMP_MAGFILTER, D3DTEXF_POINT))) {
        return 117;
    }
    if (FAILED(IDirect3DDevice9_SetSamplerState(
            g_device, 0, D3DSAMP_MINFILTER, D3DTEXF_POINT))) {
        return 118;
    }
    return 0;
}

// Create the three shader objects and pin the ps_1_x rejection.
static int setup_shaders(void) {
    HRESULT hr = IDirect3DDevice9_CreateVertexShader(g_device, VS_2_0_TEXLIT, &g_vs);
    if (FAILED(hr) || g_vs == NULL) {
        return 120;
    }
    hr = IDirect3DDevice9_CreatePixelShader(g_device, PS_2_0_TEXTURED, &g_ps_textured);
    if (FAILED(hr) || g_ps_textured == NULL) {
        return 121;
    }
    hr = IDirect3DDevice9_CreatePixelShader(g_device, PS_2_0_LIT, &g_ps_lit);
    if (FAILED(hr) || g_ps_lit == NULL) {
        return 122;
    }
    hr = IDirect3DDevice9_CreatePixelShader(g_device, PS_2_0_LOOPED, &g_ps_looped);
    if (FAILED(hr) || g_ps_looped == NULL) {
        return 123;
    }
    // A ps_1_1 shader is outside the modelled opcode set on *both* renderers:
    // the device must reject it, never silently misrender it.
    {
        IDirect3DPixelShader9 *unsupported = NULL;
        hr = IDirect3DDevice9_CreatePixelShader(g_device, PS_1_1_UNSUPPORTED, &unsupported);
        if (hr != D3DERR_INVALIDCALL || unsupported != NULL) {
            return 124;
        }
    }
    // The vs_1_1 gate is the same story.
    {
        static const DWORD VS_1_1_UNSUPPORTED[] = {0xFFFE0101, 0x0000FFFF};
        IDirect3DVertexShader9 *unsupported = NULL;
        hr = IDirect3DDevice9_CreateVertexShader(g_device, VS_1_1_UNSUPPORTED, &unsupported);
        if (hr != D3DERR_INVALIDCALL || unsupported != NULL) {
            return 125;
        }
    }
    hr = IDirect3DDevice9_SetVertexShader(g_device, g_vs);
    if (FAILED(hr)) {
        return 126;
    }
    // The vertex shader's constant transform is the identity, so `oPos` is the
    // clip-space position the stream carries.
    {
        float identity[16];
        int i;
        for (i = 0; i < 16; i++) {
            identity[i] = 0.0f;
        }
        identity[0] = 1.0f;
        identity[5] = 1.0f;
        identity[10] = 1.0f;
        identity[15] = 1.0f;
        hr = IDirect3DDevice9_SetVertexShaderConstantF(g_device, 0, identity, 4);
        if (FAILED(hr)) {
            return 127;
        }
    }
    return 0;
}

// The per-draw vertex-shader diffuse (`c4`) and the pixel-shader constants.
static int set_draw_constants(DWORD diffuse, const float *light, const float *loop_spec) {
    float color[4];
    color[0] = (float)((diffuse >> 16) & 0xFF) / 255.0f;
    color[1] = (float)((diffuse >> 8) & 0xFF) / 255.0f;
    color[2] = (float)(diffuse & 0xFF) / 255.0f;
    color[3] = (float)((diffuse >> 24) & 0xFF) / 255.0f;
    HRESULT hr = IDirect3DDevice9_SetVertexShaderConstantF(g_device, 4, color, 1);
    if (FAILED(hr)) {
        return 130;
    }
    if (light != NULL) {
        hr = IDirect3DDevice9_SetPixelShaderConstantF(g_device, 0, light, 1);
        if (FAILED(hr)) {
            return 131;
        }
    }
    if (loop_spec != NULL) {
        // c2 is the loop spec (aL, aU, aD, aC); c3 scales the accumulated texel.
        float spec[8];
        spec[0] = loop_spec[0];
        spec[1] = loop_spec[1];
        spec[2] = loop_spec[2];
        spec[3] = loop_spec[3];
        spec[4] = 1.0f / loop_spec[1];
        spec[5] = 1.0f / loop_spec[1];
        spec[6] = 1.0f / loop_spec[1];
        spec[7] = 1.0f;
        hr = IDirect3DDevice9_SetPixelShaderConstantF(g_device, 2, spec, 2);
        if (FAILED(hr)) {
            return 132;
        }
    }
    return 0;
}

// One programmable quad: `x0..x1` in clip space (`-1..1`), `y0` the top edge.
static int draw_quad(float x0, float y0, float x1, float y1, DWORD color) {
    XYZ_TEX_VERTEX v[6];
    if (FAILED(IDirect3DDevice9_SetFVF(g_device, D3DFVF_XYZ | D3DFVF_DIFFUSE | D3DFVF_TEX1))) {
        return 135;
    }
    // The uv span is 1.9 texels rather than a round 1 or 2 on purpose: a point
    // sample exactly on a texel boundary is a tie, and the CPU (which floors an
    // f32) and the GPU (which interpolates with its own rounding) may pick
    // either texel. A span of 1.9 puts every pixel centre off a boundary.
    v[0].x = x0; v[0].y = y0; v[0].z = 0.5f; v[0].color = color; v[0].u = 0.05f; v[0].v = 0.05f;
    v[1].x = x1; v[1].y = y0; v[1].z = 0.5f; v[1].color = color; v[1].u = 1.95f; v[1].v = 0.05f;
    v[2].x = x1; v[2].y = y1; v[2].z = 0.5f; v[2].color = color; v[2].u = 1.95f; v[2].v = 1.95f;
    v[3].x = x0; v[3].y = y0; v[3].z = 0.5f; v[3].color = color; v[3].u = 0.05f; v[3].v = 0.05f;
    v[4].x = x1; v[4].y = y1; v[4].z = 0.5f; v[4].color = color; v[4].u = 1.95f; v[4].v = 1.95f;
    v[5].x = x0; v[5].y = y1; v[5].z = 0.5f; v[5].color = color; v[5].u = 0.05f; v[5].v = 1.95f;
    if (FAILED(IDirect3DDevice9_DrawPrimitiveUP(
            g_device, D3DPT_TRIANGLELIST, 2, v, sizeof(XYZ_TEX_VERTEX)))) {
        return 136;
    }
    return 0;
}

static int render_frame(void) {
    D3DCOLOR clear = D3DCOLOR_XRGB(24, 32, 48);
    int rc = 0;
    static const float light[4] = {0.25f, 0.15f, 0.05f, 0.0f};
    static const float loop_spec[4] = {0.0f, 3.0f, 1.0f, 0.0f};
    HRESULT hr = IDirect3DDevice9_Clear(g_device, 0, NULL, D3DCLEAR_TARGET, clear, 1.0f, 0);
    if (FAILED(hr)) {
        return 140;
    }
    hr = IDirect3DDevice9_BeginScene(g_device);
    if (FAILED(hr)) {
        return 141;
    }

    // A: textured × diffuse, the plain programmable path.
    if (FAILED(IDirect3DDevice9_SetPixelShader(g_device, g_ps_textured))) {
        return 142;
    }
    rc = set_draw_constants(D3DCOLOR_XRGB(255, 255, 255), NULL, NULL);
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(-0.95f, 0.85f, -0.35f, -0.85f, D3DCOLOR_XRGB(255, 255, 255));
    if (rc != 0) {
        return rc;
    }

    // B: the lit pixel shader — a warm constant added and saturated.
    if (FAILED(IDirect3DDevice9_SetPixelShader(g_device, g_ps_lit))) {
        return 143;
    }
    rc = set_draw_constants(D3DCOLOR_XRGB(220, 220, 255), light, NULL);
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(-0.30f, 0.85f, 0.30f, -0.85f, D3DCOLOR_XRGB(220, 220, 255));
    if (rc != 0) {
        return rc;
    }

    // C: the loop-accumulating pixel shader, a different diffuse again.
    if (FAILED(IDirect3DDevice9_SetPixelShader(g_device, g_ps_looped))) {
        return 144;
    }
    rc = set_draw_constants(D3DCOLOR_XRGB(255, 230, 180), NULL, loop_spec);
    if (rc != 0) {
        return rc;
    }
    rc = draw_quad(0.35f, 0.85f, 0.95f, -0.85f, D3DCOLOR_XRGB(255, 230, 180));
    if (rc != 0) {
        return rc;
    }

    hr = IDirect3DDevice9_EndScene(g_device);
    if (FAILED(hr)) {
        return 145;
    }
    hr = IDirect3DDevice9_Present(g_device, NULL, NULL, NULL, NULL);
    if (FAILED(hr)) {
        return 146;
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
            IDirect3DDevice9_SetPixelShader(g_device, NULL);
            IDirect3DDevice9_SetVertexShader(g_device, NULL);
        }
        if (g_ps_textured) {
            IDirect3DPixelShader9_Release(g_ps_textured);
            g_ps_textured = NULL;
        }
        if (g_ps_lit) {
            IDirect3DPixelShader9_Release(g_ps_lit);
            g_ps_lit = NULL;
        }
        if (g_ps_looped) {
            IDirect3DPixelShader9_Release(g_ps_looped);
            g_ps_looped = NULL;
        }
        if (g_vs) {
            IDirect3DVertexShader9_Release(g_vs);
            g_vs = NULL;
        }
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
        PostQuitMessage(g_selftest && g_timer_count < TIMER_TICKS_MIN ? 150 : 0);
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
    wc.lpszClassName = "GuiD3D9ShaderClass";
    wc.hIconSm       = NULL;
    if (RegisterClassExA(&wc) == 0) {
        ExitProcess(100);
    }
    g_hwnd = CreateWindowExA(
        0, "GuiD3D9ShaderClass", "WIE GUI D3D9 shaders",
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
    {
        int rc = setup_shaders();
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
