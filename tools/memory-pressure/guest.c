// Fills memory, leaves it alone, and checks it again: a page that comes back
// from the host's compressor or swap must hold what was written to it.
//
//   guest.exe <MiB> <seconds> [break]     "break" clears one page, to show
//                                         that the check sees it
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <windows.h>

#define PAGE 4096u
#define WORDS (PAGE / 8)
#define BLOCK (64u << 20)
#define BLOCK_PAGES (BLOCK / PAGE)
#define THREADS 4
#define FUNCTIONS 8192

// 8 MB of code, so that the code cache and its lookup table are paged as well.
// Each function returns its argument plus 1 + 200 * 77.
__asm__(".text\n.p2align 10\nfar_code:\n.rept 8192\n.p2align 10\n leaq 1(%rcx), %rax\n"
        ".rept 200\n addq $77, %rax\n.endr\n retq\n.endr\n");
extern char far_code[];

static uint64_t *blocks[64];
static uint32_t pages, now;
static volatile LONG bad, zero, healed;

static uint64_t mix(uint64_t x) {
  x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ull;
  x = (x ^ (x >> 27)) * 0x94D049BB133111EBull;
  return x ^ (x >> 31);
}
static uint64_t *at(uint32_t p) { return blocks[p / BLOCK_PAGES] + (size_t)(p % BLOCK_PAGES) * WORDS; }
// Some pages are read-only between writable ones, to split 16K host pages.
static int fixed(uint32_t p) { return p / BLOCK_PAGES % 4 == 0 && p % 8 == 5; }
// Each round rewrites a third of the pages; this is the round that last did.
static uint32_t written(uint32_t p, uint32_t round) {
  if (fixed(p)) return 0;
  uint32_t back = (round + 3 - p % 3) % 3;
  return back > round ? 0 : round - back;
}
// Odd pages compress well, even pages do not. No word is ever zero.
static uint64_t word(uint32_t p, uint64_t seed, uint32_t i) { return p & 1 ? seed : mix(seed + i) | 1; }
static uint64_t seed_of(uint32_t p, uint32_t round) { return mix(((uint64_t)round << 32 | p) + 1) | 1; }

static void fill(uint32_t p, uint32_t round) {
  volatile uint64_t *to = at(p);
  uint64_t seed = seed_of(p, round);
  for (uint32_t i = 0; i < WORDS; i++) to[i] = word(p, seed, i);
}
static void check(uint32_t p, uint32_t round) {
  volatile uint64_t *from = at(p);
  uint64_t seed = seed_of(p, round);
  uint32_t wrong = 0, zeros = 0, first = 0;
  uint64_t got = 0;
  for (uint32_t i = 0; i < WORDS; i++) {
    uint64_t v = from[i];
    if (v == word(p, seed, i)) continue;
    if (!wrong++) first = i, got = v;
    zeros += v == 0;
  }
  if (!wrong) return;
  uint32_t still = 0;
  for (uint32_t i = 0; i < WORDS; i++) still += from[i] != word(p, seed, i);
  if (zeros == wrong) InterlockedIncrement(&zero);
  if (!still) InterlockedIncrement(&healed);
  if (InterlockedIncrement(&bad) <= 20)
    printf("BAD page %u at %p: %u words wrong, %u of them zero, first %u = %016llx; %u wrong when read again\n",
           p, (void *)from, wrong, zeros, first, (unsigned long long)got, still);
}

// Thread t takes every fourth page, so that all four touch one host page at once.
static DWORD WINAPI work(void *arg) {
  for (uint32_t p = (uint32_t)(uintptr_t)arg; p < pages; p += THREADS) {
    if (now) check(p, written(p, now - 1));
    if (written(p, now) == now && !(now && fixed(p))) fill(p, now);
  }
  return 0;
}

int main(int argc, char **argv) {
  uint32_t mib = argc > 1 ? atoi(argv[1]) : 256, seconds = argc > 2 ? atoi(argv[2]) : 20;
  uint32_t count = mib / 64;
  setvbuf(stdout, 0, _IONBF, 0);
  if (!count || count > 64) return 2;
  for (uint32_t b = 0; b < count; b++)
    if (!(blocks[b] = VirtualAlloc(0, BLOCK, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE))) return 3;
  pages = count * BLOCK_PAGES;
  uint64_t start = GetTickCount64();
  int code_bad = 0;
  for (now = 0;; now++) {
    if (now == 0) // round 0 writes every page
      for (uint32_t p = 0; p < pages; p++) {
        fill(p, 0);
        DWORD old;
        if (fixed(p) && !VirtualProtect(at(p), PAGE, PAGE_READONLY, &old)) return 4;
      }
    else {
      if (now == 2 && argc > 3) memset(at(4096 + 6), 0, PAGE);
      HANDLE t[THREADS];
      for (uintptr_t i = 0; i < THREADS; i++) t[i] = CreateThread(0, 0, work, (void *)i, 0, 0);
      WaitForMultipleObjects(THREADS, t, TRUE, INFINITE);
      for (int i = 0; i < THREADS; i++) CloseHandle(t[i]);
    }
    uint64_t x = 0;
    for (int i = 0; i < FUNCTIONS; i++) x = ((uint64_t(*)(uint64_t))(far_code + i * 1024))(x);
    code_bad += x != FUNCTIONS * 15401ull;
    uint64_t t = (GetTickCount64() - start) / 1000;
    printf("round %u at %llu s: %ld bad pages (%ld zeroed, %ld right when read again), %d bad code passes\n", now,
           (unsigned long long)t, bad, zero, healed, code_bad);
    if (t >= seconds) break;
    Sleep(3000);
  }
  return bad || code_bad;
}
