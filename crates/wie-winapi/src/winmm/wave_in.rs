//! `waveIn*`: the microphone, as the one recording device.
//!
//! It shares its records, headers and due buffers with `waveOut*`: a buffer is
//! due when it is full, and a device that was not started is one on pause.

use anyhow::Result;

use super::{
    MMSYSERR_INVALHANDLE, MMSYSERR_INVALPARAM, MMSYSERR_NODRIVER, MMSYSERR_NOERROR, WHDR_DONE,
    WHDR_INQUEUE, WHDR_PREPARED, finish_wave_header, open_wave, tick_now, update_wave_header,
    wake_the_primary,
};
use crate::audio_out::Microphone;
use crate::{HandlerContext, WinApiHandlerResult};

/// The single handle `waveInOpen` gives out.
pub(super) const WAVE_IN_HANDLE: u64 = 0x5501_0101;
/// `MMSYSERR_ALLOCATED`: the device is open already.
const MMSYSERR_ALLOCATED: u64 = 4;
/// `WAVERR_UNPREPARED`: the buffer missed its `waveInPrepareHeader`.
const WAVERR_UNPREPARED: u64 = 34;
const WAVEHDR_DWBUFFERLENGTH: u64 = 8;
const WAVEHDR_DWBYTESRECORDED: u64 = 12;

