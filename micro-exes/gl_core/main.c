/* OpenGL 3.3 core: context creation, and draws read back pixel by pixel.
 * Exit 0, or 100 plus the number of the first check that failed. */
#include <windows.h>
#include <GL/gl.h>
#include <GL/glext.h>
#include <GL/wglext.h>
#include <stdio.h>
#include <string.h>

#define FUNCTIONS(X) \
    X(PFNGLCREATESHADERPROC, glCreateShader) X(PFNGLSHADERSOURCEPROC, glShaderSource) \
    X(PFNGLCOMPILESHADERPROC, glCompileShader) X(PFNGLGETSHADERIVPROC, glGetShaderiv) \
    X(PFNGLGETSHADERINFOLOGPROC, glGetShaderInfoLog) X(PFNGLCREATEPROGRAMPROC, glCreateProgram) \
    X(PFNGLATTACHSHADERPROC, glAttachShader) X(PFNGLLINKPROGRAMPROC, glLinkProgram) \
    X(PFNGLGETPROGRAMIVPROC, glGetProgramiv) X(PFNGLGETPROGRAMINFOLOGPROC, glGetProgramInfoLog) \
    X(PFNGLUSEPROGRAMPROC, glUseProgram) X(PFNGLGETATTRIBLOCATIONPROC, glGetAttribLocation) \
    X(PFNGLGETUNIFORMLOCATIONPROC, glGetUniformLocation) X(PFNGLUNIFORM1IPROC, glUniform1i) \
    X(PFNGLUNIFORM1FPROC, glUniform1f) X(PFNGLUNIFORM4FPROC, glUniform4f) \
    X(PFNGLUNIFORMMATRIX4FVPROC, glUniformMatrix4fv) \
    X(PFNGLGETUNIFORMBLOCKINDEXPROC, glGetUniformBlockIndex) \
    X(PFNGLUNIFORMBLOCKBINDINGPROC, glUniformBlockBinding) \
    X(PFNGLBINDBUFFERRANGEPROC, glBindBufferRange) \
    X(PFNGLGENVERTEXARRAYSPROC, glGenVertexArrays) X(PFNGLBINDVERTEXARRAYPROC, glBindVertexArray) \
    X(PFNGLGENBUFFERSPROC, glGenBuffers) X(PFNGLBINDBUFFERPROC, glBindBuffer) \
    X(PFNGLBUFFERDATAPROC, glBufferData) X(PFNGLBUFFERSUBDATAPROC, glBufferSubData) \
    X(PFNGLMAPBUFFERRANGEPROC, glMapBufferRange) X(PFNGLUNMAPBUFFERPROC, glUnmapBuffer) \
    X(PFNGLVERTEXATTRIBPOINTERPROC, glVertexAttribPointer) \
    X(PFNGLENABLEVERTEXATTRIBARRAYPROC, glEnableVertexAttribArray) \
    X(PFNGLDISABLEVERTEXATTRIBARRAYPROC, glDisableVertexAttribArray) \
    X(PFNGLVERTEXATTRIB4FPROC, glVertexAttrib4f) \
    X(PFNGLVERTEXATTRIBDIVISORPROC, glVertexAttribDivisor) \
    X(PFNGLDRAWARRAYSINSTANCEDPROC, glDrawArraysInstanced) \
    X(PFNGLDRAWELEMENTSBASEVERTEXPROC, glDrawElementsBaseVertex) \
    X(PFNGLACTIVETEXTUREPROC, glActiveTexture) X(PFNGLGENERATEMIPMAPPROC, glGenerateMipmap) \
    X(PFNGLGENFRAMEBUFFERSPROC, glGenFramebuffers) X(PFNGLBINDFRAMEBUFFERPROC, glBindFramebuffer) \
    X(PFNGLFRAMEBUFFERTEXTURE2DPROC, glFramebufferTexture2D) \
    X(PFNGLGENRENDERBUFFERSPROC, glGenRenderbuffers) \
    X(PFNGLBINDRENDERBUFFERPROC, glBindRenderbuffer) \
    X(PFNGLRENDERBUFFERSTORAGEPROC, glRenderbufferStorage) \
    X(PFNGLFRAMEBUFFERRENDERBUFFERPROC, glFramebufferRenderbuffer) \
    X(PFNGLCHECKFRAMEBUFFERSTATUSPROC, glCheckFramebufferStatus) \
    X(PFNGLBLITFRAMEBUFFERPROC, glBlitFramebuffer) X(PFNGLGENQUERIESPROC, glGenQueries) \
    X(PFNGLBEGINQUERYPROC, glBeginQuery) X(PFNGLENDQUERYPROC, glEndQuery) \
    X(PFNGLGETQUERYOBJECTUIVPROC, glGetQueryObjectuiv) X(PFNGLFENCESYNCPROC, glFenceSync) \
    X(PFNGLCLIENTWAITSYNCPROC, glClientWaitSync) X(PFNGLDELETESYNCPROC, glDeleteSync) \
    X(PFNGLGETSTRINGIPROC, glGetStringi)

