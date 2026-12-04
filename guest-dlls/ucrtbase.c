/*
 * Clean-room pure user-mode x86-64 CRT PE64 DLL (`ucrtbase.dll`) for WIE.
 *
 * Runs memory, string, ctype, number-conversion, qsort/bsearch, math,
 * formatting, and heap functions natively inside the guest VM with zero
 * VM exits on hot CRT calls. OS-coupled CRT APIs (stdio handles, startup,
 * exit) are intentionally not exported so they fall through to WIE's host
 * WinAPI runtime.
 *
 * Built with:
 *   x86_64-w64-mingw32-gcc -O2 -shared -nostdlib -fno-builtin \
 *       -fno-stack-protector -e DllMain ucrtbase.c -lkernel32 -o out/ucrtbase.dll
 */

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>

#define EXPORT __declspec(dllexport)

typedef void *HANDLE;
typedef uint32_t DWORD;
typedef int BOOL;

__declspec(dllimport) HANDLE __stdcall GetProcessHeap(void);
__declspec(dllimport) void *__stdcall HeapAlloc(HANDLE hHeap, DWORD dwFlags, size_t dwBytes);
__declspec(dllimport) void *__stdcall HeapReAlloc(HANDLE hHeap, DWORD dwFlags, void *lpMem, size_t dwBytes);
__declspec(dllimport) BOOL __stdcall HeapFree(HANDLE hHeap, DWORD dwFlags, void *lpMem);
__declspec(dllimport) size_t __stdcall HeapSize(HANDLE hHeap, DWORD dwFlags, const void *lpMem);

#define HEAP_ZERO_MEMORY 0x00000008u

BOOL __stdcall DllMain(void *hinst, DWORD reason, void *reserved) {
    (void)hinst;
    (void)reason;
    (void)reserved;
    return 1;
}

/* ── Memory ─────────────────────────────────────────────────────────────── */

EXPORT void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    while (n >= 8) {
        *(uint64_t *)d = *(const uint64_t *)s;
        d += 8;
        s += 8;
        n -= 8;
    }
    while (n--) *d++ = *s++;
    return dst;
}

EXPORT void *memmove(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    if (d == s || n == 0) return dst;
    if (d < s) {
        return memcpy(dst, src, n);
    }
    d += n;
    s += n;
    while (n >= 8) {
        d -= 8;
        s -= 8;
        *(uint64_t *)d = *(const uint64_t *)s;
        n -= 8;
    }
    while (n--) *--d = *--s;
    return dst;
}

EXPORT void *memset(void *dst, int c, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    uint8_t b = (uint8_t)c;
    uint64_t w = (uint64_t)b * 0x0101010101010101ULL;
    while (n >= 8) {
        *(uint64_t *)d = w;
        d += 8;
        n -= 8;
    }
    while (n--) *d++ = b;
    return dst;
}

EXPORT int memcmp(const void *a, const void *b, size_t n) {
    const uint8_t *pa = (const uint8_t *)a;
    const uint8_t *pb = (const uint8_t *)b;
    for (size_t i = 0; i < n; i++) {
        if (pa[i] != pb[i]) return (int)pa[i] - (int)pb[i];
    }
    return 0;
}

EXPORT void *memchr(const void *s, int c, size_t n) {
    const uint8_t *p = (const uint8_t *)s;
    uint8_t target = (uint8_t)c;
    for (size_t i = 0; i < n; i++) {
        if (p[i] == target) return (void *)(p + i);
    }
    return NULL;
}

/* ── Heap ───────────────────────────────────────────────────────────────── */

EXPORT void *malloc(size_t size) {
    return HeapAlloc(GetProcessHeap(), 0, size ? size : 1);
}

EXPORT void *calloc(size_t nmemb, size_t size) {
    if (nmemb != 0 && size > (size_t)-1 / nmemb) return NULL;
    size_t total = nmemb * size;
    return HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, total ? total : 1);
}

EXPORT void *realloc(void *ptr, size_t size) {
    if (!ptr) return malloc(size);
    if (size == 0) {
        HeapFree(GetProcessHeap(), 0, ptr);
        return NULL;
    }
    return HeapReAlloc(GetProcessHeap(), 0, ptr, size);
}

