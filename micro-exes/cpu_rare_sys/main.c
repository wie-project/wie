/*
 * Micro-PE: the machine-state instructions applications touch at start-up or
 * around numeric code. Freestanding PE64.
 *
 * Feature probing (`cpuid`, `xgetbv`), timing (`rdtsc`), the SSE control word
 * (rounding modes, flush-to-zero and denormals-are-zero, which game engines
 * set, and the sticky exception flags `_statusfp` reads), the x87 control and
 * status words, `fxsave`/`fxrstor` and `xsave`/`xrstor` as runtimes that switch
 * contexts use them, and the non-temporal moves of large `memcpy`s.
 *
 * Exit codes: 0 — everything holds; 1 — a check failed (each one prints its
 * line on stdout).
 */
#include <windows.h>

typedef unsigned long long u64;
typedef long long i64;
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;
typedef int i32;

/* A failed check prints its line and the run goes on, so one run lists them all. */
static int g_failed;

static void fail(int line) {
    char buf[32] = "FAIL cpu_rare_sys line ";
    int n = 23;
    char digits[8];
    int d = 0;
    do { digits[d++] = (char)('0' + line % 10); line /= 10; } while (line);
    while (d) buf[n++] = digits[--d];
    buf[n++] = '\n';
    DWORD written;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), buf, (DWORD)n, &written, NULL);
    g_failed = 1;
}
#define CHECK(c) do { if (!(c)) fail(__LINE__); } while (0)

static void cpuid(u32 leaf, u32 sub, u32 r[4]) {
    __asm__ volatile("cpuid" : "=a"(r[0]), "=b"(r[1]), "=c"(r[2]), "=d"(r[3]) : "a"(leaf), "c"(sub));
}

static u32 g_has_xsave;

static void feature_probing(void) {
    u32 r[4];
    cpuid(0, 0, r);
    CHECK(r[0] >= 7);
    CHECK(r[1] != 0 && r[2] != 0 && r[3] != 0); /* the vendor string */
    cpuid(1, 0, r);
    CHECK(r[3] & (1u << 26)); /* SSE2 */
    if (r[2] & (1u << 27)) {  /* OSXSAVE: XCR0 is readable */
        u32 lo, hi;
        __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
        CHECK((lo & 3) == 3); /* x87 and SSE state are always on */
        if (r[2] & (1u << 28)) CHECK((lo & 6) == 6); /* AVX advertised: the OS saves ymm */
        g_has_xsave = 1;
    }
    cpuid(0x80000000, 0, r);
    CHECK(r[0] >= 0x80000001);
}

static void timestamps(void) {
    u32 lo, hi;
    __asm__ volatile("lfence\n\trdtsc" : "=a"(lo), "=d"(hi));
    u64 first = (u64)hi << 32 | lo;
    for (volatile int i = 0; i < 100000; i++) __asm__ volatile("pause");
    __asm__ volatile("rdtsc\n\tlfence" : "=a"(lo), "=d"(hi));
    u64 second = (u64)hi << 32 | lo;
    CHECK(second > first);
}

static u32 get_mxcsr(void) {
    u32 v;
    __asm__ volatile("stmxcsr %0" : "=m"(v));
    return v;
}
static void set_mxcsr(u32 v) { __asm__ volatile("ldmxcsr %0" : : "m"(v)); }

static i64 cvt(double d) {
    i64 r;
    __asm__ volatile("cvtsd2si %1, %0" : "=r"(r) : "x"(d));
    return r;
}

static double from_bits(u64 bits) {
    union { u64 u; double d; } v = { bits };
    return v.d;
}
static u64 to_bits(double d) {
    union { double d; u64 u; } v = { d };
    return v.u;
}

static void sse_control(void) {
    u32 saved = get_mxcsr();
    CHECK((saved & 0xffc0) == 0x1f80); /* the Windows default: all masked, nearest */
    static const struct { u32 rc; i64 up, down; } modes[] = {
        {0x0000, 2, -2}, {0x2000, 2, -3}, {0x4000, 3, -2}, {0x6000, 2, -2},
    };
    for (int i = 0; i < 4; i++) {
        set_mxcsr(0x1f80 | modes[i].rc);
        CHECK(cvt(2.5) == modes[i].up);
        CHECK(cvt(-2.5) == modes[i].down);
    }

    /* 2^-1000 * 2^-30 is subnormal: kept as one, or flushed under FTZ. */
    double a = from_bits(23ULL << 52), b = from_bits(993ULL << 52), product;
    set_mxcsr(0x1f80);
    product = a;
    __asm__ volatile("mulsd %1, %0" : "+x"(product) : "x"(b));
    CHECK(to_bits(product) == 1ULL << 44);
    set_mxcsr(0x1f80 | 0x8000);
    product = a;
    __asm__ volatile("mulsd %1, %0" : "+x"(product) : "x"(b));
    CHECK(to_bits(product) == 0);

    /* Under DAZ a subnormal input reads as zero. */
    double tiny = from_bits(1ULL << 44), sum = 0.0;
    set_mxcsr(0x1f80 | 0x0040);
    __asm__ volatile("addsd %1, %0" : "+x"(sum) : "x"(tiny));
    CHECK(to_bits(sum) == 0);
    set_mxcsr(0x1f80);
    sum = 0.0;
    __asm__ volatile("addsd %1, %0" : "+x"(sum) : "x"(tiny));
    CHECK(to_bits(sum) == 1ULL << 44);

    /* The sticky flags: zero-divide, invalid, inexact. */
    double one = 1.0, zero = 0.0, three = 3.0, q;
    set_mxcsr(0x1f80);
    q = one;
    __asm__ volatile("divsd %1, %0" : "+x"(q) : "x"(zero));
    CHECK((get_mxcsr() & 0x3f) == 0x04);
    set_mxcsr(0x1f80);
    q = zero;
    __asm__ volatile("divsd %1, %0" : "+x"(q) : "x"(zero));
    CHECK((get_mxcsr() & 0x3f) == 0x01);
    set_mxcsr(0x1f80);
    q = one;
    __asm__ volatile("divsd %1, %0" : "+x"(q) : "x"(three));
    CHECK((get_mxcsr() & 0x3f) == 0x20);
    set_mxcsr(saved);
}

