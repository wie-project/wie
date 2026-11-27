//! Run the `a64` translator inside a Hypervisor.framework VM.
//! The binary needs the hypervisor entitlement: use `./scripts/vm.sh`.
//!
//! - `check`: every supported instruction form against the iced interpreter.
//! - `bench <text.bin> <kernel> <offset>`: time one `rosetta_bench` kernel.

#![allow(
    unsafe_code,
    clippy::print_stdout,
    reason = "a developer tool: Hypervisor.framework FFI, and its report is stdout"
)]

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod bench;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cases;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod check;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hv;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut vm = hv::Vm::new()?;
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check"] => check::run(&mut vm),
        ["bench", text, kernel, offset] => bench::run(&mut vm, text, kernel, offset),
        _ => Err("usage: vm check | vm bench <text.bin> <kernel> <offset>".into()),
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}