EXPORT void free(void *ptr) {
    if (ptr) HeapFree(GetProcessHeap(), 0, ptr);
}

EXPORT size_t _msize(void *ptr) {
    if (!ptr) return 0;
    return HeapSize(GetProcessHeap(), 0, ptr);
}

EXPORT void *_aligned_malloc(size_t size, size_t alignment) {
    if (alignment < sizeof(void *)) alignment = sizeof(void *);
    void *raw = malloc(size + alignment + sizeof(void *));
    if (!raw) return NULL;
    uintptr_t addr = ((uintptr_t)raw + sizeof(void *) + alignment - 1) & ~(alignment - 1);
    ((void **)addr)[-1] = raw;
    return (void *)addr;
}

EXPORT void _aligned_free(void *ptr) {
    if (ptr) free(((void **)ptr)[-1]);
}

/* ── Character classification ───────────────────────────────────────────── */

EXPORT int isupper(int c) { return c >= 'A' && c <= 'Z'; }
EXPORT int islower(int c) { return c >= 'a' && c <= 'z'; }
EXPORT int isalpha(int c) { return isupper(c) || islower(c); }
EXPORT int isdigit(int c) { return c >= '0' && c <= '9'; }
EXPORT int isalnum(int c) { return isalpha(c) || isdigit(c); }
EXPORT int isxdigit(int c) {
    return isdigit(c) || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F');
}
EXPORT int isspace(int c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f';
}
EXPORT int isblank(int c) { return c == ' ' || c == '\t'; }
EXPORT int iscntrl(int c) { return (c >= 0 && c < 0x20) || c == 0x7f; }
EXPORT int isprint(int c) { return c >= 0x20 && c <= 0x7e; }
EXPORT int isgraph(int c) { return c > 0x20 && c <= 0x7e; }
EXPORT int ispunct(int c) { return isgraph(c) && !isalnum(c); }
EXPORT int tolower(int c) { return isupper(c) ? c + ('a' - 'A') : c; }
EXPORT int toupper(int c) { return islower(c) ? c - ('a' - 'A') : c; }

EXPORT int iswupper(uint16_t c) { return isupper((int)c); }
EXPORT int iswlower(uint16_t c) { return islower((int)c); }
EXPORT int iswalpha(uint16_t c) { return isalpha((int)c); }
EXPORT int iswdigit(uint16_t c) { return isdigit((int)c); }
EXPORT int iswalnum(uint16_t c) { return isalnum((int)c); }
EXPORT int iswxdigit(uint16_t c) { return isxdigit((int)c); }
EXPORT int iswspace(uint16_t c) { return isspace((int)c); }
EXPORT uint16_t towlower(uint16_t c) { return (uint16_t)tolower((int)c); }
EXPORT uint16_t towupper(uint16_t c) { return (uint16_t)toupper((int)c); }

/* ── Narrow strings ─────────────────────────────────────────────────────── */

EXPORT size_t strlen(const char *s) {
    const char *p = s;
    while (*p) p++;
    return (size_t)(p - s);
}

EXPORT size_t strnlen(const char *s, size_t maxlen) {
    size_t i = 0;
    while (i < maxlen && s[i]) i++;
    return i;
}

EXPORT int strcmp(const char *a, const char *b) {
    while (*a && (*a == *b)) { a++; b++; }
    return (int)(uint8_t)*a - (int)(uint8_t)*b;
}

EXPORT int strncmp(const char *a, const char *b, size_t n) {
    for (size_t i = 0; i < n; i++) {
        uint8_t ca = (uint8_t)a[i], cb = (uint8_t)b[i];
        if (ca != cb || ca == 0) return (int)ca - (int)cb;
    }
    return 0;
}

EXPORT int _stricmp(const char *a, const char *b) {
    while (*a && tolower((uint8_t)*a) == tolower((uint8_t)*b)) { a++; b++; }
    return tolower((uint8_t)*a) - tolower((uint8_t)*b);
}

EXPORT int _strnicmp(const char *a, const char *b, size_t n) {
    for (size_t i = 0; i < n; i++) {
        int ca = tolower((uint8_t)a[i]), cb = tolower((uint8_t)b[i]);
        if (ca != cb || ca == 0) return ca - cb;
    }
    return 0;
}

