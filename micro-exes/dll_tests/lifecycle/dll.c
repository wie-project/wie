/*
 * A DLL that reports the notifications it receives. Built four times:
 *   as is    counts thread notifications and reports a FreeLibrary detach
 *   -DQUIET  calls DisableThreadLibraryCalls on process attach
 *   -DFAILS  refuses process attach, and reports the detach that follows
 *   -DEXITS  judges the process exit in its process detach, which ends in
 *            ExitProcess: 0 when the other threads are stopped and no DllMain
 *            is still running, else the failing code
 */

#include <windows.h>

static volatile LONG thread_attaches;
static volatile LONG thread_detaches;
static volatile LONG running;
static volatile LONG overlaps;

__declspec(dllexport) LONG attaches(void) { return thread_attaches; }
__declspec(dllexport) LONG detaches(void) { return thread_detaches; }
__declspec(dllexport) LONG overlapped(void) { return overlaps; }

#ifdef EXITS
static volatile LONG *watched;
static volatile LONG attaching;

/* A counter that another thread keeps raising until it is stopped. */
__declspec(dllexport) void watch(volatile LONG *counter) { watched = counter; }

static UINT judge_exit(void) {
    LONG before;
    if (attaching != 0) {
        return 40; /* exit did not wait for the loader lock */
    }
    if (watched != NULL) {
        before = *watched;
        Sleep(100);
        if (*watched != before) {
            return 41; /* another thread still runs */
        }
    }
    return 0;
}
#endif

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
#ifdef EXITS
        InterlockedIncrement(&attaching);
        Sleep(200);
        InterlockedDecrement(&attaching);
#endif
        count_alone(&thread_attaches);
    } else if (reason == DLL_THREAD_DETACH) {
        count_alone(&thread_detaches);
    } else if (reason == DLL_PROCESS_DETACH) {
#if defined(EXITS)
        if (reserved != NULL) {
            ExitProcess(judge_exit());
        }
#elif defined(FAILS)
        SetEnvironmentVariableA("WIE_REFUSED_DETACHED", "1");
#elif !defined(QUIET)
        SetEnvironmentVariableA("WIE_DETACHED", "1");
#endif
    }
    return TRUE;
}
