//! Host-side MSVC C++ EH tables (FuncInfo / try-block map / ThrowInfo).
//!
//! Layouts follow the publicly documented MSVC x64 exception model used by
//! `_CxxThrowException` / `__CxxFrameHandler*` (magic `0x1993052x`). Clean-room:
//! PE/COFF language data + widely documented structure field orders — no
//! third-party OS source.

use crate::exception::MemRead;

/// `FuncInfo.magicNumber` values used by MSVC C++ EH.
pub const FUNCINFO_MAGIC_V1: u32 = 0x1993_0520;
pub const FUNCINFO_MAGIC_V2: u32 = 0x1993_0521;
pub const FUNCINFO_MAGIC_V3: u32 = 0x1993_0522;

/// Catch-all adjective / null type descriptor: any thrown type matches.
const HT_CATCH_ALL_TYPE: u32 = 0;

/// `HandlerType.adjectives` bits (public MSVC EH docs).
pub const HT_IS_CONST: u32 = 0x01;
pub const HT_IS_REFERENCE: u32 = 0x08;
pub const HT_IS_STD_DOT_DOT: u32 = 0x40;

/// x64 `HandlerType` size: adjectives, type RVA, dispCatchObj, handler RVA, dispFrame.
const HANDLER_TYPE_SIZE: u64 = 20;

/// Minimal view of MSVC `FuncInfo` (first fields common to v1–v3).
#[derive(Debug, Clone, Copy)]
pub struct FuncInfoHeader {
    pub magic: u32,
    pub max_state: i32,
    pub unwind_map_rva: u32,
    pub n_try_blocks: u32,
    pub try_block_map_rva: u32,
    pub n_ip_map: u32,
    pub ip_to_state_map_rva: u32,
}

/// One try / catch region.
#[derive(Debug, Clone, Copy)]
pub struct TryBlockMapEntry {
    pub try_low: i32,
    pub try_high: i32,
    pub catch_high: i32,
    pub n_catches: i32,
    pub handler_array_rva: u32,
}

/// One catch handler descriptor (`HandlerType`, x64 relative form).
#[derive(Debug, Clone, Copy)]
pub struct HandlerType {
    pub adjectives: u32,
    /// RVA of `TypeDescriptor`, or 0 for catch-all (`...`).
    pub type_rva: u32,
    /// Byte displacement of the catch object from the establisher frame.
    pub disp_catch_obj: i32,
    /// RVA of the catch handler code.
    pub handler_rva: u32,
    /// Nested-frame displacement (x64); 0 when unused.
    pub disp_frame: i32,
}

/// Unwind-map entry: transition + optional destructor action.
#[derive(Debug, Clone, Copy)]
pub struct UnwindMapEntry {
    pub to_state: i32,
    /// RVA of destructor / cleanup function, or 0.
    pub action_rva: u32,
}

/// Result of a successful MSVC catch match.
#[derive(Debug, Clone, Copy)]
pub struct MsvcCatch {
    pub landing_pad: u64,
    pub disp_catch_obj: i32,
    pub adjectives: u32,
    pub type_rva: u32,
    /// Nested frame displacement from establisher (x64 `HandlerType.dispFrame`).
    pub disp_frame: i32,
    /// State at the throw site inside this function (for later dtor walk).
    pub state: i32,
    /// `tryLow` of the matched try block — UnwindMap target before entering catch.
    pub try_low: i32,
    pub func_info: FuncInfoHeader,
}