EXPORT int strcasecmp(const char *a, const char *b) { return _stricmp(a, b); }
EXPORT int strncasecmp(const char *a, const char *b, size_t n) { return _strnicmp(a, b, n); }

EXPORT char *strcpy(char *dst, const char *src) {
    char *d = dst;
    while ((*d++ = *src++) != 0) {}
    return dst;
}

EXPORT char *strncpy(char *dst, const char *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i]; i++) dst[i] = src[i];
    for (; i < n; i++) dst[i] = 0;
    return dst;
}

EXPORT char *strcat(char *dst, const char *src) {
    strcpy(dst + strlen(dst), src);
    return dst;
}

EXPORT char *strncat(char *dst, const char *src, size_t n) {
    char *d = dst + strlen(dst);
    size_t i = 0;
    for (; i < n && src[i]; i++) d[i] = src[i];
    d[i] = 0;
    return dst;
}

EXPORT int strcpy_s(char *dst, size_t dst_sz, const char *src) {
    if (!dst || !src || dst_sz == 0) return 22;
    size_t len = strlen(src);
    if (len + 1 > dst_sz) { dst[0] = 0; return 34; }
    memcpy(dst, src, len + 1);
    return 0;
}

EXPORT int strncpy_s(char *dst, size_t dst_sz, const char *src, size_t count) {
    if (!dst || !src || dst_sz == 0) return 22;
    size_t n = (count == (size_t)-1) ? strlen(src) : strnlen(src, count);
    if (n + 1 > dst_sz) { dst[0] = 0; return 34; }
    memcpy(dst, src, n);
    dst[n] = 0;
    return 0;
}

EXPORT int strcat_s(char *dst, size_t dst_sz, const char *src) {
    if (!dst || !src || dst_sz == 0) return 22;
    size_t dlen = strnlen(dst, dst_sz);
    size_t slen = strlen(src);
    if (dlen + slen + 1 > dst_sz) { dst[0] = 0; return 34; }
    memcpy(dst + dlen, src, slen + 1);
    return 0;
}

EXPORT char *strchr(const char *s, int c) {
    char target = (char)c;
    for (;;) {
        if (*s == target) return (char *)s;
        if (!*s) return NULL;
        s++;
    }
}

EXPORT char *strrchr(const char *s, int c) {
    char target = (char)c;
    const char *last = NULL;
    for (;;) {
        if (*s == target) last = s;
        if (!*s) return (char *)last;
        s++;
    }
}

EXPORT char *strstr(const char *hay, const char *needle) {
    if (!*needle) return (char *)hay;
    size_t nlen = strlen(needle);
    for (; *hay; hay++) {
        if (*hay == *needle && memcmp(hay, needle, nlen) == 0) return (char *)hay;
    }
    return NULL;
}

EXPORT size_t strspn(const char *s, const char *accept) {
    size_t n = 0;
    while (s[n] && strchr(accept, (uint8_t)s[n])) n++;
    return n;
}

EXPORT size_t strcspn(const char *s, const char *reject) {
    size_t n = 0;
    while (s[n] && !strchr(reject, (uint8_t)s[n])) n++;
    return n;
}

EXPORT char *strpbrk(const char *s, const char *accept) {
    while (*s) {
        if (strchr(accept, (uint8_t)*s)) return (char *)s;
        s++;
    }
    return NULL;
}

EXPORT char *_strdup(const char *s) {
    if (!s) return NULL;
    size_t n = strlen(s) + 1;
    char *copy = (char *)malloc(n);
    if (copy) memcpy(copy, s, n);
    return copy;
}

EXPORT char *strdup(const char *s) { return _strdup(s); }

/* ── Wide strings (UTF-16LE) ────────────────────────────────────────────── */

EXPORT size_t wcslen(const uint16_t *s) {
    const uint16_t *p = s;
    while (*p) p++;
    return (size_t)(p - s);
}

EXPORT size_t wcsnlen(const uint16_t *s, size_t maxlen) {
    size_t i = 0;
    while (i < maxlen && s[i]) i++;
    return i;
}

