// A vectored handler skips a bad load on a worker thread, many times.
//
// Exits 0 only when every fault reached the handler and the thread went on
// with the registers the handler did not touch.

#include <windows.h>
#include <stdio.h>

#define FAULTS 1000

static volatile long g_hits;

static LONG CALLBACK skip_load(EXCEPTION_POINTERS *info) {
    if (info->ExceptionRecord->ExceptionCode != EXCEPTION_ACCESS_VIOLATION) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    g_hits++;
    info->ContextRecord->Rip += 2; // `mov (%rcx),%edx` is two bytes long
    return EXCEPTION_CONTINUE_EXECUTION;
}

static DWORD WINAPI worker(void *unused) {
    unsigned long long kept = 0x1122334455667788ull;
    (void)unused;
    for (int i = 0; i < FAULTS; i++) {
        unsigned long long rax = kept;
        unsigned int edx = 5;
        __asm__ volatile("mov $8, %%ecx\n\t.byte 0x8b, 0x11"
                         : "+a"(rax), "+d"(edx)
                         :
                         : "rcx", "memory");
        if (rax != kept || edx != 5) {
            return 1;
        }
    }
    return 0;
}

int main(void) {
    DWORD code = 1;
    AddVectoredExceptionHandler(1, skip_load);
    HANDLE thread = CreateThread(NULL, 0, worker, NULL, 0, NULL);
    if (thread == NULL) {
        return 2;
    }
    WaitForSingleObject(thread, INFINITE);
    GetExitCodeThread(thread, &code);
    printf("mt_worker_handler: %ld faults handled, worker returned %lu\n", g_hits, code);
    return code == 0 && g_hits == FAULTS ? 0 : 3;
}
