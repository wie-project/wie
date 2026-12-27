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
/// buffer's PCM, keeps the header `WHDR_INQUEUE` while it plays, and queues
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
    // Win64 stack args live ABOVE rsp: arg5 (dwInstance) at [rsp+0x28], arg6
    // (fdwOpen) at [rsp+0x30] — the same convention the handler's
    // `read_stack_arg` uses (see set_time_set_event_flags).
    engine
        .mem_write(STACK_TOP + 0x30, &flags.to_le_bytes())
        .expect("write fdwOpen slot");
    engine
        .mem_write(STACK_TOP + 0x28, &0x7A_u64.to_le_bytes())
        .expect("write dwInstance slot");
    write_regs(&mut engine, phwo, 0, format_va, callback_va, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);

    // WAVEHDR @ 0x2100: lpData=0x3000, dwBufferLength=8820 (200ms at
    // 22050 Hz stereo 16-bit), dwFlags=WHDR_PREPARED.
    let header_va = 0x2100_u64;
    let data_va = 0x3000_u64;
    let pcm: Vec<u8> = (0..8820).map(|i| (i & 0xFF) as u8).collect();
    engine.mem_write(data_va, &pcm).expect("write pcm");
    let mut header_bytes = [0_u8; 48];
    header_bytes[0..8].copy_from_slice(&data_va.to_le_bytes());
    header_bytes[8..12].copy_from_slice(&8820_u32.to_le_bytes());
    header_bytes[24..28].copy_from_slice(&0x2_u32.to_le_bytes()); // PREPARED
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
    // 2. The buffer is still playing.
    assert_eq!(
        read_guest_u32(&mut engine, header_va + 24),
        0x12,
        "PREPARED|INQUEUE until the buffer has played"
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
    crate::winmm::finish_wave_buffer(&mut engine, state.winmm(), &due);
    assert_eq!(
        read_guest_u32(&mut engine, header_va + 24),
        0x3,
        "PREPARED|DONE when its completion is delivered"
    );
}

/// The format of the devices the buffer-queue tests register.
const STEREO_1000_HZ: crate::winmm::WaveFormat = crate::winmm::WaveFormat {
    tag: 1,
    channels: 2,
    samples_per_sec: 1_000,
    block_align: 4,
    bits_per_sample: 16,
};

/// Asking whether a format would do passes no place for a handle, and opens
/// nothing.
#[test]
fn a_wave_out_format_query_needs_no_handle() {
    const WAVE_FORMAT_QUERY: u64 = 1;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut fmt = [0_u8; 18];
    fmt[0..2].copy_from_slice(&1_u16.to_le_bytes());
    fmt[2..4].copy_from_slice(&2_u16.to_le_bytes());
    fmt[4..8].copy_from_slice(&48_000_u32.to_le_bytes());
    fmt[12..14].copy_from_slice(&4_u16.to_le_bytes());
    fmt[14..16].copy_from_slice(&16_u16.to_le_bytes());
    engine.mem_write(0x2000, &fmt).expect("write format");
    engine
        .mem_write(STACK_TOP + 0x30, &WAVE_FORMAT_QUERY.to_le_bytes())
        .expect("write fdwOpen slot");
    write_regs(&mut engine, 0, 0, 0x2000, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);

    write_regs(&mut engine, 0x5500_0101, 0, 0, 0, 0);
    assert_ne!(
        dispatch_winmm(&mut engine, &mut state, "waveOutPause"),
        0,
        "no device is open"
    );
}

