//! Run the `a64` translator inside a Hypervisor.framework VM.
//! The binary needs the hypervisor entitlement: use `./scripts/vm.sh`.
//!
//! - `check`: translated code against the iced interpreter and known results.
//! - `bench <image> <symbols> <kernel>`: time one `rosetta_bench` kernel.
//! - `pe <exe>`: load a PE at its preferred base with per-page protections,
//!   and take a fault handled inside the VM (plan §3 gates 2 and 4).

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
mod cases_int;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cases_rare;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cases_sse;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod cases_state;
mod cases_vex;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod check;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod coverage;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod engine;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod hv;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod pe;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // No machine needed, so no entitlement either.
    if let Some(("coverage", paths)) = args.split_first().map(|(a, b)| (a.as_str(), b)) {
        return coverage::run(paths);
    }
    let mut vm = hv::Vm::new()?;
    // The harness owns its guest memory, in the machine's own window.
    vm.map_flat();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["check"] => check::run(vm),
        ["bench", image, symbols, kernel] => bench::run(vm, image, symbols, kernel),
        ["pe", path] => pe::run(vm, path),
        _ => Err("usage: vm check | vm bench <image> <symbols> <kernel> | vm pe <exe>".into()),
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {}
