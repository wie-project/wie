/*
 * Micro-PE: the x87 forms past plain load/add/store. Freestanding PE64.
 *
 * mingw's `long double` is the 80-bit x87 format, so its math library, its
 * `printf` and its `isnan` (`fxam`) run these; so do older numeric code and
 * engines ported from 32-bit. Transcendentals, the integer and BCD loads and
 * stores, the compares that set `EFLAGS` directly or through `fnstsw ax;
 * sahf`, the conditional moves, and the environment save and restore.
 *
 * Expected values are written out (computed off-line); a transcendental may be
 * one or two units in the last place off a correctly rounded `double`.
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

/* A failed check prints its line and the run goes on, so one run lists them all. */
static int g_failed;

static void fail(int line) {
    char buf[32] = "FAIL cpu_rare_x87 line ";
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

static u64 bits(double d) {
    union { double d; u64 u; } v = { d };
    return v.u;
}

/* Within two units in the last place of `want`, same sign. */
static int close_to(double got, u64 want) {
    u64 g = bits(got);
    return g == want || (g > want ? g - want : want - g) <= 2;
}

#define UNARY(insn, x) ({ double r_; double x_ = (x); \
    __asm__ volatile("fldl %1\n\t" insn "\n\tfstpl %0" : "=m"(r_) : "m"(x_)); r_; })

static void constants(void) {
    double r;
    __asm__ volatile("fninit\n\tfldpi\n\tfstpl %0" : "=m"(r));
    CHECK(bits(r) == 0x400921fb54442d18ULL);
    __asm__ volatile("fldl2e\n\tfstpl %0" : "=m"(r));
    CHECK(close_to(r, 0x3ff71547652b82feULL));
    __asm__ volatile("fldln2\n\tfstpl %0" : "=m"(r));
    CHECK(close_to(r, 0x3fe62e42fefa39efULL));
    __asm__ volatile("fldlg2\n\tfstpl %0" : "=m"(r));
    CHECK(close_to(r, 0x3fd34413509f79ffULL));
    __asm__ volatile("fldl2t\n\tfstpl %0" : "=m"(r));
    CHECK(close_to(r, 0x400a934f0979a371ULL));
}

static void transcendentals(void) {
    CHECK(close_to(UNARY("fsin", 0.5), 0x3fdeaee8744b05f0ULL));
    CHECK(close_to(UNARY("fcos", 0.5), 0x3fec1528065b7d50ULL));
    CHECK(bits(UNARY("fsqrt", 2.0)) == 0x3ff6a09e667f3bcdULL);
    CHECK(close_to(UNARY("f2xm1", 0.5), 0x3fda827999fcef34ULL));

    double s, c, one = 1.0;
    __asm__ volatile("fldl %2\n\tfsincos\n\tfstpl %0\n\tfstpl %1" : "=m"(c), "=m"(s) : "m"(one));
    CHECK(close_to(s, 0x3feaed548f090ceeULL) && close_to(c, 0x3fe14a280fb5068cULL));

    double t, pushed, half = 0.5;
    __asm__ volatile("fldl %2\n\tfptan\n\tfstpl %0\n\tfstpl %1" : "=m"(pushed), "=m"(t) : "m"(half));
    CHECK(bits(pushed) == bits(1.0) && close_to(t, 0x3fe17b4f5bf3474aULL));

    double y = 0.5, x = 2.0, r;
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfpatan\n\tfstpl %0" : "=m"(r) : "m"(y), "m"(x));
    CHECK(close_to(r, 0x3fcf5b75f92c80ddULL));

    double three = 3.0, eight = 8.0;
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfyl2x\n\tfstpl %0" : "=m"(r) : "m"(three), "m"(eight));
    CHECK(bits(r) == bits(9.0));
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfyl2xp1\n\tfstpl %0" : "=m"(r) : "m"(one), "m"(half));
    CHECK(close_to(r, 0x3fe2b803473f7ad1ULL));
}

