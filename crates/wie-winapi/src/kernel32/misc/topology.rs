//! `GetLogicalProcessorInformationEx`: the CPU topology the guest can see.
//!
//! Guest threads run in parallel, so the guest sees as many logical processors
//! as the Mac has: a program told that there is one leaves out the bus locks of
//! its atomic operations (.NET's allocator does). `cpuid` has no topology leaves
//! (0x0B / 0x1F return zero), and leaf 1 advertises a Haswell-class part, so the
//! records describe one package of cores with one logical processor each, one
//! NUMA node in group 0, and the caches those cores sit behind.
//!
//! The records are hand-assembled rather than built from a struct because the
//! guest-facing layout is `winnt.h`'s, and the offsets are asserted in the
//! module's tests against the SDK documentation.

use super::{Context, ERROR_INVALID_PARAMETER, HandlerContext, Result, low_u32};
use crate::guest_memory::{read_u32, write_u32};
use crate::kernel32::{ERROR_INSUFFICIENT_BUFFER, WinApiHandlerResult};

/// `LOGICAL_PROCESSOR_RELATIONSHIP` (winnt.h).
const RELATION_PROCESSOR_CORE: u32 = 0;
const RELATION_NUMA_NODE: u32 = 1;
const RELATION_CACHE: u32 = 2;
const RELATION_PROCESSOR_PACKAGE: u32 = 3;
const RELATION_GROUP: u32 = 4;
/// `RelationAll` — every relationship in one buffer.
const RELATION_ALL: u32 = 0xffff;

/// `PROCESSOR_CACHE_TYPE` values (winnt.h).
const CACHE_UNIFIED: u32 = 0;
const CACHE_INSTRUCTION: u32 = 1;
const CACHE_DATA: u32 = 2;

/// Size of the `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` header: the
/// `Relationship` and `Size` dwords.
const HEADER_SIZE: usize = 8;

/// The logical processors of the machine, at most one group of them (64).
pub fn processor_count() -> u32 {
    static COUNT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *COUNT.get_or_init(|| {
        let host = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        u32::try_from(host).unwrap_or(u32::MAX).min(u64::BITS)
    })
}

/// `KAFFINITY` of all of them, in group 0.
pub(crate) fn processor_mask() -> u64 {
    mask_of(processor_count())
}

fn mask_of(count: u32) -> u64 {
    u64::MAX >> u64::BITS.saturating_sub(count).min(u64::BITS - 1)
}

/// The cache hierarchy: `(level, associativity, line size, size, type)`.
/// Haswell-class parts ship 32 KiB L1i and L1d and 256 KiB L2 for each core and
/// a shared L3, and nothing here contradicts the feature bits `cpuid` leaf 1
/// advertises.
type Cache = (u8, u8, u16, u32, u32);
const CORE_CACHES: [Cache; 3] = [
    (1, 8, 64, 32 * 1024, CACHE_INSTRUCTION),
    (1, 8, 64, 32 * 1024, CACHE_DATA),
    (2, 8, 64, 256 * 1024, CACHE_UNIFIED),
];
const SHARED_CACHE: Cache = (3, 16, 64, 2 * 1024 * 1024, CACHE_UNIFIED);

/// Every core as the affinity mask of its one logical processor.
fn cores(count: u32) -> impl Iterator<Item = u64> {
    (0..count.min(u64::BITS)).map(|index| 1_u64 << index)
}

/// Every cache with the processors that share it.
fn caches(count: u32) -> impl Iterator<Item = (Cache, u64)> {
    cores(count)
        .flat_map(|core| CORE_CACHES.map(|cache| (cache, core)))
        .chain([(SHARED_CACHE, mask_of(count))])
}

/// `GROUP_AFFINITY`: `Mask`, `Group`, then `WORD Reserved[3]`.
fn push_group_affinity(out: &mut Vec<u8>, mask: u64) {
    out.extend_from_slice(&mask.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&[0_u8; 6]);
}

/// `Flags`, `EfficiencyClass`, `BYTE Reserved[20]`, `GroupCount`, one
/// `GROUP_AFFINITY`.
///
/// `Flags` stays 0 (`LTP_PC_SMT` clear): the package has one logical processor
/// per core, so it has no SMT sibling to describe.
fn push_processor_body(out: &mut Vec<u8>, mask: u64) {
    out.push(0);
    out.push(0);
    out.extend_from_slice(&[0_u8; 20]);
    out.extend_from_slice(&1_u16.to_le_bytes());
    push_group_affinity(out, mask);
}

