use super::dwarf::{LandingPadMatch, dw_eh_pe};
use super::{RuntimeFunction, UnwindCode, UnwindContext, UnwindInfo, UnwindResult, uwop};

// ── Virtual unwinding ──────────────────────────────────────────────────

/// Why a guest memory read failed during virtual unwinding (ADR-004: the
/// opaque `()` error of the old `MemRead` carried no information for
/// diagnostics; the two failure modes a read can hit are kept distinct).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// The guest VA is not mapped / not readable by the engine.
    Unmapped,
    /// The unwind structure read went out of bounds of its buffer.
    OutOfBounds,
}

/// Guest memory reader callback: `fn(guest_va, buffer) -> Result`.
pub type MemRead<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), ReadError> + 'a;

/// Reverse one function's prologue.  Given a `ctx` with RIP inside a
/// function, returns the caller's context and any registered handler.
///
/// # Arguments
/// * `read_mem` — callback to read from guest memory.
/// * `image_base` — base address of the module containing the function.
/// * `entry` — the `RUNTIME_FUNCTION` entry for the function.
/// * `ctx` — current register state.
pub fn virtual_unwind(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    entry: &RuntimeFunction,
    mut ctx: UnwindContext,
) -> Result<UnwindResult, ReadError> {
    let unwind_rva = entry.unwind_data;
    if unwind_rva == 0 {
        // Leaf function: just pop the return address.
        return unwind_leaf(read_mem, ctx);
    }

    let unwind_va = image_base.saturating_add(u64::from(unwind_rva));
    let mut header_buf = [0_u8; 4];
    read_mem(unwind_va, &mut header_buf)?;

    let info = UnwindInfo::from_bytes(&header_buf, 0).ok_or(ReadError::OutOfBounds)?;
    let code_count = usize::from(info.count_of_codes);

    let data_off = unwind_va.saturating_add(info.header_size() as u64);

    // Chain info: the data after the codes is a whole `RUNTIME_FUNCTION`
    // (begin, end, unwind RVA) naming the function whose prologue description
    // this entry reuses — CTF/COMDAT folding shares one description between
    // duplicates. `CountOfCodes` is informational there (it is the chained
    // function's count, and the code bytes are not this function's), so the
    // chained description, applied to this frame as it stands, is the whole
    // unwind: no codes to undo and no return address popped here.
    if info.flags & UnwindInfo::FLAG_CHAININFO != 0 {
        let mut chain_buf = [0_u8; 12];
        read_mem(data_off, &mut chain_buf)?;
        let chain_rva =
            u32::from_le_bytes([chain_buf[8], chain_buf[9], chain_buf[10], chain_buf[11]]);
        if chain_rva != 0 {
            let chain_entry = RuntimeFunction {
                begin_address: u32::from_le_bytes([
                    chain_buf[0],
                    chain_buf[1],
                    chain_buf[2],
                    chain_buf[3],
                ]),
                end_address: u32::from_le_bytes([
                    chain_buf[4],
                    chain_buf[5],
                    chain_buf[6],
                    chain_buf[7],
                ]),
                unwind_data: chain_rva,
            };
            return virtual_unwind(read_mem, image_base, &chain_entry, ctx);
        }
        // Chain RVA is 0 — no chain, fall through to the local description.
    }

    let codes_size = code_count * UnwindCode::SIZE;
    let mut codes_buf = vec![0_u8; codes_size];
    read_mem(unwind_va.saturating_add(4), &mut codes_buf)?;

    // Helper: read a raw 2-byte slot at index `i` (not interpreted as UNWIND_CODE).
    let raw_slot = |i: usize| -> Option<[u8; 2]> {
        codes_buf
            .get(i * 2..i * 2 + 2)
            .map(|second_slot| [second_slot[0], second_slot[1]])
    };
    let codes: Vec<UnwindCode> = (0..code_count)
        .filter_map(|i| UnwindCode::from_bytes(&codes_buf, i * 2))
        .collect();

    // Pre-compute the entry RSP (before any prologue operations) for
    // SAVE_NONVOL offset resolution when no frame pointer is used.
    // Without a frame pointer, the current ctx.rsp is somewhere inside
    // the function's frame, not at the entry point.  We back-compute
    // the entry RSP by summing all allocations and pushes.
    let mut entry_rsp = ctx.rsp;
    let fp_reg = usize::from(info.frame_register);
    if fp_reg == 0 {
        let mut scan_idx = 0;
        while scan_idx < codes.len() {
            let code_entry = &codes[scan_idx];
            match code_entry.unwind_op {
                uwop::ALLOC_SMALL => {
                    entry_rsp = entry_rsp.saturating_add(u64::from(code_entry.op_info) * 8 + 8);
                    scan_idx += 1;
                }
                uwop::ALLOC_LARGE => {
                    let size: u64 = if code_entry.op_info == 0 {
                        let slot = raw_slot(scan_idx + 1).unwrap_or([0, 0]);
                        u64::from(u16::from_le_bytes(slot)) * 8
                    } else {
                        let first_slot = raw_slot(scan_idx + 1).unwrap_or([0, 0]);
                        let second_slot = raw_slot(scan_idx + 2).unwrap_or([0, 0]);
                        u64::from(u32::from_le_bytes([
                            first_slot[0],
                            first_slot[1],
                            second_slot[0],
                            second_slot[1],
                        ]))
                    };
                    entry_rsp = entry_rsp.saturating_add(size);
                    scan_idx += if code_entry.op_info == 0 { 2 } else { 3 };
                }
                uwop::PUSH_NONVOL => {
                    entry_rsp = entry_rsp.saturating_add(8);
                    scan_idx += 1;
                }
                uwop::PUSH_MACHFRAME => {
                    entry_rsp =
                        entry_rsp.saturating_add(if code_entry.op_info == 0 { 24 } else { 32 });
                    scan_idx += 1;
                }
                _ => {
                    scan_idx += 1;
                }
            }
        }
    }
    let fp_rsp = if fp_reg != 0 {
        ctx.gpr[fp_reg].saturating_sub(u64::from(info.frame_offset) * 16)
    } else {
        entry_rsp
    };

    let mut rsp = ctx.rsp;

    // Process codes in forward order (stored in reverse prologue order;
    // we process them backwards which undoes the prologue correctly).
    let mut code_idx = 0;
    while code_idx < codes.len() {
        let code = &codes[code_idx];
        match code.unwind_op {
            uwop::PUSH_NONVOL => {
                let register_index = usize::from(code.op_info);
                let mut val_buf = [0_u8; 8];
                read_mem(rsp, &mut val_buf)?;
                ctx.gpr[register_index] = u64::from_le_bytes(val_buf);
                rsp = rsp.saturating_add(8);
                code_idx += 1;
            }
            uwop::ALLOC_LARGE => {
                let size: u64 = if code.op_info == 0 {
                    // Next raw slot is a 16-bit scaled value.
                    let slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                    u64::from(u16::from_le_bytes(slot)) * 8
                } else {
                    // Next two raw slots form a 32-bit value.
                    let first_slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                    let second_slot = raw_slot(code_idx + 2).unwrap_or([0, 0]);
                    u64::from(u32::from_le_bytes([
                        first_slot[0],
                        first_slot[1],
                        second_slot[0],
                        second_slot[1],
                    ]))
                };
                rsp = rsp.saturating_add(size);
                code_idx += if code.op_info == 0 { 2 } else { 3 };
            }
            uwop::ALLOC_SMALL => {
                let size = u64::from(code.op_info) * 8 + 8;
                rsp = rsp.saturating_add(size);
                code_idx += 1;
            }
            uwop::SET_FPREG => {
                code_idx += 1;
            }
            uwop::SAVE_NONVOL => {
                let register_index = usize::from(code.op_info);
                let slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                let offset = u64::from(u16::from_le_bytes(slot)) * 8;
                let va = fp_rsp.saturating_add(offset);
                let mut val_buf = [0_u8; 8];
                read_mem(va, &mut val_buf)?;
                ctx.gpr[register_index] = u64::from_le_bytes(val_buf);
                code_idx += 2;
            }
            uwop::SAVE_NONVOL_FAR => {
                let register_index = usize::from(code.op_info);
                let first_slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                let second_slot = raw_slot(code_idx + 2).unwrap_or([0, 0]);
                let offset = u64::from(u32::from_le_bytes([
                    first_slot[0],
                    first_slot[1],
                    second_slot[0],
                    second_slot[1],
                ]));
                let va = fp_rsp.saturating_add(offset);
                let mut val_buf = [0_u8; 8];
                read_mem(va, &mut val_buf)?;
                ctx.gpr[register_index] = u64::from_le_bytes(val_buf);
                code_idx += 3;
            }
            uwop::SAVE_XMM128 => {
                let register_index = usize::from(code.op_info);
                let slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                let offset = u64::from(u16::from_le_bytes(slot)) * 16;
                let va = fp_rsp.saturating_add(offset);
                let mut val_buf = [0_u8; 16];
                read_mem(va, &mut val_buf)?;
                ctx.xmm[register_index] = u128::from_le_bytes(val_buf);
                code_idx += 2;
            }
            uwop::SAVE_XMM128_FAR => {
                let register_index = usize::from(code.op_info);
                let first_slot = raw_slot(code_idx + 1).unwrap_or([0, 0]);
                let second_slot = raw_slot(code_idx + 2).unwrap_or([0, 0]);
                let offset = u64::from(u32::from_le_bytes([
                    first_slot[0],
                    first_slot[1],
                    second_slot[0],
                    second_slot[1],
                ]));
                let va = fp_rsp.saturating_add(offset);
                let mut val_buf = [0_u8; 16];
                read_mem(va, &mut val_buf)?;
                ctx.xmm[register_index] = u128::from_le_bytes(val_buf);
                code_idx += 3;
            }
            uwop::PUSH_MACHFRAME => {
                let extra = if code.op_info == 0 { 24 } else { 32 };
                rsp = rsp.saturating_add(extra);
                code_idx += 1;
            }
            _ => {
                code_idx += 1;
            }
        }
    }

    // Pop return address.
    let mut rip_buf = [0_u8; 8];
    read_mem(rsp, &mut rip_buf)?;
    ctx.rip = u64::from_le_bytes(rip_buf);
    rsp = rsp.saturating_add(8);
    ctx.rsp = rsp;

    // Data after the padded codes: for EHANDLER/UHANDLER it is handler_rva
    // (4 bytes) + handler_data (4 bytes). CHAININFO never reaches here (it
    // returned above), so this data is always handler info.
    let handler_flags = UnwindInfo::FLAG_EHANDLER | UnwindInfo::FLAG_UHANDLER;
    if info.flags & handler_flags != 0 {
        let mut h_buf = [0_u8; 8];
        read_mem(data_off, &mut h_buf)?;
        let hrva = u32::from_le_bytes([h_buf[0], h_buf[1], h_buf[2], h_buf[3]]);
        // Full language-data DWORD (MSVC: FuncInfo RVA; Mingw: first LSDA dword).
        let hdata = u32::from_le_bytes([h_buf[4], h_buf[5], h_buf[6], h_buf[7]]);
        // ExceptionData starts immediately after the personality RVA.
        let exception_data_va = data_off.saturating_add(4);
        Ok(UnwindResult {
            ctx,
            handler_rva: Some(hrva),
            handler_data: Some(hdata),
            exception_data_va: Some(exception_data_va),
        })
    } else {
        Ok(UnwindResult {
            ctx,
            handler_rva: None,
            handler_data: None,
            exception_data_va: None,
        })
    }
}

