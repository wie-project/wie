/*
 * Micro-PE: the SSE2-to-SSE4.2, AES, PCLMULQDQ, AVX2 and FMA forms that
 * vectorised code reaches outside its main loop: saturating and averaging
 * integer ops, shuffles and blends, the horizontal and dot-product forms,
 * rounding, the string compares, the crypto rounds, gathers and masked loads.
 * Freestanding PE64; every feature used here is one the emulated CPUID reports.
 *
 * The table of two-operand cases was generated off-line from a model of each
 * instruction over fixed inputs; the rest are written out. Each case runs with
 * the first operand in xmm0 (the destination) and the second in xmm1.
 *
 * Exit codes: 0 — everything holds; 1 — a check failed (each one prints its
 * line on stdout).
 */
#include <windows.h>

typedef unsigned long long u64;
typedef unsigned int u32;
typedef unsigned short u16;
typedef unsigned char u8;

/* A failed check prints its line and the run goes on, so one run lists them all. */
static int g_failed;

static void fail(int line) {
    char buf[32] = "FAIL cpu_rare_simd line ";
    int n = 24;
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

static const u64 Z[2] __attribute__((aligned(16))) = {0, 0};
static const u64 A[2] __attribute__((aligned(16))) = {0x7a69584736251403ULL, 0x02f1e0cfbead9c8bULL};
static const u64 B[2] __attribute__((aligned(16))) = {0x9376593c1f02e5c8ULL, 0x7b5e412407eacdb0ULL};
static const u64 FA[2] __attribute__((aligned(16))) = {0xc01000003fc00000ULL, 0x4110000040800000ULL};
static const u64 FB[2] __attribute__((aligned(16))) = {0x404000003f000000ULL, 0x40000000bf800000ULL};
static const u64 DA[2] __attribute__((aligned(16))) = {0x4004000000000000ULL, 0xc022000000000000ULL};
static const u64 DB[2] __attribute__((aligned(16))) = {0x3fd0000000000000ULL, 0x4010000000000000ULL};
static const u64 K0[2] __attribute__((aligned(16))) = {0x0000000000000003ULL, 0x0000000000000000ULL};
static const u64 K1[2] __attribute__((aligned(16))) = {0x4110000040800000ULL, 0x4180000040100000ULL};
static const u64 K2[2] __attribute__((aligned(16))) = {0xfffffffe00000001ULL, 0xfffffff90000012cULL};
static const u64 K3[2] __attribute__((aligned(16))) = {0xc020000040200000ULL, 0x3fe0000040600000ULL};
static const u64 K4[2] __attribute__((aligned(16))) = {0xc020000040200000ULL, 0xbfe000004079999aULL};
static const u64 K5[2] __attribute__((aligned(16))) = {0xc020000040200000ULL, 0xbe4ccccd406ccccdULL};
static const u64 K6[2] __attribute__((aligned(16))) = {0x4000cccccccccccdULL, 0x401c000000000000ULL};
static const u64 K7[2] __attribute__((aligned(16))) = {0xc004000000000000ULL, 0x4058c00000000000ULL};
static const u64 K8[2] __attribute__((aligned(16))) = {0x7a69584736251403ULL, 0x7b5e412407eacdb0ULL};

/* BIN: `insn xmm1, xmm0` with xmm0 = a, xmm1 = b. UN: `insn xmm1, xmm0` with
 * xmm1 = a. IMM: `insn xmm0` on xmm0 = a, the immediate in `insn`. */
#define RUN_BIN(insn) "movdqa %1, %%xmm0\n\tmovdqa %2, %%xmm1\n\t" insn " %%xmm1, %%xmm0\n\tmovdqu %%xmm0, %0"
#define RUN_UN(insn) "movdqa %1, %%xmm1\n\tpxor %%xmm0, %%xmm0\n\t" insn " %%xmm1, %%xmm0\n\tmovdqu %%xmm0, %0"
#define RUN_IMM(insn) "movdqa %1, %%xmm0\n\t" insn " %%xmm0\n\tmovdqu %%xmm0, %0"
#define T(kind, insn, a, b, lo, hi) do { u64 out_[2]; \
    __asm__ volatile(RUN_##kind(insn) : "=m"(out_) : "m"(a), "m"(b) : "xmm0", "xmm1"); \
    CHECK(out_[0] == (lo) && out_[1] == (hi)); } while (0)

static void table(void) {
    T(BIN, "pmaddwd", A, B, 0xeadf170a048238a2ULL, 0xf97b0b9a1186f3b2ULL);
    T(BIN, "pmulhuw", A, B, 0x46821ec5068e11f6ULL, 0x016a393405e57dc6ULL);
    T(BIN, "pmulhw", A, B, 0xcc191ec5068efdf3ULL, 0x016af810fdfb138bULL);
    T(BIN, "pmuludq", A, B, 0x068f1a4ffce45158ULL, 0x05e5a32d01c4ee90ULL);
    T(BIN, "psadbw", A, B, 0x0000000000000202ULL, 0x00000000000003a0ULL);
    T(BIN, "pavgb", A, B, 0x877059422b147d66ULL, 0x3fa8917a63ccb59eULL);
    T(BIN, "pavgw", A, B, 0x86f058c22a947ce6ULL, 0x3f2890fa634cb51eULL);
    T(BIN, "pminub", A, B, 0x7a69583c1f021403ULL, 0x025e412407ad9c8bULL);
    T(BIN, "pmaxsw", A, B, 0x7a69593c36251403ULL, 0x7b5e412407eacdb0ULL);
    T(BIN, "pcmpgtb", A, B, 0xff0000ffffffffffULL, 0x0000000000000000ULL);
    T(BIN, "packsswb", A, B, 0x7f8080807f7f7f7fULL, 0x7f7f7f80807f7f80ULL);
    T(BIN, "packssdw", A, B, 0x7fff80007fff7fffULL, 0x7fff7fff80007fffULL);
    T(BIN, "paddusb", A, B, 0xffdfb1835527f9cbULL, 0x7dfffff3c5ffffffULL);
    T(BIN, "psubusw", A, B, 0x0000000017230000ULL, 0x00009fabb6c30000ULL);
    T(BIN, "paddsw", A, B, 0x0ddf7fff5527f9cbULL, 0x7e4f21f3c6978000ULL);
    T(UN, "pshuflw $0x1b,", A, Z, 0x1403362558477a69ULL, 0x02f1e0cfbead9c8bULL);
    T(UN, "pshufhw $0x1b,", A, Z, 0x7a69584736251403ULL, 0x9c8bbeade0cf02f1ULL);
    T(IMM, "pslldq $3,", A, Z, 0x4736251403000000ULL, 0xcfbead9c8b7a6958ULL);
    T(IMM, "psrldq $5,", A, Z, 0xcfbead9c8b7a6958ULL, 0x000000000002f1e0ULL);
    T(BIN, "psllw", A, K0, 0xd348c238b128a018ULL, 0x17880678f568e458ULL);
    T(BIN, "shufps $0x4e,", FA, FB, 0x4110000040800000ULL, 0x404000003f000000ULL);
    T(BIN, "unpcklps", FA, FB, 0x3f0000003fc00000ULL, 0x40400000c0100000ULL);
    T(BIN, "unpckhps", FA, FB, 0xbf80000040800000ULL, 0x4000000041100000ULL);
    T(BIN, "minps", FA, FB, 0xc01000003f000000ULL, 0x40000000bf800000ULL);
    T(BIN, "maxps", FA, FB, 0x404000003fc00000ULL, 0x4110000040800000ULL);
    T(BIN, "cmpltps", FA, FB, 0xffffffff00000000ULL, 0x0000000000000000ULL);
    T(BIN, "andnps", FA, FB, 0x0040000000000000ULL, 0x00000000bf000000ULL);
    T(BIN, "movhlps", FA, FB, 0x40000000bf800000ULL, 0x4110000040800000ULL);
    T(BIN, "movlhps", FA, FB, 0xc01000003fc00000ULL, 0x404000003f000000ULL);
    T(BIN, "shufpd $1,", DA, DB, 0xc022000000000000ULL, 0x3fd0000000000000ULL);
    T(BIN, "unpckhpd", DA, DB, 0xc022000000000000ULL, 0x4010000000000000ULL);
    T(UN, "sqrtps", K1, Z, 0x4040000040000000ULL, 0x408000003fc00000ULL);
    T(UN, "cvtps2pd", FA, Z, 0x3ff8000000000000ULL, 0xc002000000000000ULL);
    T(UN, "cvtpd2ps", DA, Z, 0xc110000040200000ULL, 0x0000000000000000ULL);
    T(UN, "cvtdq2ps", K2, Z, 0xc00000003f800000ULL, 0xc0e0000043960000ULL);
    T(UN, "cvtps2dq", K3, Z, 0xfffffffe00000002ULL, 0x0000000200000004ULL);
    T(UN, "cvttps2dq", K4, Z, 0xfffffffe00000002ULL, 0xffffffff00000003ULL);
    T(BIN, "haddps", FA, FB, 0x41500000bf400000ULL, 0x3f80000040600000ULL);
    T(BIN, "addsubps", FA, FB, 0x3f4000003f800000ULL, 0x4130000040a00000ULL);
    T(BIN, "hsubpd", DA, DB, 0x4027000000000000ULL, 0xc00e000000000000ULL);
    T(UN, "movddup", DA, Z, 0x4004000000000000ULL, 0x4004000000000000ULL);
    T(UN, "movshdup", FA, Z, 0xc0100000c0100000ULL, 0x4110000041100000ULL);
    T(UN, "movsldup", FA, Z, 0x3fc000003fc00000ULL, 0x4080000040800000ULL);
    T(BIN, "pshufb", A, B, 0x00699ccf02250000ULL, 0xbef114477a000000ULL);
    T(BIN, "palignr $5,", A, B, 0x2407eacdb0937659ULL, 0x47362514037b5e41ULL);
    T(UN, "pabsw", A, Z, 0x7a69584736251403ULL, 0x02f11f3141536375ULL);
    T(BIN, "phaddd", A, B, 0xc19f7d5ab08e6c4aULL, 0x83490ed4b2793f04ULL);
    T(BIN, "pmaddubsw", A, B, 0xfc742f3c06d4fd3cULL, 0x597455fcf654b57cULL);
    T(BIN, "pmulhrsw", A, B, 0x98333d8b0d1efbe7ULL, 0x02d6f020fbf62718ULL);
    T(BIN, "psignb", A, B, 0x866958473625ecfdULL, 0x02f1e0cfbe536475ULL);
    T(BIN, "pminsd", A, B, 0x9376593c1f02e5c8ULL, 0x02f1e0cfbead9c8bULL);
    T(BIN, "pmaxud", A, B, 0x9376593c36251403ULL, 0x7b5e4124bead9c8bULL);
    T(BIN, "pmulld", A, B, 0xc61b5fa4fce45158ULL, 0xd51a2c1c01c4ee90ULL);
    T(BIN, "pmuldq", A, B, 0x068f1a4ffce45158ULL, 0xfdfad57d01c4ee90ULL);
    T(BIN, "blendps $5,", FA, FB, 0xc01000003f000000ULL, 0x41100000bf800000ULL);
    T(UN, "pmovzxbw", A, Z, 0x0036002500140003ULL, 0x007a006900580047ULL);
    T(UN, "pmovsxwd", A, Z, 0x0000362500001403ULL, 0x00007a6900005847ULL);
    T(BIN, "insertps $0x90,", FA, FB, 0xbf8000003fc00000ULL, 0x4110000040800000ULL);
    T(UN, "roundps $1,", K5, Z, 0xc040000040000000ULL, 0xbf80000040400000ULL);
    T(BIN, "roundsd $2,", K6, K7, 0xc000000000000000ULL, 0x401c000000000000ULL);
    T(BIN, "dpps $0xf1,", FA, FB, 0x0000000041000000ULL, 0x0000000000000000ULL);
    T(BIN, "pcmpeqq", K8, A, 0xffffffffffffffffULL, 0x0000000000000000ULL);
    T(BIN, "packusdw", A, B, 0xffff0000ffffffffULL, 0xffffffff0000ffffULL);
    T(UN, "phminposuw", A, Z, 0x00000000000702f1ULL, 0x0000000000000000ULL);
    T(BIN, "pcmpgtq", A, B, 0xffffffffffffffffULL, 0x0000000000000000ULL);
    T(BIN, "mpsadbw $0,", A, B, 0x01d001d001d001d0ULL, 0x01d001d001d001d0ULL);
}

static void masks_and_lanes(void) {
    u32 m;
    __asm__("movdqa %1, %%xmm0\n\tpmovmskb %%xmm0, %0" : "=r"(m) : "m"(A) : "xmm0");
    CHECK(m == 0x7f00); /* the sign bits of A's bytes */
    __asm__("movaps %1, %%xmm0\n\tmovmskps %%xmm0, %0" : "=r"(m) : "m"(FA) : "xmm0");
    CHECK(m == 0x2);
    __asm__("movapd %1, %%xmm0\n\tmovmskpd %%xmm0, %0" : "=r"(m) : "m"(DA) : "xmm0");
    CHECK(m == 0x2);

    u64 r, out[2];
    __asm__("movdqa %1, %%xmm0\n\tpextrw $5, %%xmm0, %k0" : "=r"(r) : "m"(A) : "xmm0");
    CHECK(r == 0xbead);
    __asm__("movdqa %1, %%xmm0\n\tpextrb $15, %%xmm0, %k0" : "=r"(r) : "m"(A) : "xmm0");
    CHECK(r == 0x02);
    __asm__("movdqa %1, %%xmm0\n\tpextrq $1, %%xmm0, %0" : "=r"(r) : "m"(A) : "xmm0");
    CHECK(r == A[1]);
    __asm__("movaps %1, %%xmm0\n\textractps $3, %%xmm0, %k0" : "=r"(r) : "m"(FA) : "xmm0");
    CHECK(r == 0x41100000);
    __asm__("movdqa %1, %%xmm0\n\tpinsrw $1, %k2, %%xmm0\n\tpinsrb $0, %k2, %%xmm0\n\tpinsrq $1, %3, %%xmm0\n\tmovdqu %%xmm0, %0"
            : "=m"(out) : "m"(A), "r"(0xabcdULL), "r"(0x1122334455667788ULL) : "xmm0");
    CHECK(out[0] == ((A[0] & ~0xffff00ffULL) | 0xabcd0000ULL | 0xcd) && out[1] == 0x1122334455667788ULL);

    /* `ptest`: ZF when a AND b is zero, CF when (NOT a) AND b is. */
    u8 zf, cf;
    __asm__("movdqa %2, %%xmm0\n\tptest %3, %%xmm0\n\tsetz %0\n\tsetc %1" : "=q"(zf), "=q"(cf) : "m"(A), "m"(Z) : "xmm0", "cc");
    CHECK(zf == 1 && cf == 1);
    __asm__("movdqa %2, %%xmm0\n\tptest %3, %%xmm0\n\tsetz %0\n\tsetc %1" : "=q"(zf), "=q"(cf) : "m"(A), "m"(A) : "xmm0", "cc");
    CHECK(zf == 0 && cf == 1);

    /* The variable blends read their mask from xmm0. */
    __asm__("movdqa %1, %%xmm0\n\tmovdqa %2, %%xmm2\n\tmovdqa %3, %%xmm1\n\tpblendvb %%xmm0, %%xmm1, %%xmm2\n\tmovdqu %%xmm2, %0"
            : "=m"(out) : "m"(A), "m"(Z), "m"(B) : "xmm0", "xmm1", "xmm2");
    CHECK(out[0] == 0 && out[1] == (B[1] & 0x00ffffffffffffffULL));
    __asm__("movaps %1, %%xmm0\n\tmovaps %2, %%xmm2\n\tmovaps %3, %%xmm1\n\tblendvps %%xmm0, %%xmm1, %%xmm2\n\tmovups %%xmm2, %0"
            : "=m"(out) : "m"(FA), "m"(FA), "m"(FB) : "xmm0", "xmm1", "xmm2");
    CHECK(out[0] == ((FB[0] & 0xffffffff00000000ULL) | (FA[0] & 0xffffffff)) && out[1] == FA[1]);
}

static void scalar_forms(void) {
    float f = 1.5f;
    double d;
    __asm__("cvtss2sd %1, %0" : "=x"(d) : "x"(f));
    CHECK(d == 1.5);
    double big = 1e300;
    float narrowed;
    __asm__("cvtsd2ss %1, %0" : "=x"(narrowed) : "x"(big));
    union { float f; u32 u; } inf = { narrowed };
    CHECK(inf.u == 0x7f800000);
    u8 below;
    float two = 2.0f;
    __asm__("comiss %2, %1\n\tsetb %0" : "=q"(below) : "x"(f), "x"(two) : "cc");
    CHECK(below == 1);

    /* The reciprocal estimates promise 12 bits. */
    float est[4];
    __asm__("movaps %1, %%xmm0\n\trsqrtps %%xmm0, %%xmm1\n\tmovups %%xmm1, %0" : "=m"(est) : "m"(K1) : "xmm0", "xmm1");
    static const float want_rsqrt[4] = {0.5f, 1.0f / 3.0f, 2.0f / 3.0f, 0.25f};
    for (int i = 0; i < 4; i++) {
        float e = est[i] - want_rsqrt[i];
        CHECK(e < 0.001f && e > -0.001f);
    }
    __asm__("movaps %1, %%xmm0\n\trcpps %%xmm0, %%xmm1\n\tmovups %%xmm1, %0" : "=m"(est) : "m"(K1) : "xmm0", "xmm1");
    static const float want_rcp[4] = {0.25f, 1.0f / 9.0f, 1.0f / 2.25f, 1.0f / 16.0f};
    for (int i = 0; i < 4; i++) {
        float e = est[i] - want_rcp[i];
        CHECK(e < 0.001f && e > -0.001f);
    }
}

static void string_compares(void) {
    /* `pcmpistri` as strchr/strspn code uses it: the first byte of the text
     * that is any of the set, NUL-terminated both. */
    static const char set[16] __attribute__((aligned(16))) = "xyz";
    static const char text[16] __attribute__((aligned(16))) = "abcdefyhij";
    u32 index;
    __asm__("movdqa %1, %%xmm0\n\tpcmpistri $0x00, %2, %%xmm0" : "=c"(index) : "m"(set), "m"(text) : "xmm0", "cc");
    CHECK(index == 6);
    /* `pcmpestri` with explicit lengths, equal-ordered: a substring search. */
    static const char needle[16] __attribute__((aligned(16))) = "def";
    __asm__("movdqa %1, %%xmm0\n\tpcmpestri $0x0c, %2, %%xmm0" : "=c"(index) : "m"(needle), "m"(text), "a"(3), "d"(10) : "xmm0", "cc");
    CHECK(index == 3);
}

static void crypto(void) {
    /* FIPS-197 appendix C.1. */
    static const u8 key[16] __attribute__((aligned(16))) = {0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15};
    static const u8 plain[16] __attribute__((aligned(16))) = {0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
                                                               0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff};
    static const u8 cipher[16] = {0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30,
                                  0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a};
    static u8 schedule[11][16] __attribute__((aligned(16)));
#define EXPAND(i, rcon) __asm__ volatile( \
        "movdqa %1, %%xmm1\n\taeskeygenassist $" #rcon ", %%xmm1, %%xmm2\n\tpshufd $0xff, %%xmm2, %%xmm2\n\t" \
        "movdqa %%xmm1, %%xmm3\n\tpslldq $4, %%xmm3\n\tpxor %%xmm3, %%xmm1\n\tpslldq $4, %%xmm3\n\tpxor %%xmm3, %%xmm1\n\t" \
        "pslldq $4, %%xmm3\n\tpxor %%xmm3, %%xmm1\n\tpxor %%xmm2, %%xmm1\n\tmovdqa %%xmm1, %0" \
        : "=m"(schedule[i]) : "m"(schedule[i - 1]) : "xmm1", "xmm2", "xmm3")
    for (int i = 0; i < 16; i++) schedule[0][i] = key[i];
    EXPAND(1, 0x01); EXPAND(2, 0x02); EXPAND(3, 0x04); EXPAND(4, 0x08); EXPAND(5, 0x10);
    EXPAND(6, 0x20); EXPAND(7, 0x40); EXPAND(8, 0x80); EXPAND(9, 0x1b); EXPAND(10, 0x36);

    u8 out[16];
    __asm__ volatile("movdqa %1, %%xmm0\n\tpxor (%2), %%xmm0\n\t"
                     "aesenc 16(%2), %%xmm0\n\taesenc 32(%2), %%xmm0\n\taesenc 48(%2), %%xmm0\n\t"
                     "aesenc 64(%2), %%xmm0\n\taesenc 80(%2), %%xmm0\n\taesenc 96(%2), %%xmm0\n\t"
                     "aesenc 112(%2), %%xmm0\n\taesenc 128(%2), %%xmm0\n\taesenc 144(%2), %%xmm0\n\t"
                     "aesenclast 160(%2), %%xmm0\n\tmovdqu %%xmm0, %0"
                     : "=m"(out) : "m"(plain), "r"(schedule), "m"(schedule) : "xmm0");
    for (int i = 0; i < 16; i++) CHECK(out[i] == cipher[i]);

    /* Back again with the equivalent inverse cipher. */
    u8 back[16];
    __asm__ volatile("movdqu %1, %%xmm0\n\tpxor 160(%2), %%xmm0\n\t"
                     "aesimc 144(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\taesimc 128(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\t"
                     "aesimc 112(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\taesimc 96(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\t"
                     "aesimc 80(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\taesimc 64(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\t"
                     "aesimc 48(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\taesimc 32(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\t"
                     "aesimc 16(%2), %%xmm1\n\taesdec %%xmm1, %%xmm0\n\taesdeclast (%2), %%xmm0\n\tmovdqu %%xmm0, %0"
                     : "=m"(back) : "m"(out), "r"(schedule), "m"(schedule) : "xmm0", "xmm1");
    for (int i = 0; i < 16; i++) CHECK(back[i] == plain[i]);

    /* Carry-less multiply, as GCM and CRC folding use it. */
    T(BIN, "pclmulqdq $0x00,", A, B, 0x944d2e5cff248e58ULL, 0x3a0bf44f59acd884ULL);
    T(BIN, "pclmulqdq $0x11,", A, B, 0xa95686292da7a350ULL, 0x00dd4d72694f4278ULL);
    T(BIN, "pclmulqdq $0x01,", A, B, 0xaa98802569cb0418ULL, 0x01503fb265ba8454ULL);
}

