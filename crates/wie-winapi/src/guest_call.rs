//! Host → guest calls from inside a WinAPI handler: re-entry continuations.
//!
//! Most handlers answer from host state and never run guest code. A few cannot:
//! `pthread_once`'s init routine, the TSD destructors, and — the caller that
//! moved this out of `pthread` — the `IWICBitmap` a Direct2D WIC render target
//! draws into. `windowscodecs.dll` has no host implementation in WIE, so it
//! runs as guest code and its bitmap is a guest COM object: getting pixels into
//! it means calling `IWICBitmap::Lock`, `IWICBitmapLock::GetStride`,
//! `GetDataPointer` and `Release` *from the host*.
//!
//! # How a handler calls guest code at all
//!
//! There is no separate runtime facility, and none is needed: an export's fake
//! VA is a trap address, so when guest code `ret`s to it the runtime stops and
//! dispatches that export's handler again. A handler that wants to call guest
//! code therefore
//!
//! 1. carves a private frame below the `RSP` it was entered with and plants its
//!    own fake VA (the `RIP` it was entered with) there as the callee's return
//!    address,
//! 2. points `RIP` at the guest function, `RSP` at that frame, and `RCX`/`RDX`/
//!    `R8`/`R9` at the first four arguments,
//! 3. returns [`WinApiHandlerResult`] with `return_address = func`, which the
//!    runtime resumes at with the WinAPI lock dropped,
//! 4. and is dispatched *again* when the callee returns, with `RAX` holding its
//!    return value.
//!
//! The private frame is what makes step 4 repeatable. The caller's own return
//! address stays where the guest put it, so a whole sequence of calls runs at
//! the same depth, the scratch block lives above the callee's shadow space
//! (which it may write) and below the caller's live frame (which it may not),
//! and the handler's own `finish` still finds its return address once the frame
//! is collapsed.
//!
//! # The sequence state machine
//!
//! A handler cannot suspend itself mid-function, so a sequence is described as a
//! script of [`Step`]s and driven by [`drive`]: on every entry it replays from
//! the step recorded for the guest thread, running host steps inline and
//! stopping again at the next guest call. Each handler therefore has the same
//! three-part shape — ask [`in_flight`] whether it is a re-entry, read its
//! arguments from the frame's seeds when it is, then [`drive`] either to the end
//! or to the next call.
//!
//! Steps may consume what earlier steps produced: [`Arg::Scratch`] reads an
//! out-parameter out of the scratch block, and [`Target::Vtable`] reaches a
//! COM method through an object the previous call handed back.
//!
//! # What this cannot do
//!
//! * A guest exception unwinding past a planted frame leaves the record for
//!   that thread behind; the next entry to the same export on that thread would
//!   mistake itself for a re-entry.
//! * A guest thread that exits inside the call leaves the same record, and a
//!   recycled TID inherits it.
//! * Return values are `RAX` only — a guest function's `XMM0` result is dropped.
//!
//! Both leaks are the exposure `pthread`'s own `pending` records have carried
//! since the mechanism was introduced; neither is reachable from the D2D/WIC
//! calls this module exists for.

use anyhow::{Context as _, Result};
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::guest_memory::{read_u64, write_u64};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// Distance below the guest `RSP` at handler entry where a call frame is
/// carved.
///
/// Reusing the caller's own return-address slot would only work for a single
/// call — every `ret` walks `RSP` back through the frame the caller already
/// had — and would leave no room for scratch that the callee cannot overwrite.
const FRAME_GAP: u64 = 0x200;

/// Offset of the scratch block from the frame base: past the 8-byte return
/// address and the 0x20-byte shadow space the callee is free to spill into.
const SCRATCH_OFFSET: u64 = 0x28;

/// The number of caller words a sequence carries across its guest calls.
pub(crate) const SEED_SLOTS: usize = 4;

/// The words a handler stores in its frame when it starts a sequence, so it can
/// recover its own arguments on a re-entry — where `RCX` and friends belong to
/// the guest callee and no longer mean anything.
pub(crate) type Seeds = [u64; SEED_SLOTS];

