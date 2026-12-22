//! Where each guest thread was standing, sampled at quantum boundaries.
//!
//! A guest thread that spins without ever making a host stop is the one fault
//! this runtime cannot report on its own: `[FAULT]` needs a fault, and the pump
//! only sees threads that come back to ask for something. macOS `sample` shows
//! the smell — one host thread at ~90 % CPU inside `Vm::resume`, every peer
//! parked — and no amount of host-side detail says *which guest instructions*
//! are running.
//!
//! It does say where to look, though: a spinning guest thread cannot avoid the
//! 10 ms preemption slice, so it returns to the runtime once per slice. That
//! boundary is the sampling point. Each thread publishes its guest `rip` (the
//! exact instruction a slice cut the vCPU on, from
//! [`CpuEngine::parked_rip`]), `rsp`, the five argument registers and a short
//! `.pdata` unwind chain — the same shape `[FAULT]` prints, for a thread that
//! has not crashed.
//!
//! Armed by `WIE_RUNTIME_PROFILE` (it reads the same process-wide gate the frame
//! timer does) and rate-limited per thread, so an unarmed run pays one relaxed
//! atomic load per quantum. The lines go out with the profile report, which
//! SIGINT dumps: the recovery procedure is "arm the profile, let it spin, `kill
//! -INT`, read which function repeated".

use std::cell::Cell;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use wie_cpu::CpuEngine;
use wie_winapi::port::WinApiState;

/// Samples kept per guest thread. Several, because the point is the loop: one
/// sample names a function, four name the instructions it cycles through.
const SAMPLES_PER_THREAD: usize = 4;

/// Guest threads the report lists. A Chromium parent runs a dozen; past eight
/// the report stops being readable and the threads past it are the parked ones.
const THREADS_LISTED: usize = 8;

/// Guest threads the registry keeps. Past this the samples of a new thread are
/// dropped rather than growing without bound, the same policy the worker export
/// table follows.
const THREADS_KEPT: usize = 32;

/// Wall between two samples of one thread.
///
/// The slice hands the runtime a boundary every 10 ms, so this samples every
/// other boundary: enough for the report to show a loop, few enough that the
/// unwind does not dominate the run it is describing.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(20);

/// Frames in one sample's unwind chain.
const CHAIN_FRAMES: usize = 6;

/// Preferred base of the main image, for a `rip` the module table does not
/// claim — the same fallback `[FAULT]` prints.
const MAIN_EXE_PREFERRED_BASE: u64 = 0x1_4000_0000;

/// One guest thread's recent samples, oldest first, formatted at record time.
struct ThreadRips {
    tid: u32,
    samples: Vec<String>,
}

static RIP_SAMPLES: OnceLock<Mutex<Vec<ThreadRips>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<ThreadRips>> {
    RIP_SAMPLES.get_or_init(|| Mutex::new(Vec::new()))
}

thread_local! {
    /// When this thread last sampled (see [`SAMPLE_INTERVAL`]).
    static LAST_SAMPLE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// When the interval dump last ran from this thread (`WIE_THREAD_RIPS`).
    static LAST_DUMP: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Sample `tid`'s engine at a quantum boundary.
///
/// `engine` is the running thread's own engine and `state` is held under the
/// WinAPI lock by the caller (both hooks run inside it), so nothing here takes a
/// lock the guest could hold. Callers do not gate this: the profile gate and the
/// rate limit are checked first, and both are cheap.
pub(crate) fn record(tid: u32, engine: &mut dyn CpuEngine, state: &WinApiState) {
    if !wie_winapi::port::frame_timing_enabled() {
        return;
    }
    if !due() {
        return;
    }
    let sample = describe(engine, state);
    let Ok(mut threads) = registry().lock() else {
        // A poisoned registry is a diagnostic that must not become the defect.
        return;
    };
    if let Some(entry) = threads.iter_mut().find(|entry| entry.tid == tid) {
        if entry.samples.len() == SAMPLES_PER_THREAD {
            entry.samples.remove(0);
        }
        entry.samples.push(sample);
    } else if threads.len() < THREADS_KEPT {
        threads.push(ThreadRips {
            tid,
            samples: vec![sample],
        });
    }
    // Released before the interval dump: `report_lines` takes the same lock.
    drop(threads);
    emit_on_interval();
}

/// Emit the block to stderr every `WIE_THREAD_RIPS` milliseconds.
///
/// The exit path is the normal reader, but a session whose primary thread is
/// parked in an infinite wait never reaches it — not on exit, and not on the
/// profiling Ctrl+C, whose check sits at the pump's loop top. When that switch
/// is set the block goes to the log instead, which is the only way to read a
/// stuck run.
fn emit_on_interval() {
    let Some(interval_ms) = crate::knobs::thread_rips_interval_ms() else {
        return;
    };
    let interval = Duration::from_millis(interval_ms);
    let now = Instant::now();
    let due = LAST_DUMP.with(|last| {
        let due = last
            .get()
            .is_none_or(|previous| now.saturating_duration_since(previous) >= interval);
        if due {
            last.set(Some(now));
        }
        due
    });
    if due {
        tracing::error!("{}", report_lines().join("\n"));
    }
}

/// The profile report's `thread_rips:` block; empty unless something was
/// sampled.
pub(crate) fn report_lines() -> Vec<String> {
    let Ok(threads) = registry().lock() else {
        return Vec::new();
    };
    if threads.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "thread_rips: {} guest threads sampled every {} ms at quantum slices",
        threads.len(),
        SAMPLE_INTERVAL.as_millis()
    )];
    for entry in threads.iter().take(THREADS_LISTED) {
        lines.push(format!("  tid={:#x}", entry.tid));
        for sample in &entry.samples {
            lines.push(format!("    {sample}"));
        }
    }
    if threads.len() > THREADS_LISTED {
        lines.push(format!(
            "  … {} more sampled threads",
            threads.len().saturating_sub(THREADS_LISTED)
        ));
    }
    lines
}