// ── LSDA helpers ───────────────────────────────────────────────────────

fn read_uleb128(read_mem: &mut MemRead<'_>, cursor: &mut u64) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let mut raw_byte = [0u8; 1];
        read_mem(*cursor, &mut raw_byte).ok()?;
        *cursor = cursor.saturating_add(1);
        value |= u64::from(raw_byte[0] & 0x7f) << shift;
        if raw_byte[0] & 0x80 == 0 {
            return Some(value);
        }
        shift = shift.saturating_add(7);
        if shift > 56 {
            return None;
        }
    }
}

fn read_sleb128(read_mem: &mut MemRead<'_>, cursor: &mut u64) -> Option<i64> {
    let mut value = 0i64;
    let mut shift = 0u32;
    let mut b = [0u8; 1];
    loop {
        read_mem(*cursor, &mut b).ok()?;
        *cursor = cursor.saturating_add(1);
        value |= i64::from(b[0] & 0x7f) << shift;
        shift = shift.saturating_add(7);
        if b[0] & 0x80 == 0 {
            if shift < 64 && (b[0] & 0x40) != 0 {
                value |= -1i64 << shift;
            }
            return Some(value);
        }
        if shift > 56 {
            return None;
        }
    }
}

/// Size in bytes of a fixed-width DWARF EH format nibble, or `None` for LEB/omit/unknown.
fn dw_format_size(format: u8) -> Option<u64> {
    match format {
        dw_eh_pe::ABSPTR | dw_eh_pe::UDATA8 | dw_eh_pe::SDATA8 => Some(8),
        dw_eh_pe::UDATA2 | dw_eh_pe::SDATA2 => Some(2),
        dw_eh_pe::UDATA4 | dw_eh_pe::SDATA4 => Some(4),
        _ => None,
    }
}

