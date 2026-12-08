/*
 * Micro-PE WINE PRIMORDIAL DLLs: the 54 Tier 1 + Tier 2 Wine 11.0 guest DLLs
 * load through LoadLibraryA, and the representative ones answer a real
 * exported call.
 *
 * CRT-linked console program. Loading is the load-time half of the problem —
 * every one of these PEs is a real Wine build whose import table must resolve
 * against the host kernel32/ntdll/advapi32 floor — and each export check is a
 * call that crosses the guest/host boundary, so a stub that resolves but
 * answers nothing still fails here.
 *
 * Exit codes:
 *   0  — ok
 *   1  — LoadLibraryA failed (`FAIL <dll> err=<GetLastError>`)
 *   2  — FreeLibrary failed
 *   10 — psapi!EnumProcesses (or its export)
 *   11 — psapi!GetProcessMemoryInfo
 *   12 — normaliz!IsNormalizedString
 *   13 — normaliz!NormalizeString
 *   14 — powrprof!CallNtPowerInformation
 *   15 — setupapi!SetupDiGetClassDevsW
 *   16 — setupapi!SetupDiDestroyDeviceInfoList
 *   17 — msvcr90!atoi
 *   18 — vcomp100!omp_get_max_threads
 *   19 — msacm32!acmGetVersion
 *   20 — xmllite!CreateXmlReader (export missing)
 *   21 — gdiplus!GdiplusStartup / GdiplusShutdown
 *
 * Docs: LoadLibraryA, GetProcAddress, EnumProcesses,
 * GetProcessMemoryInfo, IsNormalizedString, NormalizeString,
 * CallNtPowerInformation, SetupDiGetClassDevsW,
 * SetupDiDestroyDeviceInfoList, GdiplusStartup (Microsoft Learn). Clean room.
 */

#include <windows.h>
#include <psapi.h>
#include <setupapi.h>
#include <stdio.h>
#include <string.h>

/* Every DLL added to guest-dlls/wine for the Tier 1 + Tier 2 set, in the order
 * the fetch list carries them. */
static const char *const PRIMORDIAL_DLLS[] = {
    "psapi.dll",     "userenv.dll",   "wtsapi32.dll",  "powrprof.dll",
    "rstrtmgr.dll",  "mpr.dll",       "pdh.dll",       "wevtapi.dll",
    "credui.dll",    "normaliz.dll",  "lz32.dll",      "setupapi.dll",
    "gdiplus.dll",   "windowscodecs.dll", "usp10.dll", "riched20.dll",
    "msftedit.dll",  "mlang.dll",     "t2embed.dll",   "wintrust.dll",
    "ncrypt.dll",    "rsaenh.dll",    "cryptnet.dll",  "cryptui.dll",
    "oleacc.dll",    "oledlg.dll",    "olepro32.dll",  "hlink.dll",
    "xmllite.dll",   "msxml3.dll",    "msxml6.dll",    "xinput1_3.dll",
    "xinput1_4.dll", "xinput9_1_0.dll", "vcomp.dll",   "vcomp100.dll",
    "vcomp110.dll",  "vcomp120.dll",  "atl.dll",       "atl80.dll",
    "atl90.dll",     "atl100.dll",    "atl110.dll",    "msvcr80.dll",
    "msvcr90.dll",   "msvcp80.dll",   "msvcp90.dll",   "msvcp60.dll",
    "msacm32.dll",   "msvfw32.dll",   "avifil32.dll",  "scrrun.dll",
    "jscript.dll",   "vbscript.dll",
};

#define DLL_COUNT (sizeof(PRIMORDIAL_DLLS) / sizeof(PRIMORDIAL_DLLS[0]))

_Static_assert(DLL_COUNT == 54,
               "the Tier 1 + Tier 2 guest DLL set is 54 modules");

static HMODULE g_handles[DLL_COUNT];

/* Handle of an already-loaded table entry, so the checks below cannot silently
 * resolve a DLL the load loop never loaded. */
static HMODULE loaded_handle(const char *dll) {
    unsigned int i;

    for (i = 0; i < DLL_COUNT; i++) {
        if (strcmp(PRIMORDIAL_DLLS[i], dll) == 0) {
            return g_handles[i];
        }
    }
    return NULL;
}

/* `GetProcAddress`, but a missing export is reported here rather than read as a
 * NULL pointer at the call site. `void *` on purpose: casting to the exact
 * function type is the caller's job. */