/// Forget every sample and this thread's rate limit.
///
/// Guest threads are host threads created for the run, so no caller needs this
/// in production; it exists so a test does not depend on what another test left
/// on the same nextest worker thread.
#[cfg(test)]
pub(crate) fn clear() {
    if let Ok(mut threads) = registry().lock() {
        threads.clear();
    }
    LAST_SAMPLE.with(|last| last.set(None));
}

/// True when this thread may sample now, stamping the time when it may.
fn due() -> bool {
    let now = Instant::now();
    LAST_SAMPLE.with(|last| {
        let due = last
            .get()
            .is_none_or(|previous| now.saturating_duration_since(previous) >= SAMPLE_INTERVAL);
        if due {
            last.set(Some(now));
        }
        due
    })
}

/// One sample as a report line: where, on what stack, holding what.
fn describe(engine: &mut dyn CpuEngine, state: &WinApiState) -> String {
    // Read before the context snapshot: both borrow the engine, and the parked
    // VA is the one the slice cut, which `snapshot_thread_context` cannot say —
    // it reports the unit entry the vCPU was executing.
    let parked = engine.parked_rip();
    let ctx = engine.snapshot_thread_context();
    let gpr = |index: usize| ctx.gpr.get(index).copied().unwrap_or(0);
    let rip = parked.unwrap_or(ctx.rip);
    let mut line = format!(
        "{rip:#x} ({}) rsp={:#x} rax={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x}",
        va_symbol(state, rip),
        gpr(4),
        gpr(0),
        gpr(1),
        gpr(2),
        gpr(8),
        gpr(9),
    );
    // The unit entry is a function boundary the disassembly can be opened at,
    // so name it whenever it is not the instruction the slice stopped on.
    if ctx.rip != 0 && ctx.rip != rip {
        line.push_str(&format!(" unit={}", va_symbol(state, ctx.rip)));
    }
    // The chain is what turns a bare `rip` into "which caller is spinning on
    // this": unwound from the engine's current context the way `[FAULT]` does.
    let frames = wie_winapi::port::guest_backtrace(engine, state, CHAIN_FRAMES);
    if frames.len() > 1 {
        let chain: Vec<String> = frames
            .iter()
            .skip(1)
            .map(|(frame_rip, _)| va_symbol(state, *frame_rip))
            .collect();
        line.push_str(&format!(" via {}", chain.join(" <- ")));
    }
    line
}

