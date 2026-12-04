/*
 * A DLL that reports the notifications it receives. Built four times:
 *   as is    counts thread notifications and reports a FreeLibrary detach
 *   -DQUIET  calls DisableThreadLibraryCalls on process attach
 *   -DFAILS  refuses process attach, and reports the detach that follows
 *   -DEXITS  turns the process-exit detach into ExitProcess(0)
 */

#include <windows.h>

static volatile LONG thread_attaches;
static volatile LONG thread_detaches;
static volatile LONG running;
static volatile LONG overlaps;

__declspec(dllexport) LONG attaches(void) { return thread_attaches; }
__declspec(dllexport) LONG detaches(void) { return thread_detaches; }
__declspec(dllexport) LONG overlapped(void) { return overlaps; }

/* Lingers, so that a second DllMain running beside this one would be seen. */
static void count_alone(volatile LONG *counter) {
    if (InterlockedIncrement(&running) != 1) {
        InterlockedIncrement(&overlaps);
    }
    Sleep(5);
    InterlockedIncrement(counter);
    InterlockedDecrement(&running);
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
    (void)instance;
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
#ifdef QUIET
        DisableThreadLibraryCalls(instance);
#endif
#ifdef FAILS
        return FALSE;
#endif
    } else if (reason == DLL_THREAD_ATTACH) {
        count_alone(&thread_attaches);
    } else if (reason == DLL_THREAD_DETACH) {
        count_alone(&thread_detaches);
    } else if (reason == DLL_PROCESS_DETACH) {
#if defined(EXITS)
        if (reserved != NULL) {
            ExitProcess(0);
        }
#elif defined(FAILS)
        SetEnvironmentVariableA("WIE_REFUSED_DETACHED", "1");
#elif !defined(QUIET)
        SetEnvironmentVariableA("WIE_DETACHED", "1");
#endif
    }
    return TRUE;
}