fn is_signed_format(format: u8) -> bool {
    matches!(
        format,
        dw_eh_pe::SLEB128 | dw_eh_pe::SDATA2 | dw_eh_pe::SDATA4 | dw_eh_pe::SDATA8
    )
}

/// Read an encoded pointer value; advances `cursor`. Returns the raw numeric
/// value before application of pcrel/datarel/indirect (those need the value's
/// storage address and bases).
fn read_encoded_value(
    read_mem: &mut MemRead<'_>,
    cursor: &mut u64,
    encoding: u8,
) -> Option<(u64, u64)> {
    // Returns (raw_value_as_u64, value_storage_va)
    if encoding == dw_eh_pe::OMIT {
        return Some((0, *cursor));
    }
    let format = encoding & 0x0f;
    let storage = *cursor;
    let encoded = match format {
        dw_eh_pe::ULEB128 => read_uleb128(read_mem, cursor)?,
        dw_eh_pe::SLEB128 => read_sleb128(read_mem, cursor)? as u64,
        f => {
            let format_size = dw_format_size(f)?;
            let mut scratch = [0u8; 8];
            read_mem(*cursor, &mut scratch[..format_size as usize]).ok()?;
            *cursor = cursor.saturating_add(format_size);
            let mut value = 0u64;
            for (i, &byte) in scratch.iter().take(format_size as usize).enumerate() {
                value |= u64::from(byte) << (i * 8);
            }
            // A 64-bit signed value is already sign-extended across the whole
            // register, and masking it would shift by 64.
            if is_signed_format(f) && format_size < 8 {
                let bits = format_size * 8;
                let sign = 1u64 << (bits - 1);
                if value & sign != 0 {
                    value |= !((1u64 << bits) - 1);
                }
            }
            value
        }
    };
    Some((encoded, storage))
}

