/*
 * Micro-PE: CoCreateInstance(CLSID_MMDeviceEnumerator) through Wine combase.
 *
 * Chromium's CoreAudioUtil creates the enumerator this way, so the class must
 * be registered where combase looks (HKLM\Software\Classes\CLSID\...).
 *
 * CRT-linked console program. Exit codes:
 *   0 — ok
 *   1 — CoInitializeEx failed
 *   2 — CoCreateInstance(MMDeviceEnumerator) failed (HRESULT printed)
 *   3 — IMMDeviceEnumerator::GetDefaultAudioEndpoint failed
 */

#include <stdio.h>
#include <windows.h>
#include <objbase.h>

static const GUID clsid_mmdev = {0xBCDE0395, 0xE52F, 0x467C, {0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E}};
static const GUID iid_enum = {0xA95664D2, 0x9614, 0x4F35, {0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6}};

typedef HRESULT(WINAPI *GetDefEpFn)(void *, int, int, void **);
typedef ULONG(WINAPI *ReleaseFn)(void *);

int main(void)
{
    void ***en = NULL, ***dev = NULL;
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(hr))
        return 1;
    hr = CoCreateInstance(&clsid_mmdev, NULL, CLSCTX_ALL, &iid_enum, (void **)&en);
    if (FAILED(hr) || !en) {
        printf("CoCreateInstance(MMDeviceEnumerator) = 0x%08lx\n", (unsigned long)hr);
        return 2;
    }
    /* eRender, eConsole */
    if (((GetDefEpFn)(*en)[4])(en, 0, 0, (void **)&dev) != 0 || !dev)
        return 3;
    ((ReleaseFn)(*dev)[2])(dev);
    ((ReleaseFn)(*en)[2])(en);
    CoUninitialize();
    printf("ok\n");
    return 0;
}
