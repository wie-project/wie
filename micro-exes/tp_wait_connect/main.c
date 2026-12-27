/*
 * Micro-PE threadpool wait: the shape `base::win::ObjectWatcher` uses on a
 * Winsock connect event — `WSAEventSelect(s, ev, FD_CONNECT)`, a non-blocking
 * `connect` that pends, then `RegisterWaitForSingleObject(&w, ev, cb, …)` and
 * a guest wait for the callback's own event.
 *
 * Freestanding on purpose: the CRT thread-attach path faults on a guest worker
 * thread in the main image's data page (`__wie_dll_thread_attach` →
 * `lock add [image_data], 1` on a read-only page), which would turn every stage
 * below into that bug's symptom instead of the threadpool's. This fixture
 * links kernel32 + ws2_32 and touches no CRT state.
 *
 * The five stages separate the ways the callback can be lost:
 *
 *   1. event ALREADY signalled, WT_EXECUTEONLYONCE — the ordering WIE's
 *      synchronous `connect` produces: the FD_CONNECT signal lands before the
 *      registration exists.
 *   2. event signalled AFTER registration (re-arming, no WT_EXECUTEONLYONCE),
 *      from a worker thread — twice, because the *bounded* await is the one a
 *      runtime can park on without ever polling the pool again, so it runs
 *      before any earlier stage has left a busy guest thread behind.
 *   3. auto-reset event already signalled (the consuming variant).
 *   4. CreateThreadpoolWait / SetThreadpoolWait on an already-signalled event,
 *      then WaitForThreadpoolWaitCallbacks.
 *   5. a real loopback socket: listener in this process, client in
 *      non-blocking mode through WSAEventSelect, `connect` answering
 *      WSAEWOULDBLOCK, then the registration, the callback, and the
 *      FD_CONNECT record `WSAEnumNetworkEvents` reports.
 *   6. `UnregisterWaitEx(w, completion_event)` on a wait that never fired, then
 *      a wait on that event — `ObjectWatcher::StopWatching`, which the browser
 *      UI thread runs with no timeout: Windows signals the event once no
 *      callback is running, and a runtime that drops it hangs that thread.
 *
 * Every stage waits at most 5 s for its callback, so a lost dispatch is a
 * timeout with a named exit code, never a hang.
 *
 * Exit codes:
 *   0  — ok
 *   1  — CreateEvent failed
 *   2  — RegisterWaitForSingleObject (WT_EXECUTEONLYONCE) failed
 *   3  — callback never fired for an already-signalled manual-reset event
 *   4  — RegisterWaitForSingleObject (re-arming) failed
 *   5  — callback never fired for an event signalled after registration
 *   6  — CreateThread failed
 *   7  — callback never fired for an already-signalled auto-reset event
 *   8  — CreateThreadpoolWait failed
 *   9  — callback never fired for an already-signalled threadpool wait
 *  10  — WSAStartup / listener socket / bind / listen / getsockname failed
 *  11  — client socket or WSAEventSelect failed
 *  12  — connect did not report WSAEWOULDBLOCK on the non-blocking socket
 *  13  — callback never fired for the socket's FD_CONNECT event
 *  14  — WSAEnumNetworkEvents reported no FD_CONNECT
 *  15  — WSAEnumNetworkEvents reported FD_CONNECT with a nonzero code
 *  16  — UnregisterWaitEx failed
 *  17  — UnregisterWaitEx never signalled its completion event
 */

#include <winsock2.h>
#include <windows.h>

#define WAIT_SLICE_MS 5000

static HANDLE g_stdout;

/* Guest stdout without the CRT: `wie run` shows what a fixture wrote. */
static void say(const char *text) {
    DWORD written = 0;
    DWORD length = 0;
    if (g_stdout == NULL || g_stdout == INVALID_HANDLE_VALUE) {
        return;
    }
    while (text[length] != '\0') {
        length++;
    }
    if (length != 0) {
        WriteFile(g_stdout, text, length, &written, NULL);
    }
}

/* What a callback sees: the event it signals, and the flag it sets. */
typedef struct {
    HANDLE done;
    volatile LONG *count;
    volatile LONG timed_out;
} Watched;

static VOID CALLBACK on_wait(PVOID param, BOOLEAN timer_or_wait_fired) {
    Watched *watched = (Watched *)param;
    if (watched == NULL) {
        return;
    }
    if (timer_or_wait_fired) {
        watched->timed_out = 1;
    }
    *watched->count = 1;
    SetEvent(watched->done);
}

/* `PTP_WAIT_CALLBACK`: (instance, context, wait, result). */
static VOID CALLBACK on_tp_wait(
    PTP_CALLBACK_INSTANCE instance,
    PVOID param,
    PTP_WAIT wait,
    TP_WAIT_RESULT result) {
    Watched *watched = (Watched *)param;
    (void)instance;
    (void)wait;
    if (watched == NULL) {
        return;
    }
    if (result != WAIT_OBJECT_0) {
        watched->timed_out = 1;
    }
    *watched->count = 1;
    SetEvent(watched->done);
}