/// Apply DW_EH_PE application + optional indirect to a raw encoded value.
fn apply_encoding(
    read_mem: &mut MemRead<'_>,
    encoding: u8,
    encoded: u64,
    storage_va: u64,
    image_base: u64,
    func_start: u64,
    data_base: u64,
) -> Option<u64> {
    if encoding == dw_eh_pe::OMIT {
        return Some(0);
    }
    // Zero raw value → null pointer (Itanium type-table catch-all, omit reloc).
    if encoded == 0 {
        return Some(0);
    }
    let application = encoding & 0x70;
    let mut addr = match application {
        0x00 => encoded, // absptr / absolute
        dw_eh_pe::PCREL => storage_va.wrapping_add(encoded),
        dw_eh_pe::TEXTREL => image_base.wrapping_add(encoded),
        dw_eh_pe::DATAREL => data_base.wrapping_add(encoded),
        dw_eh_pe::FUNCREL => func_start.wrapping_add(encoded),
        dw_eh_pe::ALIGNED => encoded, // rare; treat as absolute
        _ => encoded,
    };
    if encoding & dw_eh_pe::INDIRECT != 0 && addr != 0 {
        let mut scratch = [0u8; 8];
        read_mem(addr, &mut scratch).ok()?;
        addr = u64::from_le_bytes(scratch);
    }
    Some(addr)
}

