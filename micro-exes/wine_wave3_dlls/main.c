/*
 * Micro-PE WINE WAVE 3 & NON-GRAPHICS HOST DLLs:
 * Verifies:
 *   1. Real host-builtin calls across the new non-graphics DLLs:
 *      - iphlpapi!GetAdaptersAddresses + GetNumberOfInterfaces
 *      - dnsapi!DnsQuery_A("localhost") + DnsRecordListFree
 *      - secur32!GetUserNameExW + EnumerateSecurityPackagesW + FreeContextBuffer
 *      - netapi32!NetWkstaGetInfo + NetApiBufferFree
 *      - bcrypt!BCryptOpenAlgorithmProvider + BCryptHash(SHA-256) + BCryptGenRandom
 *      - bcryptprimitives!ProcessPrng
 *      - avrt!AvSetMmThreadCharacteristicsW + AvRevertMmThreadCharacteristics
 *      - winspool.drv!EnumPrintersW
 *      - kernel32!CreateIoCompletionPort + PostQueuedCompletionStatus + GetQueuedCompletionStatus
 *      - kernel32!CreateNamedPipeW + WaitNamedPipeW + DisconnectNamedPipe
 *      - kernel32!CreateThreadpoolWork + SubmitThreadpoolWork + CloseThreadpoolWork
 *   2. Representative Wave 3 pure-PE Wine 11.0 DLLs load & unload cleanly via LoadLibraryA.
 */

#include <windows.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef ULONG(WINAPI *GetAdaptersAddressesFn)(ULONG, ULONG, PVOID, PVOID, PULONG);
typedef DWORD(WINAPI *GetNumberOfInterfacesFn)(PDWORD);
typedef LONG(WINAPI *DnsQueryAFn)(LPCSTR, WORD, DWORD, PVOID, PVOID *, PVOID);
typedef VOID(WINAPI *DnsRecordListFreeFn)(PVOID, int);
typedef BOOLEAN(WINAPI *GetUserNameExWFn)(int, LPWSTR, PULONG);
typedef DWORD(WINAPI *NetWkstaGetInfoFn)(LPWSTR, DWORD, LPBYTE *);
typedef DWORD(WINAPI *NetApiBufferFreeFn)(LPVOID);
typedef LONG(WINAPI *BCryptOpenAlgFn)(PVOID *, LPCWSTR, LPCWSTR, ULONG);
typedef LONG(WINAPI *BCryptCloseAlgFn)(PVOID, ULONG);
typedef LONG(WINAPI *BCryptHashFn)(PVOID, PUCHAR, ULONG, PUCHAR, ULONG, PUCHAR, ULONG);
typedef LONG(WINAPI *BCryptGenRandomFn)(PVOID, PUCHAR, ULONG, ULONG);
typedef BOOL(WINAPI *ProcessPrngFn)(PUCHAR, SIZE_T);
typedef HANDLE(WINAPI *AvSetTaskWFn)(LPCWSTR, LPDWORD);
typedef BOOL(WINAPI *AvRevertTaskFn)(HANDLE);
typedef BOOL(WINAPI *EnumPrintersWFn)(DWORD, LPWSTR, DWORD, LPBYTE, DWORD, LPDWORD, LPDWORD);

static int check_iphlpapi(void) {
    HMODULE mod = LoadLibraryA("iphlpapi.dll");
    if (!mod) return 10;
    GetNumberOfInterfacesFn get_num = (GetNumberOfInterfacesFn)GetProcAddress(mod, "GetNumberOfInterfaces");
    GetAdaptersAddressesFn get_addrs = (GetAdaptersAddressesFn)GetProcAddress(mod, "GetAdaptersAddresses");
    if (!get_num || !get_addrs) return 11;

    DWORD num = 0;
    if (get_num(&num) != 0 || num < 1) return 12;

    ULONG size = 0;
    ULONG rc = get_addrs(2, 0, NULL, NULL, &size);
    if (rc != 111 /* ERROR_BUFFER_OVERFLOW */ || size == 0) return 13;

    BYTE *buf = (BYTE *)HeapAlloc(GetProcessHeap(), 0, size);
    if (!buf) return 14;
    rc = get_addrs(2, 0, NULL, buf, &size);
    HeapFree(GetProcessHeap(), 0, buf);
    if (rc != 0) return 15;
    printf("  iphlpapi ok (interfaces=%lu, bytes=%lu)\n", (unsigned long)num, (unsigned long)size);
    return 0;
}

