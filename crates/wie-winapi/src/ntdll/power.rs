//! `NtPowerInformation` — the NT power-status query Wine's `powrprof.dll`
//! forwards `CallNtPowerInformation` to.
//!
//! WIE has no power management to report: there is no battery, no sleep
//! transition and no thermal policy on the host model it emulates. The answer
//! is therefore the "always on mains power, never throttled" one — a zeroed
//! structure, except for the processor record whose MHz fields a caller divides
//! by. The buffer contract is real, though: a caller that under-sizes its
//! output buffer gets `STATUS_BUFFER_TOO_SMALL`, one that passes none gets
//! `STATUS_INVALID_PARAMETER`, and an unknown information level is rejected the
//! same way, so a caller probing for a class this does not model fails cleanly
//! instead of reading an uninitialized struct.
//!
//! Documented gaps: every level outside the four named below (policy classes,
//! `LastSleepTime` / `LastWakeTime`, the hibernation file classes) answers
//! `STATUS_INVALID_PARAMETER`.

use anyhow::{Context, Result};

use super::{STATUS_BUFFER_TOO_SMALL, STATUS_INVALID_PARAMETER, STATUS_SUCCESS};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `SystemPowerCapabilities` — `SYSTEM_POWER_CAPABILITIES`, 32 flag bytes,
/// then `BATTERY_REPORTING_SCALE BatteryScale[3]`, then eight
/// `SYSTEM_POWER_STATE` enums (x64: 88 bytes).
const LEVEL_SYSTEM_POWER_CAPABILITIES: u64 = 4;
const SYSTEM_POWER_CAPABILITIES_SIZE: usize = 88;

/// `SystemBatteryState` — `SYSTEM_BATTERY_STATE`: eight flag bytes then six
/// `ULONG` capacities (x64: 32 bytes).
const LEVEL_SYSTEM_BATTERY_STATE: u64 = 5;
const SYSTEM_BATTERY_STATE_SIZE: usize = 32;

/// `ProcessorInformation` — one `PROCESSOR_POWER_INFORMATION` per processor;
/// WIE emulates a single processor, so the answer is exactly one record.
const LEVEL_PROCESSOR_INFORMATION: u64 = 11;
const PROCESSOR_POWER_INFORMATION_SIZE: usize = 24;

/// `SystemExecutionState` — the input is an `EXECUTION_STATE` (`ULONG`); the
/// call only resets the idle timer, so nothing is reported back.
const LEVEL_SYSTEM_EXECUTION_STATE: u64 = 16;
const EXECUTION_STATE_SIZE: usize = 4;

/// The `PROCESSOR_POWER_INFORMATION` MHz answer. WIE reports no frequency
/// scaling, so `MaxMhz`, `CurrentMhz` and `MhzLimit` all carry one value; zero
/// would be a divisor guest code can hit when it computes a load factor.
const PROCESSOR_MHZ: u32 = 2_400;