/// One guest call's argument.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Arg {
    /// A literal value.
    Value(u64),
    /// The `u64` at `frame.scratch + offset`, read when the call is entered.
    ///
    /// This is how a later call consumes an earlier one's out-parameter — the
    /// `IWICBitmapLock` from `Lock` — without the handler running in between.
    Scratch(u64),
    /// The `float` in the low half of the `u64` at `frame.scratch + offset`,
    /// passed in the XMM register of its position.
    Float(u64),
}

/// What a failing `HRESULT` return does to the rest of the sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// Record the value and go on: a `ULONG` reference count, or a getter whose
    /// result is not an `HRESULT`.
    Ignore,
    /// Skip the remaining steps and report the code to the handler.
    Hresult,
}

/// Whether a host step lets the sequence continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Run the next step.
    Continue,
    /// Stop here and report `code` as the sequence's failure.
    Stop(u64),
    /// Continue at this script index: a loop the guest decides the length of.
    Jump(usize),
}

/// One step of a sequence.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Step {
    /// Enter a COM method with up to four register arguments and the shadow
    /// space the frame already reserves.
    ///
    /// The callee is always a vtable slot, read from guest memory when the step
    /// runs: a handler reaches a WIC bitmap it does not own, and the lock that
    /// bitmap hands back is only known after the `Lock` that produced it.
    Call {
        /// Scratch offset of the `u64` holding the COM object.
        object: u64,
        /// The object's vtable slot.
        slot: u64,
        /// `RCX`, `RDX`, `R8`, `R9`.
        args: [Arg; 4],
        /// What a failing `HRESULT` return means for the rest of the script.
        check: Check,
    },
    /// Enter an exported function. The fifth and sixth argument are the first
    /// two words of the scratch block, which a [`Step::Host`] writes; the callee
    /// may change them.
    Function {
        /// The function's guest VA.
        address: u64,
        /// `RCX`, `RDX`, `R8`, `R9`.
        args: [Arg; 4],
        /// Scratch offset that takes the return value.
        result: Option<u64>,
    },
    /// Run host code between two calls: the pixel copy into a locked bitmap, or
    /// a validation that decides whether the next call should happen at all.
    ///
    /// A host step sees the seeds and the scratch block, not the return values
    /// already recorded — those are only read once the sequence is done.
    Host(HostStep),
}

/// Host work between two guest calls.
pub(crate) type HostStep = fn(&mut dyn CpuEngine, &mut WinApiState, &CallFrame) -> Result<Verdict>;

/// What a handler sees of its own frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallFrame {
    /// Guest VA of the scratch block: [`SCRATCH_OFFSET`] into the private
    /// frame, so around 0x1D0 bytes of it are writable and out of reach of both
    /// the callee and the caller.
    pub(crate) scratch: u64,
    /// The words stored when the sequence started — the handler's own
    /// arguments, which no longer exist anywhere once the first guest call has
    /// overwritten its registers.
    pub(crate) seeds: Seeds,
}

/// Where a driven sequence stopped.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// A guest call is in flight: return this result from the handler, and
    /// expect to be dispatched again when the callee returns.
    Pending(WinApiHandlerResult),
    /// The script ran out, or a checked `HRESULT` / a host step stopped it, in
    /// which case `failed` is the code to report. The private frame is already
    /// collapsed, so the handler may `finish`.
    ///
    /// Return values are not captured — a call's out-parameters are written
    /// where the caller pointed them, which is the scratch block.
    Done { failed: Option<u64> },
}

/// One thread's sequence in flight.
#[derive(Debug, Clone)]
struct SequenceState {
    /// The fake VA this export was entered at — planted as the callee's return
    /// address so the callee returns into the same handler.
    self_va: u64,
    /// The guest `RSP` at handler entry, where the guest's own return address
    /// for this call still sits.
    entry_rsp: u64,
    /// Base of the private frame; the callee's `RSP` while it runs.
    frame_rsp: u64,
    /// Scratch block on the private frame.
    scratch: u64,
    seeds: Seeds,
    /// Next script index to run.
    index: usize,
    /// A call is in flight and its `RAX` has not been read yet.
    awaiting: bool,
    /// The check that applies to that call.
    check: Check,
    /// Scratch offset that takes that call's return value.
    result: Option<u64>,
}