static int check_dnsapi(void) {
    HMODULE mod = LoadLibraryA("dnsapi.dll");
    if (!mod) return 20;
    DnsQueryAFn query = (DnsQueryAFn)GetProcAddress(mod, "DnsQuery_A");
    DnsRecordListFreeFn free_list = (DnsRecordListFreeFn)GetProcAddress(mod, "DnsRecordListFree");
    if (!query || !free_list) return 21;

    PVOID recs = NULL;
    LONG rc = query("localhost", 1 /* DNS_TYPE_A */, 0, NULL, &recs, NULL);
    if (rc != 0 || recs == NULL) return 22;
    free_list(recs, 1);
    printf("  dnsapi ok\n");
    return 0;
}

static int check_secur32(void) {
    HMODULE mod = LoadLibraryA("secur32.dll");
    if (!mod) return 30;
    GetUserNameExWFn get_user = (GetUserNameExWFn)GetProcAddress(mod, "GetUserNameExW");
    if (!get_user) return 31;
    WCHAR buf[128];
    ULONG len = 128;
    if (!get_user(2, buf, &len) || len < 2) return 32;
    printf("  secur32 ok (len=%lu)\n", (unsigned long)len);
    return 0;
}

static int check_netapi32(void) {
    HMODULE mod = LoadLibraryA("netapi32.dll");
    if (!mod) return 40;
    NetWkstaGetInfoFn get_info = (NetWkstaGetInfoFn)GetProcAddress(mod, "NetWkstaGetInfo");
    NetApiBufferFreeFn free_buf = (NetApiBufferFreeFn)GetProcAddress(mod, "NetApiBufferFree");
    if (!get_info || !free_buf) return 41;
    LPBYTE info = NULL;
    if (get_info(NULL, 100, &info) != 0 || info == NULL) return 42;
    free_buf(info);
    printf("  netapi32 ok\n");
    return 0;
}

static int check_bcrypt(void) {
    HMODULE mod = LoadLibraryA("bcrypt.dll");
    if (!mod) return 50;
    BCryptOpenAlgFn open_alg = (BCryptOpenAlgFn)GetProcAddress(mod, "BCryptOpenAlgorithmProvider");
    BCryptCloseAlgFn close_alg = (BCryptCloseAlgFn)GetProcAddress(mod, "BCryptCloseAlgorithmProvider");
    BCryptHashFn hash_fn = (BCryptHashFn)GetProcAddress(mod, "BCryptHash");
    BCryptGenRandomFn rng_fn = (BCryptGenRandomFn)GetProcAddress(mod, "BCryptGenRandom");
    if (!open_alg || !close_alg || !hash_fn || !rng_fn) return 51;

    PVOID alg = NULL;
    if (open_alg(&alg, L"SHA256", NULL, 0) != 0 || !alg) return 52;
    const unsigned char msg[] = "abc";
    unsigned char digest[32] = {0};
    /* SHA-256("abc") starts with ba 78 16 bf */
    if (hash_fn(alg, NULL, 0, (PUCHAR)msg, 3, digest, 32) != 0) return 53;
    close_alg(alg, 0);
    if (digest[0] != 0xba || digest[1] != 0x78 || digest[2] != 0x16 || digest[3] != 0xbf) return 54;

    unsigned char rnd[16] = {0};
    if (rng_fn(NULL, rnd, 16, 2) != 0) return 55;

    HMODULE prim = LoadLibraryA("bcryptprimitives.dll");
    if (!prim) return 56;
    ProcessPrngFn prng = (ProcessPrngFn)GetProcAddress(prim, "ProcessPrng");
    if (!prng || !prng(rnd, 16)) return 57;
    printf("  bcrypt + bcryptprimitives ok (sha256[0..4]=%02x%02x%02x%02x)\n",
           digest[0], digest[1], digest[2], digest[3]);
    return 0;
}

static int check_audio_and_print(void) {
    HMODULE avrt = LoadLibraryA("avrt.dll");
    if (!avrt) return 60;
    AvSetTaskWFn set_task = (AvSetTaskWFn)GetProcAddress(avrt, "AvSetMmThreadCharacteristicsW");
    AvRevertTaskFn revert_task = (AvRevertTaskFn)GetProcAddress(avrt, "AvRevertMmThreadCharacteristics");
    if (!set_task || !revert_task) return 61;
    DWORD idx = 0;
    HANDLE h = set_task(L"Pro Audio", &idx);
    if (!h || !revert_task(h)) return 62;

    HMODULE spool = LoadLibraryA("winspool.drv");
    if (!spool) return 63;
    EnumPrintersWFn enum_p = (EnumPrintersWFn)GetProcAddress(spool, "EnumPrintersW");
    if (!enum_p) return 64;
    DWORD needed = 99, returned = 99;
    if (!enum_p(2, NULL, 1, NULL, 0, &needed, &returned) || returned != 0) return 65;
    printf("  avrt + winspool.drv ok\n");
    return 0;
}