/// Handles `NtPowerInformation(POWER_INFORMATION_LEVEL InformationLevel, PVOID
/// InputBuffer, ULONG InputBufferLength, PVOID OutputBuffer, ULONG
/// OutputBufferLength)`.
pub(super) fn handle_nt_power_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let level = engine
        .read_rcx()
        .context("failed to read RCX for NtPowerInformation")?;
    let input_va = engine
        .read_rdx()
        .context("failed to read RDX for NtPowerInformation")?;
    let input_len = engine
        .read_r8()
        .context("failed to read R8 for NtPowerInformation")?
        & u64::from(u32::MAX);
    let output_va = engine
        .read_r9()
        .context("failed to read R9 for NtPowerInformation")?;
    let output_len = arg(engine, 4)
        .context("failed to read NtPowerInformation OutputBufferLength")?
        & u64::from(u32::MAX);

    // `SystemExecutionState` reads its request from the *input* buffer: it is
    // the one level here that would accept a NULL output.
    if level == LEVEL_SYSTEM_EXECUTION_STATE {
        if input_va == 0 || input_len < u64::try_from(EXECUTION_STATE_SIZE).unwrap_or(u64::MAX) {
            return ctx.finish(STATUS_INVALID_PARAMETER);
        }
        // `ES_SYSTEM_REQUIRED` / `ES_DISPLAY_REQUIRED` only reset the host idle
        // timer, which the emulator does not model; reading the request keeps
        // the contract that the input buffer must be there and readable.
        let _requested_state = crate::guest_memory::read_u32(engine, input_va)
            .context("failed to read NtPowerInformation EXECUTION_STATE")?;
        if output_va != 0 && output_len >= u64::try_from(EXECUTION_STATE_SIZE).unwrap_or(u64::MAX) {
            let zeros = [0_u8; EXECUTION_STATE_SIZE];
            engine
                .mem_write(output_va, &zeros)
                .context("failed to zero NtPowerInformation SystemExecutionState output")?;
        }
        return ctx.finish(STATUS_SUCCESS);
    }

    let (required, processor_information) = match level {
        LEVEL_SYSTEM_POWER_CAPABILITIES => (SYSTEM_POWER_CAPABILITIES_SIZE, false),
        LEVEL_SYSTEM_BATTERY_STATE => (SYSTEM_BATTERY_STATE_SIZE, false),
        LEVEL_PROCESSOR_INFORMATION => (PROCESSOR_POWER_INFORMATION_SIZE, true),
        _ => return ctx.finish(STATUS_INVALID_PARAMETER),
    };
    if output_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if output_len < u64::try_from(required).unwrap_or(u64::MAX) {
        return ctx.finish(STATUS_BUFFER_TOO_SMALL);
    }

    let mut buffer = vec![0_u8; required];
    if processor_information {
        // `Number` stays 0 (the only processor) and both idle states stay 0;
        // only the MHz fields answer, so a load-factor division is defined.
        for offset in [4_u64, 8, 12] {
            let start = usize::try_from(offset).unwrap_or(0);
            if let Some(slot) = buffer.get_mut(start..start.saturating_add(4)) {
                slot.copy_from_slice(&PROCESSOR_MHZ.to_le_bytes());
            }
        }
    }
    engine
        .mem_write(output_va, &buffer)
        .context("failed to write the NtPowerInformation output buffer")?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `CallNtPowerInformation(POWER_INFORMATION_LEVEL InformationLevel,
/// PVOID InputBuffer, ULONG InputBufferLength, PVOID OutputBuffer, ULONG
/// OutputBufferLength)`.
///
/// The same five arguments in the same registers with the same `NTSTATUS`
/// return, so it forwards: `powrprof`'s export is a rename of the NT call, and
/// a Chromium delay-load of `api-ms-win-power-base-l1-1-0.dll` reaches it
/// during startup. A separate body would be a second copy of the buffer
/// contract, and the two would drift.
pub(super) fn handle_call_nt_power_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_nt_power_information(ctx)
}

/// `PlatformRoleDesktop` — the `POWER_PLATFORM_ROLE` for a machine with no
/// battery, i.e. the same "always on mains power" the levels above report.
const PLATFORM_ROLE_DESKTOP: u32 = 1;

/// Handles `PowerDeterminePlatformRoleEx(ULONG Version)`; `Version` is
/// `POWER_PLATFORM_ROLE_VERSION` (`2` — V2) and does not change the answer.
///
/// WIE models a desktop: there is no battery, so there is no role below
/// `PlatformRoleDesktop` to report, and `PlatformRoleMobile` would make the
/// guest throttle itself against a power source that cannot exist here. The
/// version is read rather than ignored silently — a caller that passes garbage
/// still gets the same role, which is what Windows does with an unknown version
/// below `POWER_PLATFORM_ROLE_VERSION_V2`.
pub(super) fn handle_power_determine_platform_role_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _version = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for PowerDeterminePlatformRoleEx")?;
    ctx.finish(u64::from(PLATFORM_ROLE_DESKTOP))
}
