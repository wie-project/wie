/*
 * Cross-page self-modifying code.
 *
 * A translated unit is dropped by a store to any guest byte it was translated
 * from, and the pages of those bytes are read-only in stage 1 while the words
 * are live — that is how a JIT that patches a page it is still running from is
 * seen at all, without `FlushInstructionCache` (a no-op on x86-64) and without
 * a protection change.
 *
 * Both halves of that used to follow the unit's *entries* rather than its
 * bytes. A block that starts near the end of one page and continues onto the
 * next has every entry on the first page, so the second page was never made
 * read-only: a store there did not fault, nothing was invalidated, and the
 * stale words kept running what the guest had replaced. The unit here is that
 * shape —
 *
 *     page 1                       page 2
 *     ... | b8 00 00 | 00 00 | c3
 *           mov eax, imm32   ^      ret
 *                            the patch
 *
 * — with the `ret` executed first, so the `mov` becomes the last instruction of
 * its own unit, as a unit that runs into an already-translated address does.
 *
 * Exit codes: 0 = pass. Otherwise see the `fail()` calls below.
 */

#include <windows.h>

#define PAGE 0x1000
#define REGION (2 * PAGE)
/* `int3`: a unit that ends up running anything but the blocks below stops
 * loudly instead of returning a plausible value. */
#define GUARD 0xCC

typedef unsigned int (*fn)(void);

/* The four bytes of a `mov eax, imm32` immediate, little-endian. */
static unsigned int imm(unsigned char b0, unsigned char b1, unsigned char b2, unsigned char b3) {
    return (unsigned int)b0 | ((unsigned int)b1 << 8) | ((unsigned int)b2 << 16) |
           ((unsigned int)b3 << 24);
}

static void fail(unsigned int code) { ExitProcess(code); }

static void put(unsigned char *at, unsigned char value) { *(volatile unsigned char *)at = value; }

void entry(void) {
    unsigned char *base;
    unsigned char *stub;
    unsigned char *tail;
    unsigned char *second;
    fn call_stub;
    fn call_tail;

    base = (unsigned char *)VirtualAlloc(0, REGION, MEM_COMMIT | MEM_RESERVE,
                                         PAGE_EXECUTE_READWRITE);
    if (!base) {
        fail(1);
    }
    for (int i = 0; i < REGION; i++) {
        base[i] = GUARD;
    }

    /* The `mov` starts three bytes below the boundary, so two of its immediate's
     * bytes are on the first page and two on the second; the `ret` is the first
     * thing after it. */
    second = base + PAGE;
    stub = second - 3;
    tail = second + 2;
    put(stub + 0, 0xb8); /* mov eax, imm32 */
    put(stub + 1, 0x00);
    put(stub + 2, 0x00);
    put(second + 0, 0x00);
    put(second + 1, 0x00);
    put(tail, 0xc3); /* ret */

    call_stub = (fn)stub;
    call_tail = (fn)tail;

    /* `ret` first: the block that follows the `mov` is then already translated,
     * which is what ends the `mov`'s unit at the straddle. */
    call_tail();
    if (call_stub() != imm(0, 0, 0, 0)) {
        fail(10);
    }

    /* Patch the immediate's high half, on the page the block runs into. */
    put(second + 0, 0x7f);
    if (call_stub() != imm(0, 0, 0x7f, 0)) {
        fail(11);
    }
    put(second + 1, 0x01);
    if (call_stub() != imm(0, 0, 0x7f, 0x01)) {
        fail(12);
    }

    /* And its low half, on the page the block starts on: neither page of the
     * span may be the only one watched. */
    put(stub + 2, 0x55);
    if (call_stub() != imm(0, 0x55, 0x7f, 0x01)) {
        fail(13);
    }
    put(stub + 1, 0x33);
    if (call_stub() != imm(0x33, 0x55, 0x7f, 0x01)) {
        fail(14);
    }

    ExitProcess(0);
}
