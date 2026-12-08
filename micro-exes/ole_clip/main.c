/*
 * Micro-PE OLE clipboard, real Windows semantics: put CF_TEXT on the Win32
 * clipboard, read it back through the IDataObject OleGetClipboard hands out,
 * then flush and tear down.
 *
 * CRT-linked console program (printf). Every COM object touched here is made by
 * the guest-side ole32 — the micro writes no vtable of its own, it only calls
 * through the ones ole32 hands back. Exit codes:
 *   0  — ok
 *   1  — CoInitialize failed
 *   2  — OleInitialize failed
 *   3  — OleSetClipboard(NULL) clear failed
 *   4  — OpenClipboard failed
 *   5  — GlobalAlloc failed
 *   6  — EmptyClipboard failed
 *   7  — SetClipboardData(CF_TEXT) failed
 *   8  — OleGetClipboard failed / returned NULL
 *   9  — QueryInterface(IID_IDataObject) failed / returned NULL
 *  10  — AddRef/Release refcount outside the Windows rules
 *  11  — GetData(CF_TEXT) failed
 *  12  — GlobalLock of the returned handle failed
 *  13  — GetData payload was not "hello ole"
 *  14  — OleFlushClipboard failed
 */

#include <windows.h>
#include <objbase.h>
#include <oleidl.h>
#include <stdio.h>
#include <string.h>

/* IID_IDataObject normally comes from -luuid; the build links only -lole32,
 * so declare the GUID locally. It is the real one: ole32 only answers
 * QueryInterface for the interface the object actually implements. */
static const GUID IID_IDataObject_local = {0x0000010E, 0x0000, 0x0000,
                                           {0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46}};

int main(void)
{
    HRESULT hr;
    IDataObject *p = NULL;
    IDataObject *q = NULL;
    FORMATETC fmt;
    STGMEDIUM stg;
    HGLOBAL hMem;
    char payload[] = "hello ole";
    char *locked;
    ULONG ref;

    printf("ole_clip: CoInitialize...\n");
    hr = CoInitialize(NULL);
    if (hr != S_OK && hr != S_FALSE) {
        printf("  FAILED (0x%08lx)\n", (unsigned long)hr);
        return 1;
    }
    printf("  ok\n");

    printf("ole_clip: OleInitialize...\n");
    hr = OleInitialize(NULL);
    if (hr != S_OK && hr != S_FALSE) {
        printf("  FAILED (0x%08lx)\n", (unsigned long)hr);
        return 2;
    }
    printf("  ok\n");

    printf("ole_clip: OleSetClipboard(NULL) clear...\n");
    hr = OleSetClipboard(NULL);
    if (FAILED(hr)) {
        printf("  FAILED (0x%08lx)\n", (unsigned long)hr);
        return 3;
    }
    printf("  ok\n");

    printf("ole_clip: SetClipboardData(CF_TEXT) \"%s\"...\n", payload);
    if (!OpenClipboard(NULL)) {
        printf("  FAILED (OpenClipboard err=%lu)\n", (unsigned long)GetLastError());
        return 4;
    }
    if (!EmptyClipboard()) {
        printf("  FAILED (EmptyClipboard err=%lu)\n", (unsigned long)GetLastError());
        CloseClipboard();
        return 6;
    }
    hMem = GlobalAlloc(GMEM_MOVEABLE, sizeof(payload));
    if (hMem == NULL) {
        printf("  FAILED (GlobalAlloc err=%lu)\n", (unsigned long)GetLastError());
        CloseClipboard();
        return 5;
    }
    locked = (char *)GlobalLock(hMem);
    if (locked == NULL) {
        printf("  FAILED (GlobalLock err=%lu)\n", (unsigned long)GetLastError());
        GlobalFree(hMem);
        CloseClipboard();
        return 5;
    }
    memcpy(locked, payload, sizeof(payload));
    GlobalUnlock(hMem);
    /* On success the clipboard owns the handle: no GlobalFree. */
    if (SetClipboardData(CF_TEXT, hMem) == NULL) {
        printf("  FAILED (SetClipboardData err=%lu)\n", (unsigned long)GetLastError());
        GlobalFree(hMem);
        CloseClipboard();
        return 7;
    }
    if (!CloseClipboard()) {
        printf("  FAILED (CloseClipboard err=%lu)\n", (unsigned long)GetLastError());
        return 7;
    }
    printf("  ok\n");

    printf("ole_clip: OleGetClipboard...\n");
    hr = OleGetClipboard(&p);
    if (FAILED(hr) || p == NULL) {
        printf("  FAILED (hr=0x%08lx p=%p)\n", (unsigned long)hr, (void *)p);
        return 8;
    }
    printf("  p=%p\n", (void *)p);

    printf("ole_clip: QueryInterface(IID_IDataObject)...\n");
    hr = p->lpVtbl->QueryInterface(p, &IID_IDataObject_local, (void **)&q);
    if (FAILED(hr) || q == NULL) {
        printf("  FAILED (hr=0x%08lx q=%p)\n", (unsigned long)hr, (void *)q);
        return 9;
    }
    printf("  ok\n");

    printf("ole_clip: AddRef/Release...\n");
    ref = p->lpVtbl->AddRef(p);
    if (ref < 2) {
        printf("  FAILED (AddRef=%lu)\n", (unsigned long)ref);
        return 10;
    }
    ref = p->lpVtbl->Release(p);
    if (ref < 1) {
        printf("  FAILED (Release=%lu)\n", (unsigned long)ref);
        return 10;
    }
    q->lpVtbl->Release(q); /* drop the reference QueryInterface took */
    q = NULL;
    printf("  ok\n");

    printf("ole_clip: IDataObject::GetData(CF_TEXT)...\n");
    memset(&fmt, 0, sizeof(fmt));
    fmt.cfFormat = CF_TEXT;
    fmt.dwAspect = DVASPECT_CONTENT;
    fmt.lindex = -1;
    fmt.tymed = TYMED_HGLOBAL;
    memset(&stg, 0, sizeof(stg));
    hr = p->lpVtbl->GetData(p, &fmt, &stg);
    if (FAILED(hr)) {
        printf("  FAILED (hr=0x%08lx)\n", (unsigned long)hr);
        return 11;
    }
    if (stg.tymed != TYMED_HGLOBAL || stg.hGlobal == NULL) {
        printf("  FAILED (tymed=%lu hGlobal=%p)\n", (unsigned long)stg.tymed,
               stg.hGlobal);
        ReleaseStgMedium(&stg);
        return 11;
    }
    locked = (char *)GlobalLock(stg.hGlobal);
    if (locked == NULL) {
        printf("  FAILED (GlobalLock err=%lu)\n", (unsigned long)GetLastError());
        ReleaseStgMedium(&stg);
        return 12;
    }
    if (strcmp(locked, payload) != 0) {
        printf("  FAILED (got \"%s\")\n", locked);
        GlobalUnlock(stg.hGlobal);
        ReleaseStgMedium(&stg);
        return 13;
    }
    printf("  got \"%s\"\n", locked);
    GlobalUnlock(stg.hGlobal);
    ReleaseStgMedium(&stg);

    p->lpVtbl->Release(p);
    p = NULL;

    printf("ole_clip: OleFlushClipboard...\n");
    hr = OleFlushClipboard();
    if (FAILED(hr)) {
        printf("  FAILED (0x%08lx)\n", (unsigned long)hr);
        return 14;
    }
    printf("  ok\n");

    OleSetClipboard(NULL);
    OleUninitialize();
    CoUninitialize();
    printf("ole_clip: done\n");
    return 0;
}
