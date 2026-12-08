//! WINMM (Windows Multimedia) handler tests: the `timeGetTime` / `timeSetEvent`
//! / `timeKillEvent` timer surface and the fake wave-out device. All handlers
//! run through `crate::winmm::dispatch_winmm_extra` except the dense
//! `timeGetTime` row, which is called directly.
use super::*;

/// Dispatch one WINMM API through the extra-dispatch table and return the
/// handler's return value (the guest RAX after the Win64 return).
///
/// `Ok(None)` from the dispatcher would mean the API name is unknown — a test
/// bug — so the helper fails loudly on it.
fn dispatch_winmm(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
    let mut ctx = HandlerContext::new(engine, default_env(), state);
    crate::winmm::dispatch_winmm_extra(&mut ctx, name)
        .expect("dispatch must succeed")
        .expect("handled")
        .return_value
}

/// Direct call to the dense `WinApiId::WinmmTimegettime` handler.
fn time_get_time(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
    crate::winmm::handle_time_get_time(&mut HandlerContext::new(engine, default_env(), state))
        .expect("timeGetTime")
        .return_value
}

#[test]
fn test_time_get_time_monotonic_sanity() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let first = time_get_time(&mut engine, &mut state);
    // The session epoch is captured on first access, so the first read can be
    // 0 ms; a short sleep guarantees the second read is past zero.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let second = time_get_time(&mut engine, &mut state);
    assert!(
        second >= first,
        "timeGetTime must never go backwards: {second} < {first}"
    );
    assert!(second > 0, "after a sleep the counter must be past zero");
    assert!(
        first <= u64::from(u32::MAX) && second <= u64::from(u32::MAX),
        "timeGetTime stays inside the 32-bit ms range"
    );
}

#[test]
fn test_wave_out_get_num_devs_one() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "waveOutGetNumDevs"),
        1
    );
}

#[test]
fn test_time_set_event_allocates_handles() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // Register order: RCX=delay, R8=callback, R9=user_data (RDX=resolution).
    write_regs(&mut engine, 10, 1, 0x1234, 0x5678, 0);
    let first = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let second = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    assert!(
        first >= 0x5500_0001,
        "handles start at TIMER_HANDLE_BASE, got {first:#x}"
    );
    assert!(
        second > first,
        "each call allocates a distinct, increasing handle"
    );
}

#[test]
fn test_time_set_event_stores_state() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 10, 1, 0x1234, 0x5678, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let records = state.winmm().timer_records();
    assert_eq!(records.len(), 1, "one timer recorded");
    assert_eq!(
        records.first().copied(),
        Some((handle, 10, 0x1234, 0x5678)),
        "the record captures delay, callback VA, and user data"
    );
}

#[test]
fn test_time_kill_event_success() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 10, 1, 0x1234, 0x5678, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "timeKillEvent");
    assert_eq!(result, 0, "TIMERR_NOERROR");
    assert_eq!(state.winmm().timer_records().len(), 0, "timer removed");
}

#[test]
fn test_time_kill_event_unknown() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0x1234, 0, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "timeKillEvent");
    assert_eq!(result, 97, "TIMERR_NOCANDO");
    assert_eq!(state.winmm().timer_records().len(), 0);
}

#[test]
fn test_time_set_event_kill_round_trip() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 25, 1, 0x9999, 0xaaaa, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    assert!(handle >= 0x5500_0001);
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "timeKillEvent"), 0);
    // Killing the same id again reports it is gone.
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "timeKillEvent"), 97);
    assert_eq!(state.winmm().timer_records().len(), 0);
}

#[test]
fn test_wave_out_open_null_phwo_invalparam() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "waveOutOpen");
    assert_eq!(result, 11, "MMSYSERR_INVALPARAM");
}

#[test]
fn test_wave_out_open_valid_writes_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let phwo = 0x5000_u64;
    write_regs(&mut engine, phwo, 0, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "waveOutOpen");
    assert_eq!(result, 0, "MMSYSERR_NOERROR");
    let mut phwo_bytes = [0_u8; 8];
    engine.mem_read(phwo, &mut phwo_bytes).expect("read phwo");
    assert_eq!(
        u64::from_le_bytes(phwo_bytes),
        0x5500_0101,
        "WAVE_OUT_HANDLE written to *phwo"
    );
}