static void *need(const char *dll, const char *name) {
    HMODULE mod = loaded_handle(dll);
    void *proc = mod != NULL ? (void *)GetProcAddress(mod, name) : NULL;

    if (proc == NULL) {
        printf("  FAIL %s!%s: export not resolved\n", dll, name);
    }
    return proc;
}

/* One `PROCESSOR_POWER_INFORMATION` record is 24 bytes on x64; a real machine
 * answers one per core, so the buffer is sized for a full package. */
#define POWER_BUFFER_LEN 512
/* `ProcessorInformation` in the `POWER_INFORMATION_LEVEL` enum. */
#define POWER_LEVEL_PROCESSOR_INFORMATION 11
/* `NormalizationC` in the `NORM_FORM` enum. */
#define NORMAL_FORM_C 1

typedef BOOL(WINAPI *EnumProcessesFn)(DWORD *, DWORD, DWORD *);
typedef BOOL(WINAPI *GetProcessMemoryInfoFn)(HANDLE, PROCESS_MEMORY_COUNTERS *,
                                             DWORD);
typedef int(WINAPI *IsNormalizedStringFn)(int, LPCWSTR, int);
typedef int(WINAPI *NormalizeStringFn)(int, LPCWSTR, int, LPWSTR, int);
typedef LONG(WINAPI *CallNtPowerInformationFn)(int, PVOID, ULONG, PVOID, ULONG);
typedef HDEVINFO(WINAPI *SetupDiGetClassDevsWFn)(const GUID *, PCWSTR, HWND,
                                                 DWORD);
typedef BOOL(WINAPI *SetupDiDestroyDeviceInfoListFn)(HDEVINFO);
typedef int(__cdecl *AtoiFn)(const char *);
typedef int(__cdecl *OmpGetMaxThreadsFn)(void);
typedef DWORD(WINAPI *AcmGetVersionFn)(void);

/* `GdiplusStartupInput` as gdiplus.h declares it; the flat API takes the struct
 * by pointer, so its layout is the contract (24 bytes on x64). */
typedef struct {
    UINT32 GdiplusVersion;
    void *DebugEventCallback;
    BOOL SuppressBackgroundThread;
    BOOL SuppressExternalCodecs;
} GdiplusStartupInputLocal;

typedef LONG(WINAPI *GdiplusStartupFn)(ULONG_PTR *,
                                       GdiplusStartupInputLocal *, void *);
typedef LONG(WINAPI *GdiplusShutdownFn)(ULONG_PTR);

/* 10: psapi forwards both calls to the kernel32 K32* spellings. */
static int check_psapi(void) {
    EnumProcessesFn enum_processes;
    GetProcessMemoryInfoFn get_memory_info;
    PROCESS_MEMORY_COUNTERS counters;
    DWORD pids[16];
    DWORD needed = 0;
    DWORD count;

    printf("wine_primordial_dlls: psapi!EnumProcesses...\n");
    enum_processes = (EnumProcessesFn)need("psapi.dll", "EnumProcesses");
    if (enum_processes == NULL) {
        return 10;
    }
    if (!enum_processes(pids, (DWORD)sizeof(pids), &needed)) {
        printf("  FAILED\n");
        return 10;
    }
    count = needed / (DWORD)sizeof(pids[0]);
    if (count < 1) {
        printf("  FAILED (no PIDs, needed=%lu)\n", (unsigned long)needed);
        return 10;
    }
    printf("  ok (%lu pid(s))\n", (unsigned long)count);

    printf("wine_primordial_dlls: psapi!GetProcessMemoryInfo...\n");
    get_memory_info = (GetProcessMemoryInfoFn)need("psapi.dll",
                                                  "GetProcessMemoryInfo");
    if (get_memory_info == NULL) {
        return 11;
    }
    memset(&counters, 0, sizeof(counters));
    counters.cb = sizeof(counters);
    if (!get_memory_info(GetCurrentProcess(), &counters, sizeof(counters))) {
        printf("  FAILED\n");
        return 11;
    }
    printf("  ok (working set %lu KiB)\n",
           (unsigned long)(counters.WorkingSetSize / 1024));
    return 0;
}

/* 12–13: IDN normalisation is pure host arithmetic, so both directions of the
 * round-trip must agree. */