#define DECLARE(type, name) static type name;
FUNCTIONS(DECLARE)

enum { W = 64, H = 48 };
#define RED 0xFF0000FFu
#define GREEN 0xFF00FF00u
#define BLUE 0xFFFF0000u
#define WHITE 0xFFFFFFFFu
#define BLACK 0xFF000000u

static void fail(int check, const char *what) {
    printf("check %d failed: %s\n", check, what);
    fflush(stdout);
    ExitProcess(100 + check);
}

static void expect(int check, const char *what, int x, int y, unsigned wanted) {
    unsigned got = 0;
    glReadPixels(x, y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, &got);
    if (got != wanted) {
        printf("(%d, %d) is %08x, not %08x\n", x, y, got, wanted);
        fail(check, what);
    }
}

static GLuint shader(GLenum kind, const char *source) {
    GLuint name = glCreateShader(kind);
    GLint done = 0;
    char log[512] = "";
    glShaderSource(name, 1, &source, NULL);
    glCompileShader(name);
    glGetShaderiv(name, GL_COMPILE_STATUS, &done);
    if (!done) {
        glGetShaderInfoLog(name, sizeof log, NULL, log);
        fail(3, log);
    }
    return name;
}

static GLuint program(const char *vertex, const char *fragment) {
    GLuint name = glCreateProgram();
    GLint done = 0;
    char log[512] = "";
    glAttachShader(name, shader(GL_VERTEX_SHADER, vertex));
    glAttachShader(name, shader(GL_FRAGMENT_SHADER, fragment));
    glLinkProgram(name);
    glGetProgramiv(name, GL_LINK_STATUS, &done);
    if (!done) {
        glGetProgramInfoLog(name, sizeof log, NULL, log);
        fail(4, log);
    }
    return name;
}

static const char VERTEX[] =
    "#version 330 core\n"
    "in vec2 position; in vec4 color; in vec2 shift; out vec4 tint; out vec2 at;\n"
    "uniform mat4 turn; uniform float depth;\n"
    "void main() { tint = color; at = position * 0.5 + 0.5;\n"
    "  gl_Position = turn * vec4(position + shift, depth, 1.0); }\n";
static const char PLAIN[] =
    "#version 330 core\n"
    "in vec4 tint; in vec2 at; out vec4 result; void main() { result = tint; }\n";
static const char TEXTURED[] =
    "#version 330 core\n"
    "in vec4 tint; in vec2 at; out vec4 result; uniform sampler2D image; uniform float level;\n"
    "void main() { result = textureLod(image, at, level); }\n";
static const char PLACED[] =
    "#version 330 core\n"
    "in vec4 tint; in vec2 at; out vec4 result;\n"
    "layout(std140) uniform Colors { vec4 low; vec4 high; };\n"
    "void main() { result = gl_FragCoord.y < 8.0 ? low : high;\n"
    "  if (!gl_FrontFacing) result = vec4(1.0); }\n";