static void exact_operations(void) {
    double r, scale = 3.0, value = 1.5;
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfscale\n\tfstpl %0\n\tfstp %%st(0)" : "=m"(r) : "m"(scale), "m"(value));
    CHECK(bits(r) == bits(12.0));

    CHECK(bits(UNARY("frndint", 2.5)) == bits(2.0));
    CHECK(bits(UNARY("frndint", -0.5)) == 0x8000000000000000ULL);
    CHECK(bits(UNARY("fabs", -4.0)) == bits(4.0));
    CHECK(bits(UNARY("fchs", 4.0)) == bits(-4.0));

    double divisor = 2.0, dividend = 7.5;
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfprem\n\tfstpl %0\n\tfstp %%st(0)" : "=m"(r) : "m"(divisor), "m"(dividend));
    CHECK(bits(r) == bits(1.5));
    __asm__ volatile("fldl %1\n\tfldl %2\n\tfprem1\n\tfstpl %0\n\tfstp %%st(0)" : "=m"(r) : "m"(divisor), "m"(dividend));
    CHECK(bits(r) == bits(-0.5));

    double sig, exp, twelve = 12.0;
    __asm__ volatile("fldl %2\n\tfxtract\n\tfstpl %0\n\tfstpl %1" : "=m"(sig), "=m"(exp) : "m"(twelve));
    CHECK(bits(sig) == bits(1.5) && bits(exp) == bits(3.0));

    double ten = 10.0, four = 4.0;
    __asm__ volatile("fldl %1\n\tfsubrl %2\n\tfstpl %0" : "=m"(r) : "m"(four), "m"(ten));
    CHECK(bits(r) == bits(6.0));
    __asm__ volatile("fldl %1\n\tfdivrl %2\n\tfstpl %0" : "=m"(r) : "m"(four), "m"(ten));
    CHECK(bits(r) == bits(2.5));

    int five = 5, four_i = 4;
    __asm__ volatile("fldl %1\n\tfiaddl %2\n\tfstpl %0" : "=m"(r) : "m"(ten), "m"(five));
    CHECK(bits(r) == bits(15.0));
    __asm__ volatile("fldl %1\n\tfidivl %2\n\tfstpl %0" : "=m"(r) : "m"(ten), "m"(four_i));
    CHECK(bits(r) == bits(2.5));
    __asm__ volatile("fldl %1\n\tfimull %2\n\tfstpl %0" : "=m"(r) : "m"(ten), "m"(five));
    CHECK(bits(r) == bits(50.0));
    __asm__ volatile("fldl %1\n\tfisubl %2\n\tfstpl %0" : "=m"(r) : "m"(ten), "m"(five));
    CHECK(bits(r) == bits(5.0));

    double a = 1.0, b = 2.0, first, second;
    __asm__ volatile("fldl %2\n\tfldl %3\n\tfxch\n\tfstpl %0\n\tfstpl %1" : "=m"(first), "=m"(second) : "m"(a), "m"(b));
    CHECK(bits(first) == bits(1.0) && bits(second) == bits(2.0));
}

static void integer_and_bcd(void) {
    short w = -1234;
    int dw = 123456789;
    i64 qw = -9007199254740993LL; /* 2^53 + 1: exact in 64 bits, not in a double */
    double r;
    __asm__ volatile("filds %1\n\tfstpl %0" : "=m"(r) : "m"(w));
    CHECK(bits(r) == bits(-1234.0));
    __asm__ volatile("fildl %1\n\tfstpl %0" : "=m"(r) : "m"(dw));
    CHECK(bits(r) == bits(123456789.0));

    i64 back;
    __asm__ volatile("fildll %1\n\tfistpll %0" : "=m"(back) : "m"(qw));
    CHECK(back == qw); /* the 64-bit mantissa carries it through */

    short ws;
    double v = -2.7;
    __asm__ volatile("fldl %1\n\tfistps %0" : "=m"(ws) : "m"(v));
    CHECK(ws == -3);
    int d32;
    __asm__ volatile("fldl %1\n\tfistl %0\n\tfstp %%st(0)" : "=m"(d32) : "m"(v));
    CHECK(d32 == -3);
    i64 truncated;
    __asm__ volatile("fldl %1\n\tfisttpll %0" : "=m"(truncated) : "m"(v));
    CHECK(truncated == -2);

    u8 bcd[10];
    double n = -12345.0;
    __asm__ volatile("fldl %1\n\tfbstp %0" : "=m"(bcd) : "m"(n));
    CHECK(bcd[0] == 0x45 && bcd[1] == 0x23 && bcd[2] == 0x01 && bcd[3] == 0 && bcd[9] == 0x80);
    __asm__ volatile("fbld %1\n\tfstpl %0" : "=m"(r) : "m"(bcd));
    CHECK(bits(r) == bits(-12345.0));

    /* `long double` in memory: 80-bit pi, and 1.5 back out. */
    u8 ext[10] = {0x35, 0xc2, 0x68, 0x21, 0xa2, 0xda, 0x0f, 0xc9, 0x00, 0x40};
    __asm__ volatile("fldt %1\n\tfstpl %0" : "=m"(r) : "m"(ext));
    CHECK(bits(r) == 0x400921fb54442d18ULL);
    double onehalf = 1.5;
    __asm__ volatile("fldl %1\n\tfstpt %0" : "=m"(ext) : "m"(onehalf));
    CHECK(*(u64 *)ext == 0xc000000000000000ULL && *(u16 *)(ext + 8) == 0x3fff);
}

