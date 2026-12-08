/*
 * Micro-PE: integer forms that compilers and hand-written runtimes emit outside
 * their hot paths. Freestanding PE64.
 *
 * Big-number and hash code (double shifts, rotates through carry, CRC32C, BMI),
 * bitmap code (`bt*` on memory with a bit offset past the operand), memmove and
 * strlen written the old way (`std; rep movsb`, `repne scasb`), 8- and 16-bit
 * arithmetic, and the NaN test after `ucomisd` that reads `PF`.
 *
 * Expected values are written out (computed off-line), or come from plain C
 * that does not use the instruction under test. A failure prints its line.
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
typedef signed char i8;
typedef short i16;

/* A failed check prints its line and the run goes on, so one run lists them all. */
static int g_failed;

static void fail(int line) {
    char buf[32] = "FAIL cpu_rare_int line ";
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

static void double_shifts(void) {
    u64 a = 0x123456789abcdef0ULL, b = 0xf000000000000000ULL;
    u8 cf;
    __asm__("shld $4, %[b], %[a]\n\tsetc %[cf]" : [a] "+r"(a), [cf] "=q"(cf) : [b] "r"(b) : "cc");
    CHECK(a == 0x23456789abcdef0fULL && cf == 1);

    a = 0x1122334455667788ULL;
    b = 0xaa;
    __asm__("shrd %%cl, %[b], %[a]\n\tsetc %[cf]"
            : [a] "+r"(a), [cf] "=q"(cf) : [b] "r"(b), "c"(8) : "cc");
    CHECK(a == 0xaa11223344556677ULL && cf == 1);

    u64 wide = 0xffffffff12345678ULL;
    u32 lo = 0xabcdef01;
    __asm__("shld %%cl, %[b], %k[a]" : [a] "+r"(wide) : [b] "r"(lo), "c"(12) : "cc");
    CHECK(wide == 0x45678abcULL); /* a 32-bit destination zero-extends */

    u16 w = 0x1234, wd = 0xabcd;
    __asm__("shrd $4, %[b], %[a]" : [a] "+r"(w) : [b] "r"(wd) : "cc");
    CHECK(w == 0xd123);

    volatile u64 cell = 0x123456789abcdef0ULL;
    __asm__ volatile("shld %%cl, %[b], %[m]" : [m] "+m"(cell) : [b] "r"(0xf000000000000000ULL), "c"(4) : "cc");
    CHECK(cell == 0x23456789abcdef0fULL);
}

static void rotates_through_carry(void) {
    u64 v = 0x8000000000000001ULL;
    u8 cf;
    __asm__("stc\n\trcl $3, %[v]\n\tsetc %[cf]" : [v] "+r"(v), [cf] "=q"(cf) : : "cc");
    CHECK(v == 0xe && cf == 0);

    v = 0x8000000000000001ULL;
    __asm__("clc\n\trcr %%cl, %[v]\n\tsetc %[cf]" : [v] "+r"(v), [cf] "=q"(cf) : "c"(3) : "cc");
    CHECK(v == 0x5000000000000000ULL && cf == 0);

    /* An 8-bit rotate through carry by 9 is the identity, carry included. */
    u8 b = 0x81;
    __asm__("stc\n\trcl %%cl, %[v]\n\tsetc %[cf]" : [v] "+q"(b), [cf] "=q"(cf) : "c"(9) : "cc");
    CHECK(b == 0x81 && cf == 1);

    u16 h = 0x1234;
    __asm__("rol %%cl, %[v]" : [v] "+r"(h) : "c"(4) : "cc");
    CHECK(h == 0x2341);
}

static void bit_tests_on_memory(void) {
    volatile u64 map[4] = {0, 0, 0, 0};
    u64 bit = 100; /* qword 1, bit 36: past the operand, as a bitmap index is */
    u8 cf;
    __asm__ volatile("bts %[bit], %[m]\n\tsetc %[cf]" : [m] "+m"(map[0]), [cf] "=q"(cf) : [bit] "r"(bit) : "cc", "memory");
    CHECK(cf == 0 && map[1] == (1ULL << 36) && map[0] == 0);
    __asm__ volatile("bt %[bit], %[m]\n\tsetc %[cf]" : [cf] "=q"(cf) : [m] "m"(map[0]), [bit] "r"(bit) : "cc", "memory");
    CHECK(cf == 1);
    __asm__ volatile("btc %[bit], %[m]\n\tsetc %[cf]" : [m] "+m"(map[0]), [cf] "=q"(cf) : [bit] "r"(bit) : "cc", "memory");
    CHECK(cf == 1 && map[1] == 0);

    /* A negative offset reaches below the operand. */
    i64 back = -1;
    __asm__ volatile("bts %[bit], %[m]" : [m] "+m"(map[2]) : [bit] "r"(back) : "cc", "memory");
    CHECK(map[1] == (1ULL << 63) && map[2] == 0);

    u32 d = 0;
    __asm__("bts $33, %[v]" : [v] "+r"(d) : : "cc"); /* register form: the count wraps */
    CHECK(d == 2);
}

static void narrow_arithmetic(void) {
    u16 ax = 200;
    u8 cl = 3;
    __asm__("mulb %[c]" : "+a"(ax) : [c] "q"(cl) : "cc");
    CHECK(ax == 600);

    ax = 1000; /* 1000 / 7 = 142 r 6: al = quotient, ah = remainder */
    cl = 7;
    __asm__("divb %[c]" : "+a"(ax) : [c] "q"(cl) : "cc");
    CHECK((ax & 0xff) == 142 && (ax >> 8) == 6);

    ax = (u16)-100;
    cl = 7;
    __asm__("idivb %[c]" : "+a"(ax) : [c] "q"(cl) : "cc");
    CHECK((i8)(ax & 0xff) == -14 && (i8)(ax >> 8) == -2);

    i16 m = -300;
    i16 out;
    __asm__("imul $7, %[s], %[d]" : [d] "=r"(out) : [s] "r"(m) : "cc");
    CHECK(out == -2100);

    u64 x = 0x8000000000000000ULL, hi;
    __asm__("cqo" : "=d"(hi) : "a"(x));
    CHECK(hi == ~0ULL);

    u16 w = 0x00ff;
    u8 carry;
    __asm__("stc\n\tsbb $1, %[w]\n\tsetc %[c]" : [w] "+r"(w), [c] "=q"(carry) : : "cc");
    CHECK(w == 0x00fd && carry == 0);

    volatile u8 counter = 250;
    u8 add = 10;
    __asm__ volatile("lock xaddb %[a], %[m]" : [m] "+m"(counter), [a] "+q"(add) : : "cc", "memory");
    CHECK(add == 250 && counter == 4);

    volatile u16 slot = 0x1111;
    u16 expected = 0x1111, desired = 0x2222;
    __asm__ volatile("lock cmpxchgw %[d], %[m]" : [m] "+m"(slot), "+a"(expected) : [d] "r"(desired) : "cc", "memory");
    CHECK(slot == 0x2222);

    volatile u64 pair = 0x0000000200000001ULL;
    u32 elo = 1, ehi = 2;
    __asm__ volatile("lock cmpxchg8b %[m]" : [m] "+m"(pair), "+a"(elo), "+d"(ehi) : "b"(5), "c"(6) : "cc", "memory");
    CHECK(pair == 0x0000000600000005ULL);
}

static void parity_after_compares(void) {
    union { u64 bits; double d; } nan = { 0x7ff8000000000000ULL };
    double one = 1.0;
    u8 p, np;
    __asm__("ucomisd %[b], %[a]\n\tsetp %[p]\n\tsetnp %[np]"
            : [p] "=q"(p), [np] "=q"(np) : [a] "x"(nan.d), [b] "x"(one) : "cc");
    CHECK(p == 1 && np == 0);
    __asm__("ucomisd %[b], %[a]\n\tsetp %[p]" : [p] "=q"(p) : [a] "x"(one), [b] "x"(one) : "cc");
    CHECK(p == 0);

    u64 picked = 1, other = 2;
    __asm__("ucomisd %[b], %[a]\n\tcmovp %[o], %[r]"
            : [r] "+r"(picked) : [a] "x"(nan.d), [b] "x"(one), [o] "r"(other) : "cc");
    CHECK(picked == 2);

    /* x87-era idiom: the compare's flags through `ah`. */
    u16 status;
    __asm__("ucomisd %[b], %[a]\n\tlahf\n\tmovzwl %%ax, %%eax" : "=a"(status) : [a] "x"(nan.d), [b] "x"(one) : "cc");
    CHECK(((status >> 8) & 0x45) == 0x45); /* ZF, PF, CF all set for unordered */
}

static void string_forms(void) {
    /* memmove up by two bytes, backwards, the way old runtimes did it. */
    u8 buf[16];
    for (int i = 0; i < 16; i++) buf[i] = (u8)i;
    u8 *src = buf + 9, *dst = buf + 11;
    u64 n = 10;
    __asm__ volatile("std\n\trep movsb\n\tcld" : "+S"(src), "+D"(dst), "+c"(n) : : "memory");
    for (int i = 0; i < 16; i++) {
        u8 want = i < 2 ? (u8)i : i < 12 ? (u8)(i - 2) : (u8)i;
        CHECK(buf[i] == want);
    }
    CHECK(n == 0 && (u64)src == (u64)buf - 1 && dst == buf + 1);

    const char *text = "seventeen bytes!";
    const char *p = text;
    u64 count = ~0ULL;
    __asm__ volatile("repne scasb" : "+D"(p), "+c"(count) : "a"(0) : "cc", "memory");
    CHECK(~count - 1 == 16);

    const char *x = "abcdefgh", *y = "abcdXfgh";
    u64 left = 8;
    u8 equal;
    __asm__ volatile("repe cmpsb\n\tsete %[e]" : "+S"(x), "+D"(y), "+c"(left), [e] "=q"(equal) : : "cc", "memory");
    CHECK(!equal && left == 3);

    u32 words[6] = {0};
    u32 *w = words + 1;
    u64 k = 4;
    __asm__ volatile("rep stosl" : "+D"(w), "+c"(k) : "a"(0xdeadbeef) : "memory");
    CHECK(words[0] == 0 && words[1] == 0xdeadbeef && words[4] == 0xdeadbeef && words[5] == 0);

    u16 halves[4] = {1, 2, 3, 4};
    u16 *h = halves;
    u32 sum = 0;
    for (int i = 0; i < 4; i++) {
        u16 v;
        __asm__ volatile("lodsw" : "=a"(v), "+S"(h) : : "memory");
        sum += v;
    }
    CHECK(sum == 10);
}

static u32 crc32c_reference(const u8 *p, int n) {
    u32 crc = ~0u;
    for (int i = 0; i < n; i++) {
        crc ^= p[i];
        for (int b = 0; b < 8; b++) crc = (crc >> 1) ^ (0x82F63B78u & (0u - (crc & 1)));
    }
    return ~crc;
}

static void hashing_and_bmi(void) {
    const u8 *msg = (const u8 *)"123456789";
    u32 crc = ~0u;
    for (int i = 0; i < 9; i++) __asm__("crc32b %[b], %[c]" : [c] "+r"(crc) : [b] "rm"(msg[i]));
    CHECK(~crc == 0xe3069283u && ~crc == crc32c_reference(msg, 9));

    u64 crc64 = ~0u;
    u64 eight;
    const u8 *m8 = (const u8 *)"12345678";
    eight = 0;
    for (int i = 0; i < 8; i++) eight |= (u64)m8[i] << (8 * i);
    __asm__("crc32q %[b], %[c]" : [c] "+r"(crc64) : [b] "r"(eight));
    CHECK((u32)~crc64 == crc32c_reference(m8, 8));

    u64 r;
    __asm__("popcnt %[s], %[d]" : [d] "=r"(r) : [s] "r"(0xf0f0f0f0f0f0f0f0ULL) : "cc");
    CHECK(r == 32);
    u8 cf;
    __asm__("tzcnt %[s], %[d]\n\tsetc %[cf]" : [d] "=r"(r), [cf] "=q"(cf) : [s] "r"(0ULL) : "cc");
    CHECK(r == 64 && cf == 1);
    __asm__("lzcnt %[s], %[d]" : [d] "=r"(r) : [s] "r"(0x0000100000000000ULL) : "cc");
    CHECK(r == 19);
    __asm__("pdep %[m], %[s], %[d]" : [d] "=r"(r) : [s] "r"(0xbULL), [m] "r"(0xf0f0ULL));
    CHECK(r == 0xb0);
    __asm__("pext %[m], %[s], %[d]" : [d] "=r"(r) : [s] "r"(0x12345678ULL), [m] "r"(0xff00ff00ULL));
    CHECK(r == 0x1256);
    __asm__("bextr %[c], %[s], %[d]" : [d] "=r"(r) : [s] "r"(0x123456789abcdef0ULL), [c] "r"(0x100cULL) : "cc");
    CHECK(r == 0xabcd);
    u64 hi;
    __asm__("mulx %[b], %[lo], %[hi]" : [lo] "=r"(r), [hi] "=r"(hi) : "d"(~0ULL), [b] "r"(~0ULL));
    CHECK(r == 1 && hi == ~0ULL - 1);
    __asm__("rorx $8, %[s], %[d]" : [d] "=r"(r) : [s] "r"(0x1122334455667788ULL));
    CHECK(r == 0x8811223344556677ULL);

    u64 swapped = 0x0102030405060708ULL;
    __asm__("bswap %[v]" : [v] "+r"(swapped));
    CHECK(swapped == 0x0807060504030201ULL);
}

static void counted_and_table_forms(void) {
    /* loop, jrcxz and xlat, as hand-written assembly uses them. */
    static const u8 table[16] = "0123456789abcdef";
    u64 value = 0xbeef, out = 0, rcx = 4;
    __asm__ volatile(
        "1:\n\t"
        "movq %[v], %%rax\n\t"
        "andl $15, %%eax\n\t"
        "xlatb\n\t"
        "shlq $8, %[o]\n\t"
        "movb %%al, %b[o]\n\t"
        "shrq $4, %[v]\n\t"
        "loop 1b\n\t"
        : [v] "+r"(value), [o] "+r"(out), "+c"(rcx)
        : "b"(table)
        : "rax", "cc", "memory");
    CHECK(out == ((u64)'f' << 24 | 'e' << 16 | 'e' << 8 | 'b'));

    u64 taken = 0;
    __asm__("xorl %%ecx, %%ecx\n\tjrcxz 1f\n\tmovl $5, %k[t]\n1:" : [t] "+r"(taken) : : "rcx");
    CHECK(taken == 0);
}

void entry(void) {
    double_shifts();
    rotates_through_carry();
    bit_tests_on_memory();
    narrow_arithmetic();
    parity_after_compares();
    string_forms();
    hashing_and_bmi();
    counted_and_table_forms();
    ExitProcess(g_failed);
}