/// Parsed Itanium LSDA header, shared by the catch and cleanup searches.
struct LsdaHeader {
    /// Resolved LPStart (`func_start` when the encoding omits it or yields 0).
    lp_base: u64,
    /// TType encoding byte.
    ttype_enc: u8,
    /// Type-table base (0 when the TType encoding is omitted).
    ttype_base: u64,
    /// Call-site table entry encoding byte.
    cs_enc: u8,
    /// First VA of the call-site records (right after the header).
    cs_start: u64,
    /// Exclusive end VA of the call-site table (the action table starts here).
    cs_end: u64,
}

/// Parse an Itanium LSDA header at `lsda_va`: LPStart, TType, call-site
/// encoding and table length.
///
/// Returns `None` when the header cannot be read or the call-site table is
/// empty.
fn parse_lsda_header(
    read_mem: &mut MemRead<'_>,
    lsda_va: u64,
    image_base: u64,
    func_start: u64,
) -> Option<LsdaHeader> {
    let mut cursor = lsda_va;

    // LPStart encoding + value
    let mut raw_byte = [0u8; 1];
    read_mem(cursor, &mut raw_byte).ok()?;
    cursor = cursor.saturating_add(1);
    let lp_enc = raw_byte[0];
    let mut lp_base = func_start;
    if lp_enc != dw_eh_pe::OMIT {
        let (encoded, storage) = read_encoded_value(read_mem, &mut cursor, lp_enc)?;
        lp_base = apply_encoding(
            read_mem, lp_enc, encoded, storage, image_base, func_start, image_base,
        )?;
        if lp_base == 0 {
            lp_base = func_start;
        }
    }

    // TType encoding + base offset (ULEB128 from after the ULEB itself)
    read_mem(cursor, &mut raw_byte).ok()?;
    cursor = cursor.saturating_add(1);
    let ttype_enc = raw_byte[0];
    let mut ttype_base = 0u64;
    if ttype_enc != dw_eh_pe::OMIT {
        let off = read_uleb128(read_mem, &mut cursor)?;
        ttype_base = cursor.saturating_add(off);
    }

    // Call-site encoding + table length
    read_mem(cursor, &mut raw_byte).ok()?;
    cursor = cursor.saturating_add(1);
    let cs_enc = raw_byte[0];
    let cs_len = read_uleb128(read_mem, &mut cursor)?;
    if cs_len == 0 {
        return None;
    }
    Some(LsdaHeader {
        lp_base,
        ttype_enc,
        ttype_base,
        cs_enc,
        cs_start: cursor,
        cs_end: cursor.saturating_add(cs_len),
    })
}

/// Read one call-site record: `(start, length, landing_pad_raw, action_index)`.
///
/// The first three fields use the table's own encoding; the action index is
/// always ULEB128 in the Itanium LSDA.
fn read_call_site(
    read_mem: &mut MemRead<'_>,
    format: u8,
    cursor: &mut u64,
) -> Option<(u64, u64, u64, u64)> {
    if format == dw_eh_pe::ULEB128 {
        return Some((
            read_uleb128(read_mem, cursor)?,
            read_uleb128(read_mem, cursor)?,
            read_uleb128(read_mem, cursor)?,
            read_uleb128(read_mem, cursor)?,
        ));
    }
    // Validate fixed-width format before reading four fields.
    let _sz = dw_format_size(format)?;
    let mut raw_at = |c: &mut u64| -> Option<u64> {
        let (encoded, _) = read_encoded_value(read_mem, c, format)?;
        Some(encoded)
    };
    let start = raw_at(cursor)?;
    let len = raw_at(cursor)?;
    let landing_raw = raw_at(cursor)?;
    // action_index is always ULEB128 in the Itanium LSDA.
    Some((start, len, landing_raw, read_uleb128(read_mem, cursor)?))
}

