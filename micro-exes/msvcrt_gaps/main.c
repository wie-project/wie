/*
 * Micro-PE: msvcrt.dll import-census gaps. notepad.exe imports these; WIE did
 * not handle them before feat/dll-coverage:
 *   fgetwc, getc, vfprintf, _wcmdln (data import), __CxxFrameHandler.
 *
 * CRT-linked console program. Stdin is injected by the host test
 * (crates/wie-runtime/tests/micro_msvcrt_gaps.rs) as "AB", so the reads are
 * sequenced: fgetwc consumes 'A', getc consumes 'B', vfprintf formats the
 * tail (its result is checked, not printed — %lc output has a console
 * artifact).
 *
 * _wcmdln is a CRT data export not directly reachable from C (mingw links
 * __p__wcmdln, not _wcmdln); its census flip is verified by the load path
 * resolving `crt_data_import_va("_wcmdln")` for binaries that import it.
 * __CxxFrameHandler is likewise exercised by the cpp_exes suite (GCC), whose
 * imports resolve through the same dispatcher.
 *
 * The second half covers the C-library gaps docs/next.md listed as missing
 * from every backend: fminf, sqrtf, localeconv and printf("%llx"). The two
 * math calls are reached through volatile function pointers because -O2 would
 * otherwise inline them into SSE instructions and no import would exist to
 * resolve. printf writes to the console, so its result is checked by length
 * against the buffer-form sprintf (whose text is compared byte for byte).
 *
 * Exit codes:
 *   0 — ok
 *   1 — fgetwc mismatch (expected L'A')
 *   2 — getc mismatch (expected 'B')
 *   3 — vfprintf returned <= 0
 *   4 — sqrtf wrong (expected 3.0f, -0.0f for -0.0f, NaN for -1.0f)
 *   5 — fminf wrong (expected NaN/signed-zero semantics of C99 F.9.9.2)
 *   6 — localeconv wrong (expected "." plus CHAR_MAX flags)
 *   7 — "%llx" wrong (sprintf text or printf length)
 */

#include <windows.h>
#include <stdio.h>
#include <wchar.h>
#include <locale.h>
#include <limits.h>
#include <math.h>
#include <stdarg.h>
#include <string.h>

/* vfprintf is a real msvcrt.dll export; wrapping it in a varargs helper makes
 * the linker emit the import. */
static int emit_vfprintf(FILE *stream, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vfprintf(stream, fmt, ap);
    va_end(ap);
    return n;
}

static volatile float f32_args[4] = {1.0f, 2.0f, 9.0f, -0.0f};

int main(void) {
    wint_t wc = fgetwc(stdin);
    if (wc != L'A') {
        return 1;
    }

    int c = getc(stdin);
    if (c != 'B') {
        return 2;
    }

    int n = emit_vfprintf(stdout, "vf=%d\n", 42);
    if (n <= 0) {
        return 3;
    }

    /* sqrtf: IEEE on the host, so -0.0f keeps its sign and -1.0f is NaN. */
    float (*sqrtf_import)(float) = sqrtf;
    float (*fminf_import)(float, float) = fminf;
    if (sqrtf_import(f32_args[2]) != 3.0f) {
        return 4;
    }
    float neg_zero_root = sqrtf_import(f32_args[3]);
    if (neg_zero_root != 0.0f || !signbit(neg_zero_root)) {
        return 4;
    }
    if (!(sqrtf_import(-1.0f) != sqrtf_import(-1.0f))) { /* NaN != NaN */
        return 4;
    }

    /* fminf: one NaN yields the other argument, two yield NaN, and
     * fmin(±0, ∓0) is -0 (C99 F.9.9.2). */
    if (fminf_import(f32_args[0], f32_args[1]) != 1.0f) {
        return 5;
    }
    float nan = NAN;
    float min_with_nan = fminf_import(nan, f32_args[1]);
    if (min_with_nan != 2.0f) {
        return 5;
    }
    float min_nan_nan = fminf_import(nan, nan);
    if (min_nan_nan == min_nan_nan) {
        return 5;
    }
    float min_zero = fminf_import(f32_args[3], 0.0f);
    if (min_zero != 0.0f || !signbit(min_zero)) {
        return 5;
    }

    /* localeconv: C locale, "." and CHAR_MAX where a category carries no
     * information. */
    struct lconv *lc = localeconv();
    if (lc == NULL) {
        return 6;
    }
    if (strcmp(lc->decimal_point, ".") != 0 || lc->thousands_sep[0] != '\0') {
        return 6;
    }
    if (lc->int_frac_digits != CHAR_MAX || lc->frac_digits != CHAR_MAX) {
        return 6;
    }
    if (lc->p_cs_precedes != CHAR_MAX || lc->n_sign_posn != CHAR_MAX) {
        return 6;
    }

    /* "%llx" and the other integer conversions the `ll` modifier applies to.
     * sprintf (the buffer walker) is checked as text; printf (the FILE walker)
     * cannot be read back, so its return value must match the same text. */
    unsigned long long v = 0x1234567890abcdefULL;
    char hex[32];
    if (sprintf(hex, "%llx", v) != 16 || strcmp(hex, "1234567890abcdef") != 0) {
        return 7;
    }
    char want[160];
    int want_len = sprintf(want, "%llX %llu %lld %lli %llo", v, ~0ULL, -1LL, -1LL, 8ULL);
    int printed = printf("%llX %llu %lld %lli %llo\n", v, ~0ULL, -1LL, -1LL, 8ULL);
    if (want_len <= 0 || printed != want_len + 1) {
        return 7;
    }
    if (strcmp(want, "1234567890ABCDEF 18446744073709551615 -1 -1 10") != 0) {
        return 7;
    }

    printf("msvcrt_gaps: ok\n");
    return 0;
}