/// Header plus body, with `Size` filled in as the whole record's byte length.
fn push_record(out: &mut Vec<u8>, relationship: u32, body: &[u8]) {
    let size = u32::try_from(HEADER_SIZE + body.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&relationship.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(body);
}

fn push_processor_record(out: &mut Vec<u8>, relationship: u32, mask: u64) {
    let mut body = Vec::new();
    push_processor_body(&mut body, mask);
    push_record(out, relationship, &body);
}

/// `NodeNumber`, `BYTE Reserved[18]`, `GroupCount`, one `GROUP_AFFINITY`.
fn push_numa_node_record(out: &mut Vec<u8>, mask: u64) {
    let mut body = Vec::new();
    body.extend_from_slice(&0_u32.to_le_bytes());
    body.extend_from_slice(&[0_u8; 18]);
    body.extend_from_slice(&1_u16.to_le_bytes());
    push_group_affinity(&mut body, mask);
    push_record(out, RELATION_NUMA_NODE, &body);
}

/// `Level`, `Associativity`, `LineSize`, `CacheSize`, `Type`,
/// `BYTE Reserved[18]`, `GroupCount`, one `GROUP_AFFINITY`.
fn push_cache_record(out: &mut Vec<u8>, cache: Cache, mask: u64) {
    let (level, associativity, line_size, cache_size, cache_type) = cache;
    let mut body = Vec::new();
    body.push(level);
    body.push(associativity);
    body.extend_from_slice(&line_size.to_le_bytes());
    body.extend_from_slice(&cache_size.to_le_bytes());
    body.extend_from_slice(&cache_type.to_le_bytes());
    body.extend_from_slice(&[0_u8; 18]);
    body.extend_from_slice(&1_u16.to_le_bytes());
    push_group_affinity(&mut body, mask);
    push_record(out, RELATION_CACHE, &body);
}

/// `MaximumGroupCount`, `ActiveGroupCount`, `BYTE Reserved[20]`, then one
/// `PROCESSOR_GROUP_INFO`: `MaximumProcessorCount`, `ActiveProcessorCount`,
/// `BYTE Reserved[38]`, `ActiveProcessorMask`.
fn push_group_record(out: &mut Vec<u8>, count: u32) {
    const PROCESSOR_GROUP_INFO_SIZE: usize = 48;
    let mut body = Vec::new();
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&[0_u8; 20]);
    let processors = u8::try_from(count).unwrap_or(u8::MAX);
    body.push(processors);
    body.push(processors);
    body.extend_from_slice(&[0_u8; 38]);
    body.extend_from_slice(&mask_of(count).to_le_bytes());
    debug_assert_eq!(
        body.len(),
        24 + PROCESSOR_GROUP_INFO_SIZE,
        "GROUP_RELATIONSHIP layout drifted"
    );
    push_record(out, RELATION_GROUP, &body);
}

/// The record buffer for `relationship` on a machine of `count` processors, or
/// `None` when the value is not a relationship this guest can have.
///
/// `None` is the Windows `ERROR_INVALID_PARAMETER` answer: the values above
/// `RelationGroup` (`RelationProcessorDie` and friends) exist on Windows 11
/// only, and reporting them from a Windows 10 build would contradict
/// `GetVersion`.
fn topology_records(relationship: u32, count: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let everyone = mask_of(count);
    match relationship {
        RELATION_PROCESSOR_CORE => {
            for core in cores(count) {
                push_processor_record(&mut out, RELATION_PROCESSOR_CORE, core);
            }
        }
        RELATION_PROCESSOR_PACKAGE => {
            push_processor_record(&mut out, RELATION_PROCESSOR_PACKAGE, everyone);
        }
        RELATION_NUMA_NODE => push_numa_node_record(&mut out, everyone),
        RELATION_CACHE => {
            for (cache, mask) in caches(count) {
                push_cache_record(&mut out, cache, mask);
            }
        }
        RELATION_GROUP => push_group_record(&mut out, count),
        RELATION_ALL => {
            for one in [
                RELATION_PROCESSOR_CORE,
                RELATION_PROCESSOR_PACKAGE,
                RELATION_NUMA_NODE,
                RELATION_CACHE,
                RELATION_GROUP,
            ] {
                out.extend(topology_records(one, count)?);
            }
        }
        _ => return None,
    }
    Some(out)
}

