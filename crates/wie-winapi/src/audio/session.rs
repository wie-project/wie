//! The Core Audio interfaces beside the stream: its clock, the volume of the
//! program's session, and the volume of the device.
//!
//! The session's volume is the program's own and scales what it plays. The
//! device's volume is the Mac's: it reads as full, and setting it does nothing.

use std::time::Instant;

use anyhow::Result;

use super::{E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK, handle_generic_iunknown};
use crate::fake_va::HostComIface;
use crate::guest_memory::{write_u32, write_u64};
use crate::host_com::alloc_host_com_object;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

/// `IID_IAudioClock` = `{CD63314F-3FBA-4A1B-812C-EF96358728E7}`.
pub(super) const IID_AUDIO_CLOCK: [u8; 16] = [
    0x4F, 0x31, 0x63, 0xCD, 0xBA, 0x3F, 0x1B, 0x4A, 0x81, 0x2C, 0xEF, 0x96, 0x35, 0x87, 0x28, 0xE7,
];
/// `IID_ISimpleAudioVolume` = `{87CE5498-68D6-44E5-9215-6DA47EF883D8}`.
pub(super) const IID_SIMPLE_AUDIO_VOLUME: [u8; 16] = [
    0x98, 0x54, 0xCE, 0x87, 0xD6, 0x68, 0xE5, 0x44, 0x92, 0x15, 0x6D, 0xA4, 0x7E, 0xF8, 0x83, 0xD8,
];
/// `IID_IAudioSessionManager` = `{BFA971F1-4D5E-40BB-935E-967039BFBEE4}`.
pub(super) const IID_AUDIO_SESSION_MANAGER: [u8; 16] = [
    0xF1, 0x71, 0xA9, 0xBF, 0x5E, 0x4D, 0xBB, 0x40, 0x93, 0x5E, 0x96, 0x70, 0x39, 0xBF, 0xBE, 0xE4,
];
/// `IID_IAudioSessionControl` = `{F4B1A599-7266-4319-A8CA-E70ACB11E8CD}`.
pub(super) const IID_AUDIO_SESSION_CONTROL: [u8; 16] = [
    0x99, 0xA5, 0xB1, 0xF4, 0x66, 0x72, 0x19, 0x43, 0xA8, 0xCA, 0xE7, 0x0A, 0xCB, 0x11, 0xE8, 0xCD,
];
/// `IID_IAudioEndpointVolume` = `{5CDF2C82-841E-4546-9722-0CF74078229A}`.
pub(super) const IID_AUDIO_ENDPOINT_VOLUME: [u8; 16] = [
    0x82, 0x2C, 0xDF, 0x5C, 0x1E, 0x84, 0x46, 0x45, 0x97, 0x22, 0x0C, 0xF7, 0x40, 0x78, 0x22, 0x9A,
];

/// Make an object of `iface` and hand it out at `out`.
pub(super) fn hand_out(ctx: &mut HandlerContext<'_>, iface: HostComIface, out: u64) -> Answer {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let slots = match iface {
        HostComIface::AudioClock => 6,
        HostComIface::SimpleAudioVolume => 7,
        HostComIface::AudioSessionManager => 5,
        HostComIface::AudioSessionControl => 12,
        _ => 21,
    };
    let object = alloc_host_com_object(ctx.engine, ctx.state, iface, slots)?;
    write_u64(ctx.engine, out, object)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    ctx.state.audio().com_refcounts.insert(object, 1);
    ctx.finish(S_OK)
}