static void x87_control(void) {
    u16 cw;
    __asm__ volatile("fninit\n\tfnstcw %0" : "=m"(cw));
    CHECK(cw == 0x037f);
    u16 up = 0x0b7f; /* round up */
    i32 out;
    double half = 2.5;
    __asm__ volatile("fldcw %1\n\tfldl %2\n\tfistpl %0\n\tfldcw %3"
                     : "=m"(out) : "m"(up), "m"(half), "m"(cw));
    CHECK(out == 3);
    __asm__ volatile("fldl %1\n\tfistpl %0" : "=m"(out) : "m"(half));
    CHECK(out == 2); /* back to nearest-even */

    u16 sw;
    double one = 1.0, zero = 0.0;
    __asm__ volatile("fnclex\n\tfldl %1\n\tfdivl %2\n\tfstp %%st(0)\n\tfnstsw %0"
                     : "=m"(sw) : "m"(one), "m"(zero));
    CHECK(sw & 0x04); /* ZE */
    __asm__ volatile("fnclex\n\tfnstsw %%ax" : "=a"(sw));
    CHECK((sw & 0x3f) == 0);
}

static void saved_state(void) {
    static u8 area[512] __attribute__((aligned(16)));
    u64 marker[2] = {0x1122334455667788ULL, 0x99aabbccddeeff00ULL}, back[2];
    __asm__ volatile("movdqu %1, %%xmm0\n\tfxsave %0" : "=m"(area) : "m"(marker) : "xmm0");
    CHECK(*(u16 *)area == 0x037f);
    CHECK(*(u32 *)(area + 24) == get_mxcsr());
    CHECK(*(u64 *)(area + 160) == marker[0] && *(u64 *)(area + 168) == marker[1]);
    __asm__ volatile("pxor %%xmm0, %%xmm0\n\tfxrstor %1\n\tmovdqu %%xmm0, %0"
                     : "=m"(back) : "m"(area) : "xmm0");
    CHECK(back[0] == marker[0] && back[1] == marker[1]);

    if (!g_has_xsave) return;
    static u8 xarea[4096] __attribute__((aligned(64)));
    for (int i = 0; i < 4096; i++) xarea[i] = 0;
    __asm__ volatile("movdqu %1, %%xmm0\n\txsave %0" : "+m"(xarea) : "m"(marker), "a"(3), "d"(0) : "xmm0");
    CHECK(*(u64 *)(xarea + 160) == marker[0]);
    CHECK((*(u64 *)(xarea + 512) & 3) == 3 || (*(u64 *)(xarea + 512) & 2) == 2); /* XSTATE_BV */
    __asm__ volatile("pxor %%xmm0, %%xmm0\n\txrstor %1\n\tmovdqu %%xmm0, %0"
                     : "=m"(back) : "m"(xarea), "a"(3), "d"(0) : "xmm0");
    CHECK(back[0] == marker[0] && back[1] == marker[1]);
}

static void streaming_moves(void) {
    static u64 src[8] __attribute__((aligned(16))), dst[8] __attribute__((aligned(16)));
    for (int i = 0; i < 8; i++) { src[i] = 0x0101010101010101ULL * (u64)(i + 1); dst[i] = 0; }
    __asm__ volatile("movnti %1, %0" : "=m"(dst[0]) : "r"(src[0]));
    __asm__ volatile("movdqa %1, %%xmm1\n\tmovntdq %%xmm1, %0" : "=m"(dst[2]) : "m"(src[2]) : "xmm1");
    __asm__ volatile("movaps %1, %%xmm2\n\tmovntps %%xmm2, %0" : "=m"(dst[4]) : "m"(src[4]) : "xmm2");
    __asm__ volatile("movntdqa %1, %%xmm3\n\tmovdqa %%xmm3, %0" : "=m"(dst[6]) : "m"(src[6]) : "xmm3");
    __asm__ volatile("sfence\n\tprefetchnta %0\n\tprefetchw %0\n\tclflush %0\n\tmfence" : : "m"(src[0]) : "memory");
    CHECK(dst[0] == src[0] && dst[1] == 0);
    CHECK(dst[2] == src[2] && dst[3] == src[3]);
    CHECK(dst[4] == src[4] && dst[5] == src[5]);
    CHECK(dst[6] == src[6] && dst[7] == src[7]);
}

void entry(void) {
    feature_probing();
    timestamps();
    sse_control();
    x87_control();
    saved_state();
    streaming_moves();
    ExitProcess(g_failed);
}
