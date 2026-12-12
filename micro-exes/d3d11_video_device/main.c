/*
 * Micro-PE: the ID3D11VideoDevice ladder Chromium's DirectComposition support
 * probes.
 *
 * GetGpuDriverOverlayInfo and CheckVideoProcessorFormatSupport As() the device
 * for ID3D11VideoDevice(1) and log an error when the query fails. The latter
 * then calls CheckFormatSupport, CreateVideoProcessorEnumerator and
 * CheckVideoProcessorFormat. Every one of those must succeed while reporting
 * no support, so Chromium stays quiet and keeps its video path off.
 *
 * CRT-linked console program. Exit codes:
 *   1 — D3D11CreateDevice failed
 *   2 — QueryInterface(ID3D11VideoDevice / ID3D11VideoDevice1) failed
 *   3 — CheckFormatSupport on a planar video format failed
 *   4 — CreateVideoProcessorEnumerator failed
 *   5 — CheckVideoProcessorFormat failed or reported support
 *   6 — the enumerator's GetDevice did not return the ID3D11Device
 */

#define COBJMACROS
#include <stdio.h>
#include <windows.h>
#include <d3d11.h>
#include <d3d11_1.h>

static const GUID iid_videodevice = {0x10EC4D5B, 0x975A, 0x4689, {0xB9, 0xE4, 0xD0, 0xAA, 0xC3, 0x0F, 0xE3, 0x33}};
static const GUID iid_videodevice1 = {0x29DA1D51, 0x1321, 0x4454, {0x80, 0x4B, 0xF5, 0xFC, 0x9F, 0x86, 0x1F, 0x0F}};

int main(void)
{
    ID3D11Device *device = NULL;
    ID3D11DeviceContext *context = NULL;
    D3D_FEATURE_LEVEL feature_level = 0;
    HRESULT hr = D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
                                   D3D11_SDK_VERSION, &device, &feature_level, &context);
    if (FAILED(hr) || !device)
    {
        printf("D3D11CreateDevice = 0x%08lx\n", (unsigned long)hr);
        return 1;
    }

    /* Both ladder members must answer: older Chromium asks for the base name,
     * current Chromium for …1. */
    ID3D11VideoDevice *video = NULL;
    hr = ID3D11Device_QueryInterface(device, &iid_videodevice, (void **)&video);
    if (FAILED(hr) || !video)
    {
        printf("QueryInterface(ID3D11VideoDevice) = 0x%08lx\n", (unsigned long)hr);
        return 2;
    }
    ID3D11VideoDevice1 *video1 = NULL;
    hr = ID3D11Device_QueryInterface(device, &iid_videodevice1, (void **)&video1);
    if (FAILED(hr) || !video1)
    {
        printf("QueryInterface(ID3D11VideoDevice1) = 0x%08lx\n", (unsigned long)hr);
        return 2;
    }

    /* CheckVideoProcessorFormatSupport's follow-up: the probe format must come
     * back S_OK (the flags themselves are not what gates the video path). */
    unsigned support = 0xdeadbeef;
    hr = ID3D11Device_CheckFormatSupport(device, DXGI_FORMAT_P010, &support);
    if (FAILED(hr))
    {
        printf("CheckFormatSupport(P010) = 0x%08lx\n", (unsigned long)hr);
        return 3;
    }

    D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc = {0};
    desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    desc.InputFrameRate.Numerator = 60;
    desc.InputFrameRate.Denominator = 1;
    desc.InputWidth = 1920;
    desc.InputHeight = 1080;
    desc.OutputFrameRate = desc.InputFrameRate;
    desc.OutputWidth = 1920;
    desc.OutputHeight = 1080;
    desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
    ID3D11VideoProcessorEnumerator *enumerator = NULL;
    hr = ID3D11VideoDevice_CreateVideoProcessorEnumerator(video, &desc, &enumerator);
    if (FAILED(hr) || !enumerator)
    {
        printf("CreateVideoProcessorEnumerator = 0x%08lx\n", (unsigned long)hr);
        return 4;
    }

    unsigned flags = 0xdeadbeef;
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(enumerator, DXGI_FORMAT_NV12, &flags);
    if (FAILED(hr) || flags != 0)
    {
        printf("CheckVideoProcessorFormat(NV12) = 0x%08lx, flags 0x%x\n", (unsigned long)hr, flags);
        return 5;
    }

    /* The enumerator is an ID3D11DeviceChild: GetDevice is the ID3D11Device
     * the video device came from, not the video-device facade. */
    ID3D11Device *owner = NULL;
    ID3D11VideoProcessorEnumerator_GetDevice(enumerator, &owner);
    if (owner != device)
    {
        printf("GetDevice = %p, want %p\n", (void *)owner, (void *)device);
        return 6;
    }
    ID3D11Device_Release(owner);
    ID3D11VideoProcessorEnumerator_Release(enumerator);
    ID3D11VideoDevice1_Release(video1);
    ID3D11VideoDevice_Release(video);
    ID3D11DeviceContext_Release(context);
    ID3D11Device_Release(device);
    printf("ok\n");
    return 0;
}