/// Buffers play one after the other, and a pause holds back those that remain.
#[test]
fn wave_out_buffers_play_in_turn_and_wait_out_a_pause() {
    let mut state = default_winapi_state();
    let handle = 0x5500_0101;
    let mut engine = test_engine();
    let now = u32::try_from(crate::kernel32::clock::tick_count_32()).expect("a 32-bit tick");
    state
        .winmm()
        .register_wave_out(handle, STEREO_1000_HZ, 0, 0, 0x0003_0000);
    // 60 s each, so no pause of the test thread reaches the end of one.
    state
        .winmm()
        .queue_wave_out_buffer(handle, 0x2100, 60_000, now);
    state
        .winmm()
        .queue_wave_out_buffer(handle, 0x2200, 60_000, now);
    let first = state.pop_next_due_timer(now + 60_000).expect("the first");
    assert_eq!(first.header_va, 0x2100);
    assert!(state.pop_next_due_timer(now + 60_000).is_none());

    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutPause"), 0);
    assert!(
        state.pop_next_due_timer(now + 200_000).is_none(),
        "a paused device finishes nothing"
    );
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutRestart"), 0);
    let second = state.pop_next_due_timer(now + 200_000).expect("the second");
    assert_eq!(second.header_va, 0x2200);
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

/// `waveOutReset` hands every buffer back at once: its header is `WHDR_DONE`
/// and its `WOM_DONE` due.
#[test]
fn test_wave_out_reset_returns_pending_buffers() {
    const WHDR_PREPARED_INQUEUE: u32 = 0x12;
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let handle = 0x5500_0101;
    let header_va = 0x2100_u64;
    engine
        .mem_write(header_va + 24, &WHDR_PREPARED_INQUEUE.to_le_bytes())
        .expect("write dwFlags");
    let now = u32::try_from(crate::kernel32::clock::tick_count_32()).expect("a 32-bit tick");
    state
        .winmm()
        .register_wave_out(handle, STEREO_1000_HZ, 0, 0, 0x0003_0000);
    state
        .winmm()
        .queue_wave_out_buffer(handle, header_va, 60_000, now);
    assert!(state.pop_next_due_timer(now).is_none(), "due 60 s out");

    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutReset"), 0);
    assert_eq!(read_guest_u32(&mut engine, header_va + 24), 0x3);
    assert!(state.pop_next_due_timer(now + 30_000).is_some());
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
    // `queue_wave_out_buffer` only queues for a REGISTERED device handle, so
    // seed the fake wave-out the way `waveOutOpen` would (the wheel probes
    // below don't care about the dispatch itself).
    state.winmm().register_wave_out(
        0x5500_0101,
        STEREO_1000_HZ,
        0xBEEF_0000,
        0x7A,
        0x0003_0000, // CALLBACK_FUNCTION
    );
    state
        .winmm()
        .queue_wave_out_buffer(0x5500_0101, 0, 40, 1_000);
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

// ── mmio: the RIFF file I/O the MCI codecs parse media with ──────────────

/// Guest buffer layout for the `mmio` tests: the file name, the `MMIOINFO`,
/// the two `MMCKINFO`s (parent + child) and the read buffer, all inside the
/// fixture's guest pages.
const MMIO_PATH_VA: u64 = 0x6000;
const MMIO_INFO_VA: u64 = 0x7000;
const MMIO_PARENT_VA: u64 = 0x7100;
const MMIO_CHILD_VA: u64 = 0x7200;
const MMIO_BUFFER_VA: u64 = 0x8000;

/// `mmioFOURCC` for a four-character id.
fn fourcc(tag: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*tag)
}

/// A `WinApiState` whose volumes point at a fresh temp bottle, with the guest
/// current directory at `C:\` — the shape every `mmio` path resolution takes.
fn state_with_bottle(tag: &str) -> (std::path::PathBuf, WinApiState) {
    let root = std::env::temp_dir().join(format!("wie-winmm-{tag}-{}", std::process::id()));
    let _unused = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("drive_c")).expect("create bottle drive_c");
    let mut state = default_winapi_state();
    state.file_io.bottle_root = Some(root.clone());
    state.file_io.volumes = VolumeConfig {
        bottle_root: Some(root.clone()),
        drive_d_root: None,
    };
    state.file_io.current_directory_wide = r"C:\".encode_utf16().collect();
    (root, state)
}

/// Write an `MMCKINFO` (`ckid`, `cksize`, `fccType`, `dwDataOffset`,
/// `dwFlags`) at `va`.
fn write_mmckinfo(engine: &mut IcedCpu, va: u64, words: [u32; 5]) {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    engine.mem_write(va, &bytes).expect("write MMCKINFO");
}

/// Read one `u32` field out of a guest structure.
fn read_guest_u32(engine: &mut IcedCpu, va: u64) -> u32 {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes).expect("read guest u32");
    u32::from_le_bytes(bytes)
}