fn read_u32(read_mem: &mut MemRead<'_>, va: u64) -> Option<u32> {
    let mut bytes = [0u8; 4];
    read_mem(va, &mut bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_i32(read_mem: &mut MemRead<'_>, va: u64) -> Option<i32> {
    read_u32(read_mem, va).map(|u| i32::from_le_bytes(u.to_le_bytes()))
}

/// Parse `FuncInfo` header at guest VA. Returns `None` if magic unknown.
pub fn parse_func_info(read_mem: &mut MemRead<'_>, va: u64) -> Option<FuncInfoHeader> {
    let magic = read_u32(read_mem, va)?;
    if magic != FUNCINFO_MAGIC_V1 && magic != FUNCINFO_MAGIC_V2 && magic != FUNCINFO_MAGIC_V3 {
        return None;
    }
    Some(FuncInfoHeader {
        magic,
        max_state: read_i32(read_mem, va + 4)?,
        unwind_map_rva: read_u32(read_mem, va + 8)?,
        n_try_blocks: read_u32(read_mem, va + 12)?,
        try_block_map_rva: read_u32(read_mem, va + 16)?,
        n_ip_map: read_u32(read_mem, va + 20)?,
        ip_to_state_map_rva: read_u32(read_mem, va + 24)?,
    })
}

/// Exact IP-to-state lookup: last map entry with `Ip <= control_pc` RVA.
///
/// Returns `None` only when the table cannot be read. When the PC is before
/// the first entry, returns `-1` (no EH state). Empty map → `None` (caller
/// must not invent a state).
pub fn state_for_ip(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    info: &FuncInfoHeader,
    control_pc: u64,
) -> Option<i32> {
    if info.n_ip_map == 0 || info.ip_to_state_map_rva == 0 {
        return None;
    }
    let map_va = image_base.saturating_add(u64::from(info.ip_to_state_map_rva));
    let pc_rva = control_pc.saturating_sub(image_base) as u32;
    // Entries sorted by Ip; each is 8 bytes: Ip (u32 RVA) + State (i32).
    let mut best_state: Option<i32> = None;
    for i in 0..info.n_ip_map {
        let entry_va = map_va.saturating_add(u64::from(i) * 8);
        let ip = read_u32(read_mem, entry_va)?;
        let state = read_i32(read_mem, entry_va + 4)?;
        if pc_rva >= ip {
            best_state = Some(state);
        } else {
            break;
        }
    }
    // PC before first entry → state -1 (outside any try).
    Some(best_state.unwrap_or(-1))
}

fn read_try_block(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    info: &FuncInfoHeader,
    index: u32,
) -> Option<TryBlockMapEntry> {
    let base = image_base.saturating_add(u64::from(info.try_block_map_rva));
    let entry_va = base.saturating_add(u64::from(index) * 20);
    Some(TryBlockMapEntry {
        try_low: read_i32(read_mem, entry_va)?,
        try_high: read_i32(read_mem, entry_va + 4)?,
        catch_high: read_i32(read_mem, entry_va + 8)?,
        n_catches: read_i32(read_mem, entry_va + 12)?,
        handler_array_rva: read_u32(read_mem, entry_va + 16)?,
    })
}

fn read_handler_type(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    array_rva: u32,
    index: i32,
) -> Option<HandlerType> {
    if index < 0 {
        return None;
    }
    let base = image_base.saturating_add(u64::from(array_rva));
    // x64 MSVC EH: 20-byte HandlerType (includes dispFrame).
    let entry_va = base.saturating_add(u64::from(index as u32).saturating_mul(HANDLER_TYPE_SIZE));
    let handler_rva = read_u32(read_mem, entry_va + 12)?;
    // Reject obvious non-RVA garbage (HRESULT-like high bits, null).
    if handler_rva == 0 || handler_rva >= 0x8000_0000 {
        return None;
    }
    Some(HandlerType {
        adjectives: read_u32(read_mem, entry_va)?,
        type_rva: read_u32(read_mem, entry_va + 4)?,
        disp_catch_obj: read_i32(read_mem, entry_va + 8)?,
        handler_rva,
        disp_frame: read_i32(read_mem, entry_va + 16).unwrap_or(0),
    })
}

/// Collect TypeDescriptor RVAs from `ThrowInfo.pCatchableTypeArray`.
///
/// `ThrowInfo` (x64, image-relative): attributes, pmfnUnwind, pForwardCompat,
/// pCatchableTypeArray — four dwords. Each CatchableType starts with
/// properties + type RVA.
pub fn throw_catchable_type_rvas(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    throw_info_va: u64,
) -> Option<Vec<u32>> {
    if throw_info_va == 0 {
        return None;
    }
    // pCatchableTypeArray at +12
    let cta_rva = read_u32(read_mem, throw_info_va.saturating_add(12))?;
    if cta_rva == 0 {
        return None;
    }
    let cta_va = image_base.saturating_add(u64::from(cta_rva));
    let count = read_i32(read_mem, cta_va)?;
    if count <= 0 || count > 64 {
        return None;
    }
    let mut type_rvas = Vec::with_capacity(count as usize);
    for i in 0..count {
        let ct_rva = read_u32(
            read_mem,
            cta_va
                .saturating_add(4)
                .saturating_add(u64::from(i as u32) * 4),
        )?;
        if ct_rva == 0 {
            continue;
        }
        let ct_va = image_base.saturating_add(u64::from(ct_rva));
        // CatchableType.pType at +4
        let type_rva = read_u32(read_mem, ct_va.saturating_add(4))?;
        if type_rva != 0 {
            type_rvas.push(type_rva);
        }
    }
    if type_rvas.is_empty() {
        None
    } else {
        Some(type_rvas)
    }
}

/// Optional size of the primary catchable type (for by-value copy).
pub fn throw_object_size(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    throw_info_va: u64,
) -> Option<u32> {
    if throw_info_va == 0 {
        return None;
    }
    let cta_rva = read_u32(read_mem, throw_info_va.saturating_add(12))?;
    if cta_rva == 0 {
        return None;
    }
    let cta_va = image_base.saturating_add(u64::from(cta_rva));
    let count = read_i32(read_mem, cta_va)?;
    if count <= 0 {
        return None;
    }
    let ct_rva = read_u32(read_mem, cta_va.saturating_add(4))?;
    if ct_rva == 0 {
        return None;
    }
    let ct_va = image_base.saturating_add(u64::from(ct_rva));
    // size at +20 (after props, pType, thisDisplacement[3])
    read_u32(read_mem, ct_va.saturating_add(20))
}

fn handler_matches(handler: &HandlerType, thrown_types: Option<&[u32]>) -> bool {
    if handler.type_rva == HT_CATCH_ALL_TYPE || (handler.adjectives & HT_IS_STD_DOT_DOT) != 0 {
        return true;
    }
    match thrown_types {
        Some(types) => types.contains(&handler.type_rva),
        // No ThrowInfo: only catch-all is safe (never guess a typed handler).
        None => false,
    }
}

/// Build the successful-match record from a matched `HandlerType`.
fn msvc_catch_from(
    image_base: u64,
    handler: HandlerType,
    state: i32,
    try_low: i32,
    func_info: FuncInfoHeader,
) -> MsvcCatch {
    MsvcCatch {
        landing_pad: image_base.saturating_add(u64::from(handler.handler_rva)),
        disp_catch_obj: handler.disp_catch_obj,
        adjectives: handler.adjectives,
        type_rva: handler.type_rva,
        disp_frame: handler.disp_frame,
        state,
        try_low,
        func_info,
    }
}

/// Search `FuncInfo` for a catch covering `control_pc`.
///
/// Matching policy:
/// 1. Resolve **exact** EH state from IP map when present; if map missing, only
///    consider catch-all handlers (no invented state).
/// 2. For each try block whose `[tryLow, tryHigh]` covers the state, scan handlers
///    in order: first exact type match (via ThrowInfo CatchableType RVAs), else
///    catch-all (`type_rva == 0` / `HT_IsStdDotDot`).
/// 3. Never accept an arbitrary typed handler without a type match.
pub fn find_msvc_catch(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    func_info_va: u64,
    control_pc: u64,
    throw_info_va: u64,
) -> Option<MsvcCatch> {
    let info = parse_func_info(read_mem, func_info_va)?;
    if info.n_try_blocks == 0 || info.try_block_map_rva == 0 {
        return None;
    }

    let Some(state) = state_for_ip(read_mem, image_base, &info, control_pc) else {
        // No IP map: only catch-all in any try (rare for MSVC x64).
        return find_catch_all_any_try(read_mem, image_base, &info, -1);
    };

    let thrown_types = throw_catchable_type_rvas(read_mem, image_base, throw_info_va);

    // Two-pass over handlers in state-covered tries: typed match, then catch-all.
    let mut catch_all: Option<MsvcCatch> = None;

    for throw_info_va in 0..info.n_try_blocks {
        let try_block_va = read_try_block(read_mem, image_base, &info, throw_info_va)?;
        if state < try_block_va.try_low || state > try_block_va.try_high {
            continue;
        }
        if try_block_va.n_catches <= 0 || try_block_va.handler_array_rva == 0 {
            continue;
        }
        for hi in 0..try_block_va.n_catches {
            let handler_va =
                read_handler_type(read_mem, image_base, try_block_va.handler_array_rva, hi)?;
            if handler_va.handler_rva == 0 {
                continue;
            }
            let is_catch_all = handler_va.type_rva == HT_CATCH_ALL_TYPE
                || (handler_va.adjectives & HT_IS_STD_DOT_DOT) != 0;
            if !is_catch_all {
                if handler_matches(&handler_va, thrown_types.as_deref()) {
                    return Some(msvc_catch_from(
                        image_base,
                        handler_va,
                        state,
                        try_block_va.try_low,
                        info,
                    ));
                }
            } else if catch_all.is_none() {
                catch_all = Some(msvc_catch_from(
                    image_base,
                    handler_va,
                    state,
                    try_block_va.try_low,
                    info,
                ));
            }
        }
    }
    catch_all
}

fn find_catch_all_any_try(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    info: &FuncInfoHeader,
    state: i32,
) -> Option<MsvcCatch> {
    for throw_info_va in 0..info.n_try_blocks {
        let try_block_va = read_try_block(read_mem, image_base, info, throw_info_va)?;
        if try_block_va.n_catches <= 0 || try_block_va.handler_array_rva == 0 {
            continue;
        }
        for hi in 0..try_block_va.n_catches {
            let handler_va =
                read_handler_type(read_mem, image_base, try_block_va.handler_array_rva, hi)?;
            let is_catch_all = handler_va.type_rva == HT_CATCH_ALL_TYPE
                || (handler_va.adjectives & HT_IS_STD_DOT_DOT) != 0;
            if is_catch_all && handler_va.handler_rva != 0 {
                return Some(msvc_catch_from(
                    image_base,
                    handler_va,
                    state,
                    try_block_va.try_low,
                    *info,
                ));
            }
        }
    }
    None
}

/// Read one unwind-map entry for `state` (index into the map).
pub fn read_unwind_map_entry(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    unwind_map_rva: u32,
    state: i32,
) -> Option<UnwindMapEntry> {
    if state < 0 || unwind_map_rva == 0 {
        return None;
    }
    let base = image_base.saturating_add(u64::from(unwind_map_rva));
    let e = base.saturating_add(u64::from(state as u32) * 8);
    Some(UnwindMapEntry {
        to_state: read_i32(read_mem, e)?,
        action_rva: read_u32(read_mem, e + 4)?,
    })
}

/// Walk UnwindMap from `from_state` down toward `to_state` (exclusive of `to_state`
/// when `to_state >= -1`). Collects cleanup action RVAs in destruction order.
///
/// Does not execute actions — the dispatcher decides how to call guest code.
pub fn collect_unwind_actions(
    read_mem: &mut MemRead<'_>,
    image_base: u64,
    unwind_map_rva: u32,
    max_state: i32,
    from_state: i32,
    to_state: i32,
) -> Vec<u32> {
    let mut actions = Vec::new();
    if unwind_map_rva == 0 || from_state < 0 {
        return actions;
    }
    let mut state = from_state;
    // Bound iterations to avoid cycles from corrupt tables.
    for _ in 0..64 {
        if state < 0 || state <= to_state {
            break;
        }
        if max_state > 0 && state >= max_state {
            break;
        }
        let Some(entry) = read_unwind_map_entry(read_mem, image_base, unwind_map_rva, state) else {
            break;
        };
        if entry.action_rva != 0 {
            actions.push(entry.action_rva);
        }
        if entry.to_state >= state {
            // Corrupt / non-progressing map.
            break;
        }
        state = entry.to_state;
    }
    actions
}

/// Compute the catch-object address for writing the exception pointer / value.
///
/// `establisher_frame` is the fixed stack frame base of the catching function
/// (RSP after prologue for typical frames). When `disp_frame` is a small positive
/// nested-frame offset that looks like a pointer slot, nested handling may read
/// an outer frame; for the common non-nested case `disp_frame` is a stack size
/// constant and is ignored (object is at `establisher + disp_catch_obj`).
pub fn catch_object_address(establisher_frame: u64, catch: &MsvcCatch) -> Option<u64> {
    if catch.disp_catch_obj == 0 {
        return None;
    }
    let disp = i64::from(catch.disp_catch_obj);
    let base = establisher_frame.cast_signed();
    let addr = base.saturating_add(disp);
    if addr <= 0 {
        return None;
    }
    Some(addr.cast_unsigned())
}

/// Whether the catch expects a pointer (reference / catch-all object slot)
/// rather than a by-value copy.
#[must_use]
pub fn catch_is_reference(adjectives: u32) -> bool {
    (adjectives & HT_IS_REFERENCE) != 0
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::unreadable_literal,
        clippy::unusual_byte_groupings
    )]

    use super::*;
    use crate::exception_helpers::MemSim;

    #[test]
    fn parse_func_info_magic() {
        let mut mem = MemSim::new();
        mem.map(0x1000, 64);
        mem.write_bytes(0x1000, &FUNCINFO_MAGIC_V3.to_le_bytes());
        mem.write_bytes(0x1004, &0i32.to_le_bytes());
        let mut reader = mem.reader();
        let header = parse_func_info(&mut reader, 0x1000).expect("header");
        assert_eq!(header.magic, FUNCINFO_MAGIC_V3);
    }

    #[test]
    fn find_catch_all_with_ip_map() {
        let mut mem = MemSim::new();
        let image = 0x14000_0000u64;
        let func_info_va = image + 0x2000;
        mem.map(func_info_va, 64);
        mem.write_bytes(func_info_va, &FUNCINFO_MAGIC_V3.to_le_bytes());
        mem.write_bytes(func_info_va + 4, &1i32.to_le_bytes()); // maxState
        mem.write_bytes(func_info_va + 8, &0u32.to_le_bytes()); // unwind map
        mem.write_bytes(func_info_va + 12, &1u32.to_le_bytes()); // nTryBlocks
        mem.write_bytes(func_info_va + 16, &0x2100u32.to_le_bytes()); // try map rva
        mem.write_bytes(func_info_va + 20, &2u32.to_le_bytes()); // nIPMap
        mem.write_bytes(func_info_va + 24, &0x2300u32.to_le_bytes()); // ip map rva

        // IP map: [0x1000 → -1], [0x1010 → 0]
        let ip_map_va = image + 0x2300;
        mem.map(ip_map_va, 32);
        mem.write_bytes(ip_map_va, &0x1000u32.to_le_bytes());
        mem.write_bytes(ip_map_va + 4, &(-1i32).to_le_bytes());
        mem.write_bytes(ip_map_va + 8, &0x1010u32.to_le_bytes());
        mem.write_bytes(ip_map_va + 12, &0i32.to_le_bytes());

        // TryBlockMap at image+0x2100: tryLow=0 tryHigh=0
        let try_block_va = image + 0x2100;
        mem.map(try_block_va, 32);
        mem.write_bytes(try_block_va, &0i32.to_le_bytes());
        mem.write_bytes(try_block_va + 4, &0i32.to_le_bytes());
        mem.write_bytes(try_block_va + 8, &1i32.to_le_bytes());
        mem.write_bytes(try_block_va + 12, &1i32.to_le_bytes());
        mem.write_bytes(try_block_va + 16, &0x2200u32.to_le_bytes());

        // HandlerType catch-all, 20-byte x64 layout
        let handler_va = image + 0x2200;
        mem.map(handler_va, 32);
        mem.write_bytes(handler_va, &HT_IS_STD_DOT_DOT.to_le_bytes());
        mem.write_bytes(handler_va + 4, &0u32.to_le_bytes());
        mem.write_bytes(handler_va + 8, &0i32.to_le_bytes());
        mem.write_bytes(handler_va + 12, &0x5000u32.to_le_bytes());
        mem.write_bytes(handler_va + 16, &0i32.to_le_bytes());

        let mut reader = mem.reader();
        // PC in try → state 0
        let catch_match =
            find_msvc_catch(&mut reader, image, func_info_va, image + 0x1010, 0).expect("catch");
        assert_eq!(catch_match.landing_pad, image + 0x5000);
        assert_eq!(catch_match.state, 0);

        // PC before try → state -1 → no catch
        let mut reader = mem.reader();
        assert!(find_msvc_catch(&mut reader, image, func_info_va, image + 0x1000, 0).is_none());
    }

    #[test]
    fn typed_match_prefers_correct_handler_not_first() {
        let mut mem = MemSim::new();
        let image = 0x14000_0000u64;
        let func_info_va = image + 0x2000;
        mem.map(func_info_va, 64);
        mem.write_bytes(func_info_va, &FUNCINFO_MAGIC_V1.to_le_bytes());
        mem.write_bytes(func_info_va + 4, &2i32.to_le_bytes());
        mem.write_bytes(func_info_va + 8, &0u32.to_le_bytes());
        mem.write_bytes(func_info_va + 12, &1u32.to_le_bytes());
        mem.write_bytes(func_info_va + 16, &0x2100u32.to_le_bytes());
        mem.write_bytes(func_info_va + 20, &1u32.to_le_bytes());
        mem.write_bytes(func_info_va + 24, &0x2300u32.to_le_bytes());

        let ip_map_va = image + 0x2300;
        mem.map(ip_map_va, 16);
        mem.write_bytes(ip_map_va, &0x1000u32.to_le_bytes());
        mem.write_bytes(ip_map_va + 4, &1i32.to_le_bytes());

        let try_block_va = image + 0x2100;
        mem.map(try_block_va, 32);
        mem.write_bytes(try_block_va, &1i32.to_le_bytes()); // tryLow
        mem.write_bytes(try_block_va + 4, &1i32.to_le_bytes()); // tryHigh
        mem.write_bytes(try_block_va + 8, &2i32.to_le_bytes());
        mem.write_bytes(try_block_va + 12, &2i32.to_le_bytes()); // nCatches
        mem.write_bytes(try_block_va + 16, &0x2200u32.to_le_bytes());

        // Two handlers: wrong type first, correct type second (dispCatch=48)
        let handler_va = image + 0x2200;
        mem.map(handler_va, 64);
        // h0 wrong
        mem.write_bytes(handler_va, &(HT_IS_CONST | HT_IS_REFERENCE).to_le_bytes());
        mem.write_bytes(handler_va + 4, &0xAAAAu32.to_le_bytes());
        mem.write_bytes(handler_va + 8, &0i32.to_le_bytes());
        mem.write_bytes(handler_va + 12, &0x5000u32.to_le_bytes());
        mem.write_bytes(handler_va + 16, &56i32.to_le_bytes());
        // h1 correct CSystemException-like
        mem.write_bytes(
            handler_va + 20,
            &(HT_IS_CONST | HT_IS_REFERENCE).to_le_bytes(),
        );
        mem.write_bytes(handler_va + 24, &0x1340_a8u32.to_le_bytes());
        mem.write_bytes(handler_va + 28, &48i32.to_le_bytes());
        mem.write_bytes(handler_va + 32, &0x5dba4u32.to_le_bytes());
        mem.write_bytes(handler_va + 36, &72i32.to_le_bytes());

        // ThrowInfo + CatchableTypeArray for type 0x1340a8
        let throw_info_va = image + 0x3000;
        mem.map(throw_info_va, 64);
        mem.write_bytes(throw_info_va, &0u32.to_le_bytes()); // attributes
        mem.write_bytes(throw_info_va + 4, &0u32.to_le_bytes());
        mem.write_bytes(throw_info_va + 8, &0u32.to_le_bytes());
        mem.write_bytes(throw_info_va + 12, &0x3100u32.to_le_bytes()); // CTA rva
        let catchable_array_va = image + 0x3100;
        mem.map(catchable_array_va, 32);
        mem.write_bytes(catchable_array_va, &1i32.to_le_bytes());
        mem.write_bytes(catchable_array_va + 4, &0x3200u32.to_le_bytes()); // CT rva
        let catchable_type_va = image + 0x3200;
        mem.map(catchable_type_va, 32);
        mem.write_bytes(catchable_type_va, &0u32.to_le_bytes()); // props
        mem.write_bytes(catchable_type_va + 4, &0x1340_a8u32.to_le_bytes()); // type
        mem.write_bytes(catchable_type_va + 20, &4u32.to_le_bytes()); // size

        let mut reader = mem.reader();
        let catch_match = find_msvc_catch(
            &mut reader,
            image,
            func_info_va,
            image + 0x1000,
            throw_info_va,
        )
        .expect("typed catch");
        assert_eq!(catch_match.landing_pad, image + 0x5dba4);
        assert_eq!(catch_match.disp_catch_obj, 48);
        assert_eq!(catch_match.type_rva, 0x1340_a8);
    }

    #[test]
    fn state_for_ip_exact() {
        let mut mem = MemSim::new();
        let image = 0x400000u64;
        let fi_hdr = FuncInfoHeader {
            magic: FUNCINFO_MAGIC_V1,
            max_state: 2,
            unwind_map_rva: 0,
            n_try_blocks: 0,
            try_block_map_rva: 0,
            n_ip_map: 4,
            ip_to_state_map_rva: 0x1000,
        };
        let map = image + 0x1000;
        mem.map(map, 64);
        // Real 7za-like map pattern
        let entries = [
            (0x14d08u32, -1i32),
            (0x14d21, 0),
            (0x14e2f, -1),
            (0x14e34, 0),
        ];
        for (i, (ip, st)) in entries.iter().enumerate() {
            let e = map + (i as u64) * 8;
            mem.write_bytes(e, &ip.to_le_bytes());
            mem.write_bytes(e + 4, &st.to_le_bytes());
        }
        let mut reader = mem.reader();
        assert_eq!(
            state_for_ip(&mut reader, image, &fi_hdr, image + 0x14d08),
            Some(-1)
        );
        assert_eq!(
            state_for_ip(&mut reader, image, &fi_hdr, image + 0x14d21),
            Some(0)
        );
        assert_eq!(
            state_for_ip(&mut reader, image, &fi_hdr, image + 0x14d30),
            Some(0)
        );
        assert_eq!(
            state_for_ip(&mut reader, image, &fi_hdr, image + 0x14e2f),
            Some(-1)
        );
        assert_eq!(
            state_for_ip(&mut reader, image, &fi_hdr, image + 0x14e40),
            Some(0)
        );
    }

    #[test]
    fn collect_unwind_actions_order() {
        let mut mem = MemSim::new();
        let image = 0x400000u64;
        let map = image + 0x2000;
        mem.map(map, 64);
        // state0 → -1 action 0
        mem.write_bytes(map, &(-1i32).to_le_bytes());
        mem.write_bytes(map + 4, &0u32.to_le_bytes());
        // state1 → 0 action 0x1000
        mem.write_bytes(map + 8, &0i32.to_le_bytes());
        mem.write_bytes(map + 12, &0x1000u32.to_le_bytes());
        // state2 → 1 action 0x2000
        mem.write_bytes(map + 16, &1i32.to_le_bytes());
        mem.write_bytes(map + 20, &0x2000u32.to_le_bytes());

        let mut reader = mem.reader();
        let acts = collect_unwind_actions(&mut reader, image, 0x2000, 3, 2, -1);
        assert_eq!(acts, vec![0x2000, 0x1000]);
    }

    #[test]
    fn catch_object_address_disp() {
        let catch_match = MsvcCatch {
            landing_pad: 0,
            disp_catch_obj: 48,
            adjectives: HT_IS_REFERENCE,
            type_rva: 1,
            disp_frame: 72,
            state: 1,
            try_low: 1,
            func_info: FuncInfoHeader {
                magic: FUNCINFO_MAGIC_V1,
                max_state: 0,
                unwind_map_rva: 0,
                n_try_blocks: 0,
                try_block_map_rva: 0,
                n_ip_map: 0,
                ip_to_state_map_rva: 0,
            },
        };
        assert_eq!(
            catch_object_address(0x207f_e000, &catch_match),
            Some(0x207f_e000 + 48)
        );
        assert!(catch_is_reference(HT_IS_CONST | HT_IS_REFERENCE));
    }
}