static void avx2_and_fma(void) {
    static const float ones[4] __attribute__((aligned(16))) = {1, 1, 1, 1};
    float f[4];
    __asm__("vmovaps %1, %%xmm0\n\tvmovaps %2, %%xmm1\n\tvmovaps %3, %%xmm2\n\t"
            "vfmadd231ps %%xmm1, %%xmm0, %%xmm2\n\tvmovups %%xmm2, %0"
            : "=m"(f) : "m"(FA), "m"(FB), "m"(ones) : "xmm0", "xmm1", "xmm2");
    CHECK(f[0] == 1.75f && f[1] == -5.75f && f[2] == -3.0f && f[3] == 19.0f);
    double x = 3.0, y = 4.0, z = 0.5;
    __asm__("vfmadd213sd %2, %1, %0" : "+x"(x) : "x"(y), "x"(z));
    CHECK(x == 12.5);
    __asm__("vfnmadd231sd %2, %1, %0" : "+x"(z) : "x"(y), "x"(y));
    CHECK(z == -15.5);

    static const u32 v[8] __attribute__((aligned(32))) = {10, 11, 12, 13, 14, 15, 16, 17};
    static const u32 rev[8] __attribute__((aligned(32))) = {7, 6, 5, 4, 3, 2, 1, 0};
    u32 o[8];
    __asm__("vmovdqa %1, %%ymm0\n\tvmovdqa %2, %%ymm1\n\tvpermd %%ymm0, %%ymm1, %%ymm2\n\tvmovdqu %%ymm2, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v), "m"(rev) : "xmm0", "xmm1", "xmm2");
    for (int i = 0; i < 8; i++) CHECK(o[i] == v[7 - i]);
    __asm__("vmovdqa %1, %%ymm0\n\tvperm2i128 $0x01, %%ymm0, %%ymm0, %%ymm1\n\tvmovdqu %%ymm1, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v) : "xmm0", "xmm1");
    CHECK(o[0] == 14 && o[4] == 10);
    __asm__("vmovdqa %1, %%ymm0\n\tvpermq $0x1b, %%ymm0, %%ymm1\n\tvmovdqu %%ymm1, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v) : "xmm0", "xmm1");
    CHECK(o[0] == 16 && o[1] == 17 && o[6] == 10 && o[7] == 11);
    __asm__("vpbroadcastd %1, %%ymm0\n\tvmovdqu %%ymm0, %0\n\tvzeroupper" : "=m"(o) : "m"(v[3]) : "xmm0");
    for (int i = 0; i < 8; i++) CHECK(o[i] == 13);
    __asm__("vmovdqa %1, %%xmm0\n\tvinserti128 $1, %%xmm0, %%ymm0, %%ymm0\n\tvextracti128 $1, %%ymm0, %%xmm1\n\t"
            "vmovdqu %%ymm0, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v) : "xmm0", "xmm1");
    CHECK(o[4] == 10 && o[7] == 13);

    /* A gather: every other element. */
    static const u32 idx[8] __attribute__((aligned(32))) = {0, 2, 4, 6, 1, 3, 5, 7};
    __asm__("vmovdqa %2, %%ymm1\n\tvpcmpeqd %%ymm2, %%ymm2, %%ymm2\n\tvpxor %%ymm0, %%ymm0, %%ymm0\n\t"
            "vpgatherdd %%ymm2, (%1,%%ymm1,4), %%ymm0\n\tvmovdqu %%ymm0, %0\n\tvzeroupper"
            : "=m"(o) : "r"(v), "m"(idx), "m"(v) : "xmm0", "xmm1", "xmm2");
    for (int i = 0; i < 8; i++) CHECK(o[i] == v[idx[i]]);

    /* A masked load: lanes whose mask sign is clear read as zero. */
    static const u32 mask[8] __attribute__((aligned(32))) = {~0u, 0, ~0u, 0, 0, 0, 0, ~0u};
    __asm__("vmovdqa %2, %%ymm1\n\tvpmaskmovd %1, %%ymm1, %%ymm0\n\tvmovdqu %%ymm0, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v), "m"(mask) : "xmm0", "xmm1");
    CHECK(o[0] == 10 && o[1] == 0 && o[2] == 12 && o[6] == 0 && o[7] == 17);

    static const u32 counts[8] __attribute__((aligned(32))) = {0, 1, 2, 3, 31, 32, 33, 4};
    __asm__("vmovdqa %1, %%ymm0\n\tvmovdqa %2, %%ymm1\n\tvpsllvd %%ymm1, %%ymm0, %%ymm2\n\tvmovdqu %%ymm2, %0\n\tvzeroupper"
            : "=m"(o) : "m"(v), "m"(counts) : "xmm0", "xmm1", "xmm2");
    CHECK(o[0] == 10 && o[1] == 22 && o[3] == 104 && o[4] == 0 && o[5] == 0 && o[6] == 0 && o[7] == 272);

    u32 bitsmask;
    u8 zf;
    __asm__("vpcmpeqd %%ymm0, %%ymm0, %%ymm0\n\tvpmovmskb %%ymm0, %0\n\tvptest %%ymm0, %%ymm0\n\tsetz %1\n\tvzeroupper"
            : "=r"(bitsmask), "=q"(zf) : : "xmm0", "cc");
    CHECK(bitsmask == 0xffffffffu && zf == 0);
}

void entry(void) {
    table();
    masks_and_lanes();
    scalar_forms();
    string_compares();
    crypto();
    avx2_and_fma();
    ExitProcess(g_failed);
}