/// Extended LSDA match with optional thrown-typeinfo filtering and switch value.
pub fn find_landing_pad_ex(
    read_mem: &mut MemRead<'_>,
    lsda_va: u64,
    image_base: u64,
    func_start: u64,
    control_pc: u64,
    thrown_typeinfo: Option<u64>,
) -> Option<LandingPadMatch> {
    let header = parse_lsda_header(read_mem, lsda_va, image_base, func_start)?;
    let LsdaHeader {
        lp_base,
        ttype_enc,
        ttype_base,
        cs_enc,
        cs_start,
        cs_end,
    } = header;
    let action_table = cs_end;

    // IP-1: exception PC for a CALL is typically the return address (one past
    // the call). GCC call-site ranges cover the call insn only, so match IP-1.
    let match_pc = control_pc.saturating_sub(1);
    let pcs = [match_pc, control_pc];

    let format = cs_enc & 0x0f;
    let is_absolute = format == dw_eh_pe::ABSPTR;
    let mut cursor = cs_start;

    while cursor < cs_end {
        let (cs_s, cs_len_v, lp_raw, aidx) = read_call_site(read_mem, format, &mut cursor)?;

        if lp_raw == 0 {
            continue;
        }

        let (rstart, rend) = if is_absolute {
            (cs_s, cs_s.saturating_add(cs_len_v))
        } else {
            (
                lp_base.saturating_add(cs_s),
                lp_base.saturating_add(cs_s).saturating_add(cs_len_v),
            )
        };

        let covers = pcs.iter().any(|&p| p >= rstart && p < rend);
        if !covers {
            continue;
        }

        let landing_va = if is_absolute {
            lp_raw
        } else {
            lp_base.saturating_add(lp_raw)
        };
        if landing_va == 0 {
            continue;
        }

        // action_index == 0 with a landing pad is a **cleanup-only** site
        // (run dtors, then `_Unwind_Resume`). Never treat as a catch during search.
        if aidx == 0 {
            continue;
        }
        // No type table: cannot match typed/catch-all handlers reliably.
        if ttype_enc == dw_eh_pe::OMIT {
            continue;
        }

        // Walk action records (1-based byte offset into action table).
        if let Some(sw) = match_action(
            read_mem,
            action_table,
            aidx,
            ttype_base,
            ttype_enc,
            image_base,
            func_start,
            thrown_typeinfo,
        ) {
            return Some(LandingPadMatch {
                landing_pad: landing_va,
                action_index: aidx,
                switch_value: sw,
            });
        }
        // Typed mismatch / cleanup-only action chain: keep searching.
    }
    None
}

/// Find a cleanup-only landing pad for `control_pc` (phase-2 intermediate frames).
///
/// Call-site with `landing_pad != 0` and `action_index == 0`, or an action chain
/// that has no catch (cleanup filters only).
pub fn find_cleanup_landing_pad(
    read_mem: &mut MemRead<'_>,
    lsda_va: u64,
    image_base: u64,
    func_start: u64,
    control_pc: u64,
) -> Option<LandingPadMatch> {
    let header = parse_lsda_header(read_mem, lsda_va, image_base, func_start)?;
    let LsdaHeader {
        lp_base,
        cs_enc,
        cs_start,
        cs_end,
        ..
    } = header;
    let match_pc = control_pc.saturating_sub(1);
    let pcs = [match_pc, control_pc];
    let format = cs_enc & 0x0f;
    let is_absolute = format == dw_eh_pe::ABSPTR;

    let mut cursor = cs_start;
    while cursor < cs_end {
        let (cs_s, cs_len_v, lp_raw, aidx) = read_call_site(read_mem, format, &mut cursor)?;
        if lp_raw == 0 || aidx != 0 {
            // Only pure cleanups (action 0). Catch sites are handled in search.
            continue;
        }
        let (rstart, rend) = if is_absolute {
            (cs_s, cs_s.saturating_add(cs_len_v))
        } else {
            (
                lp_base.saturating_add(cs_s),
                lp_base.saturating_add(cs_s).saturating_add(cs_len_v),
            )
        };
        if !pcs.iter().any(|&p| p >= rstart && p < rend) {
            continue;
        }
        let landing_va = if is_absolute {
            lp_raw
        } else {
            lp_base.saturating_add(lp_raw)
        };
        if landing_va != 0 {
            return Some(LandingPadMatch {
                landing_pad: landing_va,
                action_index: 0,
                switch_value: 0,
            });
        }
    }
    None
}