#[test]
fn test_wave_out_open_close_round_trip() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let phwo = 0x5000_u64;
    write_regs(&mut engine, phwo, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);
    // waveOutClose ignores its handle argument and always succeeds.
    write_regs(&mut engine, 0x5500_0101, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutClose"), 0);
}

#[test]
fn test_wave_out_prepare_header_null_invalparam() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // hwo in RCX, NULL header pointer in RDX.
    write_regs(&mut engine, 1, 0, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "waveOutPrepareHeader");
    assert_eq!(result, 11, "MMSYSERR_INVALPARAM");
}

#[test]
fn test_wave_out_prepare_header_valid_noerror() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    // hwo in RCX, a valid header VA in RDX.
    write_regs(&mut engine, 1, 0x5000, 0, 0, 0);
    let result = dispatch_winmm(&mut engine, &mut state, "waveOutPrepareHeader");
    assert_eq!(result, 0, "MMSYSERR_NOERROR");
}

/// Write the 5th Win64 stack arg (`fuEvent`) for `timeSetEvent` at
/// `[rsp+0x28]`, like `PeekMessage`'s `wRemoveMsg`.
fn set_time_set_event_flags(engine: &mut IcedCpu, flags: u32) {
    let rsp = engine.read_rsp().expect("rsp for flags");
    engine
        .mem_write(rsp.wrapping_add(0x28), &flags.to_le_bytes())
        .expect("write fuEvent flags");
}

#[test]
fn test_pop_due_one_shot_zero_delay() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    set_time_set_event_flags(&mut engine, 0); // TIME_ONESHOT
    write_regs(&mut engine, 0, 1, 0x1234, 0x5678, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let due_tick = state
        .winmm()
        .timer_records_full()
        .first()
        .map_or(0, |record| record.4);
    let popped = state.pop_due_timers(due_tick);
    assert_eq!(
        popped.len(),
        1,
        "delay 0 one-shot must be due at its due tick"
    );
    assert_eq!(
        popped.first().map(|due_timer| due_timer.handle),
        Some(handle)
    );
    assert_eq!(
        popped.first().map(|due_timer| due_timer.callback_va),
        Some(0x1234)
    );
    assert_eq!(
        popped.first().map(|due_timer| due_timer.user_data),
        Some(0x5678)
    );
    assert_eq!(
        state.winmm().timer_records().len(),
        0,
        "one-shot must be removed after pop"
    );
    // Second pop at same tick finds nothing.
    assert_eq!(state.pop_due_timers(due_tick).len(), 0);
}

#[test]
fn test_pop_due_periodic_rearms_and_kill() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let delay = 10_u32;
    set_time_set_event_flags(&mut engine, 0x0001); // TIME_PERIODIC
    write_regs(&mut engine, u64::from(delay), 1, 0x1234, 0x5678, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let due_tick = state
        .winmm()
        .timer_records_full()
        .first()
        .map_or(0, |record| record.4);
    // First fire at due.
    let first = state.pop_due_timers(due_tick);
    assert_eq!(first.len(), 1);
    assert_eq!(
        first.first().map(|due_timer| due_timer.handle),
        Some(handle)
    );
    // Re-armed: due += delay, still present.
    let rearmed_due = state
        .winmm()
        .timer_records_full()
        .first()
        .map_or(0, |record| record.4);
    assert_eq!(rearmed_due, due_tick.wrapping_add(delay));
    assert_eq!(
        state
            .winmm()
            .timer_records_full()
            .first()
            .map(|record| record.5),
        Some(true),
        "periodic flag must persist"
    );
    // Not yet due at old due.
    assert_eq!(state.pop_due_timers(due_tick).len(), 0);
    // Due again at new due.
    let second = state.pop_due_timers(rearmed_due);
    assert_eq!(second.len(), 1);
    assert_eq!(
        second.first().map(|due_timer| due_timer.handle),
        Some(handle)
    );
    // Kill stops periodic.
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "timeKillEvent"), 0);
    assert_eq!(state.winmm().timer_records().len(), 0);
    assert_eq!(
        state.pop_due_timers(rearmed_due.wrapping_add(delay)).len(),
        0,
        "killed periodic must not fire again"
    );
}

