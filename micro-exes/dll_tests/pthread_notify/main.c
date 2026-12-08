/*
 * DLL test: pthread threads notify DLLs however they end, and keep the full
 * width of their result.
 *
 * Exit codes name the failing check; 0 is success.
 */

#include <pthread.h>
#include <windows.h>

#define RESULT ((void *)0x123456789ULL)

typedef LONG (*count_fn)(void);

static void *returns(void *parameter) { return parameter; }

static void *exits(void *parameter) {
    pthread_exit(parameter);
    return NULL;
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
    HMODULE dll = LoadLibraryA("dll_notify_funcs.dll");
    pthread_t threads[2];
    void *result;
    int i;

    check(dll != NULL, 1);
    check(pthread_create(&threads[0], NULL, returns, RESULT) == 0, 3);
    check(pthread_create(&threads[1], NULL, exits, RESULT) == 0, 4);
    for (i = 0; i < 2; i++) {
        result = NULL;
        check(pthread_join(threads[i], &result) == 0, 5);
        check(result == RESULT, 6);
    }
    /* A join returns once the thread's result is in, detaches already sent. */
    check(count(dll, "attaches") == 2, 7);
    Sleep(100);
    check(count(dll, "detaches") == 2, 8);
    ExitProcess(0);
}
