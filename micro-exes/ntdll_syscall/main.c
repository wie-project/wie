/*
 * ntdll service stubs and the guest `syscall` instruction.
 *
 * Chromium's window sandbox installs its interceptor by reading 32 bytes at the
 * child's `ntdll` export (`ServiceResolverThunk::IsFunctionAService`), accepting
 * them only if they are a Windows x64 service stub, copying them aside, and
 * pointing the export at itself. WIE's synthetic `ntdll` therefore has to
 * publish real stubs, and the `syscall` at the end of one has to reach the host
 * and dispatch by SSN. This fixture is the guest-side proof of both:
 *
 *   A) walk `ntdll`'s export directory by hand — the same binary search a
 *      resolver does, because `GetProcAddress` would answer WIE's fake VA and
 *      never touch the stub;
 *   B) check the bytes are the Windows 10 1511+ stub, and that
 *      `KUSER_SHARED_DATA.SystemCall` reads 0 so its `jne` falls through;
 *   C) call the export through its export-table address, with the stub's own
 *      `syscall` in the path, and check the NTSTATUS;
 *   D) execute `syscall` directly with the SSN read out of the stub, which is
 *      the same stop without a stub in the way;
 *   E) copy the stub into a fresh buffer and call the copy, which is exactly
 *      what a resolver does with the bytes it saved.
 *
 * Exit codes: 0 pass; otherwise the line that failed is named below.
 */

#include <windows.h>

/* NTSTATUS, as the 32 bits the handlers return (winnt.h already has
 * STATUS_INVALID_HANDLE; the other two are spelled out so the fixture does not
 * depend on which SDK header set the build happens to have). */
#ifndef STATUS_SUCCESS
#define STATUS_SUCCESS 0x00000000u
#endif
#ifndef STATUS_INVALID_SYSTEM_SERVICE
#define STATUS_INVALID_SYSTEM_SERVICE 0xC000001Cu
#endif

/* Guest address of `KUSER_SHARED_DATA.SystemCall`: bit 0 clear means the stub's
 * `test` falls through to `syscall`, set means it takes the `int 2eh` path. */
#define KUSER_SYSTEM_CALL ((volatile unsigned char *)0x7FFE0308)

/* One byte of the stub's `mov r10, rcx; mov eax, ssn`. */
#define STUB_SIZE 32
#define STUB_SYSCALL_AT 18

typedef unsigned int (*nt_close_fn)(void *handle);
typedef unsigned int (*nt_query_time_fn)(void *out);

static void fail(unsigned int code) { ExitProcess(code); }

/* `strcmp` by hand: this fixture cannot lean on a libc, and the walk below has
 * to be the resolver's byte compare rather than a lookup that might differ. */
static int same_name(const char *left, const char *right) {
    while (*left != 0 && *left == *right) {
        left++;
        right++;
    }
    return *left == *right;
}

/*
 * An export's address, by walking `IMAGE_EXPORT_DIRECTORY`: the binary search
 * over `AddressOfNames` a resolver performs (Chromium's `ResolveNTFunctionPtr`,
 * `sandbox/win/src/interception.cc`).
 */