/// Walk LSDA action records starting at 1-based `action_index`.
///
/// Two-pass (matches libstdc++ personality preference):
/// 1. Prefer a **typed** catch whose typeinfo equals the thrown type
/// 2. Otherwise accept catch-all (`filter == 0` or null typeinfo entry)
///
/// Returns the handler switch value for RDX (`filter` for typed, `0` for `...`).
// Wide signature: one LSDA action match needs the whole unwind-table context.
#[allow(clippy::too_many_arguments)]
fn match_action(
    read_mem: &mut MemRead<'_>,
    action_table: u64,
    action_index: u64,
    ttype_base: u64,
    ttype_enc: u8,
    image_base: u64,
    func_start: u64,
    thrown_typeinfo: Option<u64>,
) -> Option<i64> {
    if action_index == 0 {
        return None; // cleanup-only; not a catch
    }
    let mut catch_all: Option<i64> = None;
    let mut idx = action_index;
    for _ in 0..32 {
        let record_va = action_table.saturating_add(idx.saturating_sub(1));
        let mut cursor = record_va;
        let filter = read_sleb128(read_mem, &mut cursor)?;
        let next = read_sleb128(read_mem, &mut cursor)?;

        if filter == 0 {
            // Catch-all (`...`). Remember; typed matches win if present later.
            if catch_all.is_none() {
                catch_all = Some(0);
            }
        } else if filter > 0 {
            let slot_ti = resolve_ttype(
                read_mem,
                ttype_base,
                ttype_enc,
                filter as u64,
                image_base,
                func_start,
            );
            match slot_ti {
                Some(0) => {
                    // Null typeinfo entry → catch-all under a non-zero filter.
                    if catch_all.is_none() {
                        catch_all = Some(filter);
                    }
                }
                Some(entry) => {
                    let matched = match thrown_typeinfo {
                        None => true,
                        Some(ti) => entry == ti,
                    };
                    if matched {
                        return Some(filter);
                    }
                }
                None => {}
            }
        }
        // filter < 0: cleanup / exception-spec — skip for catch selection.
        if next == 0 {
            break;
        }
        // `next` is a signed byte displacement from the start of the next field.
        let mut scan_cursor = record_va;
        let _f = read_sleb128(read_mem, &mut scan_cursor)?;
        let disp_field = scan_cursor;
        let next_i = (disp_field as i64).saturating_add(next);
        if next_i <= 0 {
            break;
        }
        let next_va = next_i as u64;
        if next_va < action_table {
            break;
        }
        idx = next_va.saturating_sub(action_table).saturating_add(1);
    }
    catch_all
}

/// Resolve a 1-based type-table index to a typeinfo pointer VA.
fn resolve_ttype(
    read_mem: &mut MemRead<'_>,
    ttype_base: u64,
    ttype_enc: u8,
    index: u64,
    image_base: u64,
    func_start: u64,
) -> Option<u64> {
    if index == 0 || ttype_enc == dw_eh_pe::OMIT {
        return None;
    }
    let format = ttype_enc & 0x0f;
    let entry_size = match format {
        dw_eh_pe::ULEB128 | dw_eh_pe::SLEB128 => return None, // variable — uncommon for ttype
        f => dw_format_size(f).unwrap_or(0),
    };
    if entry_size == 0 {
        return None;
    }
    // Type table grows downward from ttype_base; entry N is at base - N*size.
    let slot = ttype_base.saturating_sub(index.saturating_mul(entry_size));
    let mut cursor = slot;
    let (encoded, storage) = read_encoded_value(read_mem, &mut cursor, ttype_enc & 0x0f)?;
    // Re-apply with full encoding (pcrel/indirect use storage = slot).
    apply_encoding(
        read_mem, ttype_enc, encoded, storage, image_base, func_start,
        image_base, // datarel base ≈ image base on PE
    )
}

/// Unwind a leaf function (no unwind info).  Simply pops the return address.
fn unwind_leaf(
    read_mem: &mut MemRead<'_>,
    mut ctx: UnwindContext,
) -> Result<UnwindResult, ReadError> {
    let mut rip_buf = [0_u8; 8];
    read_mem(ctx.rsp, &mut rip_buf)?;
    ctx.rip = u64::from_le_bytes(rip_buf);
    ctx.rsp = ctx.rsp.saturating_add(8);
    Ok(UnwindResult {
        ctx,
        handler_rva: None,
        handler_data: None,
        exception_data_va: None,
    })
}