EXPORT int wcscmp(const uint16_t *a, const uint16_t *b) {
    while (*a && (*a == *b)) { a++; b++; }
    return (int)*a - (int)*b;
}

EXPORT int wcsncmp(const uint16_t *a, const uint16_t *b, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (a[i] != b[i] || a[i] == 0) return (int)a[i] - (int)b[i];
    }
    return 0;
}

EXPORT int _wcsicmp(const uint16_t *a, const uint16_t *b) {
    while (*a && towlower(*a) == towlower(*b)) { a++; b++; }
    return (int)towlower(*a) - (int)towlower(*b);
}

EXPORT int _wcsnicmp(const uint16_t *a, const uint16_t *b, size_t n) {
    for (size_t i = 0; i < n; i++) {
        uint16_t ca = towlower(a[i]), cb = towlower(b[i]);
        if (ca != cb || ca == 0) return (int)ca - (int)cb;
    }
    return 0;
}

EXPORT uint16_t *wcscpy(uint16_t *dst, const uint16_t *src) {
    uint16_t *d = dst;
    while ((*d++ = *src++) != 0) {}
    return dst;
}

EXPORT uint16_t *wcsncpy(uint16_t *dst, const uint16_t *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i]; i++) dst[i] = src[i];
    for (; i < n; i++) dst[i] = 0;
    return dst;
}

EXPORT uint16_t *wcscat(uint16_t *dst, const uint16_t *src) {
    wcscpy(dst + wcslen(dst), src);
    return dst;
}

EXPORT uint16_t *wcschr(const uint16_t *s, uint16_t c) {
    for (;;) {
        if (*s == c) return (uint16_t *)s;
        if (!*s) return NULL;
        s++;
    }
}

EXPORT uint16_t *wcsrchr(const uint16_t *s, uint16_t c) {
    const uint16_t *last = NULL;
    for (;;) {
        if (*s == c) last = s;
        if (!*s) return (uint16_t *)last;
        s++;
    }
}

EXPORT uint16_t *wcsstr(const uint16_t *hay, const uint16_t *needle) {
    if (!*needle) return (uint16_t *)hay;
    size_t nlen = wcslen(needle);
    for (; *hay; hay++) {
        if (*hay == *needle && memcmp(hay, needle, nlen * 2) == 0) return (uint16_t *)hay;
    }
    return NULL;
}

EXPORT uint16_t *wmemcpy(uint16_t *d, const uint16_t *s, size_t n) {
    return (uint16_t *)memcpy(d, s, n * 2);
}
EXPORT uint16_t *wmemmove(uint16_t *d, const uint16_t *s, size_t n) {
    return (uint16_t *)memmove(d, s, n * 2);
}
EXPORT uint16_t *wmemset(uint16_t *d, uint16_t c, size_t n) {
    for (size_t i = 0; i < n; i++) d[i] = c;
    return d;
}
EXPORT int wmemcmp(const uint16_t *a, const uint16_t *b, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (a[i] != b[i]) return (int)a[i] - (int)b[i];
    }
    return 0;
}
EXPORT uint16_t *wmemchr(const uint16_t *s, uint16_t c, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (s[i] == c) return (uint16_t *)(s + i);
    }
    return NULL;
}

/* ── Numbers, qsort, bsearch, rand ──────────────────────────────────────── */

EXPORT int abs(int x) { return x < 0 ? -x : x; }
EXPORT long labs(long x) { return x < 0 ? -x : x; }
EXPORT long long llabs(long long x) { return x < 0 ? -x : x; }

static uint32_t g_rand_state = 1;
EXPORT void srand(unsigned int seed) { g_rand_state = seed; }
EXPORT int rand(void) {
    g_rand_state = g_rand_state * 214013u + 2531011u;
    return (int)((g_rand_state >> 16) & 0x7fffu);
}

static int digit_val(int c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'z') return c - 'a' + 10;
    if (c >= 'A' && c <= 'Z') return c - 'A' + 10;
    return -1;
}