/// Read one `u64` field out of a guest structure.
fn read_guest_u64(engine: &mut IcedCpu, va: u64) -> u64 {
    let mut bytes = [0_u8; 8];
    engine.mem_read(va, &mut bytes).expect("read guest u64");
    u64::from_le_bytes(bytes)
}

/// `mmioOpenW(name, info, flags)` through the dispatch table.
fn mmio_open(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, flags: u32) -> u64 {
    write_guest_utf16(engine, MMIO_PATH_VA, name);
    let flags = u64::from(flags);
    write_regs(engine, MMIO_PATH_VA, MMIO_INFO_VA, flags, 0, 0);
    dispatch_winmm(engine, state, "mmioOpenW")
}

/// A 48-byte RIFF/WAVE file: a `fmt ` chunk (16 bytes) and a `data` chunk
/// (4 bytes), the two chunks every AVI/WAV parser descends into.
fn riff_wave_bytes() -> Vec<u8> {
    let mut bytes = Vec::new();
    // RIFF header: id, size (file length - 8), form type.
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&40_u32.to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    // fmt chunk: PCM, mono, 8000 Hz, 1 byte/frame, 8-bit.
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // wFormatTag = PCM
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // nChannels
    bytes.extend_from_slice(&8000_u32.to_le_bytes()); // nSamplesPerSec
    bytes.extend_from_slice(&8000_u32.to_le_bytes()); // nAvgBytesPerSec
    bytes.extend_from_slice(&1_u16.to_le_bytes()); // nBlockAlign
    bytes.extend_from_slice(&8_u16.to_le_bytes()); // wBitsPerSample
    // data chunk.
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&4_u32.to_le_bytes());
    bytes.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    bytes
}

/// The `mmio` round trip an MCI codec performs: open through the bottle,
/// `MMIO_FINDRIFF` into the form, `MMIO_FINDCHUNK` for each child, read it,
/// ascend out, and seek back to the top — every position and every `MMCKINFO`
/// field checked against the Windows contract.
#[test]
fn test_mmio_riff_round_trip() {
    let (root, mut state) = state_with_bottle("mmio-riff");
    let mut engine = test_engine();
    let media = root.join("drive_c").join("clip.wav");
    std::fs::write(&media, riff_wave_bytes()).expect("write the RIFF fixture");

    // Open for reading: the MMIOINFO comes back carrying the handle.
    let handle = mmio_open(&mut engine, &mut state, r"C:\clip.wav", 0);
    assert!(handle >= 0x5500_1001, "a nonzero HMMIO: {handle:#x}");
    assert_eq!(
        read_guest_u64(&mut engine, MMIO_INFO_VA + 104),
        handle,
        "MMIOINFO.hmmio carries the handle"
    );
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_INFO_VA + 16),
        0,
        "MMIOINFO.wErrorRet is clean on success"
    );

    // MMIO_FINDRIFF into the form: the walk starts at the file top.
    write_mmckinfo(&mut engine, MMIO_PARENT_VA, [0, 0, fourcc(b"WAVE"), 0, 0]);
    write_regs(
        &mut engine,
        handle,
        MMIO_PARENT_VA,
        0,
        u64::from(crate::winmm::mmio::MMIO_FINDRIFF),
        0,
    );
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioDescend"), 0);
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_PARENT_VA),
        fourcc(b"RIFF"),
        "ckid is the chunk id"
    );
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_PARENT_VA + 4),
        40,
        "cksize excludes the 8-byte header"
    );
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_PARENT_VA + 8),
        fourcc(b"WAVE"),
        "fccType is the form type"
    );
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_PARENT_VA + 12),
        8,
        "a RIFF chunk's data offset is the form type's offset"
    );

    // The position is now 12 (past the form type), so the child search finds
    // `fmt ` at 12.
    write_mmckinfo(&mut engine, MMIO_CHILD_VA, [fourcc(b"fmt "), 0, 0, 0, 0]);
    write_regs(
        &mut engine,
        handle,
        MMIO_CHILD_VA,
        MMIO_PARENT_VA,
        u64::from(crate::winmm::mmio::MMIO_FINDCHUNK),
        0,
    );
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioDescend"), 0);
    assert_eq!(read_guest_u32(&mut engine, MMIO_CHILD_VA + 4), 16, "cksize");
    assert_eq!(read_guest_u32(&mut engine, MMIO_CHILD_VA + 12), 20);
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_CHILD_VA + 8),
        0,
        "a non-RIFF chunk has no form type"
    );

    // Read the chunk's data: PCM, mono.
    write_regs(&mut engine, handle, MMIO_BUFFER_VA, 16, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioRead"), 16);
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_BUFFER_VA) & 0xFFFF,
        1,
        "wFormatTag = PCM"
    );

    // Ascend out of `fmt ` (16 bytes, so no pad) and find `data` at 36.
    write_regs(&mut engine, handle, MMIO_CHILD_VA, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioAscend"), 0);
    write_mmckinfo(&mut engine, MMIO_CHILD_VA, [fourcc(b"data"), 0, 0, 0, 0]);
    write_regs(
        &mut engine,
        handle,
        MMIO_CHILD_VA,
        MMIO_PARENT_VA,
        u64::from(crate::winmm::mmio::MMIO_FINDCHUNK),
        0,
    );
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioDescend"), 0);
    assert_eq!(read_guest_u32(&mut engine, MMIO_CHILD_VA + 4), 4, "cksize");
    assert_eq!(read_guest_u32(&mut engine, MMIO_CHILD_VA + 12), 44);
    write_regs(&mut engine, handle, MMIO_BUFFER_VA, 4, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioRead"), 4);
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_BUFFER_VA),
        0x4433_2211,
        "the chunk's bytes, in file order"
    );

    // Seek back to the top (SEEK_SET, 0) and re-read the form id.
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioSeek"), 0);

    // A chunk that is not in the file: the walk runs out of file.
    write_mmckinfo(&mut engine, MMIO_CHILD_VA, [fourcc(b"junk"), 0, 0, 0, 0]);
    write_regs(
        &mut engine,
        handle,
        MMIO_CHILD_VA,
        0,
        u64::from(crate::winmm::mmio::MMIO_FINDCHUNK),
        0,
    );
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mmioDescend"),
        265,
        "MMIOERR_CHUNKNOTFOUND"
    );

    // Close releases the handle; a second close reports it.
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioClose"), 0);
    assert_eq!(state.winmm().open_mmio_count(), 0);
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mmioClose"),
        272,
        "MMIOERR_INVALIDFILE"
    );
    let _unused = std::fs::remove_dir_all(&root);
}