static int check_normaliz(void) {
    IsNormalizedStringFn is_normalized;
    NormalizeStringFn normalize;
    WCHAR buffer[16];
    int len;

    printf("wine_primordial_dlls: normaliz!IsNormalizedString...\n");
    is_normalized = (IsNormalizedStringFn)need("normaliz.dll",
                                               "IsNormalizedString");
    if (is_normalized == NULL) {
        return 12;
    }
    if (!is_normalized(NORMAL_FORM_C, L"hello", 5)) {
        printf("  FAILED\n");
        return 12;
    }
    printf("  ok\n");

    printf("wine_primordial_dlls: normaliz!NormalizeString...\n");
    normalize = (NormalizeStringFn)need("normaliz.dll", "NormalizeString");
    if (normalize == NULL) {
        return 13;
    }
    memset(buffer, 0, sizeof(buffer));
    len = normalize(NORMAL_FORM_C, L"hello", 5, buffer, 16);
    if (len != 5 || wcscmp(buffer, L"hello") != 0) {
        printf("  FAILED (len=%d)\n", len);
        return 13;
    }
    printf("  ok (len=%d)\n", len);
    return 0;
}

/* 14: a zeroed-then-partly-filled status answer, `STATUS_SUCCESS`. */
static int check_powrprof(void) {
    CallNtPowerInformationFn call_nt_power_information;
    BYTE buffer[POWER_BUFFER_LEN];
    LONG status;

    printf("wine_primordial_dlls: powrprof!CallNtPowerInformation(11)...\n");
    call_nt_power_information = (CallNtPowerInformationFn)need(
        "powrprof.dll", "CallNtPowerInformation");
    if (call_nt_power_information == NULL) {
        return 14;
    }
    memset(buffer, 0, sizeof(buffer));
    status = call_nt_power_information(POWER_LEVEL_PROCESSOR_INFORMATION, NULL,
                                       0, buffer, (ULONG)sizeof(buffer));
    if (status != 0) {
        printf("  FAILED (status=0x%08lx)\n", (unsigned long)status);
        return 14;
    }
    printf("  ok\n");
    return 0;
}

/* 15–16: the same device-list flow `setupapi_list` drives, exercised here only
 * because this DLL is part of the primordial set. */
static int check_setupapi(void) {
    SetupDiGetClassDevsWFn get_class_devs;
    SetupDiDestroyDeviceInfoListFn destroy_list;
    HDEVINFO dev_info_set;

    printf("wine_primordial_dlls: setupapi!SetupDiGetClassDevsW...\n");
    get_class_devs = (SetupDiGetClassDevsWFn)need("setupapi.dll",
                                                 "SetupDiGetClassDevsW");
    if (get_class_devs == NULL) {
        return 15;
    }
    /* A NULL class GUID needs DIGCF_ALLCLASSES (0x04). */
    dev_info_set = get_class_devs(NULL, NULL, NULL, 0x04);
    if (dev_info_set == INVALID_HANDLE_VALUE) {
        printf("  FAILED (err=%lu)\n", (unsigned long)GetLastError());
        return 15;
    }
    printf("  ok\n");

    printf("wine_primordial_dlls: setupapi!SetupDiDestroyDeviceInfoList...\n");
    destroy_list = (SetupDiDestroyDeviceInfoListFn)need(
        "setupapi.dll", "SetupDiDestroyDeviceInfoList");
    if (destroy_list == NULL) {
        return 16;
    }
    if (!destroy_list(dev_info_set)) {
        printf("  FAILED\n");
        return 16;
    }
    printf("  ok\n");
    return 0;
}

/* 17: a CRT export that must not need any host callback at all. */
static int check_msvcr90(void) {
    AtoiFn atoi_fn;
    int value;

    printf("wine_primordial_dlls: msvcr90!atoi(\"42\")...\n");
    atoi_fn = (AtoiFn)need("msvcr90.dll", "atoi");
    if (atoi_fn == NULL) {
        return 17;
    }
    value = atoi_fn("42");
    if (value != 42) {
        printf("  FAILED (value=%d)\n", value);
        return 17;
    }
    printf("  ok (value=%d)\n", value);
    return 0;
}

/* 18: vcomp answers a thread count without a parallel region. */
static int check_vcomp100(void) {
    OmpGetMaxThreadsFn get_max_threads;
    int threads;

    printf("wine_primordial_dlls: vcomp100!omp_get_max_threads...\n");
    get_max_threads = (OmpGetMaxThreadsFn)need("vcomp100.dll",
                                               "omp_get_max_threads");
    if (get_max_threads == NULL) {
        return 18;
    }
    threads = get_max_threads();
    if (threads < 1) {
        printf("  FAILED (threads=%d)\n", threads);
        return 18;
    }
    printf("  ok (threads=%d)\n", threads);
    return 0;
}

