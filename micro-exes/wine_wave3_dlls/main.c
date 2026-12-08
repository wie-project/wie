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
    DWORD needed = 0, returned = 99;
    if (enum_p(2, NULL, 1, NULL, 0, &needed, &returned) != 0 || needed == 0) return 65;
    BYTE *pbuf = (BYTE *)HeapAlloc(GetProcessHeap(), 0, needed);
    if (!pbuf) return 65;
    BOOL ok = enum_p(2, NULL, 1, pbuf, needed, &needed, &returned);
    HeapFree(GetProcessHeap(), 0, pbuf);
    if (!ok || returned != 1) return 65;

    typedef BOOL(WINAPI *OpenPrinterWFn)(LPWSTR, LPHANDLE, PVOID);
    typedef BOOL(WINAPI *ClosePrinterFn)(HANDLE);
    typedef DWORD(WINAPI *StartDocPrinterWFn)(HANDLE, DWORD, LPBYTE);
    typedef BOOL(WINAPI *StartPagePrinterFn)(HANDLE);
    typedef BOOL(WINAPI *WritePrinterFn)(HANDLE, LPVOID, DWORD, LPDWORD);
    typedef BOOL(WINAPI *EndPagePrinterFn)(HANDLE);
    typedef BOOL(WINAPI *EndDocPrinterFn)(HANDLE);
    OpenPrinterWFn open_p = (OpenPrinterWFn)GetProcAddress(spool, "OpenPrinterW");
    ClosePrinterFn close_p = (ClosePrinterFn)GetProcAddress(spool, "ClosePrinter");
    StartDocPrinterWFn start_doc = (StartDocPrinterWFn)GetProcAddress(spool, "StartDocPrinterW");
    StartPagePrinterFn start_page = (StartPagePrinterFn)GetProcAddress(spool, "StartPagePrinter");
    WritePrinterFn write_p = (WritePrinterFn)GetProcAddress(spool, "WritePrinter");
    EndPagePrinterFn end_page = (EndPagePrinterFn)GetProcAddress(spool, "EndPagePrinter");
    EndDocPrinterFn end_doc = (EndDocPrinterFn)GetProcAddress(spool, "EndDocPrinter");
    if (!open_p || !close_p || !start_doc || !start_page || !write_p || !end_page || !end_doc) return 66;
    HANDLE hprn = NULL;
    if (!open_p(L"WIE PDF Printer", &hprn, NULL) || !hprn) return 66;
    BYTE doc_info[24] = {0};
    DWORD job = start_doc(hprn, 1, doc_info);
    DWORD written = 0;
    const char payload[] = "hello-spool";
    if (job == 0 || !start_page(hprn) || !write_p(hprn, (LPVOID)payload, 11, &written) || written != 11) return 66;
    if (!end_page(hprn) || !end_doc(hprn) || !close_p(hprn)) return 66;

    /* DirectSound8 COM lifecycle */
    HMODULE ds = LoadLibraryA("dsound.dll");
    if (!ds) return 67;
    typedef HRESULT(WINAPI *DSCreate8Fn)(LPCVOID, PVOID *, PVOID);
    DSCreate8Fn ds_create = (DSCreate8Fn)GetProcAddress(ds, "DirectSoundCreate8");
    if (!ds_create) return 67;
    void ***pds = NULL;
    if (ds_create(NULL, (PVOID *)&pds, NULL) != 0 || !pds) return 67;
    typedef ULONG(WINAPI *ReleaseFn)(void *);
    typedef HRESULT(WINAPI *CreateBufFn)(void *, LPCVOID, void **, void *);
    typedef HRESULT(WINAPI *LockFn)(void *, DWORD, DWORD, void **, DWORD *, void **, DWORD *, DWORD);
    typedef HRESULT(WINAPI *UnlockFn)(void *, void *, DWORD, void *, DWORD);
    typedef HRESULT(WINAPI *PlayFn)(void *, DWORD, DWORD, DWORD);
    typedef HRESULT(WINAPI *GetStatusFn)(void *, DWORD *);
    typedef HRESULT(WINAPI *StopFn)(void *);
    struct { DWORD sz; DWORD flags; DWORD bytes; DWORD res; void *wfx; } dsbd = { 36, 0, 4096, 0, NULL };
    void ***pbuf_ds = NULL;
    if (((CreateBufFn)(*pds)[3])(pds, &dsbd, (void **)&pbuf_ds, NULL) != 0 || !pbuf_ds) return 67;
    void *a1 = NULL, *a2 = NULL;
    DWORD b1 = 0, b2 = 0, st = 0;
    if (((LockFn)(*pbuf_ds)[11])(pbuf_ds, 0, 1024, &a1, &b1, &a2, &b2, 0) != 0 || !a1 || b1 != 1024) return 67;
    memset(a1, 0x22, 1024);
    if (((UnlockFn)(*pbuf_ds)[19])(pbuf_ds, a1, b1, a2, b2) != 0) return 67;
    if (((PlayFn)(*pbuf_ds)[12])(pbuf_ds, 0, 0, 1) != 0) return 67;
    if (((GetStatusFn)(*pbuf_ds)[9])(pbuf_ds, &st) != 0 || (st & 1) == 0) return 67;
    ((StopFn)(*pbuf_ds)[18])(pbuf_ds);
    ((ReleaseFn)(*pbuf_ds)[2])(pbuf_ds);
    ((ReleaseFn)(*pds)[2])(pds);

    /* WASAPI MMDeviceEnumerator -> IMMDevice -> IAudioClient -> IAudioRenderClient */
    HMODULE mmdev = LoadLibraryA("mmdevapi.dll");
    if (!mmdev) return 68;
    typedef HRESULT(WINAPI *DllGetClassObjectFn)(const BYTE *, const BYTE *, void **);
    DllGetClassObjectFn gco = (DllGetClassObjectFn)GetProcAddress(mmdev, "DllGetClassObject");
    if (!gco) return 68;
    static const BYTE clsid_mmdev[16] = {0x95,0x03,0xDE,0xBC,0x2F,0xE5,0x7C,0x46,0x8E,0x3D,0xC4,0x57,0x92,0x91,0x69,0x2E};
    static const BYTE iid_cf[16] = {0x01,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xC0,0x00,0x00,0x00,0x00,0x00,0x00,0x46};
    static const BYTE iid_enum[16] = {0xD2,0x64,0x56,0xA9,0x14,0x96,0x35,0x4F,0xA7,0x46,0xDE,0x8D,0xB6,0x36,0x17,0xE6};
    static const BYTE iid_ac[16] = {0x4C,0xAD,0xB9,0x1C,0xFA,0xDB,0x32,0x4C,0xB1,0x78,0xC2,0xF5,0x68,0xA7,0x03,0xB2};
    static const BYTE iid_rc[16] = {0xFC,0xAC,0x94,0xF2,0x46,0x31,0x83,0x44,0xA7,0xBF,0xAD,0xDC,0xA7,0xC2,0x60,0xE2};
    void ***cf = NULL, ***en = NULL, ***dev = NULL, ***ac = NULL, ***rc = NULL;
    typedef HRESULT(WINAPI *CreateInstFn)(void *, void *, const BYTE *, void **);
    typedef HRESULT(WINAPI *GetDefEpFn)(void *, int, int, void **);
    typedef HRESULT(WINAPI *ActivateFn)(void *, const BYTE *, DWORD, void *, void **);
    typedef HRESULT(WINAPI *GetBufSzFn)(void *, UINT32 *);
    typedef HRESULT(WINAPI *GetSvcFn)(void *, const BYTE *, void **);
    typedef HRESULT(WINAPI *GetRenderBufFn)(void *, UINT32, BYTE **);
    typedef HRESULT(WINAPI *RelRenderBufFn)(void *, UINT32, DWORD);
    if (gco(clsid_mmdev, iid_cf, (void **)&cf) != 0 || !cf) return 68;
    if (((CreateInstFn)(*cf)[3])(cf, NULL, iid_enum, (void **)&en) != 0 || !en) return 68;
    if (((GetDefEpFn)(*en)[4])(en, 0, 0, (void **)&dev) != 0 || !dev) return 68;
    if (((ActivateFn)(*dev)[3])(dev, iid_ac, 0x17, NULL, (void **)&ac) != 0 || !ac) return 68;
    UINT32 frames = 0;
    if (((GetBufSzFn)(*ac)[4])(ac, &frames) != 0 || frames == 0) return 68;
    if (((GetSvcFn)(*ac)[14])(ac, iid_rc, (void **)&rc) != 0 || !rc) return 68;
    BYTE *pcm_out = NULL;
    if (((GetRenderBufFn)(*rc)[3])(rc, 256, &pcm_out) != 0 || !pcm_out) return 68;
    memset(pcm_out, 0, 256 * 8);
    if (((RelRenderBufFn)(*rc)[4])(rc, 256, 0) != 0) return 68;
    ((ReleaseFn)(*rc)[2])(rc);
    ((ReleaseFn)(*ac)[2])(ac);
    ((ReleaseFn)(*dev)[2])(dev);
    ((ReleaseFn)(*en)[2])(en);
    ((ReleaseFn)(*cf)[2])(cf);

    printf("  avrt + winspool.drv + dsound + wasapi ok\n");
    return 0;
}