impl SequenceState {
    /// Whether this frame belongs to the current handler entry: either no guest
    /// call has been issued yet (it was opened earlier in this same entry), or
    /// this entry is the callee returning into the planted frame — it `ret`ed
    /// to `self_va`, popping the slot at `frame_rsp`. An awaiting frame reached
    /// any other way is stale: a guest exception or thread exit unwound past it.
    fn is_resumption(&self, engine: &mut dyn CpuEngine) -> Result<bool> {
        if !self.awaiting {
            return Ok(true);
        }
        // Compared by address, so a nested sequence of the same export is told
        // apart from this one's return.
        let rip = engine
            .read_rip()
            .context("read RIP for a guest call re-entry")?;
        let rsp = engine
            .read_rsp()
            .context("read RSP for a guest call re-entry")?;
        Ok(rip == self.self_va && rsp == self.frame_rsp.wrapping_add(8))
    }

    fn view(&self) -> CallFrame {
        CallFrame {
            scratch: self.scratch,
            seeds: self.seeds,
        }
    }
}

/// Every guest thread's in-flight sequences, hung off [`WinApiState`].
///
/// Keyed by guest TID rather than by object: which handler resumes is decided by
/// the fake VA the callee returns to, and each guest thread has its own engine,
/// so a frame can only ever belong to the thread that planted it. A callee may
/// itself call an export that runs a sequence — a DirectWrite collection loader
/// creates its font files that way — so each thread has a stack of them,
/// innermost last.
#[derive(Debug, Clone, Default)]
pub(crate) struct GuestCallStack {
    frames: HashMap<u32, Vec<SequenceState>>,
}

impl GuestCallStack {
    fn take(&mut self, tid: u32) -> Option<SequenceState> {
        let stack = self.frames.get_mut(&tid)?;
        let state = stack.pop();
        if stack.is_empty() {
            self.frames.remove(&tid);
        }
        state
    }

    fn put(&mut self, tid: u32, state: SequenceState) {
        self.frames.entry(tid).or_default().push(state);
    }
}

/// Take this thread's innermost sequence if the current handler entry belongs
/// to it, dropping the ones a guest exception or thread exit unwound past.
fn take_resumed(ctx: &mut HandlerContext<'_>, tid: u32) -> Result<Option<SequenceState>> {
    while let Some(state) = ctx.state.guest_calls.take(tid) {
        if state.is_resumption(&mut *ctx.engine)? {
            return Ok(Some(state));
        }
        let rsp = ctx.engine.read_rsp().context("read RSP for a guest call")?;
        if rsp <= state.frame_rsp {
            // Not above the planted frame: that callee is still running, and it
            // called this handler, or jumped to it as its last act.
            ctx.state.guest_calls.put(tid, state);
            return Ok(None);
        }
        tracing::warn!(tid, "dropping a stale guest call frame");
    }
    Ok(None)
}

/// The frame of the sequence in flight for this guest thread, if any.
///
/// `Some` means this handler entry is a re-entry after a guest call — including
/// in the first statement of the handler, before it has looked at any register,
/// because on a re-entry the register arguments belong to the callee.
///
/// # Errors
/// Propagates the thread lookup.
pub(crate) fn in_flight(ctx: &mut HandlerContext<'_>) -> Result<Option<CallFrame>> {
    let tid = ctx.state.current_tid();
    let Some(state) = take_resumed(ctx, tid)? else {
        return Ok(None);
    };
    let frame = state.view();
    ctx.state.guest_calls.put(tid, state);
    Ok(Some(frame))
}

/// Open a frame for the sequence this entry is about to start, or reuse the one
/// already in flight.
///
/// `seeds` are stored only when the frame is new, so a caller that got here from
/// [`in_flight`] can pass anything.
///
/// # Errors
/// Propagates the `RSP`/`RIP` reads that the private frame is derived from.
pub(crate) fn open(ctx: &mut HandlerContext<'_>, seeds: Seeds) -> Result<CallFrame> {
    let tid = ctx.state.current_tid();
    if let Some(state) = take_resumed(ctx, tid)? {
        let frame = state.view();
        ctx.state.guest_calls.put(tid, state);
        return Ok(frame);
    }
    let entry_rsp = ctx.engine.read_rsp().context("read RSP for a guest call")?;
    let self_va = ctx.engine.read_rip().context("read RIP for a guest call")?;
    // 16-byte align, then bias by 8: a callee must be entered with
    // `RSP % 16 == 8`, exactly as a `call` leaves it.
    let frame_rsp = ((entry_rsp.saturating_sub(FRAME_GAP)) & !0xF_u64).wrapping_sub(8);
    let state = SequenceState {
        self_va,
        entry_rsp,
        frame_rsp,
        scratch: frame_rsp.wrapping_add(SCRATCH_OFFSET),
        seeds,
        index: 0,
        awaiting: false,
        check: Check::Ignore,
        result: None,
    };
    let frame = state.view();
    ctx.state.guest_calls.put(tid, state);
    Ok(frame)
}