EXPORT unsigned long long strtoull(const char *s, char **endptr, int base) {
    const char *p = s;
    while (isspace((uint8_t)*p)) p++;
    int neg = 0;
    if (*p == '-') { neg = 1; p++; } else if (*p == '+') { p++; }
    if (base == 0) {
        if (p[0] == '0' && (p[1] == 'x' || p[1] == 'X')) { base = 16; p += 2; }
        else if (p[0] == '0') { base = 8; p++; }
        else { base = 10; }
    } else if (base == 16 && p[0] == '0' && (p[1] == 'x' || p[1] == 'X')) {
        p += 2;
    }
    unsigned long long acc = 0;
    int any = 0;
    for (;;) {
        int d = digit_val((uint8_t)*p);
        if (d < 0 || d >= base) break;
        acc = acc * (unsigned long long)base + (unsigned long long)d;
        any = 1;
        p++;
    }
    if (endptr) *endptr = (char *)(any ? p : s);
    return neg ? (0ULL - acc) : acc;
}

EXPORT long long strtoll(const char *s, char **endptr, int base) {
    return (long long)strtoull(s, endptr, base);
}
EXPORT long strtol(const char *s, char **endptr, int base) {
    return (long)strtoll(s, endptr, base);
}
EXPORT unsigned long strtoul(const char *s, char **endptr, int base) {
    return (unsigned long)strtoull(s, endptr, base);
}
EXPORT int atoi(const char *s) { return (int)strtoll(s, NULL, 10); }
EXPORT long atol(const char *s) { return (long)strtoll(s, NULL, 10); }
EXPORT long long atoll(const char *s) { return strtoll(s, NULL, 10); }
EXPORT long long _atoi64(const char *s) { return strtoll(s, NULL, 10); }

EXPORT double strtod(const char *s, char **endptr) {
    const char *p = s;
    while (isspace((uint8_t)*p)) p++;
    int neg = 0;
    if (*p == '-') { neg = 1; p++; } else if (*p == '+') { p++; }
    double val = 0.0;
    int any = 0;
    while (isdigit((uint8_t)*p)) {
        val = val * 10.0 + (double)(*p - '0');
        any = 1;
        p++;
    }
    if (*p == '.') {
        p++;
        double frac = 0.1;
        while (isdigit((uint8_t)*p)) {
            val += (double)(*p - '0') * frac;
            frac *= 0.1;
            any = 1;
            p++;
        }
    }
    if (any && (*p == 'e' || *p == 'E')) {
        const char *ep = p + 1;
        int eneg = 0;
        if (*ep == '-') { eneg = 1; ep++; } else if (*ep == '+') { ep++; }
        if (isdigit((uint8_t)*ep)) {
            int exp = 0;
            while (isdigit((uint8_t)*ep)) {
                if (exp < 1000) exp = exp * 10 + (*ep - '0');
                ep++;
            }
            double mul = 1.0;
            double base10 = eneg ? 0.1 : 10.0;
            while (exp > 0) {
                if (exp & 1) mul *= base10;
                base10 *= base10;
                exp >>= 1;
            }
            val *= mul;
            p = ep;
        }
    }
    if (endptr) *endptr = (char *)(any ? p : s);
    return neg ? -val : val;
}

EXPORT float strtof(const char *s, char **endptr) { return (float)strtod(s, endptr); }
EXPORT double atof(const char *s) { return strtod(s, NULL); }

static void swap_bytes(uint8_t *a, uint8_t *b, size_t size) {
    if (a == b) return;
    while (size--) {
        uint8_t t = *a;
        *a++ = *b;
        *b++ = t;
    }
}

static void sift_down(uint8_t *base, size_t start, size_t end, size_t size,
                      int (*cmp)(const void *, const void *)) {
    size_t root = start;
    while (root * 2 + 1 <= end) {
        size_t child = root * 2 + 1;
        size_t sw = root;
        if (cmp(base + sw * size, base + child * size) < 0) sw = child;
        if (child + 1 <= end && cmp(base + sw * size, base + (child + 1) * size) < 0) {
            sw = child + 1;
        }
        if (sw == root) return;
        swap_bytes(base + root * size, base + sw * size, size);
        root = sw;
    }
}