/* Wait for `done`; nonzero when the callback signalled it in time. */
static int await_for(Watched *watched, DWORD timeout_ms) {
    DWORD wait = WaitForSingleObject(watched->done, timeout_ms);
    return wait == WAIT_OBJECT_0 && *watched->count != 0;
}

static int await(Watched *watched) {
    return await_for(watched, WAIT_SLICE_MS);
}

static DWORD WINAPI signal_later(LPVOID param) {
    HANDLE event = (HANDLE)param;
    Sleep(50);
    SetEvent(event);
    ExitThread(0);
    return 0;
}

/* Stages 1 and 3: an event already signalled when the wait registers. */
static int already_signalled(int manual_reset) {
    HANDLE done = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE event;
    HANDLE registration = NULL;
    volatile LONG count = 0;
    Watched watched;
    int ok;

    if (done == NULL) {
        return 1;
    }
    event = CreateEventW(NULL, manual_reset ? TRUE : FALSE, TRUE, NULL);
    if (event == NULL) {
        return 1;
    }
    watched.done = done;
    watched.count = &count;
    watched.timed_out = 0;

    if (!RegisterWaitForSingleObject(&registration, event, on_wait, (PVOID)&watched,
                                     INFINITE, WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE)) {
        return 2;
    }
    ok = await(&watched);
    UnregisterWaitEx(registration, INVALID_HANDLE_VALUE);
    CloseHandle(event);
    CloseHandle(done);
    if (ok) {
        return 0;
    }
    return manual_reset ? 3 : 7;
}

/* Stage 2: register on an armed event, signal it from another thread.
   `infinite` selects the wait the awaiting thread uses: Windows'
   `GetQueuedCompletionStatus(INFINITE)`/message pump (infinite) versus a
   bounded `WaitForSingleObject`, which is the one a runtime can park on
   without ever looking at the threadpool again. */
static int signalled_later(int infinite) {
    HANDLE done = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE event = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE registration = NULL;
    HANDLE thread;
    volatile LONG count = 0;
    Watched watched;
    int ok;

    if (done == NULL || event == NULL) {
        return 1;
    }
    watched.done = done;
    watched.count = &count;
    watched.timed_out = 0;
    if (!RegisterWaitForSingleObject(&registration, event, on_wait, (PVOID)&watched,
                                     INFINITE, WT_EXECUTEINWAITTHREAD)) {
        return 4;
    }
    thread = CreateThread(NULL, 0, signal_later, event, 0, NULL);
    if (thread == NULL || thread == INVALID_HANDLE_VALUE) {
        return 6;
    }
    ok = await_for(&watched, infinite ? INFINITE : WAIT_SLICE_MS);
    WaitForSingleObject(thread, WAIT_SLICE_MS);
    CloseHandle(thread);
    UnregisterWaitEx(registration, INVALID_HANDLE_VALUE);
    CloseHandle(event);
    CloseHandle(done);
    return ok ? 0 : 5;
}

/* Stage 4: the Vista+ `PTP_WAIT` shape. */
static int threadpool_wait(void) {
    HANDLE done = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE event;
    PTP_WAIT wait;
    volatile LONG count = 0;
    Watched watched;
    int ok;

    if (done == NULL) {
        return 1;
    }
    event = CreateEventW(NULL, TRUE, TRUE, NULL);
    if (event == NULL) {
        return 1;
    }
    watched.done = done;
    watched.count = &count;
    watched.timed_out = 0;
    wait = CreateThreadpoolWait(on_tp_wait, (PVOID)&watched, NULL);
    if (wait == NULL) {
        return 8;
    }
    SetThreadpoolWait(wait, event, NULL);
    ok = await(&watched);
    SetThreadpoolWait(wait, NULL, NULL);
    WaitForThreadpoolWaitCallbacks(wait, FALSE);
    CloseThreadpoolWait(wait);
    CloseHandle(event);
    CloseHandle(done);
    return ok ? 0 : 9;
}