/// Run the sequence for this thread up to the next guest call, or to the end.
///
/// `script` must be the same on every entry of one sequence — a handler derives
/// it from [`CallFrame`] and the state it recorded, both of which are stable
/// across the sequence.
///
/// # Errors
/// Propagates guest memory and register access failures, and reports a script
/// that disagrees with the recorded position.
pub(crate) fn drive(ctx: &mut HandlerContext<'_>, script: &[Step]) -> Result<Outcome> {
    let tid = ctx.state.current_tid();
    let Some(mut state) = ctx.state.guest_calls.take(tid) else {
        anyhow::bail!("no guest call frame for TID {tid}");
    };
    if state.index > script.len() {
        anyhow::bail!(
            "guest call frame for TID {tid} resumed at step {} of a {}-step script",
            state.index,
            script.len()
        );
    }
    // The call the previous `drive` entered has returned.
    if state.awaiting {
        let value = ctx
            .engine
            .read_rax()
            .context("read RAX from a guest call")?;
        state.awaiting = false;
        if let Some(offset) = state.result.take() {
            write_u64(ctx.engine, state.scratch.saturating_add(offset), value)
                .context("keep a guest call's return value")?;
        }
        if state.check == Check::Hresult
            && let Some(code) = failed_hresult(value)
        {
            return Ok(Outcome::Done {
                failed: close(ctx.engine, state, Some(code))?,
            });
        }
    }
    while let Some(step) = script.get(state.index) {
        match *step {
            Step::Host(host) => {
                let frame = state.view();
                match host(&mut *ctx.engine, &mut *ctx.state, &frame)? {
                    Verdict::Continue => state.index = state.index.saturating_add(1),
                    Verdict::Jump(index) => state.index = index,
                    Verdict::Stop(code) => {
                        return Ok(Outcome::Done {
                            failed: close(ctx.engine, state, Some(code))?,
                        });
                    }
                }
            }
            Step::Call { args, .. } | Step::Function { args, .. } => {
                let callee = match *step {
                    Step::Call {
                        object,
                        slot,
                        check,
                        ..
                    } => {
                        state.check = check;
                        resolve(ctx.engine, state.scratch, object, slot)?
                    }
                    Step::Function {
                        address, result, ..
                    } => {
                        state.check = Check::Ignore;
                        state.result = result;
                        address
                    }
                    Step::Host(_) => anyhow::bail!("a host step enters no guest code"),
                };
                enter(ctx.engine, &state, callee, args)?;
                state.index = state.index.saturating_add(1);
                state.awaiting = true;
                ctx.state.guest_calls.put(tid, state);
                return Ok(Outcome::Pending(WinApiHandlerResult {
                    return_address: callee,
                    return_value: 0,
                }));
            }
        }
    }
    Ok(Outcome::Done {
        failed: close(ctx.engine, state, None)?,
    })
}

/// Collapse the private frame.
///
/// `RSP` goes back to the value the handler was entered with, so the handler's
/// own `finish` pops the guest's real return address from the slot it has been
/// sitting in all along.
fn close(
    engine: &mut dyn CpuEngine,
    state: SequenceState,
    failed: Option<u64>,
) -> Result<Option<u64>> {
    engine
        .write_rsp(state.entry_rsp)
        .context("restore the caller's RSP after a guest call")?;
    Ok(failed)
}