static void *resolve_export(unsigned char *module, const char *wanted) {
    unsigned char *base = module;
    unsigned int nt = *(unsigned int *)(base + 0x3c);
    unsigned char *optional = base + nt + 24;
    unsigned int export_rva = *(unsigned int *)(optional + 112);
    unsigned char *dir;
    unsigned int names;
    unsigned int functions;
    unsigned int ordinals;
    unsigned int count;
    unsigned int low;
    unsigned int high;

    if (export_rva == 0) {
        return 0;
    }
    dir = base + export_rva;
    count = *(unsigned int *)(dir + 24);
    functions = *(unsigned int *)(dir + 28);
    names = *(unsigned int *)(dir + 32);
    ordinals = *(unsigned int *)(dir + 36);

    low = 0;
    high = count;
    while (low < high) {
        unsigned int middle = low + (high - low) / 2;
        const char *candidate = (const char *)(base + *(unsigned int *)(base + names + middle * 4));
        int cmp = same_name(candidate, wanted);
        if (cmp == 1) {
            /* equal: `AddressOfNameOrdinals[middle]` indexes the functions. */
            unsigned int index = *(unsigned short *)(base + ordinals + middle * 2);
            unsigned int rva = *(unsigned int *)(base + functions + index * 4);
            if (rva == 0) {
                return 0;
            }
            return base + rva;
        }
        /* `same_name` is an equality test, so order the pair here instead. */
        {
            const char *a = candidate;
            const char *b = wanted;
            while (*a != 0 && *a == *b) {
                a++;
                b++;
            }
            if ((unsigned char)*a < (unsigned char)*b) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
    }
    return 0;
}

/* The SSN a service stub carries: `mov eax, imm32` at offset 3. */
static unsigned int stub_ssn(const unsigned char *stub) {
    return *(const unsigned int *)(stub + 4);
}

/* The Windows 10 1511+ stub a sandbox resolver accepts
 * (`IsServiceWithInt2E`): `mov r10, rcx; mov eax, ssn; test byte ptr
 * [7ffe0308h], 1; jne +3; syscall; ret; int 2eh; ret`. */
static int is_service_stub(const unsigned char *stub) {
    static const unsigned char FIXED[11] = {0x4C, 0x8B, 0xD1, 0xB8, 0, 0, 0, 0, 0xF6, 0x04, 0x25};
    unsigned int index;

    for (index = 0; index < 4; index++) {
        if (stub[index] != FIXED[index]) {
            return 0;
        }
    }
    /* The SSN occupies 4..8 and is the caller's to check. */
    for (index = 8; index < 11; index++) {
        if (stub[index] != FIXED[index]) {
            return 0;
        }
    }
    if (*(const unsigned int *)(stub + 11) != 0x7FFE0308u) {
        return 0;
    }
    if (stub[15] != 0x01) {
        return 0;
    }
    if (stub[16] != 0x75 || stub[17] != 0x03) {
        return 0;
    }
    if (stub[18] != 0x0F || stub[19] != 0x05) {
        return 0;
    }
    if (stub[20] != 0xC3) {
        return 0;
    }
    if (stub[21] != 0xCD || stub[22] != 0x2E) {
        return 0;
    }
    return stub[23] == 0xC3;
}

/*
 * `syscall` with the SSN in `eax` and the first argument in `r10` — the Win64
 * syscall ABI — returning the NTSTATUS in `rax`.
 *
 * Naked on purpose: the stop resumes at the address after the `syscall`, which
 * is the `ret` the handler's return stands in for, so a compiler-generated
 * prologue or epilogue here would be skipped half-way.
 */
__attribute__((naked)) static unsigned int raw_nt_close(unsigned int ssn, void *handle) {
    __asm__ __volatile__(
        "movq %rdx, %r10\n\t" /* handle: Win64 arg0 -> syscall arg0 */
        "movl %ecx, %eax\n\t" /* SSN -> eax */
        "syscall\n\t"
        "ret\n\t");
}

__attribute__((naked)) static unsigned int raw_nt_query_time(unsigned int ssn, void *out) {
    __asm__ __volatile__(
        "movq %rdx, %r10\n\t"
        "movl %ecx, %eax\n\t"
        "syscall\n\t"
        "ret\n\t");
}

void entry(void) {
    unsigned char *ntdll;
    unsigned char *close_stub;
    unsigned char *time_stub;
    unsigned int close_ssn;
    unsigned int time_ssn;
    unsigned char *copy;
    unsigned long long system_time;
    unsigned int index;

    ntdll = (unsigned char *)GetModuleHandleA("ntdll.dll");
    if (ntdll == 0) {
        fail(1);
    }
    close_stub = (unsigned char *)resolve_export(ntdll, "NtClose");
    if (close_stub == 0) {
        fail(2);
    }
    time_stub = (unsigned char *)resolve_export(ntdll, "NtQuerySystemTime");
    if (time_stub == 0) {
        fail(3);
    }
    if (!is_service_stub(close_stub)) {
        fail(4);
    }
    if (!is_service_stub(time_stub)) {
        fail(5);
    }
    close_ssn = stub_ssn(close_stub);
    time_ssn = stub_ssn(time_stub);
    if (close_ssn >= 0x1000 || time_ssn >= 0x1000) {
        fail(6);
    }
    if (close_ssn == time_ssn) {
        fail(7);
    }
    /* The stub's `test` reads this byte: non-zero would take `int 2eh`. */
    if (*KUSER_SYSTEM_CALL != 0) {
        fail(8);
    }

    /* A: call the export through its export-table address (stub + syscall). */
    if (((nt_close_fn)close_stub)(0) != STATUS_INVALID_HANDLE) {
        fail(9);
    }
    if (((nt_close_fn)close_stub)((void *)0x1234) != STATUS_SUCCESS) {
        fail(10);
    }

    /* B: the same service without the stub in front of it. */
    if (raw_nt_close(close_ssn, 0) != STATUS_INVALID_HANDLE) {
        fail(11);
    }
    if (raw_nt_close(close_ssn, (void *)0x1234) != STATUS_SUCCESS) {
        fail(12);
    }

    /* C: the first argument really arrives in `r10`, and the handler writes
     * through it. */
    system_time = 0;
    if (raw_nt_query_time(time_ssn, &system_time) != STATUS_SUCCESS) {
        fail(13);
    }
    if (system_time == 0) {
        fail(14);
    }

    /* D: an SSN no export carries is `STATUS_INVALID_SYSTEM_SERVICE`. */
    if (raw_nt_close(0xFFF, 0) != STATUS_INVALID_SYSTEM_SERVICE) {
        fail(15);
    }

    /* E: the copied stub — what a resolver writes into its own thunk and calls
     * after it has replaced the export. */
    copy = (unsigned char *)VirtualAlloc(0, 0x1000, MEM_COMMIT | MEM_RESERVE,
                                         PAGE_EXECUTE_READWRITE);
    if (copy == 0) {
        fail(16);
    }
    for (index = 0; index < STUB_SIZE; index++) {
        copy[index] = close_stub[index];
    }
    if (copy[STUB_SYSCALL_AT] != 0x0F || copy[STUB_SYSCALL_AT + 1] != 0x05) {
        fail(17);
    }
    if (((nt_close_fn)copy)(0) != STATUS_INVALID_HANDLE) {
        fail(18);
    }
    if (((nt_close_fn)copy)((void *)0x1234) != STATUS_SUCCESS) {
        fail(19);
    }

    ExitProcess(0);
}