/* 19: the ACM version word is what a caller gates features on. */
static int check_msacm32(void) {
    AcmGetVersionFn get_version;
    DWORD version;

    printf("wine_primordial_dlls: msacm32!acmGetVersion...\n");
    get_version = (AcmGetVersionFn)need("msacm32.dll", "acmGetVersion");
    if (get_version == NULL) {
        return 19;
    }
    version = get_version();
    if (version == 0) {
        printf("  FAILED (version=0)\n");
        return 19;
    }
    printf("  ok (version=0x%08lx)\n", (unsigned long)version);
    return 0;
}

/* 20: xmllite is pulled in for its reader factory only; resolving the export
 * is the check — constructing a reader needs a stream this micro has none of. */
static int check_xmllite(void) {
    printf("wine_primordial_dlls: xmllite!CreateXmlReader...\n");
    if (need("xmllite.dll", "CreateXmlReader") == NULL) {
        return 20;
    }
    printf("  ok (resolved)\n");
    return 0;
}

/* 21: GDI+ has a real start/stop pair, so a half-initialised DLL is visible. */
static int check_gdiplus(void) {
    GdiplusStartupFn startup;
    GdiplusShutdownFn shutdown;
    GdiplusStartupInputLocal input;
    ULONG_PTR token = 0;
    LONG status;

    printf("wine_primordial_dlls: gdiplus!GdiplusStartup...\n");
    startup = (GdiplusStartupFn)need("gdiplus.dll", "GdiplusStartup");
    if (startup == NULL) {
        return 21;
    }
    memset(&input, 0, sizeof(input));
    input.GdiplusVersion = 1;
    status = startup(&token, &input, NULL);
    if (status != 0 || token == 0) {
        printf("  FAILED (status=%ld)\n", (long)status);
        return 21;
    }
    printf("  ok\n");

    printf("wine_primordial_dlls: gdiplus!GdiplusShutdown...\n");
    shutdown = (GdiplusShutdownFn)need("gdiplus.dll", "GdiplusShutdown");
    if (shutdown == NULL) {
        return 21;
    }
    status = shutdown(token);
    if (status != 0) {
        printf("  FAILED (status=%ld)\n", (long)status);
        return 21;
    }
    printf("  ok\n");
    return 0;
}

/* Reverse order: a DLL that is still referenced by a later one must outlive
 * it. */
static int unload_all(void) {
    unsigned int i;

    printf("wine_primordial_dlls: FreeLibrary x%u...\n", (unsigned)DLL_COUNT);
    for (i = DLL_COUNT; i-- > 0;) {
        if (g_handles[i] != NULL && !FreeLibrary(g_handles[i])) {
            printf("  FAILED %s\n", PRIMORDIAL_DLLS[i]);
            return 2;
        }
        g_handles[i] = NULL;
    }
    printf("  ok\n");
    return 0;
}

int main(void) {
    unsigned int i;
    int rc;

    printf("wine_primordial_dlls: LoadLibraryA x%u...\n", (unsigned)DLL_COUNT);
    for (i = 0; i < DLL_COUNT; i++) {
        HMODULE mod;

        /* Named *before* the load on purpose: a guest-side abort inside that
         * module's DllMain never returns to the FAIL line below, so the last
         * printed name is the frontier the load reached. */
        printf("  %s\n", PRIMORDIAL_DLLS[i]);
        mod = LoadLibraryA(PRIMORDIAL_DLLS[i]);

        if (mod == NULL) {
            printf("FAIL %s err=%lu\n", PRIMORDIAL_DLLS[i],
                   (unsigned long)GetLastError());
            return 1;
        }
        g_handles[i] = mod;
    }
    printf("  ok (%u module(s))\n", (unsigned)DLL_COUNT);

    rc = check_psapi();
    if (rc != 0) {
        return rc;
    }
    rc = check_normaliz();
    if (rc != 0) {
        return rc;
    }
    rc = check_powrprof();
    if (rc != 0) {
        return rc;
    }
    rc = check_setupapi();
    if (rc != 0) {
        return rc;
    }
    rc = check_msvcr90();
    if (rc != 0) {
        return rc;
    }
    rc = check_vcomp100();
    if (rc != 0) {
        return rc;
    }
    rc = check_msacm32();
    if (rc != 0) {
        return rc;
    }
    rc = check_xmllite();
    if (rc != 0) {
        return rc;
    }
    rc = check_gdiplus();
    if (rc != 0) {
        return rc;
    }

    rc = unload_all();
    if (rc != 0) {
        return rc;
    }

    printf("wine_primordial_dlls: done\n");
    return 0;
}
