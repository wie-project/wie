/*
 * CreateFile with SECURITY_ATTRIBUTES::bInheritHandle. The child reads through
 * the inherited handle and must not find the one that was not inheritable.
 * Exit codes: 0 ok, otherwise the number of the failed step (20+: the child's).
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

#define NAME "wie_inherit_file.txt"

static int child(const char *inherited, const char *private_one) {
    HANDLE file = (HANDLE)(ULONG_PTR)strtoull(inherited, NULL, 16);
    HANDLE other = (HANDLE)(ULONG_PTR)strtoull(private_one, NULL, 16);
    char text[8] = {0};
    DWORD got = 0, flags = 0;
    if (!ReadFile(file, text, 5, &got, NULL)) return 20;
    if (got != 5 || memcmp(text, "hello", 5) != 0) return 21;
    if (GetHandleInformation(other, &flags)) return 22;
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 3) return child(argv[1], argv[2]);

    DWORD put = 0, flags = 0, code = 99;
    HANDLE file = CreateFileA(NAME, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (file == INVALID_HANDLE_VALUE) return 1;
    if (!WriteFile(file, "hello", 5, &put, NULL) || put != 5) return 2;
    CloseHandle(file);

    SECURITY_ATTRIBUTES sa = {sizeof sa, NULL, TRUE};
    file = CreateFileA(NAME, GENERIC_READ, FILE_SHARE_READ, &sa, OPEN_EXISTING, 0, NULL);
    HANDLE other = CreateFileA(NAME, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
    if (file == INVALID_HANDLE_VALUE || other == INVALID_HANDLE_VALUE) return 3;
    if (!GetHandleInformation(file, &flags) || !(flags & HANDLE_FLAG_INHERIT)) return 4;
    if (!GetHandleInformation(other, &flags) || (flags & HANDLE_FLAG_INHERIT)) return 5;

    char self[MAX_PATH], line[MAX_PATH + 64];
    GetModuleFileNameA(NULL, self, sizeof self);
    snprintf(line, sizeof line, "\"%s\" %llx %llx", self,
             (unsigned long long)(ULONG_PTR)file, (unsigned long long)(ULONG_PTR)other);
    STARTUPINFOA si = {.cb = sizeof si};
    PROCESS_INFORMATION pi;
    if (!CreateProcessA(NULL, line, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) return 6;
    if (WaitForSingleObject(pi.hProcess, 20000) != WAIT_OBJECT_0) return 7;
    if (!GetExitCodeProcess(pi.hProcess, &code)) return 8;
    CloseHandle(file);
    CloseHandle(other);
    DeleteFileA(NAME);
    if (code == 0) printf("inherit_file ok\n");
    return (int)code;
}