/* Stage 5: the real shape — non-blocking connect through WSAEventSelect. */
static int socket_connect(void) {
    WSADATA wsa;
    SOCKET listener = INVALID_SOCKET;
    SOCKET client = INVALID_SOCKET;
    struct sockaddr_in addr;
    int addr_len = (int)sizeof(addr);
    WSAEVENT event;
    HANDLE done;
    HANDLE registration = NULL;
    WSANETWORKEVENTS networks;
    volatile LONG count = 0;
    Watched watched;
    unsigned short port;
    int ok;
    unsigned i;

    if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) {
        return 10;
    }
    listener = socket(AF_INET, SOCK_STREAM, 0);
    if (listener == INVALID_SOCKET) {
        return 10;
    }
    for (i = 0; i < (unsigned)sizeof(addr); i++) {
        ((unsigned char *)&addr)[i] = 0;
    }
    addr.sin_family = AF_INET;
    addr.sin_port = 0;
    addr.sin_addr.s_addr = inet_addr("127.0.0.1");
    if (bind(listener, (struct sockaddr *)&addr, sizeof(addr)) == SOCKET_ERROR) {
        return 10;
    }
    if (listen(listener, 1) == SOCKET_ERROR) {
        return 10;
    }
    if (getsockname(listener, (struct sockaddr *)&addr, &addr_len) == SOCKET_ERROR) {
        return 10;
    }
    port = ntohs(addr.sin_port);
    if (port == 0) {
        return 10;
    }

    client = socket(AF_INET, SOCK_STREAM, 0);
    if (client == INVALID_SOCKET) {
        return 11;
    }
    event = WSACreateEvent();
    if (event == WSA_INVALID_EVENT) {
        return 11;
    }
    if (WSAEventSelect(client, event, FD_CONNECT) == SOCKET_ERROR) {
        return 11;
    }
    addr.sin_port = htons(port);
    if (connect(client, (struct sockaddr *)&addr, sizeof(addr)) != SOCKET_ERROR) {
        say("  connect reported success on the non-blocking socket\r\n");
        return 12;
    }
    if (WSAGetLastError() != WSAEWOULDBLOCK) {
        say("  connect did not report WSAEWOULDBLOCK\r\n");
        return 12;
    }

    /* What ObjectWatcher does next: watch the event the connect signals. */
    done = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (done == NULL) {
        return 1;
    }
    watched.done = done;
    watched.count = &count;
    watched.timed_out = 0;
    if (!RegisterWaitForSingleObject(&registration, (HANDLE)event, on_wait, (PVOID)&watched,
                                     INFINITE, WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE)) {
        say("  RegisterWaitForSingleObject(socket event) failed\r\n");
        return 2;
    }
    ok = await(&watched);
    UnregisterWaitEx(registration, INVALID_HANDLE_VALUE);
    if (!ok) {
        return 13;
    }

    for (i = 0; i < (unsigned)sizeof(networks); i++) {
        ((unsigned char *)&networks)[i] = 0;
    }
    if (WSAEnumNetworkEvents(client, event, &networks) == SOCKET_ERROR) {
        return 14;
    }
    if ((networks.lNetworkEvents & FD_CONNECT) == 0) {
        say("  WSAEnumNetworkEvents: no FD_CONNECT\r\n");
        return 14;
    }
    if (networks.iErrorCode[FD_CONNECT_BIT] != 0) {
        say("  FD_CONNECT reported an error code\r\n");
        return 15;
    }

    WSACloseEvent(event);
    closesocket(client);
    closesocket(listener);
    CloseHandle(done);
    WSACleanup();
    return 0;
}

/* Stage 6: unregister with a completion event, the way StopWatching does. */
static int unregister_signals_completion(void) {
    HANDLE watched_event;
    HANDLE fired;
    HANDLE completion;
    HANDLE registration = NULL;
    LONG count = 0;
    Watched watched;

    /* never signalled: the callback must not run, only the unregister */
    watched_event = CreateEventW(NULL, TRUE, FALSE, NULL);
    fired = CreateEventW(NULL, TRUE, FALSE, NULL);
    completion = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (watched_event == NULL || fired == NULL || completion == NULL) {
        return 1;
    }
    watched.done = fired;
    watched.count = &count;
    watched.timed_out = 0;
    if (!RegisterWaitForSingleObject(&registration, watched_event, on_wait, (PVOID)&watched,
                                     INFINITE, WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE)) {
        return 2;
    }
    if (!UnregisterWaitEx(registration, completion)) {
        return 16;
    }
    if (WaitForSingleObject(completion, WAIT_SLICE_MS) != WAIT_OBJECT_0) {
        return 17;
    }
    CloseHandle(completion);
    CloseHandle(fired);
    CloseHandle(watched_event);
    return 0;
}

void entry(void) {
    int rc;

    g_stdout = GetStdHandle(STD_OUTPUT_HANDLE);

    say("tp_wait_connect: pre-signalled manual-reset event, WT_EXECUTEONLYONCE...\r\n");
    rc = already_signalled(1);
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: pre-signalled auto-reset event...\r\n");
    rc = already_signalled(0);
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: event signalled after registration, bounded await...\r\n");
    rc = signalled_later(0);
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: event signalled after registration, infinite await...\r\n");
    rc = signalled_later(1);
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: CreateThreadpoolWait/SetThreadpoolWait...\r\n");
    rc = threadpool_wait();
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: non-blocking connect through WSAEventSelect...\r\n");
    rc = socket_connect();
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    say("tp_wait_connect: UnregisterWaitEx signals its completion event...\r\n");
    rc = unregister_signals_completion();
    if (rc != 0) {
        say("  FAILED\r\n");
        ExitProcess((UINT)rc);
    }
    say("  ok\r\n");

    ExitProcess(0);
}