/* Heapsort: O(n log n) worst-case, O(1) stack space. */
EXPORT void qsort(void *base, size_t nmemb, size_t size,
                  int (*cmp)(const void *, const void *)) {
    if (nmemb < 2 || size == 0) return;
    uint8_t *b = (uint8_t *)base;
    for (size_t start = (nmemb - 2) / 2 + 1; start > 0; start--) {
        sift_down(b, start - 1, nmemb - 1, size, cmp);
    }
    for (size_t end = nmemb - 1; end > 0; end--) {
        swap_bytes(b, b + end * size, size);
        sift_down(b, 0, end - 1, size, cmp);
    }
}

EXPORT void *bsearch(const void *key, const void *base, size_t nmemb, size_t size,
                     int (*cmp)(const void *, const void *)) {
    const uint8_t *b = (const uint8_t *)base;
    size_t lo = 0, hi = nmemb;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        const void *elem = b + mid * size;
        int c = cmp(key, elem);
        if (c == 0) return (void *)elem;
        if (c < 0) hi = mid; else lo = mid + 1;
    }
    return NULL;
}

/* ── Math (runs natively on VM SSE2/SSE4.1/x87) ─────────────────────────── */

EXPORT double fabs(double x) { return x < 0.0 ? -x : x; }
EXPORT float fabsf(float x) { return x < 0.0f ? -x : x; }