/// Point the engine at `callee`, on the private frame.
fn enter(
    engine: &mut dyn CpuEngine,
    state: &SequenceState,
    callee: u64,
    args: [Arg; 4],
) -> Result<()> {
    let mut values = [0_u64; 4];
    if args.iter().any(|arg| matches!(arg, Arg::Float(_))) {
        let mut context = engine.snapshot_thread_context();
        for (register, arg) in context.xmm.iter_mut().zip(args) {
            if let Arg::Float(_) = arg {
                *register = u128::from(resolve_arg(engine, state.scratch, arg)?);
            }
        }
        engine.restore_thread_context(&context);
    }
    for (slot, arg) in values.iter_mut().zip(args) {
        *slot = resolve_arg(engine, state.scratch, arg)?;
    }
    engine
        .write_rsp(state.frame_rsp)
        .context("set the guest call frame")?;
    engine
        .mem_write(state.frame_rsp, &state.self_va.to_le_bytes())
        .context("plant the re-entry return address")?;
    engine
        .write_rcx(values[0])
        .context("set guest call argument 0")?;
    engine
        .write_rdx(values[1])
        .context("set guest call argument 1")?;
    engine
        .write_r8(values[2])
        .context("set guest call argument 2")?;
    engine
        .write_r9(values[3])
        .context("set guest call argument 3")?;
    engine.write_rip(callee).context("enter the guest call")
}

/// The guest VA of the `slot`-th vtable entry of the object in scratch `object`.
fn resolve(engine: &mut dyn CpuEngine, scratch: u64, object: u64, slot: u64) -> Result<u64> {
    let instance = read_u64(engine, scratch.saturating_add(object))
        .context("read the guest object for a vtable call")?;
    if instance == 0 {
        anyhow::bail!("vtable call through a null guest object");
    }
    let vtable = read_u64(engine, instance).context("read a guest vtable pointer")?;
    read_u64(engine, vtable.saturating_add(slot.saturating_mul(8)))
        .context("read a guest vtable slot")
}

/// The value an [`Arg`] names.
fn resolve_arg(engine: &mut dyn CpuEngine, scratch: u64, arg: Arg) -> Result<u64> {
    match arg {
        Arg::Value(value) => Ok(value),
        Arg::Scratch(offset) | Arg::Float(offset) => {
            read_u64(engine, scratch.saturating_add(offset))
                .context("read a guest call argument from scratch")
        }
    }
}

/// The `HRESULT` a return value carries, if it is one of failure.
fn failed_hresult(value: u64) -> Option<u64> {
    let code = u32::try_from(value & 0xffff_ffff).unwrap_or(0);
    (code.cast_signed() < 0).then(|| u64::from(code))
}

#[cfg(test)]
mod tests {
    //! The continuation against hand-assembled guest code.
    //!
    //! `d2d1`'s WIC tests drive this machinery end to end; these pin what those
    //! only reach indirectly — the frame's ABI alignment, the step order, and a
    //! checked `HRESULT` stopping a sequence before its remaining steps.

    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::IcedCpu;

    /// The fake VA a handler is entered at, and returns its callee into.
    const EXPORT_VA: u64 = 0x7FFF_0000_0000_0042;

    /// The guest address a finished handler returns to.
    const DONE: u64 = 0xC0FF_EE00;

    /// The stack `test_engine` enters handlers on.
    const STACK_TOP: u64 = 0x100_FF00;

    /// Stub code, its witnesses, the double's vtable, and the double itself.
    const CODE: u64 = 0x1000;
    const SECOND: u64 = 0x1040;
    const WITNESS: u64 = 0x2000;
    const VTABLE: u64 = 0x3000;
    const OBJECT_VA: u64 = 0x4000;

    /// Scratch offset holding the double's pointer.
    const OBJECT: u64 = 0x30;

    /// `mov rax, imm64; mov qword ptr [rax], rcx; xor eax, eax; ret` — record a
    /// call's first argument at `witness`.
    fn recording_stub(witness: u64) -> Vec<u8> {
        let mut code = vec![0x48, 0xB8]; // mov rax, imm64
        code.extend_from_slice(&witness.to_le_bytes());
        code.extend_from_slice(&[0x48, 0x89, 0x08]); // mov qword ptr [rax], rcx
        code.extend_from_slice(&[0x31, 0xC0]); // xor eax, eax
        code.push(0xC3); // ret
        code
    }

    /// `mov eax, imm32; ret`.
    fn returning_stub(value: u32) -> Vec<u8> {
        let mut code = vec![0xB8];
        code.extend_from_slice(&value.to_le_bytes());
        code.push(0xC3);
        code
    }

