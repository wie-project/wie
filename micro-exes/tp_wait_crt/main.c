/*
 * A threadpool wait callback in a CRT-linked exe. The CRT gives the process a
 * module that wants DLL_THREAD_ATTACH, so the callback thread starts through
 * the runtime's attach call table; the callback must still receive its
 * context (RDX), not NULL.
 *
 * Exit codes: 0 ok, 1 setup failed, 2 callback never ran, 3 wrong context,
 * 4 wrong wait result.
 */

#include <stdio.h>
#include <windows.h>

static volatile LONG g_ran;
static volatile LONG g_bad_context;
static volatile LONG g_bad_result;
static int g_marker;

static VOID CALLBACK on_wait(PTP_CALLBACK_INSTANCE instance, PVOID context,
                             PTP_WAIT wait, TP_WAIT_RESULT result) {
    (void)instance;
    (void)wait;
    if (context != &g_marker) InterlockedExchange(&g_bad_context, 1);
    if (result != WAIT_OBJECT_0) InterlockedExchange(&g_bad_result, 1);
    InterlockedExchange(&g_ran, 1);
}

int main(void) {
    HANDLE event = CreateEventW(NULL, TRUE, TRUE, NULL);
    if (event == NULL) return 1;
    PTP_WAIT wait = CreateThreadpoolWait(on_wait, &g_marker, NULL);
    if (wait == NULL) return 1;
    SetThreadpoolWait(wait, event, NULL);
    for (int i = 0; i < 500 && !g_ran; i++) Sleep(10);
    WaitForThreadpoolWaitCallbacks(wait, FALSE);
    CloseThreadpoolWait(wait);
    CloseHandle(event);
    if (!g_ran) return 2;
    if (g_bad_context) return 3;
    if (g_bad_result) return 4;
    printf("tp_wait_crt ok\n");
    return 0;
}
