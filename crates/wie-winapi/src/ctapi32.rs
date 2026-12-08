//! Handles `CTAPI32.dll` — Smart Card Card-Terminal API (Tier 1).
//!
//! Pure Rust (zero `unsafe`) implementation of the three CT-API entry points:
//! `CT_init`, `CT_data`, and `CT_close`. Tracks open card terminal numbers
//! (`ctn`) and answers standard CT-BCS commands (`RESET CT` -> `90 00`,
//! `REQUEST ICC` -> `64 00` no card present) cleanly.

use ahash::HashMap;
use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u8, read_u16, write_bytes, write_u8, write_u16};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const CT_OK: u64 = 0;
const CT_ERR_INVALID: u64 = (-1i8 as u8) as u64; // -1
const CT_ERR_CT: u64 = (-8i8 as u8) as u64; // -8
const CT_ERR_MEMORY: u64 = (-11i8 as u8) as u64; // -11

/// Open card-terminal sessions keyed by `ctn`.
#[derive(Debug, Default)]
pub struct CtApiState {
    terminals: HashMap<u16, u16>,
}

crate::soft_dispatch::soft_exports! {
    ("ct_close", handle_ct_close),
    ("ct_data", handle_ct_data),
    ("ct_init", handle_ct_init),
}

/// Dispatch a `CTAPI32.dll` export by name.
pub fn dispatch_ctapi32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `char CT_init(unsigned short ctn, unsigned short pn)`
fn handle_ct_init(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let pn = (ctx.engine.read_rdx()? & 0xFFFF) as u16;
    ctx.state.ctapi().terminals.insert(ctn, pn);
    ctx.finish(CT_OK)
}

/// `char CT_close(unsigned short ctn)`
fn handle_ct_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let removed = ctx.state.ctapi().terminals.remove(&ctn).is_some();
    ctx.finish(if removed { CT_OK } else { CT_ERR_INVALID })
}

/// `char CT_data(unsigned short ctn, unsigned char *dad, unsigned char *sad, unsigned short lenc, unsigned char *command, unsigned short *lenr, unsigned char *response)`
fn handle_ct_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ctn = (ctx.engine.read_rcx()? & 0xFFFF) as u16;
    let dad_ptr = ctx.engine.read_rdx()?;
    let sad_ptr = ctx.engine.read_r8()?;
    let lenc = (ctx.engine.read_r9()? & 0xFFFF) as usize;
    let cmd_ptr = arg(&mut *ctx.engine, 4)?;
    let lenr_ptr = arg(&mut *ctx.engine, 5)?;
    let resp_ptr = arg(&mut *ctx.engine, 6)?;

    if !ctx.state.ctapi().terminals.contains_key(&ctn) {
        return ctx.finish(CT_ERR_INVALID);
    }
    if dad_ptr == 0 || sad_ptr == 0 || lenr_ptr == 0 || resp_ptr == 0 {
        return ctx.finish(CT_ERR_INVALID);
    }
    let cap = usize::from(read_u16(&mut *ctx.engine, lenr_ptr)?);
    if cap < 2 {
        return ctx.finish(CT_ERR_MEMORY);
    }
    let dad = read_u8(&mut *ctx.engine, dad_ptr)?;
    let sad = read_u8(&mut *ctx.engine, sad_ptr)?;
    let mut cmd = vec![0u8; lenc.min(260)];
    if cmd_ptr != 0 && !cmd.is_empty() {
        read_bytes(&mut *ctx.engine, cmd_ptr, &mut cmd)?;
    } else {
        cmd.clear();
    }

    // Swap DAD/SAD for the response per CT-API specification.
    write_u8(&mut *ctx.engine, dad_ptr, sad)?;
    write_u8(&mut *ctx.engine, sad_ptr, dad)?;

    // CT-BCS commands (CLA = 0x20):
    //   0x11 = RESET CT -> 90 00 (OK)
    //   0x12 = REQUEST ICC -> 64 00 (no card inserted)
    //   0x13 = GET STATUS -> 90 00
    //   0x15 = EJECT ICC -> 90 00
    let sw: [u8; 2] = if cmd.len() >= 2 && cmd[0] == 0x20 {
        match cmd[1] {
            0x11 | 0x13 | 0x15 => [0x90, 0x00],
            0x12 => [0x64, 0x00],
            _ => [0x6D, 0x00], // INS not supported
        }
    } else if dad == 0 {
        // Direct ICC APDU with no card inserted.
        return ctx.finish(CT_ERR_CT);
    } else {
        [0x6E, 0x00] // CLA not supported
    };

    write_bytes(&mut *ctx.engine, resp_ptr, &sw)?;
    write_u16(&mut *ctx.engine, lenr_ptr, 2)?;
    ctx.finish(CT_OK)
}