    /// Host step: record that the sequence reached it.
    fn announce(
        engine: &mut dyn CpuEngine,
        _state: &mut crate::WinApiState,
        _frame: &CallFrame,
    ) -> Result<Verdict> {
        write_u64(engine, WITNESS + 8, 0x5A5A)?;
        Ok(Verdict::Continue)
    }

    /// Both tests call slot 0 of a double whose vtable names their stubs.
    fn install_object(engine: &mut IcedCpu) {
        engine
            .mem_write(VTABLE, &CODE.to_le_bytes())
            .expect("vtable");
        engine
            .mem_write(VTABLE + 8, &SECOND.to_le_bytes())
            .expect("vtable");
        engine
            .mem_write(OBJECT_VA, &VTABLE.to_le_bytes())
            .expect("object");
    }

    /// One handler entry's engine, and the state it runs against.
    struct Call {
        engine: IcedCpu,
        state: crate::WinApiState,
    }

    impl Call {
        fn new() -> Self {
            let mut engine = test_engine();
            engine.write_rip(EXPORT_VA).expect("rip");
            engine.write_rsp(STACK_TOP).expect("rsp");
            engine
                .mem_write(STACK_TOP, &DONE.to_le_bytes())
                .expect("return address");
            install_object(&mut engine);
            Self {
                engine,
                state: test_state(),
            }
        }

        /// One handler entry, opened and driven to the next stop.
        fn enter(&mut self, script: &[Step]) -> Result<Outcome> {
            let mut ctx =
                HandlerContext::new(&mut self.engine, test_environment(), &mut self.state);
            open(&mut ctx, [0; SEED_SLOTS])?;
            let frame = open(&mut ctx, [0; SEED_SLOTS])?;
            write_u64(ctx.engine, frame.scratch + OBJECT, OBJECT_VA)?;
            drive(&mut ctx, script)
        }

        /// Run whatever guest code the last entry asked for, as the runtime
        /// would when the callee returns into the export.
        fn run_callee(&mut self) {
            for _ in 0..16 {
                self.engine.step_once().expect("guest step");
                if self.engine.read_rip().expect("rip") == EXPORT_VA {
                    return;
                }
            }
            panic!("the callee never returned into the export");
        }

        fn witness(&mut self, offset: u64) -> u64 {
            let mut bytes = [0_u8; 8];
            self.engine
                .mem_read(WITNESS + offset, &mut bytes)
                .expect("witness");
            u64::from_le_bytes(bytes)
        }
    }

    /// One `Call` step through slot `slot` with a single register argument.
    fn call_of(slot: u64, argument: u64, check: Check) -> Step {
        Step::Call {
            object: OBJECT,
            slot,
            args: [
                Arg::Value(argument),
                Arg::Value(0),
                Arg::Value(0),
                Arg::Value(0),
            ],
            check,
        }
    }

    #[test]
    fn the_frame_is_a_private_aligned_frame_of_its_own() {
        let mut call = Call::new();
        let mut ctx = HandlerContext::new(&mut call.engine, test_environment(), &mut call.state);
        let frame = open(&mut ctx, [1, 2, 3, 4]).expect("frame");
        let entry_rsp = ctx.engine.read_rsp().expect("rsp");
        assert_eq!(
            frame.seeds,
            [1, 2, 3, 4],
            "the seeds are the caller's words"
        );
        assert!(
            frame.scratch < entry_rsp && frame.scratch > entry_rsp - FRAME_GAP,
            "the scratch block sits on the private frame, below the caller's live frame"
        );
        // A second open finds the same frame rather than starting another.
        let again = open(&mut ctx, [9, 9, 9, 9]).expect("frame");
        assert_eq!(again.scratch, frame.scratch);
        assert_eq!(again.seeds, [1, 2, 3, 4], "seeds are stored once");
    }