#[test]
fn test_pop_due_not_due_stays() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    set_time_set_event_flags(&mut engine, 0); // one-shot
    write_regs(&mut engine, 1000, 1, 0x1234, 0x5678, 0);
    dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let due_tick = state
        .winmm()
        .timer_records_full()
        .first()
        .map_or(0, |record| record.4);
    let not_due = due_tick.wrapping_sub(1);
    let popped = state.pop_due_timers(not_due);
    assert_eq!(popped.len(), 0, "timer must not fire before due");
    assert_eq!(state.winmm().timer_records().len(), 1, "timer stays put");
}

#[test]
fn test_pop_next_due_timer_singular() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    set_time_set_event_flags(&mut engine, 0);
    write_regs(&mut engine, 5, 1, 0x1111, 0x2222, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "timeSetEvent");
    let due_tick = state
        .winmm()
        .timer_records_full()
        .first()
        .map_or(0, |record| record.4);
    let next_timer = state.pop_next_due_timer(due_tick);
    assert_eq!(
        next_timer.as_ref().map(|due_timer| due_timer.handle),
        Some(handle)
    );
    assert_eq!(state.pop_next_due_timer(due_tick), None);
}

/// Wave 5 slice 1: `waveOutWrite` with a CALLBACK_FUNCTION device sinks the
/// buffer's PCM, marks the header `WHDR_DONE` (polling contract), and queues
/// a `WOM_DONE` completion due at `now + buffer_duration_ms` through the
/// shared timer table.
#[test]
fn test_wave_out_write_sinks_pcm_and_queues_wom_done() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // waveOutOpen(phwo=0x5000, format @ 0x2000, callback @ 0xBEEF_0000,
    // fdwOpen = CALLBACK_FUNCTION (0x30000), dwInstance = 0x7A).
    let phwo = 0x5000_u64;
    let format_va = 0x2000_u64;
    let callback_va = 0xBEEF_0000_u64;
    // WAVEFORMATEX: PCM, stereo, 22050 Hz, 4 bytes/frame, 16-bit.
    let mut fmt = [0_u8; 18];
    fmt[0..2].copy_from_slice(&1_u16.to_le_bytes()); // wFormatTag = PCM
    fmt[2..4].copy_from_slice(&2_u16.to_le_bytes()); // nChannels
    fmt[4..8].copy_from_slice(&22_050_u32.to_le_bytes()); // nSamplesPerSec
    fmt[8..12].copy_from_slice(&88_200_u32.to_le_bytes()); // nAvgBytesPerSec
    fmt[12..14].copy_from_slice(&4_u16.to_le_bytes()); // nBlockAlign
    fmt[14..16].copy_from_slice(&16_u16.to_le_bytes()); // wBitsPerSample
    engine.mem_write(format_va, &fmt).expect("write format");
    let flags = 0x0003_0000_u64; // CALLBACK_FUNCTION
    // Win64 stack args live ABOVE rsp: arg5 (fdwOpen) at [rsp+0x28], arg6
    // (dwInstance) at [rsp+0x30] — the same convention the handler's
    // `read_stack_arg` uses (see set_time_set_event_flags).
    engine
        .mem_write(STACK_TOP + 0x28, &flags.to_le_bytes())
        .expect("write fdwOpen slot");
    engine
        .mem_write(STACK_TOP + 0x30, &0x7A_u64.to_le_bytes())
        .expect("write dwInstance slot");
    write_regs(&mut engine, phwo, 0, format_va, callback_va, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);

    // WAVEHDR @ 0x2100: lpData=0x3000, dwBufferLength=8820 (200ms at
    // 22050 Hz stereo 16-bit), dwFlags=WHDR_PREPARED|WHDR_INQUEUE.
    let header_va = 0x2100_u64;
    let data_va = 0x3000_u64;
    let pcm: Vec<u8> = (0..8820).map(|i| (i & 0xFF) as u8).collect();
    engine.mem_write(data_va, &pcm).expect("write pcm");
    let mut header_bytes = [0_u8; 48];
    header_bytes[0..8].copy_from_slice(&data_va.to_le_bytes());
    header_bytes[8..12].copy_from_slice(&8820_u32.to_le_bytes());
    header_bytes[24..28].copy_from_slice(&0x12_u32.to_le_bytes()); // PREPARED|INQUEUE
    engine
        .mem_write(header_va, &header_bytes)
        .expect("write header");

    // Sample the clock BEFORE the write dispatch: the handler queues at
    // `its_now + duration`, and `its_now >= now`, so the not-due-yet and
    // due-by-+300 assertions below hold regardless of how much wall time the
    // dispatch itself burns (a descheduled debug-build test thread could
    // otherwise overshoot the 100 ms buffer duration between the two).
    let now =
        u32::try_from(crate::kernel32::clock::tick_count_32() & u64::from(u32::MAX)).unwrap_or(0);
    write_regs(&mut engine, 0x5500_0101, header_va, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutWrite"), 0);

    // 1. The PCM landed in the playback sink.
    assert_eq!(
        state.winmm().playback_sink(),
        pcm.as_slice(),
        "the submitted buffer must reach the playback sink"
    );
    // 2. The header is DONE and no longer INQUEUE.
    let mut flag_bytes = [0_u8; 4];
    engine
        .mem_read(header_va + 24, &mut flag_bytes)
        .expect("read dwFlags");
    let out_flags = u32::from_le_bytes(flag_bytes);
    assert_ne!(out_flags & 0x1, 0, "WHDR_DONE must be set");
    assert_eq!(
        out_flags & 0x10,
        0,
        "WHDR_INQUEUE must be cleared after write"
    );
    // 3. A WOM_DONE completion is queued (~100 ms out) for the function
    // callback, carrying the wave-out handle.
    // The completion is NOT due yet: the buffer is ~100 ms of audio and the
    // handler's clock sample is at or after `now`.
    assert!(
        state.pop_next_due_timer(now).is_none(),
        "a ~100 ms buffer must not complete immediately"
    );
    // Advancing the guest clock past the buffer's duration delivers it (the
    // slack dwarfs any dispatch pause between the two clock samples).
    let later = now.wrapping_add(1_000);
    let due = state
        .pop_next_due_timer(later)
        .expect("the WOM_DONE completion must fire ~200 ms out");
    assert_eq!(due.handle, 0x5500_0101, "the completion names the device");
    assert_eq!(
        due.kind,
        crate::winmm::DueTimerKind::WaveOutDone,
        "the pump dispatches it with the waveOutProc ABI"
    );
    assert_eq!(due.callback_va, callback_va, "the guest function VA");
    assert_eq!(due.user_data, 0x7A, "dwInstance round-trips");
}

