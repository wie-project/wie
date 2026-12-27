/*
 * Micro-PE: GetFileInformationByHandleEx on an ordinary file.
 *
 * Chromium and libuv's fs worker threads call it with the basic, standard,
 * name and attribute-tag classes; an unhandled call kills the worker thread.
 *
 * Freestanding, kernel32 only.
 *
 * Exit codes:
 *   0 — ok
 *   1 — setup failed (create / write the file)
 *   2 — FileStandardInfo failed or reported the wrong size
 *   3 — FileBasicInfo failed or reported no attributes
 *   4 — FileNameInfo failed or the name does not end in the file name
 *   5 — FileAttributeTagInfo failed
 *   6 — a too-small buffer did not fail with ERROR_BAD_LENGTH
 *   7 — an unsupported class did not fail with ERROR_INVALID_PARAMETER
 */

#include <windows.h>

static int run(void) {
    static const WCHAR path[] = L"C:\\wie_file_info_ex.tmp";
    static const WCHAR tail[] = L"wie_file_info_ex.tmp";
    FILE_STANDARD_INFO standard;
    FILE_BASIC_INFO basic;
    FILE_ATTRIBUTE_TAG_INFO tag;
    union {
        FILE_NAME_INFO info;
        char bytes[sizeof(FILE_NAME_INFO) + 520];
    } name;
    DWORD written = 0;
    DWORD chars;
    DWORD tail_len = (sizeof(tail) / sizeof(tail[0])) - 1;
    DWORD i;
    HANDLE file;
    int rc = 0;

    file = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                       FILE_ATTRIBUTE_NORMAL | FILE_FLAG_DELETE_ON_CLOSE, NULL);
    if (file == INVALID_HANDLE_VALUE) return 1;
    if (!WriteFile(file, "hello", 5, &written, NULL) || written != 5) { rc = 1; goto out; }

    if (!GetFileInformationByHandleEx(file, FileStandardInfo, &standard, sizeof(standard)) ||
        standard.EndOfFile.QuadPart != 5 || standard.Directory) { rc = 2; goto out; }
    if (!GetFileInformationByHandleEx(file, FileBasicInfo, &basic, sizeof(basic)) ||
        basic.FileAttributes == 0) { rc = 3; goto out; }
    if (!GetFileInformationByHandleEx(file, FileNameInfo, &name, sizeof(name))) { rc = 4; goto out; }
    chars = name.info.FileNameLength / sizeof(WCHAR);
    if (chars < tail_len) { rc = 4; goto out; }
    for (i = 0; i < tail_len; i++) {
        WCHAR c = name.info.FileName[chars - tail_len + i];
        if (c >= L'A' && c <= L'Z') c = (WCHAR)(c - L'A' + L'a');
        if (c != tail[i]) { rc = 4; goto out; }
    }
    if (!GetFileInformationByHandleEx(file, FileAttributeTagInfo, &tag, sizeof(tag)) ||
        tag.ReparseTag != 0) { rc = 5; goto out; }

    SetLastError(0);
    if (GetFileInformationByHandleEx(file, FileStandardInfo, &standard, 4) ||
        GetLastError() != ERROR_BAD_LENGTH) { rc = 6; goto out; }
    SetLastError(0);
    if (GetFileInformationByHandleEx(file, FileIdInfo, &name, sizeof(name)) ||
        GetLastError() != ERROR_INVALID_PARAMETER) { rc = 7; goto out; }

out:
    CloseHandle(file);
    return rc;
}

void entry(void) { ExitProcess((UINT)run()); }