    #[test]
    fn a_frame_left_awaiting_is_dropped_by_a_fresh_entry() {
        let mut call = Call::new();
        call.engine
            .mem_write(CODE, &recording_stub(WITNESS))
            .expect("stub");
        let script = [call_of(0, 0x1111, Check::Ignore)];
        let outcome = call.enter(&script).expect("the call enters the guest");
        assert!(matches!(outcome, Outcome::Pending(_)));
        // The callee never returns: a fresh call arrives on the same thread
        // at the caller's stack depth instead of the planted frame's.
        call.engine.write_rip(EXPORT_VA).expect("rip");
        call.engine.write_rsp(STACK_TOP).expect("rsp");
        let mut ctx = HandlerContext::new(&mut call.engine, test_environment(), &mut call.state);
        assert!(
            in_flight(&mut ctx).expect("lookup").is_none(),
            "a stale frame is not mistaken for a re-entry"
        );
        assert!(
            ctx.state.guest_calls.frames.is_empty(),
            "the stale frame is dropped"
        );
    }

    #[test]
    fn a_sequence_runs_its_calls_in_order_and_restores_the_stack() {
        let mut call = Call::new();
        call.engine
            .mem_write(CODE, &recording_stub(WITNESS))
            .expect("first stub");
        call.engine
            .mem_write(SECOND, &recording_stub(WITNESS + 16))
            .expect("second stub");
        let script = [
            call_of(0, 0x1111, Check::Ignore),
            Step::Host(announce),
            call_of(1, 0x2222, Check::Ignore),
        ];

        let outcome = call
            .enter(&script)
            .expect("the first call enters the guest");
        assert!(
            matches!(outcome, Outcome::Pending(_)),
            "a guest call is in flight"
        );
        // The callee is entered exactly the way a `call` would leave it.
        let rsp = call.engine.read_rsp().expect("rsp");
        assert_eq!(rsp % 16, 8, "the callee sees post-call alignment");
        let mut planted = [0_u8; 8];
        call.engine
            .mem_read(rsp, &mut planted)
            .expect("planted return address");
        assert_eq!(
            u64::from_le_bytes(planted),
            EXPORT_VA,
            "the export's own fake VA is the callee's return address"
        );
        call.run_callee();
        assert_eq!(call.witness(0), 0x1111, "the first call ran");

        let outcome = call
            .enter(&script)
            .expect("the host step, then the second call");
        assert!(matches!(outcome, Outcome::Pending(_)));
        call.run_callee();
        assert_eq!(
            call.witness(8),
            0x5A5A,
            "the host step ran between the calls"
        );
        assert_eq!(call.witness(16), 0x2222, "the second call ran after it");

        let outcome = call.enter(&script).expect("the sequence ends");
        assert!(matches!(outcome, Outcome::Done { failed: None }));
        assert_eq!(
            call.engine.read_rsp().expect("rsp"),
            STACK_TOP,
            "the caller's stack is restored"
        );
    }

    #[test]
    fn a_failing_hresult_stops_the_sequence_and_skips_the_rest() {
        let mut call = Call::new();
        call.engine
            .mem_write(CODE, &returning_stub(0x8898_2F80))
            .expect("failing stub");
        call.engine
            .mem_write(SECOND, &recording_stub(WITNESS))
            .expect("unreached stub");
        let script = [
            call_of(0, 0, Check::Hresult),
            call_of(1, 0x3333, Check::Ignore),
        ];

        let mut stopped = false;
        for _ in 0..4 {
            match call.enter(&script).expect("drive") {
                Outcome::Pending(_) => call.run_callee(),
                Outcome::Done { failed } => {
                    assert_eq!(
                        failed,
                        Some(0x8898_2F80),
                        "the failing HRESULT is what the handler reports"
                    );
                    assert_eq!(call.witness(0), 0, "the step after the failure never ran");
                    stopped = true;
                    break;
                }
            }
        }
        assert!(stopped, "the sequence stopped");
        assert_eq!(
            call.engine.read_rsp().expect("rsp"),
            STACK_TOP,
            "the caller's stack is restored after a stop"
        );
    }

    #[test]
    fn a_null_object_is_refused_instead_of_calling_address_zero() {
        let mut call = Call::new();
        call.engine
            .mem_write(CODE, &returning_stub(0))
            .expect("stub");
        let script = [call_of(0, 0, Check::Ignore)];
        let mut ctx = HandlerContext::new(&mut call.engine, test_environment(), &mut call.state);
        let frame = open(&mut ctx, [0; SEED_SLOTS]).expect("frame");
        write_u64(ctx.engine, frame.scratch + OBJECT, 0).expect("null object");
        assert!(
            drive(&mut ctx, &script).is_err(),
            "a vtable call through a null object is an error, not a jump to zero"
        );
    }
}