/// `waveOutWrite` also plays the buffer: its PCM reaches the host sink
/// (`crate::audio_out`), converted from the wave-out device's format, so a real
/// session makes a sound instead of only filling a verification buffer.
#[test]
fn test_wave_out_write_plays_through_the_host_sink() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // waveOutOpen(phwo=0x5000, WAVE_MAPPER, format @ 0x2000, CALLBACK_NULL).
    let format_va = 0x2000_u64;
    let mut fmt = [0_u8; 18];
    fmt[0..2].copy_from_slice(&1_u16.to_le_bytes()); // wFormatTag = PCM
    fmt[2..4].copy_from_slice(&2_u16.to_le_bytes()); // stereo
    fmt[4..8].copy_from_slice(&48_000_u32.to_le_bytes());
    fmt[8..12].copy_from_slice(&192_000_u32.to_le_bytes());
    fmt[12..14].copy_from_slice(&4_u16.to_le_bytes());
    fmt[14..16].copy_from_slice(&16_u16.to_le_bytes());
    engine.mem_write(format_va, &fmt).expect("write format");
    write_regs(&mut engine, 0x5000, 0, format_va, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);

    // A 16-bit stereo buffer: two frames of +/-0.5 and silence.
    let header_va = 0x2100_u64;
    let data_va = 0x3000_u64;
    let pcm: Vec<u8> = [16_384_i16, -16_384, 0, 0]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    engine.mem_write(data_va, &pcm).expect("write pcm");
    let mut header_bytes = [0_u8; 48];
    header_bytes[0..8].copy_from_slice(&data_va.to_le_bytes());
    header_bytes[8..12].copy_from_slice(&8_u32.to_le_bytes());
    engine
        .mem_write(header_va, &header_bytes)
        .expect("write header");
    write_regs(&mut engine, 0x5500_0101, header_va, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutWrite"), 0);

    let captured = state.audio().sink().drain_capture();
    assert_eq!(
        captured.len(),
        4,
        "two stereo frames reached the sink: {captured:?}"
    );
    assert!((captured[0] - 0.5).abs() < 1e-3, "{captured:?}");
    assert!((captured[1] + 0.5).abs() < 1e-3, "{captured:?}");
    assert!(captured[2].abs() < 1e-6, "{captured:?}");
}

