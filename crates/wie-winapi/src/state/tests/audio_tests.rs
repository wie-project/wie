//! Host audio output tests: `dsound` and WASAPI hand their PCM to the shared
//! sink (`crate::audio_out`), which is what makes guest audio audible.
//!
//! Every test runs the guest-visible path — the flat export or the COM vtable
//! slot — and then asserts on the samples the sink captured, so a regression in
//! the wiring (a format tag dropped, a gain not applied, a region not read)
//! fails here rather than in a silent session.
use super::*;

use crate::audio::{
    CLSID_MMDEVICE_ENUMERATOR, IID_IAUDIO_CLIENT, IID_IAUDIO_RENDER_CLIENT,
    IID_IMMDEVICE_ENUMERATOR,
};

/// A state whose guest heap has no attached control block, so a handler's
/// `alloc_coherent` takes the host bump path: the `dsound` and WASAPI objects
/// these tests create are allocated from it.
fn audio_state() -> WinApiState {
    crate::test_support::test_state()
}

/// Dispatch one `avrt`/`mmdevapi`/`dsound` export or COM slot name.
fn dispatch_audio(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
    let mut ctx = HandlerContext::new(engine, default_env(), state);
    crate::audio::dispatch_audio(&mut ctx, name)
        .expect("dispatch must succeed")
        .expect("handled")
        .return_value
}

/// Write one Win64 stack argument (`index` >= 4) above `rsp`.
fn write_stack(engine: &mut IcedCpu, index: u64, value: u64) {
    let slot = STACK_TOP + 0x28 + 8 * (index - 4);
    engine
        .mem_write(slot, &value.to_le_bytes())
        .expect("write stack argument");
}

/// Read a guest `u64` (a COM object pointer a handler wrote).
fn read_guest_u64(engine: &mut IcedCpu, address: u64) -> u64 {
    let mut raw = [0_u8; 8];
    engine.mem_read(address, &mut raw).expect("read guest u64");
    u64::from_le_bytes(raw)
}

/// Guest address of the `WAVEFORMATEX` the `dsound` tests create buffers with:
/// 48 kHz stereo 16-bit PCM.
const DSOUND_FORMAT_VA: u64 = 0x2100;

/// Create an `IDirectSound8` and an `IDirectSoundBuffer8` on it, returning the
/// buffer.
fn create_dsound_buffer(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
    write_regs(engine, 0, 0x5000, 0, 0, 0);
    assert_eq!(
        dispatch_audio(engine, state, "DirectSoundCreate"),
        0,
        "DirectSoundCreate"
    );
    let device = read_guest_u64(engine, 0x5000);
    assert_ne!(device, 0, "a device COM object");

    let mut format = [0_u8; 18];
    format[0..2].copy_from_slice(&1_u16.to_le_bytes()); // WAVE_FORMAT_PCM
    format[2..4].copy_from_slice(&2_u16.to_le_bytes()); // stereo
    format[4..8].copy_from_slice(&48_000_u32.to_le_bytes());
    format[8..12].copy_from_slice(&192_000_u32.to_le_bytes());
    format[12..14].copy_from_slice(&4_u16.to_le_bytes()); // block align
    format[14..16].copy_from_slice(&16_u16.to_le_bytes()); // bits
    engine
        .mem_write(DSOUND_FORMAT_VA, &format)
        .expect("write format");

    // DSBUFFERDESC: dwSize@0, dwFlags@4, dwBufferBytes@8, dwReserved@12,
    // lpwfxFormat@16.
    let mut desc = [0_u8; 36];
    desc[0..4].copy_from_slice(&36_u32.to_le_bytes());
    desc[8..12].copy_from_slice(&4096_u32.to_le_bytes());
    desc[16..24].copy_from_slice(&DSOUND_FORMAT_VA.to_le_bytes());
    engine.mem_write(0x2200, &desc).expect("write desc");
    write_regs(engine, device, 0x2200, 0x5100, 0, 0);
    assert_eq!(
        dispatch_audio(engine, state, "IDirectSound8::Slot03"),
        0,
        "CreateSoundBuffer"
    );
    read_guest_u64(engine, 0x5100)
}

/// `Lock` a `dsound` buffer and return the guest pointer the guest writes to.
fn lock_buffer(engine: &mut IcedCpu, state: &mut WinApiState, buffer: u64, length: u64) -> u64 {
    write_regs(engine, buffer, 0, length, 0x5200, 0);
    write_stack(engine, 4, 0x5300); // pdwAudioBytes1
    write_stack(engine, 5, 0x5210); // ppvAudioPtr2
    write_stack(engine, 6, 0x5310); // pdwAudioBytes2
    write_stack(engine, 7, 0); // dwFlags
    assert_eq!(
        dispatch_audio(engine, state, "IDirectSoundBuffer8::Slot11"),
        0,
        "Lock"
    );
    read_guest_u64(engine, 0x5200)
}