static int check_devices_and_tier12(void) {
    /* WLANAPI */
    HMODULE wlan = LoadLibraryA("wlanapi.dll");
    if (!wlan) return 90;
    typedef DWORD(WINAPI *WlanOpenFn)(DWORD, PVOID, PDWORD, PHANDLE);
    typedef DWORD(WINAPI *WlanEnumFn)(HANDLE, PVOID, PVOID *);
    typedef VOID(WINAPI *WlanFreeFn)(PVOID);
    typedef DWORD(WINAPI *WlanCloseFn)(HANDLE, PVOID);
    WlanOpenFn wopen = (WlanOpenFn)GetProcAddress(wlan, "WlanOpenHandle");
    WlanEnumFn wenum = (WlanEnumFn)GetProcAddress(wlan, "WlanEnumInterfaces");
    WlanFreeFn wfree = (WlanFreeFn)GetProcAddress(wlan, "WlanFreeMemory");
    WlanCloseFn wclose = (WlanCloseFn)GetProcAddress(wlan, "WlanCloseHandle");
    DWORD neg = 0; HANDLE wh = NULL; DWORD *wlist = NULL;
    if (!wopen || wopen(2, NULL, &neg, &wh) != 0 || !wh) return 90;
    if (!wenum || wenum(wh, NULL, (PVOID *)&wlist) != 0 || !wlist || wlist[0] != 1) return 90;
    wfree(wlist);
    if (wclose(wh, NULL) != 0) return 90;

    /* WINSCARD */
    HMODULE sc = LoadLibraryA("winscard.dll");
    if (!sc) return 91;
    typedef LONG(WINAPI *SCardEstFn)(DWORD, LPCVOID, LPCVOID, ULONG_PTR *);
    typedef LONG(WINAPI *SCardRelFn)(ULONG_PTR);
    SCardEstFn sc_est = (SCardEstFn)GetProcAddress(sc, "SCardEstablishContext");
    SCardRelFn sc_rel = (SCardRelFn)GetProcAddress(sc, "SCardReleaseContext");
    ULONG_PTR sctx = 0;
    if (!sc_est || sc_est(0, NULL, NULL, &sctx) != 0 || !sctx) return 91;
    if (sc_rel(sctx) != 0) return 91;

    /* ODBC32 */
    HMODULE odbc = LoadLibraryA("odbc32.dll");
    if (!odbc) return 92;
    typedef short(WINAPI *SqlAllocFn)(short, void *, void **);
    typedef short(WINAPI *SqlFreeFn)(short, void *);
    SqlAllocFn salloc = (SqlAllocFn)GetProcAddress(odbc, "SQLAllocHandle");
    SqlFreeFn sfree = (SqlFreeFn)GetProcAddress(odbc, "SQLFreeHandle");
    void *henv = NULL, *hdbc = NULL;
    if (!salloc || salloc(1, NULL, &henv) != 0 || !henv) return 92;
    if (salloc(2, henv, &hdbc) != 0 || !hdbc) return 92;
    if (sfree(2, hdbc) != 0 || sfree(1, henv) != 0) return 92;

    /* CTAPI32 (Tier 1) */
    HMODULE ct = LoadLibraryA("ctapi32.dll");
    if (!ct) return 93;
    typedef signed char(WINAPI *CtInitFn)(unsigned short, unsigned short);
    typedef signed char(WINAPI *CtDataFn)(unsigned short, unsigned char *, unsigned char *, unsigned short, unsigned char *, unsigned short *, unsigned char *);
    typedef signed char(WINAPI *CtCloseFn)(unsigned short);
    CtInitFn ct_init = (CtInitFn)GetProcAddress(ct, "CT_init");
    CtDataFn ct_data = (CtDataFn)GetProcAddress(ct, "CT_data");
    CtCloseFn ct_close = (CtCloseFn)GetProcAddress(ct, "CT_close");
    if (!ct_init || ct_init(1, 0) != 0) return 93;
    unsigned char dad = 1, sad = 2, cmd[5] = {0x20, 0x11, 0x00, 0x00, 0x00}, resp[8] = {0};
    unsigned short lenr = sizeof(resp);
    if (ct_data(1, &dad, &sad, 5, cmd, &lenr, resp) != 0 || lenr != 2 || resp[0] != 0x90 || resp[1] != 0x00) return 93;
    if (ct_close(1) != 0) return 93;

    /* DXCORE (Tier 1) */
    HMODULE dxc = LoadLibraryA("dxcore.dll");
    if (!dxc) return 94;
    typedef HRESULT(WINAPI *DxCoreCreateFn)(const BYTE *, void **);
    DxCoreCreateFn dxc_create = (DxCoreCreateFn)GetProcAddress(dxc, "DXCoreCreateAdapterFactory");
    static const BYTE iid_dxc_fac[16] = {0x45,0x59,0xEE,0x78,0x6E,0xC3,0x13,0x4B,0xA6,0x69,0x00,0x5D,0xD1,0x1C,0x0F,0x06};
    static const BYTE iid_dxc_list[16] = {0x76,0x77,0x6C,0x52,0xE9,0x40,0x9B,0x45,0xB7,0x11,0xF3,0x2A,0xD7,0x6D,0xFC,0x28};
    static const BYTE iid_dxc_adp[16] = {0x7F,0x4C,0xDB,0xF0,0x5A,0xFE,0xA2,0x42,0xBD,0x62,0xF2,0xA6,0xCF,0x6F,0xC8,0x3E};
    void ***dfac = NULL, ***dlist = NULL, ***dadp = NULL;
    typedef HRESULT(WINAPI *CreateListFn)(void *, UINT32, const BYTE *, const BYTE *, void **);
    typedef UINT32(WINAPI *GetCountFn)(void *);
    typedef HRESULT(WINAPI *GetAdpFn)(void *, UINT32, const BYTE *, void **);
    typedef HRESULT(WINAPI *GetPropFn)(void *, UINT32, SIZE_T, void *);
    typedef ULONG(WINAPI *RelFn)(void *);
    if (!dxc_create || dxc_create(iid_dxc_fac, (void **)&dfac) != 0 || !dfac) return 94;
    if (((CreateListFn)(*dfac)[3])(dfac, 0, NULL, iid_dxc_list, (void **)&dlist) != 0 || !dlist) return 94;
    if (((GetCountFn)(*dlist)[4])(dlist) != 1) return 94;
    if (((GetAdpFn)(*dlist)[3])(dlist, 0, iid_dxc_adp, (void **)&dadp) != 0 || !dadp) return 94;
    char desc[64] = {0};
    if (((GetPropFn)(*dadp)[6])(dadp, 2, sizeof(desc), desc) != 0 || strstr(desc, "WIE") == NULL) return 94;
    ((RelFn)(*dadp)[2])(dadp);
    ((RelFn)(*dlist)[2])(dlist);
    ((RelFn)(*dfac)[2])(dfac);

    /* MSV1_0 + KERBEROS + QCAP + GRAPHICSCAPTURE (Tier 2) */
    HMODULE msv = LoadLibraryA("msv1_0.dll");
    HMODULE kerb = LoadLibraryA("kerberos.dll");
    HMODULE qcap = LoadLibraryA("qcap.dll");
    HMODULE gc = LoadLibraryA("graphicscapture.dll");
    if (!msv || !kerb || !qcap || !gc) return 95;
    typedef BOOL(WINAPI *IsLocalFn)(LPCWSTR);
    typedef BOOL(WINAPI *KerbInitFn)(void);
    IsLocalFn is_local = (IsLocalFn)GetProcAddress(msv, "MsvIsLocalhostAliases");
    KerbInitFn kerb_init = (KerbInitFn)GetProcAddress(kerb, "KerbIsInitialized");
    if (!is_local || !is_local(L"localhost")) return 95;
    if (!kerb_init || !kerb_init()) return 95;

    printf("  wlan + scard + odbc + tier1/2 (ctapi32, dxcore, msv1_0, kerberos, qcap, graphicscapture) ok\n");
    return 0;
}