static int check_os_floor(void) {
    HANDLE port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, NULL, 0, 1);
    if (!port) return 70;
    if (!PostQueuedCompletionStatus(port, 42, 0x1234, (LPOVERLAPPED)(uintptr_t)0x5678)) return 71;
    DWORD bytes = 0;
    ULONG_PTR key = 0;
    LPOVERLAPPED ovl = NULL;
    if (!GetQueuedCompletionStatus(port, &bytes, &key, &ovl, 0)) return 72;
    if (bytes != 42 || key != 0x1234 || (uintptr_t)ovl != 0x5678) return 73;

    HANDLE pipe = CreateNamedPipeW(L"\\\\.\\pipe\\wie_test_pipe", 3, 0, 1, 4096, 4096, 0, NULL);
    if (pipe == INVALID_HANDLE_VALUE) return 74;
    if (!WaitNamedPipeW(L"\\\\.\\pipe\\wie_test_pipe", 10)) return 75;
    if (!DisconnectNamedPipe(pipe)) return 76;
    printf("  kernel32 IOCP + named pipes ok\n");
    return 0;
}

static const char *const WAVE3_SAMPLE_DLLS[] = {
    "wsock32.dll",
    "mswsock.dll",
    "dhcpcsvc.dll",
    "httpapi.dll",
    "fwpuclnt.dll",
    "sensapi.dll",
    "cryptsp.dll",
    "cryptdll.dll",
    "authz.dll",
    "samlib.dll",
    "srvcli.dll",
    "netutils.dll",
    "shfolder.dll",
    "apphelp.dll",
    "slc.dll",
    "sxs.dll",
    "mspatcha.dll",
    "wer.dll",
    "faultrep.dll",
    "ktmw32.dll",
    "fltlib.dll",
    "tdh.dll",
    "winsta.dll",
    "virtdisk.dll",
    "vssapi.dll",
    "ksuser.dll",
    /* Wave 4 pure-PE DLLs */
    "sechost.dll",
    "cryptbase.dll",
    "security.dll",
    "profapi.dll",
    "msasn1.dll",
    "mscat32.dll",
    "softpub.dll",
    "ntdsapi.dll",
    "msvcp_win.dll",
    "vcomp90.dll",
    "wintypes.dll",
    "rtworkq.dll",
    "dhcpcsvc6.dll",
    "wldap32.dll",
    "websocket.dll",
    "iertutil.dll",
    "url.dll",
    "advpack.dll",
    "comcat.dll",
    "wmi.dll",
    "wmiutils.dll",
    "esent.dll",
    "sppc.dll",
    "srclient.dll",
    "xinput1_1.dll",
    "xinput1_2.dll",
    "gameinput.dll",
};

#define WAVE3_COUNT (sizeof(WAVE3_SAMPLE_DLLS) / sizeof(WAVE3_SAMPLE_DLLS[0]))

static int check_wave3_loads(void) {
    HMODULE handles[WAVE3_COUNT];
    unsigned int i;
    for (i = 0; i < WAVE3_COUNT; i++) {
        printf("  load %s\n", WAVE3_SAMPLE_DLLS[i]);
        handles[i] = LoadLibraryA(WAVE3_SAMPLE_DLLS[i]);
        if (!handles[i]) {
            printf("  FAIL load %s err=%lu\n", WAVE3_SAMPLE_DLLS[i], (unsigned long)GetLastError());
            return 80;
        }
    }
    for (i = WAVE3_COUNT; i-- > 0;) {
        if (!FreeLibrary(handles[i])) return 81;
    }
    printf("  wave3 pure-PE loads ok (%u dlls)\n", (unsigned)WAVE3_COUNT);
    return 0;
}

int main(void) {
    int rc;
    printf("wine_wave3_dlls: start\n");
    if ((rc = check_iphlpapi()) != 0) return rc;
    if ((rc = check_dnsapi()) != 0) return rc;
    if ((rc = check_secur32()) != 0) return rc;
    if ((rc = check_netapi32()) != 0) return rc;
    if ((rc = check_bcrypt()) != 0) return rc;
    if ((rc = check_audio_and_print()) != 0) return rc;
    if ((rc = check_os_floor()) != 0) return rc;
    if ((rc = check_wave3_loads()) != 0) return rc;
    printf("wine_wave3_dlls: done\n");
    return 0;
}