/// `module +0xoffset` for a guest VA the module table claims, `library!name`
/// for a fake-API VA, else the main image's preferred-base offset, else the raw
/// VA.
///
/// The fake window is checked **before** the main-image fallback because its
/// base (`0x7000_0000_0000`) is far above the executable's (`0x1_4000_0000`), so
/// the numeric fallback would claim every API stop and name it
/// `<main_exe> +0x6ffec…` — a "which API is this thread blocked in" report that
/// answers nothing. A soft slot has no dense id to name without the session's
/// soft table, so it is labelled as what it is rather than given a false name.
pub(crate) fn va_symbol(state: &WinApiState, va: u64) -> String {
    if let Some((module, offset)) = state.module_for_va(va) {
        return format!("{module} +0x{offset:x}");
    }
    match wie_winapi::port::decode_fake_va(va) {
        Some(wie_winapi::port::FakeVa::Export(id) | wie_winapi::port::FakeVa::Alias(id)) => {
            if let Some((library, export)) = wie_winapi::port::winapi_id_export(id) {
                return format!("{library}!{export}");
            }
        }
        Some(
            wie_winapi::port::FakeVa::Unresolved(index)
            | wie_winapi::port::FakeVa::UnresolvedAlias(index),
        ) => {
            return format!("<soft-api import #{index}>");
        }
        Some(wie_winapi::port::FakeVa::Com { .. } | wie_winapi::port::FakeVa::Special(_))
        | None => {}
    }
    if va >= MAIN_EXE_PREFERRED_BASE {
        return format!("<main_exe> +0x{:x}", va - MAIN_EXE_PREFERRED_BASE);
    }
    format!("{va:#x}")
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::memory::DEFAULT_LAYOUT;
    use std::sync::Arc;
    use wie_cpu::{IcedCpu, RwxPerms};
    use wie_pe::ProcessIdentity;
    use wie_winapi::port::set_frame_timing_enabled;

    const CODE_VA: u64 = 0x1_4000_1000;
    const STACK_TOP: u64 = 0x2_0000_0000;

    /// An interpreter engine sitting in a fake `main`, with a WinAPI state that
    /// can name a module.
    fn engine_in_code() -> (IcedCpu, WinApiState) {
        let mut engine = IcedCpu::open_x86_64();
        engine
            .mem_map(CODE_VA & !0xfff, 0x2000, RwxPerms::ALL)
            .expect("map code");
        engine
            .mem_map(STACK_TOP - 0x1000, 0x1000, RwxPerms::ALL)
            .expect("map stack");
        engine
            .mem_write(STACK_TOP - 8, &0_u64.to_le_bytes())
            .expect("dummy return address");
        engine.write_rip(CODE_VA).expect("rip");
        engine.write_rsp(STACK_TOP - 8).expect("rsp");
        let process = ProcessIdentity {
            module_file_name: "spin.exe".to_owned(),
            module_path: r"C:\spin\spin.exe".to_owned(),
            current_directory: r"C:\spin".to_owned(),
            command_line: "spin.exe".to_owned(),
        };
        let state = crate::memory::default_winapi_state(
            &DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");
        (engine, state)
    }

    /// A fake-API VA names the API. The fake window sits far above the
    /// executable's preferred base, so the numeric fallback would claim every
    /// API stop and print `<main_exe> +0x6ffec…` — a parked-thread sample that
    /// says nothing about which API the thread is parked in.
    #[test]
    fn a_fake_api_va_names_the_api_not_a_main_image_offset() {
        let (_, state) = engine_in_code();
        let export = va_symbol(
            &state,
            wie_winapi::port::encode_export(wie_winapi::port::WinApiId::Kernel32Getlasterror),
        );
        assert!(
            export.contains("getlasterror"),
            "expected the export's name, got {export:?}"
        );
        // A soft slot carries an index into the session's table, which this
        // function does not have; it must say so rather than invent a module.
        assert_eq!(
            va_symbol(&state, wie_winapi::port::encode_unresolved(0x17d)),
            format!("<soft-api import #{}>", 0x17d)
        );
    }

    /// The report names the thread and the address the engine stands on, which
    /// is the whole product: without both, a sample cannot be acted on.
    #[test]
    fn a_sample_names_its_thread_and_address() {
        clear();
        set_frame_timing_enabled(true);
        let (mut engine, state) = engine_in_code();
        record(0x2a, &mut engine, &state);
        let lines = report_lines();
        assert!(
            lines[0].starts_with("thread_rips: 1 guest threads"),
            "{lines:?}"
        );
        assert_eq!(lines[1], "  tid=0x2a");
        assert!(
            lines[2].starts_with(&format!("    {CODE_VA:#x} (")),
            "expected the sampled VA, got {:?}",
            lines[2]
        );
        clear();
        set_frame_timing_enabled(false);
    }

    /// The rate limit is per thread, so a spin cannot flood the report: four is
    /// the ring, and a fifth sample replaces the oldest instead of growing.
    #[test]
    fn a_thread_keeps_a_bounded_ring_of_samples() {
        clear();
        set_frame_timing_enabled(true);
        let (mut engine, state) = engine_in_code();
        for _ in 0..SAMPLES_PER_THREAD + 3 {
            // The stamp has to be cleared, or the interval drops every sample.
            LAST_SAMPLE.with(|last| last.set(None));
            record(7, &mut engine, &state);
            engine.write_rip(CODE_VA + 1).expect("advance rip");
        }
        let lines = report_lines();
        let samples = lines
            .iter()
            .filter(|line| line.starts_with("    0x"))
            .count();
        assert_eq!(samples, SAMPLES_PER_THREAD, "{lines:?}");
        clear();
        set_frame_timing_enabled(false);
    }

    /// Disarmed is the production cost: one atomic load, no registry, no lines.
    #[test]
    fn an_unarmed_run_samples_nothing() {
        clear();
        set_frame_timing_enabled(false);
        let (mut engine, state) = engine_in_code();
        record(1, &mut engine, &state);
        assert!(report_lines().is_empty());
        clear();
    }
}
