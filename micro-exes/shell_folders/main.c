/*
 * SHELL32 micro-PE: the CSIDL folder map and the shell namespace, served by
 * Wine's native shell32.dll (WIE loads it as a guest PE, `NativeOnly`).
 *
 *   1. SHGetSpecialFolderPathW(CSIDL_PERSONAL) → TRUE, non-empty path
 *   2. SHGetSpecialFolderPathW(CSIDL_APPDATA)  → TRUE
 *   3. SHGetDesktopFolder → S_OK / non-NULL (the namespace root)
 *   4. SHParseDisplayName on a real guest file → S_OK / non-NULL pidl
 *   5. SHGetFileInfoW(SHGFI_DISPLAYNAME) on that file → non-zero,
 *      szDisplayName carries the file name
 *   6. SHGetFolderPathW(CSIDL_PERSONAL) → S_OK, the seeded profile path
 *
 * Not covered yet, and why (docs/missing-winapi-handlers.md has the detail):
 *
 *   - SHGetFileInfoW with SHGFI_ATTRIBUTES, and any *nested* path: Wine's pidl
 *     walk never returns (it rebinds the desktop folder forever —
 *     `GetFileAttributesW`, `.ShellClassInfo` desktop.ini, `BindToObject`,
 *     repeat), so neither the SFGAO_* half of the info block nor a profile
 *     path is asserted. The file therefore lives at the drive root.
 *   - SHAddToRecentDocs: shell32 delay-loads comctl32's MRU ordinals, whose
 *     list persistence reaches `ntdll!NtCreateKey`, which the host does not
 *     serve yet.
 *
 * Exit codes:
 *   0  — ok
 *   1  — SHGetSpecialFolderPathW(CSIDL_PERSONAL) failed or empty
 *   2  — SHGetSpecialFolderPathW(CSIDL_APPDATA) failed
 *   3  — create/write of the test file failed
 *   4  — SHGetDesktopFolder failed
 *   5  — SHParseDisplayName failed
 *   6  — SHGetFileInfoW failed or returned no display name
 *   7  — SHGetFolderPathW failed or returned the wrong path
 */

#include <windows.h>
#include <shlobj.h>
#include <shellapi.h>
#include <shobjidl.h>
#include <stdio.h>
#include <string.h>

int main(void) {
    WCHAR personal[MAX_PATH];
    WCHAR appdata[MAX_PATH];
    WCHAR folder_path[MAX_PATH];
    WCHAR path[MAX_PATH];
    SHFILEINFOW sfi;
    IShellFolder *desktop = NULL;
    PIDLIST_ABSOLUTE pidl = NULL;
    HRESULT hr;
    HANDLE h;
    DWORD written;

    printf("shell_folders: SHGetSpecialFolderPathW(CSIDL_PERSONAL)...\n");
    if (!SHGetSpecialFolderPathW(NULL, personal, CSIDL_PERSONAL, FALSE)) {
        printf("  FAILED\n");
        return 1;
    }
    if (personal[0] == L'\0') {
        printf("  FAILED (empty path)\n");
        return 1;
    }
    printf("  ok: %ls\n", personal);

    printf("shell_folders: SHGetSpecialFolderPathW(CSIDL_APPDATA)...\n");
    if (!SHGetSpecialFolderPathW(NULL, appdata, CSIDL_APPDATA, FALSE)) {
        printf("  FAILED\n");
        return 2;
    }
    if (appdata[0] == L'\0') {
        printf("  FAILED (empty path)\n");
        return 2;
    }
    printf("  ok: %ls\n", appdata);

    printf("shell_folders: create test file in the drive root...\n");
    wcscpy(path, L"C:\\shell_test.txt");
    h = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        printf("  FAILED (CreateFileW)\n");
        return 3;
    }
    if (!WriteFile(h, "hello", 5, &written, NULL) || written != 5) {
        printf("  FAILED (WriteFile)\n");
        CloseHandle(h);
        return 3;
    }
    CloseHandle(h);

    printf("shell_folders: SHGetDesktopFolder...\n");
    hr = SHGetDesktopFolder(&desktop);
    if (FAILED(hr) || !desktop) {
        printf("  FAILED (hr=0x%08lx)\n", (unsigned long)hr);
        DeleteFileW(path);
        return 4;
    }
    printf("  ok: hr=0x%08lx\n", (unsigned long)hr);
    desktop->lpVtbl->Release(desktop);

    printf("shell_folders: SHParseDisplayName(%ls)...\n", path);
    hr = SHParseDisplayName(path, NULL, &pidl, 0, NULL);
    if (FAILED(hr) || !pidl) {
        printf("  FAILED (hr=0x%08lx)\n", (unsigned long)hr);
        DeleteFileW(path);
        return 5;
    }
    printf("  ok: hr=0x%08lx\n", (unsigned long)hr);
    ILFree(pidl);

    printf("shell_folders: SHGetFileInfoW(SHGFI_DISPLAYNAME)...\n");
    memset(&sfi, 0, sizeof(sfi));
    if (!SHGetFileInfoW(path, 0, &sfi, sizeof(sfi), SHGFI_DISPLAYNAME)) {
        printf("  FAILED (returned 0)\n");
        DeleteFileW(path);
        return 6;
    }
    if (sfi.szDisplayName[0] == L'\0') {
        printf("  FAILED (empty display name)\n");
        DeleteFileW(path);
        return 6;
    }
    if (wcscmp(sfi.szDisplayName, L"shell_test.txt") != 0) {
        printf("  FAILED (display name %ls)\n", sfi.szDisplayName);
        DeleteFileW(path);
        return 6;
    }
    printf("  ok: name=%ls\n", sfi.szDisplayName);

    printf("shell_folders: SHGetFolderPathW(CSIDL_PERSONAL)...\n");
    hr = SHGetFolderPathW(NULL, CSIDL_PERSONAL, NULL, 0, folder_path);
    if (FAILED(hr)) {
        printf("  FAILED (hr=0x%08lx)\n", (unsigned long)hr);
        DeleteFileW(path);
        return 7;
    }
    if (wcscmp(folder_path, personal) != 0) {
        printf("  FAILED (path %ls)\n", folder_path);
        DeleteFileW(path);
        return 7;
    }
    printf("  ok: hr=0x%08lx path=%ls\n", (unsigned long)hr, folder_path);

    DeleteFileW(path);
    printf("shell_folders: done\n");
    return 0;
}
