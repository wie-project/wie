/*
 * Micro-PE: the ITfThreadMgr sequence vscode's native-keymap runs at startup.
 *
 * CoCreateInstance(CLSID_TF_ThreadMgr) through Wine combase into Wine msctf,
 * QueryInterface(ITfSource), AdviseSink(ITfInputProcessorProfileActivationSink),
 * UnadviseSink. The class must be registered where combase looks.
 *
 * CRT-linked console program, on an STA thread. Exit codes:
 *   0 — ok
 *   1 — CoInitializeEx failed
 *   2 — CoCreateInstance(TF_ThreadMgr) failed (HRESULT printed)
 *   3 — QueryInterface(ITfSource) failed
 *   4 — AdviseSink failed (HRESULT printed)
 *   5 — UnadviseSink failed
 */

#define COBJMACROS
#include <stdio.h>
#include <windows.h>
#include <msctf.h>

static HRESULT WINAPI sink_qi(ITfInputProcessorProfileActivationSink *self, REFIID riid, void **out)
{
    if (IsEqualIID(riid, &IID_IUnknown) || IsEqualIID(riid, &IID_ITfInputProcessorProfileActivationSink)) {
        *out = self;
        return S_OK;
    }
    *out = NULL;
    return E_NOINTERFACE;
}
static ULONG WINAPI sink_addref(ITfInputProcessorProfileActivationSink *self) { (void)self; return 2; }
static ULONG WINAPI sink_release(ITfInputProcessorProfileActivationSink *self) { (void)self; return 1; }
static HRESULT WINAPI sink_on_activated(ITfInputProcessorProfileActivationSink *self, DWORD profile_type,
    LANGID langid, REFCLSID clsid, REFGUID catid, REFGUID guid_profile, HKL hkl, DWORD flags)
{
    (void)self; (void)profile_type; (void)langid; (void)clsid; (void)catid; (void)guid_profile; (void)hkl; (void)flags;
    return S_OK;
}

static ITfInputProcessorProfileActivationSinkVtbl sink_vtbl = {
    sink_qi, sink_addref, sink_release, sink_on_activated};
static ITfInputProcessorProfileActivationSink sink = {&sink_vtbl};

int main(void)
{
    ITfThreadMgr *mgr = NULL;
    ITfSource *source = NULL;
    DWORD cookie = 0;
    HRESULT hr = CoInitializeEx(NULL, COINIT_APARTMENTTHREADED);
    if (FAILED(hr))
        return 1;
    hr = CoCreateInstance(&CLSID_TF_ThreadMgr, NULL, CLSCTX_INPROC_SERVER, &IID_ITfThreadMgr, (void **)&mgr);
    if (FAILED(hr) || !mgr) {
        printf("CoCreateInstance(TF_ThreadMgr) = 0x%08lx\n", (unsigned long)hr);
        return 2;
    }
    if (FAILED(ITfThreadMgr_QueryInterface(mgr, &IID_ITfSource, (void **)&source)) || !source)
        return 3;
    hr = ITfSource_AdviseSink(source, &IID_ITfInputProcessorProfileActivationSink, (IUnknown *)&sink, &cookie);
    if (FAILED(hr)) {
        printf("AdviseSink = 0x%08lx\n", (unsigned long)hr);
        return 4;
    }
    if (FAILED(ITfSource_UnadviseSink(source, cookie)))
        return 5;
    ITfSource_Release(source);
    ITfThreadMgr_Release(mgr);
    CoUninitialize();
    printf("ok\n");
    return 0;
}