/// `mmioOpenW` on a file the bottle does not hold: NULL with
/// `MMIOERR_FILENOTFOUND`, unless `MMIO_CREATE` asks for the file, which is
/// created under the bottle's `drive_c` — never at a host path.
#[test]
fn test_mmio_open_w_missing_and_create() {
    let (root, mut state) = state_with_bottle("mmio-create");
    let mut engine = test_engine();

    let missing = mmio_open(&mut engine, &mut state, r"C:\new.bin", 0);
    assert_eq!(missing, 0, "a missing file opens as NULL");
    assert_eq!(
        read_guest_u32(&mut engine, MMIO_INFO_VA + 16),
        257,
        "MMIOERR_FILENOTFOUND"
    );
    assert_eq!(state.winmm().open_mmio_count(), 0);

    let created = mmio_open(
        &mut engine,
        &mut state,
        r"C:\new.bin",
        crate::winmm::mmio::MMIO_CREATE | crate::winmm::mmio::MMIO_WRITE,
    );
    assert!(created >= 0x5500_1001, "MMIO_CREATE opens: {created:#x}");
    assert!(
        root.join("drive_c").join("new.bin").is_file(),
        "the file was created inside the bottle, not at a host path"
    );
    write_regs(&mut engine, created, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioClose"), 0);
    let _unused = std::fs::remove_dir_all(&root);
}

/// `mmioOpenW` with a NULL name is the memory file the buffered RIFF path
/// uses: it opens, reads nothing, and closes like any other handle.
#[test]
fn test_mmio_open_w_memory_file() {
    let (_root, mut state) = state_with_bottle("mmio-memory");
    let mut engine = test_engine();
    write_regs(&mut engine, 0, MMIO_INFO_VA, 0, 0, 0);
    let handle = dispatch_winmm(&mut engine, &mut state, "mmioOpenW");
    assert!(handle >= 0x5500_1001, "a memory file gets a handle");
    write_regs(&mut engine, handle, MMIO_BUFFER_VA, 16, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mmioRead"),
        0,
        "an empty memory file reads nothing"
    );
    write_regs(&mut engine, handle, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "mmioClose"), 0);
}