/* Green when a matrix times its inverse is the identity. */
static const char INVERTED[] =
    "#version 330 core\n"
    "in vec4 tint; in vec2 at; out vec4 result;\n"
    "bool one2(mat2 m) { return distance(m[0], vec2(1, 0)) + distance(m[1], vec2(0, 1)) < 0.001; }\n"
    "bool one3(mat3 m) { return distance(m[0], vec3(1, 0, 0)) + distance(m[1], vec3(0, 1, 0))\n"
    "  + distance(m[2], vec3(0, 0, 1)) < 0.001; }\n"
    "bool one4(mat4 m) { return distance(m[0], vec4(1, 0, 0, 0)) + distance(m[1], vec4(0, 1, 0, 0))\n"
    "  + distance(m[2], vec4(0, 0, 1, 0)) + distance(m[3], vec4(0, 0, 0, 1)) < 0.001; }\n"
    "void main() { mat4 m = mat4(2, 1, 0, 3, 0, 1, 4, 1, 5, 0, 1, 2, 1, 1, 3, 1) + mat4(at.x);\n"
    "  bool same = one4(m * inverse(m)) && one3(mat3(m) * inverse(mat3(m)))\n"
    "    && one2(mat2(m) * inverse(mat2(m)));\n"
    "  result = same ? vec4(0, 1, 0, 1) : vec4(1, 0, 0, 1); }\n";

/* A counterclockwise triangle on the lower left, a clockwise one there, and a
 * quad on all of it. */
static const float PLACES[] = {
    -1, -1, 1, -1, -1, 1,
    -1, -1, -1, 1, 1, -1,
    -1, -1, 1, -1, -1, 1, 1, 1,
};
static const float IDENTITY[16] = {1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1};

static void use(GLuint name) {
    glUseProgram(name);
    glUniformMatrix4fv(glGetUniformLocation(name, "turn"), 1, GL_FALSE, IDENTITY);
    glUniform1f(glGetUniformLocation(name, "depth"), 0.0f);
}

