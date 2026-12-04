/*
 * DLL test: thread notifications and their serialisation, FreeLibrary, the
 * unloading of the modules a freed DLL brought with it, a refused attach and
 * the process-exit detach.
 *
 * Exit codes name the failing check; 0 is success.
 */

#include <windows.h>

typedef LONG (*count_fn)(void);
typedef int (*run_fn)(void);

static DWORD WINAPI returns(LPVOID parameter) { return (DWORD)(ULONG_PTR)parameter; }

static DWORD WINAPI exits(LPVOID parameter) {
    ExitThread((DWORD)(ULONG_PTR)parameter);
    return 0;
}

static void check(BOOL ok, UINT code) {
    if (!ok) {
        ExitProcess(code);
    }
}

static LONG count(HMODULE dll, const char *name) {
    count_fn read = (count_fn)(void*)GetProcAddress(dll, name);
    check(read != NULL, 2);
    return read();
}

void entry(void) {
    HMODULE loud, quiet, crt;
    HANDLE threads[3];
    DWORD code;
    char value[4];
    int i;

    loud = LoadLibraryA("dll_notify_funcs.dll");
    quiet = LoadLibraryA("dll_quiet_funcs.dll");
    check(loud != NULL && quiet != NULL, 1);

    threads[0] = CreateThread(NULL, 0, returns, (LPVOID)11, 0, NULL);
    threads[1] = CreateThread(NULL, 0, returns, (LPVOID)12, 0, NULL);
    threads[2] = CreateThread(NULL, 0, exits, (LPVOID)13, 0, NULL);
    for (i = 0; i < 3; i++) {
        check(threads[i] != NULL, 3);
        check(WaitForSingleObject(threads[i], INFINITE) == WAIT_OBJECT_0, 4);
        check(GetExitCodeThread(threads[i], &code) && code == (DWORD)(11 + i), 5);
    }
    check(count(loud, "attaches") == 3, 6);
    check(count(loud, "detaches") == 3, 7);
    check(count(loud, "overlapped") == 0, 22);
    check(count(quiet, "attaches") == 0 && count(quiet, "detaches") == 0, 8);

    /* Two references: the first FreeLibrary unloads nothing. */
    check(LoadLibraryA("dll_notify_funcs.dll") == loud, 9);
    check(FreeLibrary(loud), 10);
    check(GetEnvironmentVariableA("WIE_DETACHED", value, sizeof(value)) == 0, 11);
    check(FreeLibrary(loud), 12);
    check(GetEnvironmentVariableA("WIE_DETACHED", value, sizeof(value)) == 1, 13);
    check(GetModuleHandleA("dll_notify_funcs.dll") == NULL, 14);
    check(FreeLibrary(quiet), 15);

    /* The runtime a DLL pulled in leaves with it, and can come back. */
    for (i = 0; i < 20; i++) {
        run_fn run;
        crt = LoadLibraryA("dll_crt_funcs.dll");
        check(crt != NULL, 16);
        check(GetModuleHandleA("ucrtbase.dll") != NULL, 17);
        run = (run_fn)(void*)GetProcAddress(crt, "run");
        check(run != NULL && run() == 0, 18);
        check(FreeLibrary(crt), 19);
        check(GetModuleHandleA("dll_crt_funcs.dll") == NULL, 20);
        check(GetModuleHandleA("ucrtbase.dll") == NULL, 21);
    }
    /* A refused attach leaves nothing loaded, after a matching detach. */
    SetLastError(0);
    check(LoadLibraryA("dll_refuses_funcs.dll") == NULL, 23);
    check(GetLastError() == ERROR_DLL_INIT_FAILED, 24);
    check(GetModuleHandleA("dll_refuses_funcs.dll") == NULL, 25);
    check(GetEnvironmentVariableA("WIE_REFUSED_DETACHED", value, sizeof(value)) == 1, 26);

    /* Only the process detach of this DLL turns the failure into success. */
    check(LoadLibraryA("dll_exits_funcs.dll") != NULL, 27);
    ExitProcess(28);
}