// ── mci: the driver services `mciavi32`/`mciqtz32` call back into winmm ──

/// `mciSetDriverData` / `mciGetDriverData` are the per-device slot the MCI
/// drivers park their private struct in.
#[test]
fn test_mci_driver_data_round_trip() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let device = 3_u64;
    let private = 0x1234_5678_9ABC_u64;

    // Nothing stored yet.
    write_regs(&mut engine, device, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciGetDriverData"),
        0
    );

    write_regs(&mut engine, device, private, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciSetDriverData"),
        1,
        "TRUE for a real device id"
    );
    write_regs(&mut engine, device, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciGetDriverData"),
        private,
        "the pointer comes back unchanged"
    );

    // A different device has its own slot.
    write_regs(&mut engine, 4, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciGetDriverData"),
        0
    );

    // Id 0 and MCI_ALL_DEVICE_ID name no single device.
    write_regs(&mut engine, 0, private, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciSetDriverData"),
        0
    );
    write_regs(&mut engine, 0xFFFF, private, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciSetDriverData"),
        0
    );
}

/// `mciLoadCommandResource` hands out a live table handle that
/// `mciFreeCommandResource` releases exactly once.
#[test]
fn test_mci_command_resource_load_and_free() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    // mciLoadCommandResource(hInstance = 0x1400_0000, L"MCIAVI", 0).
    write_guest_utf16(&mut engine, 0x6000, "MCIAVI");
    write_regs(&mut engine, 0x1400_0000, 0x6000, 0, 0, 0);
    let table = dispatch_winmm(&mut engine, &mut state, "mciLoadCommandResource");
    assert!(table >= 0x5500_2001, "a nonzero command table: {table:#x}");
    assert_eq!(state.winmm().live_mci_command_resources(), 1);

    write_regs(&mut engine, table, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciFreeCommandResource"),
        1,
        "the live table frees"
    );
    assert_eq!(state.winmm().live_mci_command_resources(), 0);
    write_regs(&mut engine, table, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciFreeCommandResource"),
        0,
        "a second free reports the table is gone"
    );

    // A load naming neither a module nor a resource has nothing to load.
    write_regs(&mut engine, 0, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciLoadCommandResource"),
        0
    );
}

/// `mciDriverNotify` posts `MM_MCINOTIFY` to the callback window with the
/// notification code and the device id, and delivers nothing for a NULL window.
#[test]
fn test_mci_driver_notify_posts_mci_notify() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let tid = state.kernel.threads.current_tid();

    // A NULL callback window: Windows delivers nothing and reports failure.
    write_regs(&mut engine, 0, 7, 1, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciDriverNotify"),
        0
    );
    assert!(
        state.lock_message_queue().queues.messages(tid).is_empty(),
        "nothing was queued for a NULL window"
    );

    // An unowned window handle: the message lands on the calling thread's
    // queue (there is no window record to route it elsewhere).
    write_regs(&mut engine, 0x6610_00A1, 7, 1, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "mciDriverNotify"),
        1,
        "the notification was delivered"
    );
    let queued = state.lock_message_queue().queues.messages(tid).to_vec();
    assert_eq!(queued.len(), 1, "one message queued: {queued:?}");
    assert_eq!(queued.first().map(|message| message.message), Some(0x3B9));
    assert_eq!(
        queued.first().map(|message| message.word_parameter),
        Some(1),
        "wParam is MCI_NOTIFY_SUCCESSFUL"
    );
    assert_eq!(
        queued.first().map(|message| message.long_parameter),
        Some(7),
        "lParam is the device id"
    );
}

// ── waveOut transport + MIDI enumeration ────────────────────────────────

