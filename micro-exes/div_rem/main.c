// 64-bit and 32-bit division / widening multiply, hot, with non-zero remainders.
//
// Regression guard for two JIT defects that every other micro passed through:
//
//  * `wie_div64` packed `(remainder << 64) | quotient` into one u64, which is
//    `remainder | quotient`, so every 64-bit div/idiv with a non-zero remainder
//    returned garbage in RAX *and* RDX. SDL_GetTicks64 ends in
//    `cqo; idiv qword [freq]` and always has a remainder, so DOOM Retro's clock
//    was garbage and its splash screen never ended, on the JIT only.
//  * the 64-bit remainder was written through EDX, dropping its upper half.
//
// The expected values below come from constant divisions, which the compiler
// lowers to multiply-by-reciprocal, so they do not go through the instruction
// under test. Each loop runs long enough for the JIT to compile the block.
#include <windows.h>

#define CHECK(cond, code)                                                      \
  do {                                                                         \
    if (!(cond))                                                               \
      ExitProcess(code);                                                       \
  } while (0)

typedef unsigned long long u64;
typedef long long i64;

// `cqo; idiv qword [d]`: the exact shape of SDL_GetTicks64.
static inline void idiv_mem(i64 n, volatile i64 *d, i64 *q, i64 *r) {
  i64 rax = n, rdx;
  __asm__ volatile("cqo\n\tidivq %2" : "+a"(rax), "=&d"(rdx) : "m"(*d) : "cc");
  *q = rax;
  *r = rdx;
}

// `div qword [d]` with an explicit high half.
static inline void div_mem(u64 hi, u64 lo, volatile u64 *d, u64 *q, u64 *r) {
  u64 rax = lo, rdx = hi;
  __asm__ volatile("divq %2" : "+a"(rax), "+d"(rdx) : "m"(*d) : "cc");
  *q = rax;
  *r = rdx;
}

// `idiv ecx` on a sign-extended eax.
static inline void idiv32(int n, int d, int *q, int *r) {
  int eax = n, edx;
  __asm__ volatile("cltd\n\tidivl %2" : "+a"(eax), "=&d"(edx) : "r"(d) : "cc");
  *q = eax;
  *r = edx;
}

// `imul ecx`: EDX:EAX = EAX * ECX.
static inline void imul32(int a, int b, int *lo, int *hi) {
  int eax = a, edx;
  __asm__ volatile("imull %2" : "+a"(eax), "=d"(edx) : "r"(b) : "cc");
  *lo = eax;
  *hi = edx;
}

static volatile i64 g_freq = 10000000;
static volatile u64 g_big = 0x7fffffffffffffffULL;

void entry(void) {
  // SDL_GetTicks64: (now - start) * 1000 / freq.
  for (i64 i = 1; i <= 300000; i++) {
    i64 n = (i * 37 + 1) * 1000, q, r;
    idiv_mem(n, &g_freq, &q, &r);
    CHECK(q == n / 10000000, 1);
    CHECK(r == n % 10000000, 2);
  }

  // A remainder wider than 32 bits: (2^64 + 0xffffffff) / (2^63 - 1) = 2 r 2^32+1.
  // Written through EDX the remainder came back as 1.
  for (int i = 0; i < 2000; i++) {
    u64 q, r;
    div_mem(1, 0xffffffffULL, &g_big, &q, &r);
    CHECK(q == 2, 3);
    CHECK(r == 0x100000001ULL, 4);
  }

  // Negative dividends truncate toward zero: -7 / 2 = -3 r -1.
  for (int i = 0; i < 2000; i++) {
    volatile i64 two = 2;
    i64 q, r;
    idiv_mem(-7 - (i & 1) * 2, &two, &q, &r); // -7 or -9
    CHECK(q == ((i & 1) ? -4 : -3), 5);
    CHECK(r == ((i & 1) ? -1 : -1), 6);
  }

  // 32-bit forms, with a remainder.
  for (int i = 1; i <= 20000; i++) {
    int q, r;
    idiv32(i * 7 + 3, 1000, &q, &r);
    CHECK(q == (i * 7 + 3) / 1000, 7);
    CHECK(r == (i * 7 + 3) % 1000, 8);
  }

  // One-operand imul reads EAX without naming it.
  for (int i = 0; i < 2000; i++) {
    int lo, hi;
    imul32(1, 1, &lo, &hi);
    CHECK(lo == 1 && hi == 0, 9);
    imul32(-2, 3, &lo, &hi);
    CHECK(lo == -6 && hi == -1, 10);
    imul32(0x7fffffff, 0x10, &lo, &hi);
    CHECK((unsigned)lo == 0xfffffff0u && hi == 7, 11);
  }

  ExitProcess(0);
}
