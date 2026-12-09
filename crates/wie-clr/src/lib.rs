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
//! | [`typesystem`] | type identity, base chains, vtables, layouts, reified generics |
//! | [`resolve`] | `AssemblyRef`/`TypeRef`/`MemberRef`/`MethodSpec` resolution |
//! | [`heap`] | the arena-indexed mark-and-sweep managed heap |
//! | [`opcodes`] | the CIL opcode table |
//! | [`cil`] | method-body headers, instruction decoding, exception clauses |
//! | [`vm`] | modules, frames, nested runs, the [`HostBridge`] seam |
//! | [`dispatch`] | the instruction loop |
//! | [`exec`] | locals, arithmetic, conversions, branches, calls |
//! | [`objects`] | object, array, string, field, block and typed-reference instructions |
//! | [`statics`] | static fields, `.cctor`, and `FieldRVA` seed data |
//! | [`delegates`] | delegate construction, invocation lists, `Invoke` |
//! | [`exceptions`] | throw, `finally`/filter unwinding, cast/type checks |
//! | [`intrinsics`] | the built-in `System.*` surface |
//!
//! # What it implements
//!
//! `callvirt` and `constrained.` dispatch through a vtable built per constructed
//! type, interface methods resolve through the implementing type, delegates are
//! real objects over an invocation list, generic instantiations are reified (a
//! `MethodSpec` runs with its type arguments substituted, and a generic type's
//! static fields are stored per instantiation), value types round-trip through
//! locals, fields and `box`, static fields carry a `.cctor` and `FieldRVA` seed
//! data, and assemblies bind through [`HostBridge::load_assembly`].
//!
//! # Deliberate limits
//!
//! * `arglist` and varargs call sites need per-call-site signatures, which this
//!   reader does not model; the opcode reports `Unsupported` rather than lying.
//! * A managed pointer names one address-table cell, so `cpblk`/`initblk` work
//!   per cell (byte-granular within a scalar) and `localloc` hands back a managed
//!   byte array instead of a raw stack reservation. There is no pointer
//!   arithmetic, because the model has no raw addresses.
//! * `System.Threading` is cooperative: threads, `Monitor` and `Interlocked` are
//!   answered by the intrinsic surface, not by real parallelism.
//! * The BCL is the intrinsic surface, not a loaded `System.Private.CoreLib`, so
//!   a member the intrinsics do not know is a `NotFound` error rather than a
//!   managed `MissingMethodException`.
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
pub mod delegates;
pub mod dispatch;
pub mod error;
pub mod exceptions;
pub mod exec;
pub mod heap;
pub mod intrinsics;
pub mod metadata;
pub mod objects;
pub mod opcodes;
pub mod resolve;
pub mod schema;
pub mod statics;
pub mod tables;
pub mod types;
pub mod typesystem;
pub mod vm;

#[cfg(test)]
mod ecma_tests;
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
pub use types::{
    Addr, ClrType, ClrValue, FieldSignature, LocalVarSig, MethodSignature, StaticKey, TypeId,
    instantiation_from_blob, type_from_blob,
};
pub use vm::{ClrVm, HostBridge, MethodHandle, ModuleHandle, NullHost};
