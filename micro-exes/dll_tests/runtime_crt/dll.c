/*
 * A DLL linked against the C runtime, for a host that is not.
 *
 * Compiled as: x86_64-w64-mingw32-gcc -shared -o dll_crt_funcs.dll dll.c
 */

#include <stdio.h>
#include <stdlib.h>

/* Returns 0 when the runtime allocates and formats correctly. */
__declspec(dllexport) int run(void) {
    char *buffer = malloc(64);
    int ok;

    if (buffer == NULL) {
        return 1;
    }
    snprintf(buffer, 64, "%.2f", 2.5);
    ok = buffer[0] == '2' && buffer[2] == '5';
    free(buffer);
    return ok ? 0 : 2;
}