#[test]
fn test_dsound_unlock_plays_through_the_host_sink() {
    let mut engine = test_engine();
    let mut state = audio_state();
    let buffer = create_dsound_buffer(&mut engine, &mut state);

    // Play, then write and unlock: a running buffer's content plays at once.
    write_regs(&mut engine, buffer, 0, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot12"),
        0,
        "Play"
    );
    let data = lock_buffer(&mut engine, &mut state, buffer, 8);
    let pcm: Vec<u8> = [16_384_i16, -16_384, 0, 0]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    engine.mem_write(data, &pcm).expect("write guest PCM");
    write_regs(&mut engine, buffer, data, 8, 0, 0);
    write_stack(&mut engine, 4, 0); // dwAudioBytes2
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot19"),
        0,
        "Unlock"
    );

    let captured = state.audio().sink().drain_capture();
    assert_eq!(
        captured.len(),
        4,
        "two stereo frames were played: {captured:?}"
    );
    assert!((captured[0] - 0.5).abs() < 1e-3, "{captured:?}");
    assert!((captured[1] + 0.5).abs() < 1e-3, "{captured:?}");
    assert!(captured[2].abs() < 1e-6, "{captured:?}");
}

#[test]
fn test_dsound_content_written_before_play_plays_on_play() {
    let mut engine = test_engine();
    let mut state = audio_state();
    let buffer = create_dsound_buffer(&mut engine, &mut state);

    // The "fill the buffer, then play it" shape: nothing plays at Unlock.
    let data = lock_buffer(&mut engine, &mut state, buffer, 8);
    let pcm: Vec<u8> = [8_192_i16, 8_192, 8_192, 8_192]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    engine.mem_write(data, &pcm).expect("write guest PCM");
    write_regs(&mut engine, buffer, data, 8, 0, 0);
    write_stack(&mut engine, 4, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot19"),
        0,
        "Unlock"
    );
    assert!(
        state.audio().sink().drain_capture().is_empty(),
        "a stopped buffer must not play"
    );

    write_regs(&mut engine, buffer, 0, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot12"),
        0,
        "Play"
    );
    let captured = state.audio().sink().drain_capture();
    assert_eq!(captured.len(), 4, "two frames play on Play: {captured:?}");
    assert!((captured[0] - 0.25).abs() < 1e-3, "{captured:?}");
    assert!((captured[1] - 0.25).abs() < 1e-3, "{captured:?}");
}

#[test]
fn test_dsound_volume_and_pan_change_what_plays() {
    let mut engine = test_engine();
    let mut state = audio_state();
    let buffer = create_dsound_buffer(&mut engine, &mut state);

    // -600 centibels is -6 dB, i.e. half amplitude; pan +10000 is hard right.
    let volume = u64::from((-600_i32).cast_unsigned());
    write_regs(&mut engine, buffer, volume, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot15"),
        0,
        "SetVolume"
    );
    write_regs(&mut engine, buffer, 10_000, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot16"),
        0,
        "SetPan"
    );
    write_regs(&mut engine, buffer, 0, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot12"),
        0,
        "Play"
    );
    let data = lock_buffer(&mut engine, &mut state, buffer, 4);
    let pcm: Vec<u8> = [32_767_i16, 32_767]
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    engine.mem_write(data, &pcm).expect("write guest PCM");
    write_regs(&mut engine, buffer, data, 4, 0, 0);
    write_stack(&mut engine, 4, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IDirectSoundBuffer8::Slot19"),
        0,
        "Unlock"
    );

    let captured = state.audio().sink().drain_capture();
    assert_eq!(captured.len(), 2, "{captured:?}");
    assert!(
        captured[0].abs() < 1e-3,
        "hard right silences the left channel: {captured:?}"
    );
    assert!(
        (0.4..0.6).contains(&captured[1]),
        "half volume on the right channel: {captured:?}"
    );
}