int main(void) {
    WNDCLASSA class = {0};
    class.lpfnWndProc = DefWindowProcA;
    class.hInstance = GetModuleHandleA(NULL);
    class.lpszClassName = "gl_core";
    RegisterClassA(&class);
    HWND window = CreateWindowExA(0, "gl_core", "gl_core", WS_POPUP | WS_VISIBLE, 40, 40, W, H,
                                  NULL, NULL, class.hInstance, NULL);
    HDC dc = GetDC(window);
    PIXELFORMATDESCRIPTOR wanted = {sizeof wanted, 1};
    wanted.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER;
    wanted.cColorBits = 32;
    SetPixelFormat(dc, ChoosePixelFormat(dc, &wanted), &wanted);

    /* 1: a plain context leads to one of version 3.3, and to no later one. */
    HGLRC plain = wglCreateContext(dc);
    wglMakeCurrent(dc, plain);
    PFNWGLCREATECONTEXTATTRIBSARBPROC create =
        (PFNWGLCREATECONTEXTATTRIBSARBPROC)(void *)wglGetProcAddress("wglCreateContextAttribsARB");
    if (!create) fail(1, "no wglCreateContextAttribsARB");
    int attributes[] = {WGL_CONTEXT_MAJOR_VERSION_ARB, 4, WGL_CONTEXT_MINOR_VERSION_ARB, 1,
                        WGL_CONTEXT_PROFILE_MASK_ARB, WGL_CONTEXT_CORE_PROFILE_BIT_ARB, 0};
    if (create(dc, NULL, attributes)) fail(1, "a context of version 4.1");
    attributes[1] = attributes[3] = 3;
    HGLRC context = create(dc, NULL, attributes);
    if (!context || !wglMakeCurrent(dc, context)) fail(1, "no context of version 3.3");
    wglDeleteContext(plain);
    if (wglGetCurrentContext() != context) fail(1, "wglGetCurrentContext");
    if (strncmp((const char *)glGetString(GL_VERSION), "3.3", 3)) fail(1, "GL_VERSION");

    /* 2: every function has an address. */
#define LOAD(type, name) \
    if (!(name = (type)(void *)wglGetProcAddress(#name))) fail(2, #name);
    FUNCTIONS(LOAD)
    if (!glGetStringi(GL_EXTENSIONS, 0)) fail(2, "glGetStringi");

    GLint area[4] = {0};
    glGetIntegerv(GL_VIEWPORT, area);
    if (area[2] != W || area[3] != H) fail(2, "the first viewport");

    /* 3 and 4: shaders. */
    GLuint simple = program(VERTEX, PLAIN);
    GLuint textured = program(VERTEX, TEXTURED);
    GLuint placed = program(VERTEX, PLACED);

    GLuint array, buffers[4];
    glGenVertexArrays(1, &array);
    glBindVertexArray(array);
    glGenBuffers(4, buffers);
    glBindBuffer(GL_ARRAY_BUFFER, buffers[0]);
    glBufferData(GL_ARRAY_BUFFER, sizeof PLACES, PLACES, GL_STATIC_DRAW);
    GLuint position = glGetAttribLocation(simple, "position");
    GLuint color = glGetAttribLocation(simple, "color");
    GLuint shift = glGetAttribLocation(simple, "shift");
    glVertexAttribPointer(position, 2, GL_FLOAT, GL_FALSE, 0, NULL);
    glEnableVertexAttribArray(position);
    glVertexAttrib4f(shift, 0, 0, 0, 0);

    /* 5: a clear, and a triangle at the bottom left. */
    use(simple);
    glClearColor(0, 0, 1, 1);
    glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT);
    expect(5, "clear", 3, 3, BLUE);
    glVertexAttrib4f(color, 1, 0, 0, 1);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    expect(5, "the triangle", 2, 2, RED);
    expect(5, "above the triangle", W - 3, H - 3, BLUE);

    /* 6: only counterclockwise faces are front faces. */
    glEnable(GL_CULL_FACE);
    glVertexAttrib4f(color, 0, 1, 0, 1);
    glDrawArrays(GL_TRIANGLES, 3, 3);
    expect(6, "a back face", 2, 2, RED);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    expect(6, "a front face", 2, 2, GREEN);
    glDisable(GL_CULL_FACE);

    /* 7: the first row of a texture is at the bottom. */
    static const unsigned texels[4] = {RED, GREEN, BLUE, WHITE};
    GLuint textures[2];
    glGenTextures(2, textures);
    glBindTexture(GL_TEXTURE_2D, textures[0]);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, 2, 2, 0, GL_RGBA, GL_UNSIGNED_BYTE, texels);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    use(textured);
    glUniform1i(glGetUniformLocation(textured, "image"), 0);
    glVertexAttribPointer(glGetAttribLocation(textured, "position"), 2, GL_FLOAT, GL_FALSE, 0, NULL);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    expect(7, "bottom left", 2, 2, RED);
    expect(7, "bottom right", W - 3, 2, GREEN);
    expect(7, "top left", 2, H - 3, BLUE);
    expect(7, "top right", W - 3, H - 3, WHITE);

    /* 8: a level made from the first one. */
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST_MIPMAP_NEAREST);
    glGenerateMipmap(GL_TEXTURE_2D);
    glUniform1f(glGetUniformLocation(textured, "level"), 1.0f);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    unsigned mixed = 0;
    glReadPixels(9, 9, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, &mixed);
    if ((mixed & 0xFF) < 120 || (mixed & 0xFF) > 136) fail(8, "glGenerateMipmap");

    /* 9: gl_FragCoord counts from the bottom; a uniform block; gl_FrontFacing. */
    static const float colors[8] = {1, 0, 0, 1, 0, 1, 0, 1};
    glBindBuffer(GL_UNIFORM_BUFFER, buffers[1]);
    glBufferData(GL_UNIFORM_BUFFER, 256 + sizeof colors, NULL, GL_DYNAMIC_DRAW);
    void *mapped = glMapBufferRange(GL_UNIFORM_BUFFER, 256, sizeof colors, GL_MAP_WRITE_BIT);
    if (!mapped) fail(9, "glMapBufferRange");
    memcpy(mapped, colors, sizeof colors);
    if (!glUnmapBuffer(GL_UNIFORM_BUFFER)) fail(9, "glUnmapBuffer");
    glBindBufferRange(GL_UNIFORM_BUFFER, 3, buffers[1], 256, sizeof colors);
    glUniformBlockBinding(placed, glGetUniformBlockIndex(placed, "Colors"), 3);
    use(placed);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    expect(9, "low", 2, 7, RED);
    expect(9, "high", 2, 8, GREEN);
    glDrawArrays(GL_TRIANGLES, 3, 3);
    expect(9, "a back face", 2, 7, WHITE);

    /* 10: a texture that is drawn to, then copied to the window upside down. */
    GLuint framebuffer, renderbuffer;
    glBindTexture(GL_TEXTURE_2D, textures[1]);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, W, H, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
    glGenFramebuffers(1, &framebuffer);
    glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, textures[1], 0);
    glGenRenderbuffers(1, &renderbuffer);
    glBindRenderbuffer(GL_RENDERBUFFER, renderbuffer);
    glRenderbufferStorage(GL_RENDERBUFFER, GL_DEPTH24_STENCIL8, W, H);
    glFramebufferRenderbuffer(GL_FRAMEBUFFER, GL_DEPTH_STENCIL_ATTACHMENT, GL_RENDERBUFFER,
                              renderbuffer);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE)
        fail(10, "glCheckFramebufferStatus");
    glClear(GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT);
    use(simple);
    glVertexAttrib4f(color, 1, 0, 0, 1);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    expect(10, "the texture", 2, 2, RED);
    glBindFramebuffer(GL_DRAW_FRAMEBUFFER, 0);
    glBlitFramebuffer(0, 0, W, H, 0, H, W, 0, GL_COLOR_BUFFER_BIT, GL_NEAREST);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
    expect(10, "the top", 2, H - 3, RED);
    expect(10, "the bottom", W - 3, 2, BLUE);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, framebuffer);
    glBlitFramebuffer(0, 0, W, H, 0, 0, W, H, GL_COLOR_BUFFER_BIT, GL_NEAREST);
    glBindFramebuffer(GL_READ_FRAMEBUFFER, 0);
    expect(10, "the bottom of a plain copy", 2, 2, RED);

    /* 11: depth, stencil and scissor. */
    glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
    glEnable(GL_DEPTH_TEST);
    glUniform1f(glGetUniformLocation(simple, "depth"), -0.5f);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    glUniform1f(glGetUniformLocation(simple, "depth"), 0.5f);
    glVertexAttrib4f(color, 0, 1, 0, 1);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    expect(11, "behind", 2, 2, RED);
    expect(11, "beside", W - 3, H - 3, GREEN);
    glDisable(GL_DEPTH_TEST);
    glEnable(GL_STENCIL_TEST);
    glStencilFunc(GL_ALWAYS, 5, 0xFF);
    glStencilOp(GL_KEEP, GL_KEEP, GL_REPLACE);
    glDrawArrays(GL_TRIANGLES, 0, 3);
    glStencilFunc(GL_EQUAL, 5, 0xFF);
    glVertexAttrib4f(color, 1, 1, 1, 1);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    expect(11, "in the stencil", 2, 2, WHITE);
    expect(11, "out of the stencil", W - 3, H - 3, GREEN);
    glDisable(GL_STENCIL_TEST);
    glEnable(GL_SCISSOR_TEST);
    glScissor(0, 0, 8, 8);
    glClear(GL_COLOR_BUFFER_BIT);
    expect(11, "in the scissor", 7, 7, BLUE);
    expect(11, "over the scissor", 7, 8, WHITE);
    glDisable(GL_SCISSOR_TEST);

    /* 12: indices with a base vertex, and instances that are shifted. */
    glClear(GL_COLOR_BUFFER_BIT);
    static const unsigned char order[] = {0, 1, 2, 0xFF, 2, 1, 3};
    glBindBuffer(GL_ELEMENT_ARRAY_BUFFER, buffers[2]);
    glBufferData(GL_ELEMENT_ARRAY_BUFFER, sizeof order, order, GL_STATIC_DRAW);
    glVertexAttrib4f(color, 1, 0, 0, 1);
    glDrawElementsBaseVertex(GL_TRIANGLES, 3, GL_UNSIGNED_BYTE, (void *)4, 6);
    expect(12, "the upper right", W - 3, H - 3, RED);
    expect(12, "the lower left", 2, 2, BLUE);
    static const float shifts[] = {-2, 0, 0, -2};
    glBindBuffer(GL_ARRAY_BUFFER, buffers[3]);
    glBufferData(GL_ARRAY_BUFFER, sizeof shifts, shifts, GL_STATIC_DRAW);
    glVertexAttribPointer(shift, 2, GL_FLOAT, GL_FALSE, 0, NULL);
    glEnableVertexAttribArray(shift);
    glVertexAttribDivisor(shift, 1);
    glVertexAttrib4f(color, 0, 1, 0, 1);
    glDrawArraysInstanced(GL_TRIANGLE_STRIP, 6, 4, 1);
    expect(12, "an instance out of sight", 2, 2, BLUE);
    glBufferSubData(GL_ARRAY_BUFFER, 8, 8, "\0\0\0\0\0\0\0");
    glDrawArraysInstanced(GL_TRIANGLE_STRIP, 6, 4, 2);
    expect(12, "the second instance", 2, 2, GREEN);
    glDisableVertexAttribArray(shift);

    /* 13: queries and fences. */
    GLuint query, samples = 0;
    glGenQueries(1, &query);
    glBeginQuery(GL_SAMPLES_PASSED, query);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    glEndQuery(GL_SAMPLES_PASSED);
    glGetQueryObjectuiv(query, GL_QUERY_RESULT, &samples);
    if (samples != W * H) fail(13, "GL_SAMPLES_PASSED");
    GLsync fence = glFenceSync(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
    GLenum waited = glClientWaitSync(fence, GL_SYNC_FLUSH_COMMANDS_BIT, 1000000000);
    if (waited != GL_ALREADY_SIGNALED && waited != GL_CONDITION_SATISFIED) fail(13, "a fence");
    glDeleteSync(fence);

    /* 14: blending, and rows of a client's own length. */
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE);
    glVertexAttrib4f(color, 1, 0, 0, 0);
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    glDisable(GL_BLEND);
    expect(14, "a sum", 5, 5, RED | GREEN);
    unsigned rows[6] = {0};
    glPixelStorei(GL_PACK_ROW_LENGTH, 3);
    glReadPixels(0, 0, 2, 2, GL_RGBA, GL_UNSIGNED_BYTE, rows);
    if (rows[1] != (RED | GREEN) || rows[2] != 0 || rows[3] != (RED | GREEN) || rows[5] != 0)
        fail(14, "GL_PACK_ROW_LENGTH");

    use(program(VERTEX, INVERTED));
    glDrawArrays(GL_TRIANGLE_STRIP, 6, 4);
    expect(14, "inverse", 5, 5, GREEN);
    expect(14, "inverse", W - 5, H - 5, GREEN);

    /* 15: pictures, and no error so far. */
    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    for (int frame = 0; frame < 3; frame++) {
        glClear(GL_COLOR_BUFFER_BIT);
        glDrawArrays(GL_TRIANGLES, 0, 3);
        if (!SwapBuffers(dc)) fail(15, "SwapBuffers");
    }
    GLenum error = glGetError();
    if (error) {
        printf("glGetError: %04x\n", error);
        fail(15, "an error");
    }
    wglMakeCurrent(NULL, NULL);
    if (!wglDeleteContext(context)) fail(15, "wglDeleteContext");
    printf("gl_core ok\n");
    return 0;
}
