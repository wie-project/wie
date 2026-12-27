/*
 * Timer queues. Exit codes: 0 ok, otherwise the number of the failed step.
 */

#include <stdio.h>
#include <windows.h>

static int g_marker;
static volatile LONG g_once, g_ticks, g_bad, g_slow_done;
static HANDLE g_entered;

static VOID CALLBACK on_once(PVOID parameter, BOOLEAN fired) {
    if (parameter != &g_marker || !fired) InterlockedExchange(&g_bad, 1);
    InterlockedIncrement(&g_once);
}

static VOID CALLBACK on_tick(PVOID parameter, BOOLEAN fired) {
    (void)parameter;
    (void)fired;
    InterlockedIncrement(&g_ticks);
}

static VOID CALLBACK on_slow(PVOID parameter, BOOLEAN fired) {
    (void)parameter;
    (void)fired;
    SetEvent(g_entered);
    Sleep(100);
    InterlockedExchange(&g_slow_done, 1);
}

static int wait_for(volatile LONG *value, LONG at_least) {
    for (int i = 0; i < 500 && *value < at_least; i++) Sleep(10);
    return *value >= at_least;
}

int main(void) {
    HANDLE timer, queue, done = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_entered = CreateEventW(NULL, FALSE, FALSE, NULL);

    /* One shot on the default queue. */
    if (!CreateTimerQueueTimer(&timer, NULL, on_once, &g_marker, 10, 0, 0)) return 1;
    if (!wait_for(&g_once, 1) || g_bad) return 2;
    if (!DeleteTimerQueueTimer(NULL, timer, INVALID_HANDLE_VALUE)) return 3;

    /* Periodic, on a queue of its own; no tick after the queue is deleted. */
    queue = CreateTimerQueue();
    if (queue == NULL) return 4;
    if (!CreateTimerQueueTimer(&timer, queue, on_tick, NULL, 0, 10, 0)) return 5;
    if (!wait_for(&g_ticks, 5)) return 6;
    if (!DeleteTimerQueueEx(queue, INVALID_HANDLE_VALUE)) return 7;
    LONG ticks = g_ticks;
    Sleep(50);
    if (g_ticks != ticks) return 8;

    /* WT_EXECUTEONLYONCE wins over a period, and a far timer can be moved. */
    g_once = 0;
    if (!CreateTimerQueueTimer(&timer, NULL, on_once, &g_marker, 600000, 5,
                               WT_EXECUTEONLYONCE)) return 9;
    Sleep(20);
    if (g_once != 0) return 10;
    if (!ChangeTimerQueueTimer(NULL, timer, 1, 0)) return 11;
    if (!wait_for(&g_once, 1)) return 12;
    Sleep(30);
    if (g_once != 1) return 13;
    if (!DeleteTimerQueueTimer(NULL, timer, INVALID_HANDLE_VALUE)) return 14;

    /* Deleted while its callback runs: pending, then the event is set. */
    if (!CreateTimerQueueTimer(&timer, NULL, on_slow, NULL, 0, 0,
                               WT_EXECUTELONGFUNCTION)) return 15;
    if (WaitForSingleObject(g_entered, 5000) != WAIT_OBJECT_0) return 16;
    if (DeleteTimerQueueTimer(NULL, timer, done)) return 17;
    if (GetLastError() != ERROR_IO_PENDING) return 18;
    if (WaitForSingleObject(done, 5000) != WAIT_OBJECT_0) return 19;
    if (!g_slow_done) return 20;

    /* The same, waited for inside the call. */
    g_slow_done = 0;
    if (!CreateTimerQueueTimer(&timer, NULL, on_slow, NULL, 0, 0, 0)) return 21;
    if (WaitForSingleObject(g_entered, 5000) != WAIT_OBJECT_0) return 22;
    if (!DeleteTimerQueueTimer(NULL, timer, INVALID_HANDLE_VALUE)) return 23;
    if (!g_slow_done) return 24;

    printf("timer_queue ok\n");
    return 0;
}
