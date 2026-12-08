//! The single place that knows where a handler's Win64 call arguments live.
//!
//! At handler entry the guest has just executed a `call` to a fake API address,
//! so `[rsp]` holds the return address. The Win64 integer-argument convention
//! passes arguments 0..=3 in `RCX`, `RDX`, `R8`, `R9` and spills the rest into
//! the caller-allocated shadow space: argument `N >= 4` sits at
//! `rsp + 0x28 + 8 * (N - 4)` — 0x20 bytes of shadow space plus the 8-byte
//! return address, then one 8-byte slot per further argument.
//!
//! Handlers used to open-code that arithmetic, and four modules each carried
//! their own variant of it, so a wrong base offset was invisible from any one
//! call site. Every argument read goes through [`arg`] now, and a test or a
//! reviewer checks the offset here instead of at ~90 scattered sites.

use anyhow::{Context, Result};
use wie_cpu::CpuEngine;

use crate::guest_memory::read_u64;

/// Arguments 0..=3 arrive in registers; the rest spill to the stack.
const REGISTER_ARGS: usize = 4;

/// Index of the first stack-passed argument, for callers that walk a streak of
/// spilled arguments (the `wsprintf` vararg cursor).
pub(crate) const FIRST_STACK_ARG_INDEX: usize = REGISTER_ARGS;

/// Offset of the first stack argument slot from `RSP` at handler entry: the
/// 0x20-byte shadow space plus the 8-byte return address.
const FIRST_STACK_ARG: u64 = 0x28;

/// Size of one stack argument slot.
const STACK_SLOT: u64 = 8;

/// A Win64 integer-argument register (`RCX`, `RDX`, `R8`, `R9`).
///
/// Carries the register arguments as a type rather than as a bare index, so a
/// handler that names the register cannot silently read the wrong one.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ArgReg {
    /// First integer argument (index 0).
    Rcx,
    /// Second integer argument (index 1).
    Rdx,
    /// Third integer argument (index 2).
    R8,
    /// Fourth integer argument (index 3).
    R9,
}

impl ArgReg {
    /// The register's ABI name as it appears in handler error context strings.
    #[must_use]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Rcx => "RCX",
            Self::Rdx => "RDX",
            Self::R8 => "R8",
            Self::R9 => "R9",
        }
    }

    /// The zero-based argument index this register carries.
    #[must_use]
    pub(crate) const fn index(self) -> usize {
        match self {
            Self::Rcx => 0,
            Self::Rdx => 1,
            Self::R8 => 2,
            Self::R9 => 3,
        }
    }

    fn read(self, engine: &mut dyn CpuEngine) -> Result<u64> {
        Ok(match self {
            Self::Rcx => engine.read_rcx()?,
            Self::Rdx => engine.read_rdx()?,
            Self::R8 => engine.read_r8()?,
            Self::R9 => engine.read_r9()?,
        })
    }
}

/// Offset of argument `index`'s stack slot from `RSP` at handler entry.
///
/// Only called for `index >= 4`, so the subtraction cannot underflow; the
/// arithmetic stays checked because a `usize` index from a guest-supplied
/// count must not wrap into a valid-looking slot.
fn stack_offset(index: usize) -> Result<u64> {
    let slots = u64::try_from(index.saturating_sub(REGISTER_ARGS))
        .context("Win64 argument index does not fit u64")?;
    FIRST_STACK_ARG
        .checked_add(slots.saturating_mul(STACK_SLOT))
        .context("Win64 argument stack offset overflow")
}

/// Read argument `index` (zero-based) of the current Win64 call.
///
/// `0..=3` read `RCX`/`RDX`/`R8`/`R9`; `4` and above read the guest stack slot
/// the caller spilled them to. The high bits are returned as-is — a handler
/// that needs a narrower type truncates at the call site, where the argument's
/// declared width is known.
pub(crate) fn arg(engine: &mut dyn CpuEngine, index: usize) -> Result<u64> {
    let arg_reg = match index {
        0 => ArgReg::Rcx,
        1 => ArgReg::Rdx,
        2 => ArgReg::R8,
        3 => ArgReg::R9,
        _ => {
            let offset = stack_offset(index)?;
            let rsp = engine
                .read_rsp()
                .with_context(|| format!("failed to read RSP for argument {index}"))?;
            return read_u64(engine, rsp.wrapping_add(offset))
                .with_context(|| format!("failed to read argument {index} from the stack"));
        }
    };
    arg_reg
        .read(engine)
        .with_context(|| format!("failed to read {} for argument {index}", arg_reg.as_str()))
}

/// [`arg`] for one of the four register arguments, with `api_name` in the error
/// context — the form the bulk of the handlers use, where the register is the
/// natural name for the argument.
///
/// Stack arguments pass the index to [`arg`] directly instead; a handler that
/// wants its own argument name in the error wraps the call in `context`.
///
/// The formatting is lazy — no allocation on the success path.
pub(crate) fn read_arg(engine: &mut dyn CpuEngine, arg_reg: ArgReg, api_name: &str) -> Result<u64> {
    arg(engine, arg_reg.index())
        .with_context(|| format!("failed to read {} for {api_name}", arg_reg.as_str()))
}