/// `waveOutReset` / `waveOutClose` drop pending `WOM_DONE` completions.
#[test]
fn test_wave_out_reset_drops_pending_completions() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let phwo = 0x5000_u64;
    engine
        .mem_write(STACK_TOP - 0x28, &0x0003_0000_u64.to_le_bytes())
        .expect("write fdwOpen");
    write_regs(&mut engine, phwo, 0, 0, 0xBEEF_0000, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);

    // Queue a completion directly (no PCM needed for the reset semantics),
    // scheduled 60 s out so it is not due during the test.
    let now =
        u32::try_from(crate::kernel32::clock::tick_count_32() & u64::from(u32::MAX)).unwrap_or(0);
    state.winmm().queue_wave_out_done(0x5500_0101, 60_000, now);
    assert!(
        state.pop_next_due_timer(now).is_none(),
        "the completion is due 60 s out"
    );
    // reset_wave_out through waveOutReset drops it even when due.
    write_regs(&mut engine, 0x5500_0101, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutReset"), 0);
    assert!(
        state.pop_next_due_timer(now.wrapping_add(60_001)).is_none(),
        "waveOutReset must drop the pending WOM_DONE"
    );
}

/// Wave 5 slice 2: `timeBeginPeriod` records the requested minimum period
/// (the pump clamps its park waits by it), `timeEndPeriod`/a zero period
/// clears it, and the timer wheel exposes `next_due_in_ms`/`peek_due` for
/// the pump's timed parks.
#[test]
fn test_time_begin_period_records_and_timer_wheel_probes() {
    let mut state = default_winapi_state();
    assert_eq!(state.winmm().timer_period_ms(), 0, "no period requested");
    assert_eq!(state.winmm().next_due_in_ms(0), None, "empty wheel");
    assert!(!state.winmm().peek_due(0), "empty wheel has nothing due");

    // timeBeginPeriod(2) through the dispatch table.
    let mut engine = test_engine();
    write_regs(&mut engine, 2, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "timeBeginPeriod"),
        0
    );
    assert_eq!(state.winmm().timer_period_ms(), 2, "the period is recorded");

    // Queue a completion 40 ms out (now = 1_000): the wheel sees it.
    // `queue_wave_out_done` only queues for a REGISTERED device handle, so
    // seed the fake wave-out the way `waveOutOpen` would (the wheel probes
    // below don't care about the dispatch itself).
    state.winmm().register_wave_out(
        0x5500_0101,
        crate::winmm::WaveFormat {
            channels: 2,
            samples_per_sec: 22_050,
            block_align: 4,
            bits_per_sample: 16,
        },
        0xBEEF_0000,
        0x7A,
        0x0003_0000, // CALLBACK_FUNCTION
    );
    state.winmm().queue_wave_out_done(0x5500_0101, 40, 1_000);
    assert_eq!(
        state.winmm().next_due_in_ms(1_000),
        Some(40),
        "the wheel reports the ms delta to the next entry"
    );
    assert!(!state.winmm().peek_due(1_010), "not due at +10 ms");
    assert!(state.winmm().peek_due(1_040), "due at +40 ms");

    // timeEndPeriod / a zero period clears the record.
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "timeEndPeriod"), 0);
    assert_eq!(state.winmm().timer_period_ms(), 0, "cleared");
}

#[test]
fn test_wave_out_callback_kind_classification() {
    // Pins `WaveOutCallbackKind::from_fdw_open` against the Windows
    // `CALLBACK_*` values so the routing (Function -> bridge callback,
    // Window -> MM_WOM_DONE to the HWND, Event -> event set) stays faithful.
    use crate::winmm::WaveOutCallbackKind as Kind;
    let cases = [
        (0x0000_0000_u64, Kind::Null),       // CALLBACK_NULL
        (0x0001_0000, Kind::Window),         // CALLBACK_WINDOW
        (0x0002_0000, Kind::Null),           // CALLBACK_THREAD (unsupported -> Null)
        (0x0003_0000, Kind::Function),       // CALLBACK_FUNCTION
        (0x0005_0000, Kind::Event),          // CALLBACK_EVENT
        (0x0003_0000 | 0x2, Kind::Function), // flags ride alongside the kind
        (0x4, Kind::Null),                   // no kind + flags -> Null
    ];
    for (fdw_open, expected) in cases {
        assert_eq!(
            Kind::from_fdw_open(fdw_open),
            expected,
            "fdwOpen = {fdw_open:#x}"
        );
    }
}