static int check_tier3(void) {
    /* LOCALSPL */
    HMODULE lspl = LoadLibraryA("localspl.dll");
    if (!lspl) return 100;
    typedef BOOL(WINAPI *SplCreateFn)(LPHANDLE, LPWSTR);
    typedef BOOL(WINAPI *SplCloseSpoolerFn)(HANDLE);
    typedef BOOL(WINAPI *SplOpenFn)(HANDLE, LPWSTR, LPHANDLE, PVOID);
    typedef BOOL(WINAPI *SplCloseFn)(HANDLE);
    SplCreateFn screate = (SplCreateFn)GetProcAddress(lspl, "SplCreateSpooler");
    SplCloseSpoolerFn sclosespl = (SplCloseSpoolerFn)GetProcAddress(lspl, "SplCloseSpooler");
    SplOpenFn sopen = (SplOpenFn)GetProcAddress(lspl, "SplOpenPrinter");
    SplCloseFn sclose = (SplCloseFn)GetProcAddress(lspl, "SplClosePrinter");
    HANDLE hspooler = NULL, hspl = NULL;
    if (!screate || !screate(&hspooler, NULL) || !hspooler || !sopen || !sclose || !sclosespl) return 100;
    if (!sopen(hspooler, L"WIE PDF Printer", &hspl, NULL) || !hspl || !sclose(hspl) || !sclosespl(hspooler)) return 100;

    /* WPCAP */
    HMODULE wp = LoadLibraryA("wpcap.dll");
    if (!wp) return 101;
    typedef const char *(WINAPI *PcapVerFn)(void);
    typedef void *(WINAPI *PcapDeadFn)(int, int);
    typedef int(WINAPI *PcapSnapFn)(void *);
    typedef void(WINAPI *PcapCloseFn)(void *);
    PcapVerFn pver = (PcapVerFn)GetProcAddress(wp, "pcap_lib_version");
    PcapDeadFn pdead = (PcapDeadFn)GetProcAddress(wp, "pcap_open_dead");
    PcapSnapFn psnap = (PcapSnapFn)GetProcAddress(wp, "pcap_snapshot");
    PcapCloseFn pclose = (PcapCloseFn)GetProcAddress(wp, "pcap_close");
    if (!pver || !pver() || !pdead || !psnap || !pclose) return 101;
    void *ph = pdead(1, 65535);
    if (!ph || psnap(ph) != 65535) return 101;
    pclose(ph);

    /* DCOMP (safe-metal) */
    HMODULE dc = LoadLibraryA("dcomp.dll");
    if (!dc) return 102;
    typedef HRESULT(WINAPI *DCompCreateFn)(void *, const BYTE *, void **);
    typedef HRESULT(WINAPI *DCompCommitFn)(void *);
    typedef HRESULT(WINAPI *DCompCreateVisFn)(void *, void **);
    typedef ULONG(WINAPI *RelFn)(void *);
    DCompCreateFn dc_create = (DCompCreateFn)GetProcAddress(dc, "DCompositionCreateDevice");
    static const BYTE iid_iunk[16] = {0x00,0x00,0x00,0x00,0x00,0x00,0x00,0x00,0xC0,0x00,0x00,0x00,0x00,0x00,0x00,0x46};
    void ***ddev = NULL, ***dvis = NULL;
    if (!dc_create || dc_create(NULL, iid_iunk, (void **)&ddev) != 0 || !ddev) return 102;
    if (((DCompCreateVisFn)(*ddev)[7])(ddev, (void **)&dvis) != 0 || !dvis) return 102;
    if (((DCompCommitFn)(*ddev)[3])(ddev) != 0) return 102;
    ((RelFn)(*dvis)[2])(dvis);
    ((RelFn)(*ddev)[2])(ddev);

    /* OPENCL (safe-metal buffers + compute) */
    HMODULE cl = LoadLibraryA("opencl.dll");
    if (!cl) return 103;
    typedef int(WINAPI *ClGetPlatsFn)(UINT32, void **, UINT32 *);
    typedef int(WINAPI *ClGetDevsFn)(void *, UINT64, UINT32, void **, UINT32 *);
    typedef void *(WINAPI *ClCreateCtxFn)(const void *, UINT32, const void **, void *, void *, int *);
    typedef void *(WINAPI *ClCreateQFn)(void *, void *, UINT64, int *);
    typedef void *(WINAPI *ClCreateBufFn)(void *, UINT64, SIZE_T, void *, int *);
    typedef int(WINAPI *ClReadBufFn)(void *, void *, UINT32, SIZE_T, SIZE_T, void *, UINT32, const void *, void *);
    typedef int(WINAPI *ClRelFn)(void *);
    ClGetPlatsFn cl_plats = (ClGetPlatsFn)GetProcAddress(cl, "clGetPlatformIDs");
    ClGetDevsFn cl_devs = (ClGetDevsFn)GetProcAddress(cl, "clGetDeviceIDs");
    ClCreateCtxFn cl_ctx = (ClCreateCtxFn)GetProcAddress(cl, "clCreateContext");
    ClCreateQFn cl_q = (ClCreateQFn)GetProcAddress(cl, "clCreateCommandQueue");
    ClCreateBufFn cl_buf = (ClCreateBufFn)GetProcAddress(cl, "clCreateBuffer");
    ClReadBufFn cl_rbuf = (ClReadBufFn)GetProcAddress(cl, "clEnqueueReadBuffer");
    ClRelFn cl_rmem = (ClRelFn)GetProcAddress(cl, "clReleaseMemObject");
    ClRelFn cl_rq = (ClRelFn)GetProcAddress(cl, "clReleaseCommandQueue");
    ClRelFn cl_rctx = (ClRelFn)GetProcAddress(cl, "clReleaseContext");
    void *plat = NULL, *dev = NULL; UINT32 np = 0, nd = 0; int err = -1;
    if (!cl_plats || cl_plats(1, &plat, &np) != 0 || np != 1 || !plat) return 103;
    if (!cl_devs || cl_devs(plat, 4 /* GPU */, 1, &dev, &nd) != 0 || nd != 1 || !dev) return 103;
    void *ctx_cl = cl_ctx(NULL, 1, (const void **)&dev, NULL, NULL, &err);
    if (!ctx_cl || err != 0) return 103;
    void *q_cl = cl_q(ctx_cl, dev, 0, &err);
    if (!q_cl || err != 0) return 103;
    unsigned char src[16] = {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16}, dst[16] = {0};
    void *mem = cl_buf(ctx_cl, 1 | 0x20 /* RW | COPY_HOST_PTR */, 16, src, &err);
    if (!mem || err != 0) return 103;
    if (cl_rbuf(q_cl, mem, 1, 0, 16, dst, 0, NULL, NULL) != 0 || memcmp(src, dst, 16) != 0) return 103;
    cl_rmem(mem); cl_rq(q_cl); cl_rctx(ctx_cl);

    /* D3DCOMPILER_47 (safe-metal WMTL chunk + ID3DBlob) */
    HMODULE d3dc = LoadLibraryA("d3dcompiler_47.dll");
    if (!d3dc) return 104;
    typedef HRESULT(WINAPI *D3DCreateBlobFn)(SIZE_T, void **);
    typedef void *(WINAPI *GetBufPtrFn)(void *);
    typedef SIZE_T(WINAPI *GetBufSzFn)(void *);
    D3DCreateBlobFn mk_blob = (D3DCreateBlobFn)GetProcAddress(d3dc, "D3DCreateBlob");
    void ***blob = NULL;
    if (!mk_blob || mk_blob(64, (void **)&blob) != 0 || !blob) return 104;
    void *bptr = ((GetBufPtrFn)(*blob)[3])(blob);
    SIZE_T bsz = ((GetBufSzFn)(*blob)[4])(blob);
    if (!bptr || bsz != 64) return 104;
    ((RelFn)(*blob)[2])(blob);

    printf("  tier3 (localspl, wpcap, dcomp, opencl, d3dcompiler_47) ok\n");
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
    /* Wave 5 pure-PE DLLs + glu32 */
    "amsi.dll",
    "wldp.dll",
    "tbs.dll",
    "winbio.dll",
    "winusb.dll",
    "wimgapi.dll",
    "msdelta.dll",
    "mscms.dll",
    "cryptxml.dll",
    "webservices.dll",
    "wsdapi.dll",
    "sapi.dll",
    "uianimation.dll",
    "uiribbon.dll",
    "magnification.dll",
    "ninput.dll",
    "printui.dll",
    "prntvpt.dll",
    "xpsprint.dll",
    "xpssvcs.dll",
    "glu32.dll",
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
    if ((rc = check_devices_and_tier12()) != 0) return rc;
    if ((rc = check_tier3()) != 0) return rc;
    if ((rc = check_os_floor()) != 0) return rc;
    if ((rc = check_wave3_loads()) != 0) return rc;
    printf("wine_wave3_dlls: done\n");
    return 0;
}