/// Write `value` where argument `index` points.
fn answer(ctx: &mut HandlerContext<'_>, index: usize, value: u32) -> Answer {
    let out = arg(ctx.engine, index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

/// `IAudioClock`: 3 `GetFrequency`, 4 `GetPosition(position, qpc)`,
/// 5 `GetCharacteristics`. A position counts frames.
pub(super) fn clock(ctx: &mut HandlerContext<'_>, slot: u8) -> Answer {
    let this = arg(ctx.engine, 0)?;
    if let Some(done) = handle_generic_iunknown(ctx, this, slot, Some(&IID_AUDIO_CLOCK))? {
        return Ok(done);
    }
    let audio = ctx.state.audio();
    let client = audio
        .clock_to_audio_client
        .get(&this)
        .and_then(|client| audio.wasapi_clients.get_mut(client));
    let (rate, played) = client.map_or((0, 0), |client| {
        let queued = client.padding(Instant::now());
        (
            client.sample_rate,
            client.frames_rendered.saturating_sub(u64::from(queued)),
        )
    });
    let out = arg(ctx.engine, 1)?;
    match slot {
        3 | 4 if out == 0 => ctx.finish(E_POINTER),
        3 => {
            write_u64(ctx.engine, out, u64::from(rate))?;
            ctx.finish(S_OK)
        }
        4 => {
            write_u64(ctx.engine, out, played)?;
            let counter = arg(ctx.engine, 2)?;
            if counter != 0 {
                let ticks = crate::kernel32::clock::performance_counter();
                write_u64(ctx.engine, counter, ticks)?;
            }
            ctx.finish(S_OK)
        }
        5 => {
            /// `AUDIOCLOCK_CHARACTERISTIC_FIXED_FREQ`.
            const FIXED_FREQUENCY: u32 = 1;
            answer(ctx, 1, FIXED_FREQUENCY)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ISimpleAudioVolume`: set and get the volume (3, 4) and the mute (5, 6).
pub(super) fn simple_volume(ctx: &mut HandlerContext<'_>, slot: u8) -> Answer {
    let this = arg(ctx.engine, 0)?;
    if let Some(done) = handle_generic_iunknown(ctx, this, slot, Some(&IID_SIMPLE_AUDIO_VOLUME))? {
        return Ok(done);
    }
    match slot {
        3 => {
            let volume = crate::xaudio2::read_xmm_f32(ctx.engine, 1);
            if !(0.0..=1.0).contains(&volume) {
                return ctx.finish(super::E_INVALIDARG);
            }
            ctx.state.audio().session_volume = volume;
            ctx.finish(S_OK)
        }
        4 => {
            let volume = ctx.state.audio().session_volume;
            answer(ctx, 1, volume.to_bits())
        }
        5 => {
            let muted = arg(ctx.engine, 1)? & u64::from(u32::MAX) != 0;
            ctx.state.audio().session_muted = muted;
            ctx.finish(S_OK)
        }
        6 => {
            let muted = ctx.state.audio().session_muted;
            answer(ctx, 1, u32::from(muted))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IAudioSessionManager`: 3 `GetAudioSessionControl`, 4 `GetSimpleAudioVolume`.
pub(super) fn session_manager(ctx: &mut HandlerContext<'_>, slot: u8) -> Answer {
    let this = arg(ctx.engine, 0)?;
    if let Some(done) = handle_generic_iunknown(ctx, this, slot, Some(&IID_AUDIO_SESSION_MANAGER))?
    {
        return Ok(done);
    }
    let out = arg(ctx.engine, 3)?;
    match slot {
        3 => hand_out(ctx, HostComIface::AudioSessionControl, out),
        4 => hand_out(ctx, HostComIface::SimpleAudioVolume, out),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IAudioSessionControl`: the session is active, and nothing else changes it,
/// so a listener hears nothing. It has no name, picture or group.
pub(super) fn session_control(ctx: &mut HandlerContext<'_>, slot: u8) -> Answer {
    /// `AudioSessionStateActive`.
    const ACTIVE: u32 = 1;
    let this = arg(ctx.engine, 0)?;
    if let Some(done) = handle_generic_iunknown(ctx, this, slot, Some(&IID_AUDIO_SESSION_CONTROL))?
    {
        return Ok(done);
    }
    match slot {
        3 => answer(ctx, 1, ACTIVE),
        // SetDisplayName, SetIconPath, SetGroupingParam, and the listeners.
        5 | 7 | 9 | 10 | 11 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IAudioEndpointVolume`: 0 dB, which is full, on every channel.
pub(super) fn endpoint_volume(ctx: &mut HandlerContext<'_>, slot: u8) -> Answer {
    const LOWEST: f32 = -96.0;
    const STEP: f32 = 1.5;
    let this = arg(ctx.engine, 0)?;
    if let Some(done) = handle_generic_iunknown(ctx, this, slot, Some(&IID_AUDIO_ENDPOINT_VOLUME))?
    {
        return Ok(done);
    }
    match slot {
        // The listeners, every setter, and the two steps.
        3 | 4 | 6 | 7 | 10 | 11 | 14 | 17 | 18 => ctx.finish(S_OK),
        5 => answer(ctx, 1, u32::from(super::DEFAULT_CHANNELS)),
        8 => answer(ctx, 1, 0_f32.to_bits()),
        9 => answer(ctx, 1, 1_f32.to_bits()),
        12 => answer(ctx, 2, 0_f32.to_bits()),
        13 => answer(ctx, 2, 1_f32.to_bits()),
        // GetMute; QueryHardwareSupport: no volume or mute of its own.
        15 | 19 => answer(ctx, 1, 0),
        20 => {
            for (index, value) in [(1, LOWEST), (2, 0.0), (3, STEP)] {
                let out = arg(ctx.engine, index)?;
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                write_u32(ctx.engine, out, value.to_bits())?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}