/// `waveOutPause`/`waveOutRestart` acknowledge an open device and reject a
/// handle that was never opened.
#[test]
fn test_wave_out_pause_restart_validate_handle() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    write_regs(&mut engine, 0x9999, 0, 0, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "waveOutPause"),
        5,
        "MMSYSERR_INVALHANDLE for an unopened device"
    );
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "waveOutRestart"),
        5,
        "MMSYSERR_INVALHANDLE for an unopened device"
    );

    write_regs(&mut engine, 0x5000, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutOpen"), 0);
    write_regs(&mut engine, 0x5500_0101, 0, 0, 0, 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutPause"), 0);
    assert_eq!(dispatch_winmm(&mut engine, &mut state, "waveOutRestart"), 0);
}

/// `midiIn`/`midiOut` report no devices, and `GetDevCaps` answers in the
/// documented order: `MMSYSERR_INVALPARAM` for a bad output buffer,
/// `MMSYSERR_BADDEVICEID` for an id past the (zero) device count.
#[test]
fn test_midi_enumerates_no_devices() {
    let mut engine = test_engine();
    let mut state = default_winapi_state();

    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiInGetNumDevs"),
        0
    );
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiOutGetNumDevs"),
        0
    );

    // A full-size MIDIOUTCAPSW buffer (84 bytes) for an id past the count.
    write_regs(&mut engine, 0, MMIO_BUFFER_VA, 84, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiOutGetDevCapsW"),
        2,
        "MMSYSERR_BADDEVICEID"
    );
    // A short buffer (and a NULL one) is rejected first.
    write_regs(&mut engine, 0, MMIO_BUFFER_VA, 40, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiOutGetDevCapsW"),
        11,
        "MMSYSERR_INVALPARAM"
    );
    write_regs(&mut engine, 0, 0, 84, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiOutGetDevCapsW"),
        11,
        "MMSYSERR_INVALPARAM"
    );

    // MIDIINCAPSW is 76 bytes.
    write_regs(&mut engine, 0, MMIO_BUFFER_VA, 76, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiInGetDevCapsW"),
        2,
        "MMSYSERR_BADDEVICEID"
    );
    write_regs(&mut engine, 0, MMIO_BUFFER_VA, 75, 0, 0);
    assert_eq!(
        dispatch_winmm(&mut engine, &mut state, "midiInGetDevCapsW"),
        11,
        "MMSYSERR_INVALPARAM"
    );
}

/// Every `winmm.dll` import of Wine 11.0's `quartz`, `amstream`, `qedit`,
/// `qasf`, `wmvcore`, `mciqtz32`, `mciavi32`, the DirectMusic DLLs, `dplayx`,
/// `dpnet` and `xactengine3_7` — read out of their import tables with
/// `x86_64-w64-mingw32-objdump -p` — is reported by
/// [`crate::is_winapi_implemented`].
///
/// This is the drift guard the census cannot provide: a row spelled
/// differently from the import (the table entry is matched against a
/// lowercased export name, so a typo is invisible to the census and to every
/// dispatch test that uses the same spelling) still makes `wie inspect` report
/// the wrong surface, and the guest hard-fails on the real name. The names here
/// are the import tables' spellings, not the table's.
#[test]
fn test_every_imported_winmm_export_is_reported_implemented() {
    // Already covered before this slice.
    let existing = [
        "DefDriverProc",
        "timeGetTime",
        "waveOutClose",
        "waveOutOpen",
        "waveOutPrepareHeader",
        "waveOutReset",
        "waveOutUnprepareHeader",
        "waveOutWrite",
    ];
    // The gap this slice closed.
    let added = [
        "mciDriverNotify",
        "mciFreeCommandResource",
        "mciGetDriverData",
        "mciLoadCommandResource",
        "mciSetDriverData",
        "midiInGetDevCapsW",
        "midiInGetNumDevs",
        "midiOutGetDevCapsW",
        "midiOutGetNumDevs",
        "mmioAscend",
        "mmioClose",
        "mmioDescend",
        "mmioOpenW",
        "mmioRead",
        "mmioSeek",
        "waveOutPause",
        "waveOutRestart",
    ];
    for name in existing.into_iter().chain(added) {
        assert!(
            crate::is_winapi_implemented("winmm.dll", name),
            "winmm.dll!{name} is imported by the MCI/DirectMusic/DirectPlay \
             guest DLLs but not reported as implemented"
        );
    }
}

