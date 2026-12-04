//! `DllMain(DLL_PROCESS_ATTACH)` for modules loaded at run time.
//!
//! The session pump runs the static modules' entry points before the exe. A
//! `LoadLibrary` happens inside a handler, so it plants a short guest routine
//! that calls each pending entry point and returns to `LoadLibrary`'s caller,
//! and tail-jumps into it.

use anyhow::{Context, Result};

use crate::dll_loader::{DLL_PROCESS_ATTACH, StaticDllMain};
use crate::{HandlerContext, WinApiHandlerResult};

const MEM_COMMIT_RESERVE: u32 = 0x3000;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
/// Last error of a `LoadLibrary` whose `DllMain` returned FALSE.
const ERROR_DLL_INIT_FAILED: u32 = 1114;

/// Run `mains` in order, then return `handle` from the API being handled, or
/// NULL once one of them returns FALSE.
pub(crate) fn run_then_return(
    ctx: &mut HandlerContext<'_>,
    mains: &[StaticDllMain],
    handle: u64,
) -> Result<WinApiHandlerResult> {
    let code = encode(mains, handle)?;
    let address = ctx
        .engine
        .virtual_alloc(0, code.len(), MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE)
        .context("failed to allocate the DllMain routine")?;
    ctx.engine
        .mem_write(address, &code)
        .context("failed to write the DllMain routine")?;
    // A tail jump: the caller's return address is still on top of the stack.
    ctx.engine
        .write_rip(address)
        .context("failed to enter the DllMain routine")?;
    Ok(WinApiHandlerResult {
        return_address: address,
        return_value: handle,
    })
}

fn encode(mains: &[StaticDllMain], handle: u64) -> Result<Vec<u8>> {
    // sub rsp, 0x28: shadow space, and 16-byte alignment at each call.
    let mut code = vec![0x48, 0x83, 0xec, 0x28];
    let mut failure_jumps = Vec::with_capacity(mains.len());
    for main in mains {
        code.extend_from_slice(&[0x48, 0xb9]); // mov rcx, hinstDLL
        code.extend_from_slice(&main.image_base.to_le_bytes());
        code.push(0xba); // mov edx, fdwReason
        code.extend_from_slice(&DLL_PROCESS_ATTACH.to_le_bytes());
        code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d: a dynamic load
        code.extend_from_slice(&[0x48, 0xb8]); // mov rax, entry
        code.extend_from_slice(&main.image_base.wrapping_add(main.entry_rva).to_le_bytes());
        code.extend_from_slice(&[0xff, 0xd0]); // call rax
        code.extend_from_slice(&[0x85, 0xc0, 0x0f, 0x84]); // test eax, eax; jz failed
        failure_jumps.push(code.len());
        code.extend_from_slice(&[0; 4]);
    }
    code.extend_from_slice(&[0x48, 0xb8]); // mov rax, handle
    code.extend_from_slice(&handle.to_le_bytes());
    code.extend_from_slice(&[0x48, 0x83, 0xc4, 0x28, 0xc3]); // add rsp, 0x28; ret

    let failed = code.len();
    code.extend_from_slice(&[0x65, 0xc7, 0x04, 0x25]); // mov dword gs:[last error], imm32
    let last_error = u32::try_from(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET)?;
    code.extend_from_slice(&last_error.to_le_bytes());
    code.extend_from_slice(&ERROR_DLL_INIT_FAILED.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xc0, 0x48, 0x83, 0xc4, 0x28, 0xc3]);

    for at in failure_jumps {
        let offset = u32::try_from(failed - (at + 4)).context("DllMain routine too long")?;
        code.get_mut(at..at + 4)
            .context("DllMain jump out of range")?
            .copy_from_slice(&offset.to_le_bytes());
    }
    Ok(code)
}