/// Handles `WINMM.dll!waveInGetNumDevs`.
pub(crate) fn handle_wave_in_get_num_devs(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// Handles `WINMM.dll!waveInGetDevCapsW(id, WAVEINCAPSW *, cb)`.
pub(crate) fn handle_wave_in_get_dev_caps_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (caps_va, size) = (ctx.engine.read_rdx()?, ctx.engine.read_r8()? & 0xffff_ffff);
    if caps_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    // wMid@0, wPid@2, vDriverVersion@4, szPname[32]@8, dwFormats@72,
    // wChannels@76, wReserved1@78.
    let mut caps = [0_u8; 80];
    for (slot, unit) in caps[8..70]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip("Microphone".encode_utf16())
    {
        slot.copy_from_slice(&unit.to_le_bytes());
    }
    caps[72..76].copy_from_slice(&0xFFFF_u32.to_le_bytes());
    caps[76..78].copy_from_slice(&2_u16.to_le_bytes());
    let size = usize::try_from(size).unwrap_or(0).min(caps.len());
    ctx.engine
        .mem_write(caps_va, caps.get(..size).unwrap_or(&caps))?;
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInOpen`. The microphone itself is opened by
/// `waveInStart`, so that a program that only looks at its devices does not make
/// macOS ask the user.
pub(crate) fn handle_wave_in_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if ctx.state.winmm().wave_out_record(WAVE_IN_HANDLE).is_some() {
        return ctx.finish(MMSYSERR_ALLOCATED);
    }
    let result = open_wave(ctx, WAVE_IN_HANDLE)?;
    let _unknown_after_a_query = ctx
        .state
        .winmm()
        .pause_wave_out(WAVE_IN_HANDLE, true, tick_now());
    Ok(result)
}

/// Handles `WINMM.dll!waveInAddBuffer(hwi, WAVEHDR *, cb)`.
pub(crate) fn handle_wave_in_add_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (wave_in, header_va) = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
    let Some(format) = ctx.state.winmm().wave_out_format(wave_in) else {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    };
    if header_va == 0 {
        return ctx.finish(MMSYSERR_INVALPARAM);
    }
    if update_wave_header(ctx.engine, header_va, 0, 0)? & WHDR_PREPARED == 0 {
        return ctx.finish(WAVERR_UNPREPARED);
    }
    let length = read_u32(ctx.engine, header_va.saturating_add(WAVEHDR_DWBUFFERLENGTH))?;
    write_recorded(ctx.engine, header_va, 0)?;
    update_wave_header(ctx.engine, header_va, WHDR_INQUEUE, WHDR_DONE)?;
    let frames = u64::from(length) / u64::from(format.block_align.max(1));
    ctx.state
        .winmm()
        .queue_wave_out_buffer(wave_in, header_va, frames, tick_now());
    wake_the_primary(ctx.state);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInStart`. Without a host device (`WIE_AUDIO=null`)
/// the buffers fill with silence, at the pace of the clock.
pub(crate) fn handle_wave_in_start(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let wave_in = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    let Some(format) = state.winmm().wave_out_format(wave_in) else {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    };
    if state.winmm().microphone.is_none() && !state.audio().sink().is_null() {
        let Some(microphone) = format.pcm().and_then(Microphone::open) else {
            return ctx.finish(MMSYSERR_NODRIVER);
        };
        state.winmm().microphone = Some(microphone);
    }
    let _known = state.winmm().pause_wave_out(wave_in, false, tick_now());
    wake_the_primary(state);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInStop`: the buffer being filled goes back with what
/// it has, the others stay.
pub(crate) fn handle_wave_in_stop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let wave_in = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    let now = tick_now();
    if state.winmm().wave_out_format(wave_in).is_none() {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    }
    if let Some(header_va) = state.winmm().return_first_buffer(wave_in, now) {
        fill(ctx.engine, state.winmm(), header_va)?;
        finish_wave_header(ctx.engine, header_va);
    }
    let _known = state.winmm().pause_wave_out(wave_in, true, now);
    state.winmm().microphone = None;
    wake_the_primary(state);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInReset`: stopped, and every buffer back.
pub(crate) fn handle_wave_in_reset(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let wave_in = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    let now = tick_now();
    for header_va in state.winmm().reset_wave_out(wave_in, now) {
        finish_wave_header(ctx.engine, header_va);
    }
    if !state.winmm().pause_wave_out(wave_in, true, now) {
        return ctx.finish(MMSYSERR_INVALHANDLE);
    }
    state.winmm().microphone = None;
    wake_the_primary(state);
    ctx.finish(MMSYSERR_NOERROR)
}

/// Handles `WINMM.dll!waveInClose`.
pub(crate) fn handle_wave_in_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let result = super::handle_wave_out_close(ctx)?;
    if ctx.state.winmm().wave_out_record(WAVE_IN_HANDLE).is_none() {
        ctx.state.winmm().microphone = None;
    }
    Ok(result)
}

/// Put what was recorded into the buffer of `header_va`.
pub(super) fn fill(
    engine: &mut dyn wie_cpu::CpuEngine,
    winmm: &mut super::WinmmState,
    header_va: u64,
) -> Result<()> {
    let Some(format) = winmm.wave_out_format(WAVE_IN_HANDLE) else {
        return Ok(());
    };
    let length = read_u32(engine, header_va.saturating_add(WAVEHDR_DWBUFFERLENGTH))?;
    let mut data_va = [0_u8; 8];
    engine.mem_read(header_va, &mut data_va)?;
    let length = length - length % u32::from(format.block_align.max(1));
    let bytes = match &winmm.microphone {
        Some(microphone) => microphone.read(usize::try_from(length)?),
        // Unsigned 8-bit samples rest in the middle of their range.
        None => {
            let silence = if format.bits_per_sample == 8 { 0x80 } else { 0 };
            vec![silence; usize::try_from(length)?]
        }
    };
    engine.mem_write(u64::from_le_bytes(data_va), &bytes)?;
    write_recorded(engine, header_va, u32::try_from(bytes.len())?)
}

fn write_recorded(engine: &mut dyn wie_cpu::CpuEngine, header_va: u64, bytes: u32) -> Result<()> {
    engine.mem_write(
        header_va.saturating_add(WAVEHDR_DWBYTESRECORDED),
        &bytes.to_le_bytes(),
    )?;
    Ok(())
}

fn read_u32(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Result<u32> {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}