EXPORT double sqrt(double x) {
    double r;
    __asm__("sqrtsd %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT float sqrtf(float x) {
    float r;
    __asm__("sqrtss %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT double floor(double x) {
    double r;
    __asm__("roundsd $1, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT float floorf(float x) {
    float r;
    __asm__("roundss $1, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT double ceil(double x) {
    double r;
    __asm__("roundsd $2, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT float ceilf(float x) {
    float r;
    __asm__("roundss $2, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT double trunc(double x) {
    double r;
    __asm__("roundsd $3, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT float truncf(float x) {
    float r;
    __asm__("roundss $3, %1, %0" : "=x"(r) : "x"(x));
    return r;
}

EXPORT double round(double x) {
    return x >= 0.0 ? floor(x + 0.5) : ceil(x - 0.5);
}
EXPORT float roundf(float x) {
    return x >= 0.0f ? floorf(x + 0.5f) : ceilf(x - 0.5f);
}

EXPORT double fmod(double x, double y) {
    if (y == 0.0) return 0.0 / 0.0;
    return x - trunc(x / y) * y;
}
EXPORT float fmodf(float x, float y) { return (float)fmod((double)x, (double)y); }

EXPORT double sin(double x) {
    double r = x;
    __asm__("fsin" : "+t"(r));
    return r;
}
EXPORT float sinf(float x) { return (float)sin((double)x); }

EXPORT double cos(double x) {
    double r = x;
    __asm__("fcos" : "+t"(r));
    return r;
}
EXPORT float cosf(float x) { return (float)cos((double)x); }

EXPORT double tan(double x) { return sin(x) / cos(x); }
EXPORT float tanf(float x) { return (float)tan((double)x); }

EXPORT double atan2(double y, double x) {
    double r;
    __asm__("fpatan" : "=t"(r) : "0"(x), "u"(y) : "st(1)");
    return r;
}
EXPORT double atan(double x) { return atan2(x, 1.0); }
EXPORT double asin(double x) { return atan2(x, sqrt(1.0 - x * x)); }
EXPORT double acos(double x) { return atan2(sqrt(1.0 - x * x), x); }

EXPORT double ldexp(double x, int exp) {
    double e = (double)exp;
    __asm__("fscale" : "+t"(x) : "u"(e));
    return x;
}

EXPORT double exp(double x) {
    const double LOG2E = 1.44269504088896340736;
    double y = x * LOG2E;
    double iy = trunc(y);
    double fy = y - iy;
    double p = fy;
    __asm__("f2xm1" : "+t"(p));
    return ldexp(p + 1.0, (int)iy);
}
EXPORT float expf(float x) { return (float)exp((double)x); }

EXPORT double log(double x) {
    const double LN2 = 0.69314718055994530942;
    double r;
    __asm__("fyl2x" : "=t"(r) : "0"(x), "u"(LN2) : "st(1)");
    return r;
}
EXPORT float logf(float x) { return (float)log((double)x); }

EXPORT double log10(double x) {
    const double LOG10_2 = 0.30102999566398119521;
    double r;
    __asm__("fyl2x" : "=t"(r) : "0"(x), "u"(LOG10_2) : "st(1)");
    return r;
}
EXPORT float log10f(float x) { return (float)log10((double)x); }

EXPORT double pow(double x, double y) {
    if (y == 0.0) return 1.0;
    if (x == 0.0) return 0.0;
    if (x < 0.0) {
        double iy = trunc(y);
        if (iy == y) {
            double r = exp(y * log(-x));
            return (((long long)iy) & 1) ? -r : r;
        }
        return 0.0 / 0.0;
    }
    return exp(y * log(x));
}
EXPORT float powf(float x, float y) { return (float)pow((double)x, (double)y); }
EXPORT double hypot(double x, double y) { return sqrt(x * x + y * y); }

/* ── Formatting (vsnprintf / snprintf / sprintf / __stdio_common_vsprintf) ─ */

typedef struct {
    char *buf;
    size_t cap;
    size_t len;
} fmt_out;

static void out_ch(fmt_out *o, char c) {
    if (o->buf && o->len + 1 < o->cap) o->buf[o->len] = c;
    o->len++;
}

static void out_str(fmt_out *o, const char *s, size_t n) {
    for (size_t i = 0; i < n; i++) out_ch(o, s[i]);
}

static size_t format_uint(char *tmp, unsigned long long v, unsigned base, int upper) {
    const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
    size_t n = 0;
    if (v == 0) { tmp[n++] = '0'; return n; }
    while (v > 0) {
        tmp[n++] = digits[v % base];
        v /= base;
    }
    for (size_t i = 0; i < n / 2; i++) {
        char t = tmp[i]; tmp[i] = tmp[n - 1 - i]; tmp[n - 1 - i] = t;
    }
    return n;
}

EXPORT int vsnprintf(char *buf, size_t cap, const char *fmt, va_list ap) {
    fmt_out o = { buf, cap, 0 };
    for (const char *p = fmt; *p; p++) {
        if (*p != '%') { out_ch(&o, *p); continue; }
        p++;
        if (*p == '%') { out_ch(&o, '%'); continue; }
        int left = 0, plus = 0, space = 0, zero = 0, alt = 0;
        for (;; p++) {
            if (*p == '-') left = 1;
            else if (*p == '+') plus = 1;
            else if (*p == ' ') space = 1;
            else if (*p == '0') zero = 1;
            else if (*p == '#') alt = 1;
            else break;
        }
        int width = 0;
        if (*p == '*') { width = va_arg(ap, int); p++; }
        else while (isdigit((uint8_t)*p)) { width = width * 10 + (*p - '0'); p++; }
        int prec = -1;
        if (*p == '.') {
            p++;
            prec = 0;
            if (*p == '*') { prec = va_arg(ap, int); p++; }
            else while (isdigit((uint8_t)*p)) { prec = prec * 10 + (*p - '0'); p++; }
        }
        int lflag = 0;
        if (*p == 'l') { lflag = 1; p++; if (*p == 'l') { lflag = 2; p++; } }
        else if (*p == 'z' || *p == 't' || *p == 'j') { lflag = 2; p++; }
        else if (*p == 'I' && p[1] == '6' && p[2] == '4') { lflag = 2; p += 3; }
        else if (*p == 'h') { p++; if (*p == 'h') p++; }

        char spec = *p;
        if (!spec) break;
        char tmp[64];
        if (spec == 's') {
            const char *s = va_arg(ap, const char *);
            if (!s) s = "(null)";
            size_t len = (prec >= 0) ? strnlen(s, (size_t)prec) : strlen(s);
            int pad = width > (int)len ? width - (int)len : 0;
            if (!left) for (int i = 0; i < pad; i++) out_ch(&o, ' ');
            out_str(&o, s, len);
            if (left) for (int i = 0; i < pad; i++) out_ch(&o, ' ');
        } else if (spec == 'c') {
            char c = (char)va_arg(ap, int);
            int pad = width > 1 ? width - 1 : 0;
            if (!left) for (int i = 0; i < pad; i++) out_ch(&o, ' ');
            out_ch(&o, c);
            if (left) for (int i = 0; i < pad; i++) out_ch(&o, ' ');
        } else if (spec == 'd' || spec == 'i' || spec == 'u' || spec == 'x' || spec == 'X' || spec == 'o' || spec == 'p') {
            int is_signed = (spec == 'd' || spec == 'i');
            unsigned base = (spec == 'x' || spec == 'X' || spec == 'p') ? 16 : (spec == 'o' ? 8 : 10);
            int upper = (spec == 'X');
            unsigned long long uv;
            char sign = 0;
            if (spec == 'p') {
                uv = (uintptr_t)va_arg(ap, void *);
                alt = 1;
            } else if (is_signed) {
                long long sv = (lflag >= 2) ? va_arg(ap, long long) : (long long)va_arg(ap, int);
                if (sv < 0) { sign = '-'; uv = 0ULL - (unsigned long long)sv; }
                else {
                    if (plus) sign = '+'; else if (space) sign = ' ';
                    uv = (unsigned long long)sv;
                }
            } else {
                uv = (lflag >= 2) ? va_arg(ap, unsigned long long) : (unsigned long long)va_arg(ap, unsigned int);
            }
            size_t n = format_uint(tmp, uv, base, upper);
            const char *pfx = "";
            size_t pfx_len = 0;
            if (alt && (uv != 0 || spec == 'p')) {
                if (base == 16) { pfx = upper ? "0X" : "0x"; pfx_len = 2; }
                else if (base == 8) { pfx = "0"; pfx_len = 1; }
            }
            size_t total = n + pfx_len + (sign ? 1 : 0);
            int pad = width > (int)total ? width - (int)total : 0;
            char padch = (zero && !left && prec < 0) ? '0' : ' ';
            if (!left && padch == ' ') for (int i = 0; i < pad; i++) out_ch(&o, ' ');
            if (sign) out_ch(&o, sign);
            out_str(&o, pfx, pfx_len);
            if (!left && padch == '0') for (int i = 0; i < pad; i++) out_ch(&o, '0');
            out_str(&o, tmp, n);
            if (left) for (int i = 0; i < pad; i++) out_ch(&o, ' ');
        } else if (spec == 'f' || spec == 'F' || spec == 'g' || spec == 'G') {
            double v = va_arg(ap, double);
            int p_digits = prec >= 0 ? prec : 6;
            if (p_digits > 12) p_digits = 12;
            if (v < 0.0) { out_ch(&o, '-'); v = -v; }
            unsigned long long ip = (unsigned long long)v;
            size_t n = format_uint(tmp, ip, 10, 0);
            out_str(&o, tmp, n);
            if (p_digits > 0) {
                out_ch(&o, '.');
                double frac = v - (double)ip;
                for (int i = 0; i < p_digits; i++) {
                    frac *= 10.0;
                    int d = (int)frac;
                    if (d > 9) d = 9;
                    out_ch(&o, (char)('0' + d));
                    frac -= (double)d;
                }
            }
        }
    }
    if (buf && cap > 0) buf[o.len < cap ? o.len : cap - 1] = '\0';
    return (int)o.len;
}

EXPORT int _vsnprintf(char *buf, size_t cap, const char *fmt, va_list ap) {
    return vsnprintf(buf, cap, fmt, ap);
}

EXPORT int snprintf(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    return r;
}

EXPORT int _snprintf(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    return r;
}

EXPORT int vsprintf(char *buf, const char *fmt, va_list ap) {
    return vsnprintf(buf, (size_t)0x7fffffff, fmt, ap);
}

EXPORT int sprintf(char *buf, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(buf, (size_t)0x7fffffff, fmt, ap);
    va_end(ap);
    return r;
}

EXPORT int _vscprintf(const char *fmt, va_list ap) {
    return vsnprintf(NULL, 0, fmt, ap);
}

EXPORT int __stdio_common_vsprintf(uint64_t options, char *buf, size_t cap,
                                   const char *fmt, void *locale, va_list ap) {
    (void)options;
    (void)locale;
    return vsnprintf(buf, cap, fmt, ap);
}
