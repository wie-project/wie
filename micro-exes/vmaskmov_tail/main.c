/*
 * Micro-PE: VMASKMOVPS / VMASKMOVPD tail loads and stores.
 *
 * Chromium's (Skia's) AVX tail loops store the last partial vector with
 * vmaskmovps; an unimplemented store form failed a VSCodium worker thread.
 * The enabled lanes end exactly at a PAGE_NOACCESS boundary, so a backend
 * that touches the disabled lanes faults.
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes:
 *   0 — ok
 *   1 — setup failed (VirtualAlloc / VirtualProtect)
 *   2 — vmaskmovps ymm store wrote the wrong bytes
 *   3 — vmaskmovps ymm load read the wrong lanes
 *   4 — vmaskmovpd xmm store wrote the wrong bytes
 *   5 — vmaskmovpd xmm load read the wrong lanes
 */

#include <windows.h>

static int run(void) {
    static const unsigned int mask3[8] = {
        0x80000000u, 0x80000000u, 0x80000000u, 0, 0, 0, 0, 0};
    static const unsigned int data[8] = {11, 22, 33, 44, 55, 66, 77, 88};
    static const unsigned long long qmask[2] = {0x8000000000000000ull, 0};
    static const unsigned long long qdata[2] = {0x1122334455667788ull, 99};
    unsigned int out[8];
    unsigned long long qout[2];
    DWORD old;
    unsigned char *base = VirtualAlloc(NULL, 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if (!base || !VirtualProtect(base + 0x1000, 0x1000, PAGE_NOACCESS, &old))
        return 1;

    /* Three dword lanes end at the guard page; lanes 3..7 lie inside it. */
    unsigned int *dst = (unsigned int *)(base + 0x1000 - 12);
    dst[-1] = 0xdeadbeef;
    __asm__ volatile(
        "vmovdqu (%1), %%ymm7\n\t"
        "vmovdqu (%2), %%ymm0\n\t"
        "vmaskmovps %%ymm0, %%ymm7, (%0)\n\t"
        "vzeroupper"
        :
        : "r"(dst), "r"(mask3), "r"(data)
        : "xmm0", "xmm7", "memory");
    if (dst[0] != 11 || dst[1] != 22 || dst[2] != 33 || dst[-1] != 0xdeadbeef)
        return 2;

    __asm__ volatile(
        "vmovdqu (%1), %%ymm7\n\t"
        "vmaskmovps (%0), %%ymm7, %%ymm1\n\t"
        "vmovdqu %%ymm1, (%2)\n\t"
        "vzeroupper"
        :
        : "r"(dst), "r"(mask3), "r"(out)
        : "xmm1", "xmm7", "memory");
    if (out[0] != 11 || out[1] != 22 || out[2] != 33)
        return 3;
    for (int i = 3; i < 8; i++)
        if (out[i] != 0)
            return 3;

    /* One qword lane ends at the guard page; lane 1 lies inside it. */
    unsigned long long *qdst = (unsigned long long *)(base + 0x1000 - 8);
    __asm__ volatile(
        "vmovdqu (%1), %%xmm7\n\t"
        "vmovdqu (%2), %%xmm0\n\t"
        "vmaskmovpd %%xmm0, %%xmm7, (%0)"
        :
        : "r"(qdst), "r"(qmask), "r"(qdata)
        : "xmm0", "xmm7", "memory");
    if (qdst[0] != 0x1122334455667788ull)
        return 4;

    __asm__ volatile(
        "vmovdqu (%1), %%xmm7\n\t"
        "vmaskmovpd (%0), %%xmm7, %%xmm1\n\t"
        "vmovdqu %%xmm1, (%2)"
        :
        : "r"(qdst), "r"(qmask), "r"(qout)
        : "xmm1", "xmm7", "memory");
    if (qout[0] != 0x1122334455667788ull || qout[1] != 0)
        return 5;
    return 0;
}

void entry(void) { ExitProcess((UINT)run()); }