/// Without a host device, a started wave-in fills its buffers with silence, one
/// after the other at the pace of the clock, and says how much it recorded.
#[test]
fn a_wave_in_fills_its_buffers_once_started() {
    const HEADERS: [u64; 3] = [0x2100, 0x2200, 0x2300];
    let mut engine = test_engine();
    let mut state = default_winapi_state();
    let mut call = |engine: &mut _, state: &mut _, name: &str, rcx: u64, rdx: u64, r8: u64| {
        write_regs(engine, rcx, rdx, r8, 0xBEEF_0000, 0);
        dispatch_winmm(engine, state, name)
    };
    // 1000 Hz mono 8-bit, whose silence is 0x80; CALLBACK_FUNCTION.
    let mut fmt = [0_u8; 18];
    fmt[0..2].copy_from_slice(&1_u16.to_le_bytes());
    fmt[2..4].copy_from_slice(&1_u16.to_le_bytes());
    fmt[4..8].copy_from_slice(&1_000_u32.to_le_bytes());
    fmt[12..14].copy_from_slice(&1_u16.to_le_bytes());
    fmt[14..16].copy_from_slice(&8_u16.to_le_bytes());
    engine.mem_write(0x2000, &fmt).unwrap();
    engine
        .mem_write(STACK_TOP + 0x30, &0x0003_0000_u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        call(&mut engine, &mut state, "waveInOpen", 0x5000, 0, 0x2000),
        0
    );
    let mut handle = [0_u8; 8];
    engine.mem_read(0x5000, &mut handle).unwrap();
    let handle = u64::from_le_bytes(handle);
    assert_eq!(
        call(&mut engine, &mut state, "waveInOpen", 0x5000, 0, 0x2000),
        4,
        "MMSYSERR_ALLOCATED"
    );

    for header_va in HEADERS {
        let mut header = [0_u8; 48];
        header[0..8].copy_from_slice(&0x3000_u64.to_le_bytes());
        header[8..12].copy_from_slice(&500_u32.to_le_bytes());
        engine.mem_write(header_va, &header).unwrap();
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "waveInAddBuffer",
                handle,
                header_va,
                48
            ),
            34,
            "WAVERR_UNPREPARED"
        );
        for name in ["waveInPrepareHeader", "waveInAddBuffer"] {
            assert_eq!(
                call(&mut engine, &mut state, name, handle, header_va, 48),
                0
            );
        }
    }
    let now = u32::try_from(crate::kernel32::clock::tick_count_32()).expect("a 32-bit tick");
    assert_eq!(
        state.pop_next_due_timer(now + 60_000),
        None,
        "not started yet"
    );
    assert_eq!(
        call(&mut engine, &mut state, "waveInStart", handle, 0, 0),
        0
    );
    assert_eq!(state.pop_next_due_timer(now + 499), None);

    let due = state.pop_next_due_timer(now + 60_000).expect("the first");
    assert_eq!((due.header_va, due.wave_message()), (HEADERS[0], 0x3C0));
    crate::winmm::finish_wave_buffer(&mut engine, state.winmm(), &due);
    assert_eq!(read_guest_u32(&mut engine, HEADERS[0] + 12), 500);
    assert_eq!(read_guest_u32(&mut engine, HEADERS[0] + 24), 0x3);
    assert_eq!(read_guest_u32(&mut engine, 0x3000 + 496), 0x8080_8080);

    // Stopping gives the second back, a reset the third; both only once.
    assert_eq!(call(&mut engine, &mut state, "waveInStop", handle, 0, 0), 0);
    assert_eq!(read_guest_u32(&mut engine, HEADERS[1] + 24), 0x3);
    assert_eq!(read_guest_u32(&mut engine, HEADERS[2] + 24), 0x12);
    assert_eq!(
        call(&mut engine, &mut state, "waveInClose", handle, 0, 0),
        33,
        "WAVERR_STILLPLAYING"
    );
    assert_eq!(
        call(&mut engine, &mut state, "waveInReset", handle, 0, 0),
        0
    );
    assert_eq!(read_guest_u32(&mut engine, HEADERS[2] + 12), 0);
    for header_va in &HEADERS[1..] {
        let due = state.pop_next_due_timer(now + 60_000).expect("given back");
        assert_eq!((due.header_va, due.returned), (*header_va, true));
    }
    assert_eq!(
        call(&mut engine, &mut state, "waveInClose", handle, 0, 0),
        0
    );
}
