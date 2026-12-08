//! A pure-Rust ECMA-335 (CLI) runtime.
//!
//! WIE runs Windows PE binaries on the host CPU. A .NET assembly is such a PE
//! binary, but its code is CIL, not x86 — no amount of guest-memory mapping
//! makes it run. This crate is the other half of `wie-pe`: it reads the
//! ECMA-335 metadata (`#~`, `#Strings`, `#US`, `#Blob`, `#GUID`), decodes CIL
//! method bodies, and executes them on a stack VM with a managed heap.
//!
//! # Layering
//!
//! ```text
//! wie-pe  ──▶  wie-clr  ◀── HostBridge (implemented above, by wie-winapi)
//! ```
//!
//! `wie-clr` depends on `wie-pe` and nothing else from the workspace. Anything
//! the runtime needs from the Windows side — P/Invoke targets, console output,
//! assembly binding — arrives through the [`HostBridge`] trait, so this crate
//! never grows an edge to `wie-winapi` (Dependency Inversion; see
//! `scripts/check.sh`'s `EXPECTED_EDGES`).
//!
//! # Where things live
//!
//! | module | responsibility |
//! |---|---|
//! | [`metadata`] | the `BSJB` root, streams, heaps, table layout, compressed integers |
//! | [`schema`] | the II.22 table schema and II.24.2.6 column-width rules |
//! | [`tables`] | typed table rows and the lookups between them |
//! | [`types`] | [`ClrType`], [`ClrValue`], and signature decoding |
//! | [`heap`] | the arena-indexed mark-and-sweep managed heap |
//! | [`opcodes`] | the CIL opcode table |
//! | [`cil`] | method-body headers, instruction decoding, exception clauses |
//! | [`vm`] | modules, frames, call resolution |
//! | [`dispatch`] | the instruction loop |
//! | [`exec`] | locals, arithmetic, conversions, branches |
//! | [`objects`] | object, array, string and field instructions |
//! | [`exceptions`] | throw, `finally` unwinding, cast/type checks |
//! | [`intrinsics`] | the built-in `System.*` surface |
//!
//! # Deliberate limits
//!
//! `callvirt` dispatches statically (there is no vtable), a `MethodSpec` runs its
//! `MethodDef` with type parameters erased, and static fields are not modelled.
//! Each is stated at the point it matters in [`vm`] and [`exec`].
//!
//! # Safety
//!
//! Zero `unsafe` (the workspace denies it), no C or C++ dependencies, and no
//! panicking production paths: the crate root denies
//! `clippy::unwrap_used`/`expect_used`/`panic` outside tests, because every
//! input here is untrusted guest bytes.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

pub mod cil;
pub mod dispatch;
pub mod error;
pub mod exceptions;
pub mod exec;
pub mod heap;
pub mod intrinsics;
pub mod metadata;
pub mod objects;
pub mod opcodes;
pub mod schema;
pub mod tables;
pub mod types;
pub mod vm;

#[cfg(test)]
mod testing;
#[cfg(test)]
mod vm_tests;

pub use cil::{ExceptionClause, ExceptionKind, Instruction, MethodBody, Operand};
pub use error::{ClrError, ClrResult};
pub use heap::{ClrObject, GcHeap, GcId, GcStats};
pub use metadata::{CodedToken, Metadata, StreamHeader, compressed_int, compressed_uint, table};
pub use opcodes::{Opcode, OperandKind};
pub use tables::{
    AssemblyRefRow, AssemblyRow, ConstantKind, ConstantRow, CustomAttributeRow, FieldRow,
    GenericParamRow, ImplMapRow, InterfaceImplRow, MethodDefRow, MethodSpecRow, ModuleRefRow,
    ModuleRow, ParamRow, StandAloneSigRow, TypeDefRow, TypeRefRow,
};
pub use types::{ClrType, ClrValue, FieldSignature, LocalVarSig, MethodSignature, TypeId};
pub use vm::{ClrVm, HostBridge, MethodHandle, ModuleHandle, NullHost};