#[test]
fn test_wasapi_release_buffer_plays_through_the_host_sink() {
    let mut engine = test_engine();
    let mut state = audio_state();

    // DllGetClassObject(CLSID_MMDeviceEnumerator, IID_IClassFactory, &factory)
    engine
        .mem_write(0x2000, &CLSID_MMDEVICE_ENUMERATOR)
        .expect("write clsid");
    engine
        .mem_write(0x2100, &crate::host_com::IID_ICLASSFACTORY)
        .expect("write iid");
    write_regs(&mut engine, 0x2000, 0x2100, 0x5000, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "DllGetClassObject"),
        0,
        "DllGetClassObject"
    );
    let factory = read_guest_u64(&mut engine, 0x5000);
    assert_ne!(factory, 0, "a class factory");

    // factory->CreateInstance(NULL, IID_IMMDeviceEnumerator, &enumerator)
    engine
        .mem_write(0x2110, &IID_IMMDEVICE_ENUMERATOR)
        .expect("write iid");
    write_regs(&mut engine, factory, 0, 0x2110, 0x5010, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioClassFactory::Slot03"),
        0,
        "CreateInstance"
    );
    let enumerator = read_guest_u64(&mut engine, 0x5010);

    // GetDefaultAudioEndpoint(eRender, eConsole, &device)
    write_regs(&mut engine, enumerator, 0, 0, 0x5020, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IMMDeviceEnumerator::Slot04"),
        0,
        "GetDefaultAudioEndpoint"
    );
    let device = read_guest_u64(&mut engine, 0x5020);

    // Activate(IID_IAudioClient, CLSCTX_ALL, NULL, &client)
    engine
        .mem_write(0x2120, &IID_IAUDIO_CLIENT)
        .expect("write iid");
    write_regs(&mut engine, device, 0x2120, 0, 0, 0);
    write_stack(&mut engine, 4, 0x5030);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IMMDevice::Slot03"),
        0,
        "Activate"
    );
    let client = read_guest_u64(&mut engine, 0x5030);

    // GetService(IID_IAudioRenderClient, &render_client)
    engine
        .mem_write(0x2130, &IID_IAUDIO_RENDER_CLIENT)
        .expect("write iid");
    write_regs(&mut engine, client, 0x2130, 0x5040, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioClient::Slot14"),
        0,
        "GetService"
    );
    let render = read_guest_u64(&mut engine, 0x5040);

    // SetEventHandle(event): set for each period, until Stop.
    let (handle, event) = state.kernel.sync.register_event(false, false);
    write_regs(&mut engine, client, handle, 0, 0, 0);
    let _ = dispatch_audio(&mut engine, &mut state, "IAudioClient::Slot13");
    write_regs(&mut engine, client, 0, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioClient::Slot10"),
        0,
        "Start"
    );

    // GetBuffer(480 frames, &data) then ReleaseBuffer(480, 0).
    write_regs(&mut engine, render, 480, 0x5050, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioRenderClient::Slot03"),
        0,
        "GetBuffer"
    );
    let data = read_guest_u64(&mut engine, 0x5050);
    assert_ne!(data, 0, "the render buffer");
    let mut pcm = Vec::with_capacity(480 * 8);
    for _ in 0..480 {
        pcm.extend_from_slice(&0.25_f32.to_le_bytes());
        pcm.extend_from_slice(&(-0.25_f32).to_le_bytes());
    }
    engine.mem_write(data, &pcm).expect("write guest PCM");
    write_regs(&mut engine, render, 480, 0, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioRenderClient::Slot04"),
        0,
        "ReleaseBuffer"
    );
    // The clock has not played 480 frames yet, so a whole buffer does not fit.
    write_regs(&mut engine, client, 0x5060, 0, 0, 0);
    let _ = dispatch_audio(&mut engine, &mut state, "IAudioClient::Slot06");
    assert_ne!(read_guest_u64(&mut engine, 0x5060), 0, "GetCurrentPadding");
    write_regs(&mut engine, render, 4800, 0x5050, 0, 0);
    assert_eq!(
        dispatch_audio(&mut engine, &mut state, "IAudioRenderClient::Slot03"),
        0x8889_0006,
        "AUDCLNT_E_BUFFER_TOO_LARGE"
    );

    let tick = std::time::Duration::from_millis(5);
    for _ in 0..2 {
        let set = (0..400).any(|_| {
            std::thread::sleep(tick);
            event.try_wait()
        });
        assert!(set, "a period ends every 10 ms");
    }
    write_regs(&mut engine, client, 0, 0, 0, 0);
    let _ = dispatch_audio(&mut engine, &mut state, "IAudioClient::Slot11");
    std::thread::sleep(tick * 4);
    event.reset();
    std::thread::sleep(tick * 4);
    assert!(!event.is_signaled(), "Stop ends the periods");

    let captured = state.audio().sink().drain_capture();
    assert_eq!(
        captured.len(),
        960,
        "480 stereo frames were played, got {}",
        captured.len()
    );
    assert!((captured[0] - 0.25).abs() < 1e-6, "{:?}", &captured[..4]);
    assert!((captured[1] + 0.25).abs() < 1e-6, "{:?}", &captured[..4]);
    assert!((captured[958] - 0.25).abs() < 1e-6, "the last frame plays");
}