/// Handles `KERNEL32.dll!GetLogicalProcessorInformationEx`.
///
/// `Buffer` may be `NULL` or too small: that is the documented size query, so
/// the handler writes the required length into `ReturnedLength`, sets
/// `ERROR_INSUFFICIENT_BUFFER` and returns `FALSE`. A partial buffer is never
/// filled — Windows either returns the whole record set or none of it.
pub fn handle_get_logical_processor_information_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// The API name, used only in error contexts.
    const API: &str = "GetLogicalProcessorInformationEx";

    let engine = &mut *ctx.engine;
    let relationship = low_u32(engine.read_rcx()?, API)?;
    let buffer_va = engine.read_rdx()?;
    let returned_length_va = engine.read_r8()?;
    if returned_length_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some(records) = topology_records(relationship, processor_count()) else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    let required = u32::try_from(records.len()).context("record buffer exceeds a u32 length")?;

    // `ReturnedLength` on entry is the caller's buffer size; a zero size is the
    // size query, not an error.
    let capacity = read_u32(engine, returned_length_va).context(API)?;
    if buffer_va == 0 || capacity < required {
        write_u32(engine, returned_length_va, required).context(API)?;
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    engine
        .mem_write(buffer_va, &records)
        .with_context(|| format!("{API} failed to write Buffer"))?;
    write_u32(engine, returned_length_va, required).context(API)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Size of one legacy `SYSTEM_LOGICAL_PROCESSOR_INFORMATION` on x64:
/// `ULONG_PTR ProcessorMask`, `Relationship`, 4 pad bytes, then a 16-byte
/// union (`ULONGLONG Reserved[2]` sets its size and 8-byte alignment).
const LEGACY_RECORD_SIZE: usize = 32;

/// The legacy record set: cores, the caches, package, NUMA node. Fixed-size
/// records carry no group data, so `RelationGroup` has no legacy form.
fn legacy_topology_records(count: u32) -> Vec<u8> {
    fn push(out: &mut Vec<u8>, mask: u64, relationship: u32, union: &[u8]) {
        let start = out.len();
        out.extend_from_slice(&mask.to_le_bytes());
        out.extend_from_slice(&relationship.to_le_bytes());
        out.extend_from_slice(&[0_u8; 4]);
        out.extend_from_slice(union);
        out.resize(start + LEGACY_RECORD_SIZE, 0);
    }
    let mut out = Vec::new();
    // `ProcessorCore.Flags` = 0: no SMT sibling.
    for core in cores(count) {
        push(&mut out, core, RELATION_PROCESSOR_CORE, &[0]);
    }
    for ((level, associativity, line_size, cache_size, cache_type), mask) in caches(count) {
        // `CACHE_DESCRIPTOR`: Level, Associativity, LineSize, Size, Type.
        let mut cache = vec![level, associativity];
        cache.extend_from_slice(&line_size.to_le_bytes());
        cache.extend_from_slice(&cache_size.to_le_bytes());
        cache.extend_from_slice(&cache_type.to_le_bytes());
        push(&mut out, mask, RELATION_CACHE, &cache);
    }
    push(&mut out, mask_of(count), RELATION_PROCESSOR_PACKAGE, &[]);
    // `NumaNode.NodeNumber` = 0.
    push(
        &mut out,
        mask_of(count),
        RELATION_NUMA_NODE,
        &0_u32.to_le_bytes(),
    );
    out
}

/// Handles `KERNEL32.dll!GetLogicalProcessorInformation`: the fixed-record
/// form of [`handle_get_logical_processor_information_ex`], with the same size
/// query (`ERROR_INSUFFICIENT_BUFFER` and the required length when `Buffer` is
/// `NULL` or short).
pub fn handle_get_logical_processor_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// The API name, used only in error contexts.
    const API: &str = "GetLogicalProcessorInformation";

    let engine = &mut *ctx.engine;
    let buffer_va = engine.read_rcx()?;
    let returned_length_va = engine.read_rdx()?;
    if returned_length_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let records = legacy_topology_records(processor_count());
    let required = u32::try_from(records.len()).context("record buffer exceeds a u32 length")?;
    let capacity = read_u32(engine, returned_length_va).context(API)?;
    if buffer_va == 0 || capacity < required {
        write_u32(engine, returned_length_va, required).context(API)?;
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    engine
        .mem_write(buffer_va, &records)
        .with_context(|| format!("{API} failed to write Buffer"))?;
    write_u32(engine, returned_length_va, required).context(API)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::CpuEngine;

    /// Where a test puts the caller's records, and its length dword.
    const BUFFER_VA: u64 = 0x2000;
    const LENGTH_VA: u64 = 0x1F00;

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        let field = bytes.get(offset..offset + 2).expect("two bytes");
        u16::from_le_bytes(field.try_into().expect("two bytes"))
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        let field = bytes.get(offset..offset + 4).expect("four bytes");
        u32::from_le_bytes(field.try_into().expect("four bytes"))
    }

    fn u64_at(bytes: &[u8], offset: usize) -> u64 {
        let field = bytes.get(offset..offset + 8).expect("eight bytes");
        u64::from_le_bytes(field.try_into().expect("eight bytes"))
    }

    /// Walk the record set the way a guest does: `Relationship`, `Size`, then
    /// step over the record. Panics on a gap or an overrun, so every caller
    /// also asserts the structure is walkable.
    fn walk(records: &[u8]) -> Vec<(u32, usize)> {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < records.len() {
            let relationship = u32_at(records, offset);
            let size = usize::try_from(u32_at(records, offset + 4)).expect("size fits usize");
            assert!(
                size > HEADER_SIZE,
                "record at {offset} is no bigger than its header"
            );
            assert!(
                offset + size <= records.len(),
                "record at {offset} overruns the buffer"
            );
            out.push((relationship, size));
            offset += size;
        }
        out
    }

    /// Call the handler with `(relationship, buffer, capacity)`, returning the
    /// boolean result and the length dword the handler left behind.
    fn call(relationship: u32, buffer_va: u64, capacity: u32) -> (u64, u32) {
        let mut engine = test_engine();
        let mut state = test_state();
        engine
            .mem_write(LENGTH_VA, &capacity.to_le_bytes())
            .expect("seed ReturnedLength");
        engine.write_rcx(u64::from(relationship)).ok();
        engine.write_rdx(buffer_va).ok();
        engine.write_r8(LENGTH_VA).ok();

        let result = handle_get_logical_processor_information_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetLogicalProcessorInformationEx handler");

        let mut length = [0_u8; 4];
        engine
            .mem_read(LENGTH_VA, &mut length)
            .expect("read ReturnedLength");
        (result.return_value, u32::from_le_bytes(length))
    }

    /// Legacy records are 32 bytes each — core, four caches, package, NUMA —
    /// and a short buffer is the size query.
    #[test]
    fn legacy_records_answer_the_size_query_then_fill() {
        let mut engine = test_engine();
        let mut state = test_state();
        let mut run = |engine: &mut wie_cpu::IcedCpu, buffer_va: u64, capacity: u32| {
            engine
                .mem_write(LENGTH_VA, &capacity.to_le_bytes())
                .expect("seed ReturnedLength");
            engine.write_rcx(buffer_va).ok();
            engine.write_rdx(LENGTH_VA).ok();
            let result = handle_get_logical_processor_information(&mut HandlerContext::new(
                engine,
                test_environment(),
                &mut state,
            ))
            .expect("GetLogicalProcessorInformation handler");
            let mut length = [0_u8; 4];
            engine
                .mem_read(LENGTH_VA, &mut length)
                .expect("read length");
            (result.return_value, u32::from_le_bytes(length))
        };
        let expected = legacy_topology_records(processor_count());
        let size = u32::try_from(expected.len()).expect("fits u32");
        assert_eq!(run(&mut engine, 0, 0), (0, size), "size query");
        assert_eq!(run(&mut engine, BUFFER_VA, size), (1, size), "filled");
        let mut records = vec![0_u8; expected.len()];
        engine
            .mem_read(BUFFER_VA, &mut records)
            .expect("read records");
        assert_eq!(records, expected);

        let records = legacy_topology_records(1);
        assert_eq!(u64_at(&records, 0), 1, "ProcessorMask");
        assert_eq!(u32_at(&records, 8), RELATION_PROCESSOR_CORE);
        assert_eq!(u32_at(&records, 32 + 8), RELATION_CACHE);
        assert_eq!(records.get(32 + 16).copied(), Some(1), "Cache.Level");
        assert_eq!(u16_at(&records, 32 + 18), 64, "Cache.LineSize");
        assert_eq!(u32_at(&records, 32 + 20), 32 * 1024, "Cache.Size");
        assert_eq!(u32_at(&records, 32 + 24), CACHE_INSTRUCTION, "Cache.Type");
        assert_eq!(u32_at(&records, 5 * 32 + 8), RELATION_PROCESSOR_PACKAGE);
        assert_eq!(u32_at(&records, 6 * 32 + 8), RELATION_NUMA_NODE);
    }

    /// The `PROCESSOR_RELATIONSHIP` record is 48 bytes, with `GroupCount = 1`
    /// and the core's one processor in the mask of group 0.
    #[test]
    fn processor_core_record_matches_the_sdk_layout() {
        let records = topology_records(RELATION_PROCESSOR_CORE, 1).expect("core records");
        assert_eq!(records.len(), 48, "one 48-byte core record");
        assert_eq!(u32_at(&records, 0), RELATION_PROCESSOR_CORE, "Relationship");
        assert_eq!(u32_at(&records, 4), 48, "Size");
        assert_eq!(records.get(8).copied(), Some(0), "Flags: no SMT");
        assert_eq!(records.get(9).copied(), Some(0), "EfficiencyClass");
        assert_eq!(records.get(10..30), Some([0_u8; 20].as_slice()), "Reserved");
        assert_eq!(u16_at(&records, 30), 1, "GroupCount");
        assert_eq!(u64_at(&records, 32), 1, "GroupMask[0].Mask");
        assert_eq!(u16_at(&records, 40), 0, "GroupMask[0].Group");
    }

    /// Four processors: a core for each, all of them in the package, and only
    /// the last-level cache shared.
    #[test]
    fn every_processor_is_a_core_of_its_own() {
        let masks = |relationship, size: usize, at: usize| -> Vec<u64> {
            let records = topology_records(relationship, 4).expect("records");
            let each = records.chunks_exact(size);
            each.map(|record| u64_at(record, at)).collect()
        };
        assert_eq!(masks(RELATION_PROCESSOR_CORE, 48, 32), [1, 2, 4, 8]);
        assert_eq!(masks(RELATION_PROCESSOR_PACKAGE, 48, 32), [15]);
        assert_eq!(masks(RELATION_NUMA_NODE, 48, 32), [15]);
        assert_eq!(masks(RELATION_GROUP, 80, 72), [15]);
        let caches = masks(RELATION_CACHE, 56, 40);
        assert_eq!(caches, [1, 1, 1, 2, 2, 2, 4, 4, 4, 8, 8, 8, 15]);
        assert_eq!(mask_of(64), u64::MAX);
    }

    /// A cache record is 56 bytes: `Level`, `Associativity`, `LineSize`,
    /// `CacheSize`, `Type`, `GroupCount`, `Mask`.
    #[test]
    fn cache_records_match_the_sdk_layout() {
        let records = topology_records(RELATION_CACHE, 1).expect("cache records");
        assert_eq!(records.len(), 56 * 4, "one 56-byte record each");
        for (index, (cache, _mask)) in caches(1).enumerate() {
            let offset = index * 56;
            let (level, associativity, line_size, cache_size, cache_type) = cache;
            assert_eq!(u32_at(&records, offset), RELATION_CACHE, "Relationship");
            assert_eq!(u32_at(&records, offset + 4), 56, "Size");
            assert_eq!(records.get(offset + 8).copied(), Some(level), "Level");
            assert_eq!(
                records.get(offset + 9).copied(),
                Some(associativity),
                "Associativity"
            );
            assert_eq!(u16_at(&records, offset + 10), line_size, "LineSize");
            assert_eq!(u32_at(&records, offset + 12), cache_size, "CacheSize");
            assert_eq!(u32_at(&records, offset + 16), cache_type, "Type");
            assert_eq!(u16_at(&records, offset + 38), 1, "GroupCount");
            assert_eq!(u64_at(&records, offset + 40), 1, "GroupMask[0].Mask");
        }
    }

    /// `RelationAll` is the whole topology — core, package, NUMA node, four
    /// caches and the group — in a buffer a guest can walk without gaps.
    #[test]
    fn relation_all_covers_every_relationship() {
        let records = topology_records(RELATION_ALL, 1).expect("all records");
        assert_eq!(
            walk(&records),
            vec![
                (RELATION_PROCESSOR_CORE, 48),
                (RELATION_PROCESSOR_PACKAGE, 48),
                (RELATION_NUMA_NODE, 48),
                (RELATION_CACHE, 56),
                (RELATION_CACHE, 56),
                (RELATION_CACHE, 56),
                (RELATION_CACHE, 56),
                (RELATION_GROUP, 80),
            ],
            "record order and sizes"
        );
        // 8 headers + 3 processor-shaped bodies + 4 cache bodies + 1 group body.
        assert_eq!(records.len(), 8 * 8 + 40 * 3 + 48 * 4 + 72, "no gaps");
    }

    /// A `NULL` buffer is the size query: `FALSE`, `ERROR_INSUFFICIENT_BUFFER`,
    /// and the required length written back.
    #[test]
    fn null_buffer_reports_the_required_length() {
        let (result, length) = call(RELATION_ALL, 0, 0);
        let required = u32::try_from(
            topology_records(RELATION_ALL, processor_count())
                .expect("all records")
                .len(),
        )
        .expect("u32");
        assert_eq!(result, 0, "the size query fails");
        assert_eq!(length, required, "ReturnedLength is the required size");
    }

    /// A buffer one byte too small is refused rather than half-filled, and
    /// leaves the caller's buffer untouched.
    #[test]
    fn short_buffer_is_refused_without_writing() {
        let mut engine = test_engine();
        let mut state = test_state();
        let required = u32::try_from(
            topology_records(RELATION_ALL, processor_count())
                .expect("all records")
                .len(),
        )
        .expect("u32");
        engine
            .mem_write(LENGTH_VA, &(required - 1).to_le_bytes())
            .expect("seed ReturnedLength");
        engine
            .mem_write(BUFFER_VA, &[0xaa_u8; 16])
            .expect("seed sentinels");
        engine.write_rcx(u64::from(RELATION_ALL)).ok();
        engine.write_rdx(BUFFER_VA).ok();
        engine.write_r8(LENGTH_VA).ok();

        let result = handle_get_logical_processor_information_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler");
        assert_eq!(result.return_value, 0, "a short buffer fails");
        assert_eq!(
            state.process.last_error, ERROR_INSUFFICIENT_BUFFER,
            "the caller is told to grow the buffer"
        );
        let mut untouched = [0_u8; 16];
        engine
            .mem_read(BUFFER_VA, &mut untouched)
            .expect("read sentinels");
        assert_eq!(untouched, [0xaa_u8; 16], "no partial record is written");
    }

    /// A buffer exactly the required size succeeds and is filled with the whole
    /// record set.
    #[test]
    fn exact_buffer_is_filled_and_succeeds() {
        let records = topology_records(RELATION_ALL, processor_count()).expect("all records");
        let required = u32::try_from(records.len()).expect("fits u32");
        let mut engine = test_engine();
        let mut state = test_state();
        engine
            .mem_write(LENGTH_VA, &required.to_le_bytes())
            .expect("seed ReturnedLength");
        engine.write_rcx(u64::from(RELATION_ALL)).ok();
        engine.write_rdx(BUFFER_VA).ok();
        engine.write_r8(LENGTH_VA).ok();

        let result = handle_get_logical_processor_information_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler");
        assert_eq!(result.return_value, 1, "the call succeeds");
        assert_eq!(state.process.last_error, 0, "no error left behind");
        let mut buffer = vec![0_u8; records.len()];
        engine
            .mem_read(BUFFER_VA, &mut buffer)
            .expect("read records");
        assert_eq!(buffer, records, "the whole record set is written");
    }

    /// A relationship this Windows build cannot have, and a missing
    /// `ReturnedLength`, are both `ERROR_INVALID_PARAMETER`.
    #[test]
    fn unsupported_relationship_is_invalid_parameter() {
        let mut engine = test_engine();
        let mut state = test_state();
        engine
            .mem_write(LENGTH_VA, &4096_u32.to_le_bytes())
            .expect("seed ReturnedLength");
        // `RelationProcessorDie` (5) is a Windows 11 answer; claiming it from a
        // Windows 10 build would contradict `GetVersion`.
        engine.write_rcx(5).ok();
        engine.write_rdx(BUFFER_VA).ok();
        engine.write_r8(LENGTH_VA).ok();
        let result = handle_get_logical_processor_information_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler");
        assert_eq!(result.return_value, 0, "unsupported relationship fails");
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

        let mut engine = test_engine();
        let mut state = test_state();
        engine.write_rcx(u64::from(RELATION_ALL)).ok();
        engine.write_rdx(BUFFER_VA).ok();
        engine.write_r8(0).ok();
        let result = handle_get_logical_processor_information_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("handler");
        assert_eq!(result.return_value, 0, "a NULL ReturnedLength fails");
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }
}
