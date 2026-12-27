/*
 * Ctrl+C from the host terminal: the suite sends SIGINT once this printed
 * "ready". The handlers run newest first, off the main thread, while the main
 * thread waits; FALSE passes the event on. Exit codes: 0 ok, 1 no event,
 * 2 wrong order or event.
 */

#include <stdio.h>
#include <windows.h>

static HANDLE g_done;
static volatile LONG g_step;
static volatile LONG g_bad;

static BOOL WINAPI older(DWORD event) {
    if (event != CTRL_C_EVENT || InterlockedIncrement(&g_step) != 2) g_bad = 1;
    SetEvent(g_done);
    return TRUE;
}

static BOOL WINAPI newer(DWORD event) {
    if (event != CTRL_C_EVENT || InterlockedIncrement(&g_step) != 1) g_bad = 1;
    return FALSE;
}

int main(void) {
    g_done = CreateEventW(NULL, TRUE, FALSE, NULL);
    SetConsoleCtrlHandler(older, TRUE);
    SetConsoleCtrlHandler(newer, TRUE);
    puts("ready");
    fflush(stdout);
    if (WaitForSingleObject(g_done, 20000) != WAIT_OBJECT_0) return 1;
    if (g_bad) return 2;
    puts("ctrl_c ok");
    return 0;
}