static void compares(void) {
    double one = 1.0, two = 2.0;
    union { u64 u; double d; } nan = { 0x7ff8000000000000ULL };
    u8 above, parity, below;

    __asm__ volatile("fldl %2\n\tfldl %3\n\tfcomip %%st(1), %%st\n\tfstp %%st(0)\n\tseta %0\n\tsetp %1"
                     : "=q"(above), "=q"(parity) : "m"(one), "m"(two) : "cc");
    CHECK(above == 1 && parity == 0);
    __asm__ volatile("fldl %2\n\tfldl %3\n\tfucomip %%st(1), %%st\n\tfstp %%st(0)\n\tsetb %0\n\tsetp %1"
                     : "=q"(below), "=q"(parity) : "m"(one), "m"(nan.d) : "cc");
    CHECK(below == 1 && parity == 1);
    __asm__ volatile("fldl %2\n\tfldl %3\n\tfucomi %%st(1), %%st\n\tfstp %%st(0)\n\tfstp %%st(0)\n\tsetb %0\n\tsetp %1"
                     : "=q"(below), "=q"(parity) : "m"(two), "m"(one) : "cc");
    CHECK(below == 1 && parity == 0);

    /* The 16-bit-era idiom: condition codes into `ah`, then `sahf`. */
    __asm__ volatile("fldl %1\n\tfcompl %2\n\tfnstsw %%ax\n\tsahf\n\tsetb %0"
                     : "=q"(below) : "m"(one), "m"(two) : "rax", "cc");
    CHECK(below == 1);
    double minus = -3.0;
    __asm__ volatile("fldl %1\n\tftst\n\tfstp %%st(0)\n\tfnstsw %%ax\n\tsahf\n\tsetb %0"
                     : "=q"(below) : "m"(minus) : "rax", "cc");
    CHECK(below == 1);

    double picked;
    __asm__ volatile("fldl %1\n\tfldl %2\n\tstc\n\tfcmovb %%st(1), %%st\n\tfstpl %0\n\tfstp %%st(0)"
                     : "=m"(picked) : "m"(two), "m"(one) : "cc");
    CHECK(bits(picked) == bits(2.0));
    __asm__ volatile("fldl %1\n\tfldl %2\n\tmovl $2, %%eax\n\tcmpl $1, %%eax\n\t"
                     "fcmovnbe %%st(1), %%st\n\tfstpl %0\n\tfstp %%st(0)"
                     : "=m"(picked) : "m"(two), "m"(one) : "rax", "cc");
    CHECK(bits(picked) == bits(2.0)); /* CF and ZF clear: taken */

    /* `fxam`, which mingw's `isnan`/`fpclassify` on `long double` use. */
    static const struct { u64 value; u16 class; } classes[] = {
        {0x3ff0000000000000ULL, 0x0400}, /* normal */
        {0xbff0000000000000ULL, 0x0600}, /* negative normal */
        {0x0000000000000000ULL, 0x4000}, /* zero */
        {0x7ff8000000000000ULL, 0x0100}, /* NaN */
        {0x7ff0000000000000ULL, 0x0500}, /* infinity */
    };
    for (int i = 0; i < 5; i++) {
        u16 sw;
        __asm__ volatile("fldl %1\n\tfxam\n\tfnstsw %%ax\n\tfstp %%st(0)" : "=a"(sw) : "m"(classes[i].value));
        CHECK((sw & 0x4700) == classes[i].class);
    }
}

static void environment(void) {
    u8 env[28], area[108];
    double r, kept = 42.0;
    __asm__ volatile("fninit\n\tfnstenv %0" : "=m"(env));
    CHECK(*(u16 *)env == 0x037f);
    u16 cw;
    __asm__ volatile("fldenv %1\n\tfnstcw %0" : "=m"(cw) : "m"(env));
    CHECK(cw == 0x037f);

    __asm__ volatile("fldl %1\n\tfnsave %0" : "=m"(area) : "m"(kept));
    u16 sw_after;
    __asm__ volatile("fnstsw %0" : "=m"(sw_after));
    CHECK((sw_after & 0x3800) == 0); /* fnsave re-initialises: TOP is 0 */
    __asm__ volatile("frstor %1\n\tfstpl %0" : "=m"(r) : "m"(area));
    CHECK(bits(r) == bits(42.0));
}

void entry(void) {
    constants();
    transcendentals();
    exact_operations();
    integer_and_bcd();
    compares();
    environment();
    ExitProcess(g_failed);
}
