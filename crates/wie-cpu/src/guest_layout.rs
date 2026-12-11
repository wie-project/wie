//! Shared guest-layout constants (TEB, CRT data page, FILE* cookies, process heap).
//!
//! `wie-cpu` is the common dependency of `wie-winapi` and `wie-runtime`, so
//! constants that cross the crate boundary live here instead of being
//! restated in each crate. Every consumer — the guest-heap accelerator, the UCRT
//! handlers, the runtime session, the guest-heap accelerators — reads or
//! writes the same guest objects and must agree on their addresses; one
//! definition keeps them in lockstep.
//!
//! Protection encodings are deliberately NOT here: `RwxPerms` (rwx bits) and
//! `PageProtect` (`PAGE_*`) collide numerically while meaning different
//! things, so they stay separate types with explicit conversions
//! (`wie_cpu::RwxPerms`, `wie_cpu::mem::protect::PageProtect`).

use crate::GS_BASE;

// ── TEB ──────────────────────────────────────────────────────────────

/// Offset of `TEB.LastErrorValue` from the GS base.
pub const TEB_LAST_ERROR_OFFSET: u64 = 0x68;

/// Guest VA of `TEB.LastErrorValue` (GS base + offset).
pub const TEB_LAST_ERROR_VA: u64 = GS_BASE + TEB_LAST_ERROR_OFFSET;

/// Offset of `NT_TIB.StackBase` (exclusive top of the thread's stack).
pub const TEB_STACK_BASE_OFFSET: u64 = 0x08;

/// Offset of `NT_TIB.StackLimit` (low end of the committed stack).
pub const TEB_STACK_LIMIT_OFFSET: u64 = 0x10;

/// Offset of `TEB.DeallocationStack` — the allocation base of the thread's
/// stack, i.e. what `VirtualFree(DeallocationStack, 0, MEM_RELEASE)` would take
/// and what `VirtualQuery` on any stack page reports as `AllocationBase`.
///
/// Windows keeps it at `0x1478` in the first page, below the `TlsSlots` array
/// WIE does not touch; a thread whose stack was reserved with a guard gap
/// therefore has `DeallocationStack < StackLimit <= StackBase`.
pub const TEB_DEALLOCATION_STACK_OFFSET: u64 = 0x1478;

/// Offset of `NT_TIB.Self` (the TEB self pointer).
pub const TEB_SELF_OFFSET: u64 = 0x30;
/// The ROOT guest process's pid: what `GetCurrentProcessId` reports in the
/// session the CLI launched, and the id every child pid is allocated above.
///
/// One session per guest process, and every session reports its OWN value here
/// (`GetCurrentProcessId`, `TEB.ClientId.UniqueProcess`,
/// `PROCESS_BASIC_INFORMATION.UniqueProcessId`). This constant is the root's,
/// not "the" pid: a guest child gets a distinct pid from the parent's
/// `SyncState`, because Chromium and Electron key IPC channel and shared-memory
/// names on the process id and assert the child's `GetCurrentProcessId` equals
/// the parent's `PROCESS_INFORMATION.dwProcessId`.
pub const ROOT_GUEST_PROCESS_ID: u32 = 0x1234;

const _: () = assert!(ROOT_GUEST_PROCESS_ID == 0x1234);

/// Offset of `TEB.ClientId.UniqueProcess` — the process id `GetCurrentProcessId`
/// reports.
pub const TEB_CLIENT_ID_PROCESS_OFFSET: u64 = 0x40;

/// Offset of `TEB.ClientId.UniqueThread` — the thread id `GetCurrentThreadId`
/// reports.
///
/// Per thread by definition: an in-guest `GetCurrentThreadId` that returned a
/// constant would tell Chromium and V8 that every worker *is* the main thread,
/// and their per-thread tables (V8's `PerIsolateThreadData`, Chromium's
/// `ThreadIdNameManager`) would then hand one thread another's data.
pub const TEB_CLIENT_ID_THREAD_OFFSET: u64 = 0x48;

/// Offset of `TEB.ThreadLocalStoragePointer` — the first-level array of static
/// TLS block pointers a module's `__declspec(thread)` access reads through
/// (`mov rdx, gs:[58h]; mov rcx, [rdx + index*8]`).
pub const TEB_TLS_POINTER_OFFSET: u64 = 0x58;

/// Offset of `TEB.ProcessEnvironmentBlock` (every TEB points at the one PEB).
pub const TEB_PEB_OFFSET: u64 = 0x60;

/// Offset of WIE's per-thread TLS slots, in the top of the TEB's first page.
/// Windows keeps `TlsSlots` at `0x1480`; WIE's own table stays at `0xE00`, in
/// the part of the first page no other TEB field WIE writes uses.
pub const TEB_TLS_SLOTS_OFFSET: u64 = 0xE00;

/// TLS indices held in the TEB; higher ones stay on the host.
pub const TEB_TLS_SLOT_COUNT: u64 = 64;

const _: () = assert!(TEB_TLS_SLOTS_OFFSET + TEB_TLS_SLOT_COUNT * 8 <= 0x1000);

/// Offset of WIE's per-thread process-heap cache pointer (`u64`), inside the
/// first page and immediately below WIE's own TLS slot array.
///
/// The value is the guest VA of this thread's [`HEAP_TCACHE_BLOCK_SIZE`]-byte
/// heap cache block, or 0 for "this thread has no cache" (a fresh TEB is
/// zero-filled, so that is the natural default and the in-guest `HeapAlloc`/
/// `HeapFree` stubs fall back to the shared freelists when they read it).
///
/// Placement: Windows' own x64 TEB has no field WIE's guest set reads at
/// `0xDF8`, and it is the qword directly below the array WIE already reserves
/// at [`TEB_TLS_SLOTS_OFFSET`] — so claiming it widens a span WIE owns rather
/// than taking a field a Wine DLL touches (the reason `TlsSlots` at `0x1480`
/// and `ReservedForOle` at `0x1758` stay clear, and the reason
/// [`TEB_FLS_SLOTS_OFFSET`] starts past them).
pub const TEB_HEAP_TCACHE_OFFSET: u64 = 0xDF8;

/// Offset of WIE's per-thread FLS value array, in the tail of the TEB's second
/// page.
///
/// `FlsGetValue`/`FlsSetValue` are **per thread** on Windows: each thread's TEB
/// carries its own FLS data block, and a slot written by one thread is invisible
/// to every other. Chromium's `base::ThreadLocalStorage` is built on FLS on
/// Windows, so one process-wide array hands a thread a value written by another
/// — the shape of bug that shows up as a small non-pointer inside a code path
/// that dereferences it.
///
/// Placement: the second page's documented guest-read fields end at
/// `ReservedForOle` (`0x1758`); `0x1800` is the first offset past them and the
/// array fills the page exactly. `PerThreadTeb::init` zero-fills the whole TEB,
/// so a fresh thread starts with every FLS slot empty, as on Windows.
pub const TEB_FLS_SLOTS_OFFSET: u64 = 0x1800;

/// FLS indices held in the TEB — the whole Windows index space, so `FlsAlloc`
/// never has to fall back.
pub const TEB_FLS_SLOT_COUNT: u64 = 256;

const _: () = assert!(TEB_FLS_SLOTS_OFFSET + TEB_FLS_SLOT_COUNT * 8 == TEB_PAGE_SIZE_U64);

/// `TEB_PAGE_SIZE` as `u64` for the const gate above (`as` is not const-stable
/// through `try_from`; the size is a literal two pages).
const TEB_PAGE_SIZE_U64: u64 = 0x2000;

/// Size of one per-thread TEB region: two pages.
///
/// The x64 TEB runs past the first page — `TlsSlots` at `0x1480` and
/// `ReservedForOle` at `0x1758` are fields Wine DLLs read — so a one-page TEB
/// faults on any of them.
pub const TEB_PAGE_SIZE: usize = 0x2000;

// ── per-thread stacks ────────────────────────────────────────────────

/// Size of the `CreateThread` stack WIE gives a thread that does not ask for
/// one and whose image carries no `SizeOfStackReserve`.
///
/// Windows' own default for a PE image is 1 MiB (`/STACK`, and the value every
/// toolchain stamps into an image that does not override it), so this is only
/// the fallback for an image whose optional header says 0.
pub const DEFAULT_THREAD_STACK_SIZE: usize = 0x10_0000;

/// Allocation granularity of one thread stack: Windows' `MEMORY_ALLOCATION_
/// GRANULARITY`, and the unit both the stack's own reserve and its guard gap
/// are rounded to.
pub const STACK_ALLOC_GRANULARITY: u64 = 0x1_0000;

/// Bytes of unmapped VA the allocator leaves below every stack.
///
/// Windows' guard page is one 4 KiB page; a gap of one allocation granularity
/// is the same idea with margin for a probe that skips more than a page (`sub
/// rsp, 0x8000` before touching anything), and it costs VA rather than host
/// memory: the range is reserved, never committed, so a stack overflow faults
/// there instead of landing in the neighbouring stack's live frames.
pub const STACK_GUARD_SIZE: u64 = STACK_ALLOC_GRANULARITY;

/// First VA of the window worker stacks are allocated from.
///
/// The 2 GiB..4 GiB band of the low layout, which nothing else claims: every
/// fixed low region is below it (the primary stack at 2 GiB ends at 2 GiB +
/// 8 MiB, the environment block is at 768 MiB, the CRT page, the resource
/// block and the primary TEB/PEB all sit under 2 GiB — the highest of them,
/// `GS_BASE + 0x3000`, is 0x7EFD_3000), and the band ends where
/// `GuestMemory`'s own free-VA scan *starts*, at 4 GiB. A guest
/// `VirtualAlloc(NULL, …)` therefore never chooses an address inside this
/// window, so the guest's allocator and the stack allocator cannot hand out
/// the same page.
pub const STACK_WINDOW_BASE: u64 = 0x0000_0000_8000_0000;

/// Size of that window: 2 GiB, i.e. ~253 concurrent 8 MiB stacks (Chromium's
/// size) before the guard gaps. Free stacks return to the window, so a
/// process that churns thread pools reuses them instead of growing into it.
pub const STACK_WINDOW_SIZE: u64 = 0x0000_0000_8000_0000;

/// One past the window's last byte.
pub const STACK_WINDOW_END: u64 = STACK_WINDOW_BASE + STACK_WINDOW_SIZE;

const _: () = assert!(STACK_ALLOC_GRANULARITY == 0x1_0000);
const _: () = assert!(DEFAULT_THREAD_STACK_SIZE % 0x1000 == 0);
// Windows keeps `DeallocationStack` inside the first page of the TEB, clear of
// the `TlsSlots` array (`0x1480`) and of the fields WIE writes below it.
const _: () = assert!(TEB_DEALLOCATION_STACK_OFFSET == 0x1478);
// In the TEB's second page, past WIE's own first-page arrays and clear of the
// FLS block that fills the tail of that page.
const _: () =
    assert!(TEB_DEALLOCATION_STACK_OFFSET >= TEB_TLS_SLOTS_OFFSET + TEB_TLS_SLOT_COUNT * 8);
const _: () = assert!(TEB_DEALLOCATION_STACK_OFFSET + 8 <= TEB_FLS_SLOTS_OFFSET);
// The window covers one whole allocation granularity, starts on one, and stops
// where `wie_cpu::mem::vad`'s free-VA scan begins (4 GiB).
const _: () = assert!(STACK_WINDOW_BASE.is_multiple_of(STACK_ALLOC_GRANULARITY));
const _: () = assert!(STACK_WINDOW_SIZE.is_multiple_of(STACK_ALLOC_GRANULARITY));
const _: () = assert!(STACK_WINDOW_END == 1 << 32);
// Above the fixed low layout: the primary stack (2 GiB), the environment block
// (0x3000_0000), the CRT page (0x6800_0000) and the PEB page (0x7EFD_2000).
const _: () = assert!(STACK_WINDOW_BASE >= GS_BASE + 0x3000);

// ── CRT data page ────────────────────────────────────────────────────

/// Guest base of the synthetic UCRT data page (FILE* cookies, CRT pointer slots).
pub const CRT_GUEST_BASE: u64 = 0x0000_0000_6800_0000;

/// FILE* cookie for stdin (`__acrt_iob_func(0)`).
pub const CRT_FILE_STDIN: u64 = CRT_GUEST_BASE;
/// FILE* cookie for stdout (`__acrt_iob_func(1)`).
pub const CRT_FILE_STDOUT: u64 = CRT_GUEST_BASE + 0x100;
/// FILE* cookie for stderr (`__acrt_iob_func(2)`).
pub const CRT_FILE_STDERR: u64 = CRT_GUEST_BASE + 0x200;
/// Slot holding `char***` for `__p__environ`.
pub const CRT_ENVIRON_PTR_SLOT: u64 = CRT_GUEST_BASE + 0x300;
/// Slot holding `char***` for `__p___argv`.
pub const CRT_ARGV_PTR_SLOT: u64 = CRT_GUEST_BASE + 0x308;
/// Slot holding `int*` for `__p___argc`.
pub const CRT_ARGC_SLOT: u64 = CRT_GUEST_BASE + 0x310;
/// Slot holding `int*` for `__p__commode`.
pub const CRT_COMMODE_SLOT: u64 = CRT_GUEST_BASE + 0x318;
/// Slot holding `int*` for `__p__fmode`.
pub const CRT_FMODE_SLOT: u64 = CRT_GUEST_BASE + 0x320;
/// Slot holding `char**` for `__p__acmdln`.
pub const CRT_ACMDLN_PTR_SLOT: u64 = CRT_GUEST_BASE + 0x328;
/// Slot holding `wchar_t***` for `__p___wargv`.
pub const CRT_WARGV_PTR_SLOT: u64 = CRT_GUEST_BASE + 0x330;
/// Slot holding `wchar_t***` for `__p__wenviron`.
pub const CRT_WENVIRON_PTR_SLOT: u64 = CRT_GUEST_BASE + 0x338;
/// Vararg staging scratch for the UCRT format handlers.
pub const CRT_FORMAT_SCRATCH: u64 = CRT_GUEST_BASE + 0x340;
/// `char* argv[]` pointer table (null-terminated).
pub const CRT_ARGV_TABLE: u64 = CRT_GUEST_BASE + 0x400;
/// Storage for argv string bodies.
pub const CRT_ARGV_STRINGS: u64 = CRT_GUEST_BASE + 0x500;
/// One past the last byte of the CRT data page.
pub const CRT_PAGE_END: u64 = CRT_GUEST_BASE + 0x1000;

// ── KUSER_SHARED_DATA ────────────────────────────────────────────────

/// Guest base of `KUSER_SHARED_DATA`, the read-only page Windows maps at the
/// same address in every process.
///
/// Only one field is load-bearing: [`KUSER_SHARED_DATA_SYSTEM_CALL`], which
/// `ntdll`'s service stubs test to choose between `syscall` and `int 2eh`. The
/// rest reads as zero — `TickCount` included, which is honest for an emulator
/// whose clock is fixed (see the VFS's `FIXED_SYSTEM_FILETIME`).
pub const KUSER_SHARED_DATA_BASE: u64 = 0x0000_0000_7FFE_0000;

/// Size of the mapped page: Windows' `KUSER_SHARED_DATA` is one page.
pub const KUSER_SHARED_DATA_SIZE: usize = 0x1000;

/// Guest address of `KUSER_SHARED_DATA.SystemCall` — the byte an `ntdll`
/// service stub tests.
///
/// 0 means "use `syscall`", which is the path WIE answers; a non-zero value
/// sends the stub down the `int 2eh` fallback instead, which WIE does not
/// model. The page is mapped zeroed, so every stub takes the `syscall`.
pub const KUSER_SHARED_DATA_SYSTEM_CALL: u64 = KUSER_SHARED_DATA_BASE + 0x308;

// The one field WIE reads has to be inside the mapped page.
const _: () = assert!(KUSER_SHARED_DATA_SYSTEM_CALL < KUSER_SHARED_DATA_BASE + 0x1000);

// ── process heap ─────────────────────────────────────────────────────

/// Number of fixed size classes (powers-of-two-ish ladder).
pub const HEAP_SIZE_CLASS_COUNT: usize = 24;

/// Size classes in bytes (strictly increasing, all ≥ 16, 16-byte aligned).
pub const SIZE_CLASSES: [u64; HEAP_SIZE_CLASS_COUNT] = [
    16, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 3072, 4096, 6144, 8192,
    12288, 16384, 24576, 32768, 49152, 65536,
];

/// Threshold above which blocks use the large free-list instead of size classes.
///
/// Historically 16 MiB, which made `round_up_size(65537..=16MiB)` return a
/// full 16 MiB slab on every medium `malloc` — progressive process-heap burn
/// during 7za/LZMA.
pub const LARGE_THRESHOLD: u64 = 65_536;

/// Heap control block: the bump cursor, the word every allocation advances
/// (`ctrl + 0`, 8-byte aligned).
///
/// Advanced by a compare-and-swap loop on both sides — `lock cmpxchg` in the
/// in-guest stub, [`crate::CpuEngine::mem_atomic_cas_u64`] on the host — so the
/// limit check and the reservation are one indivisible step and no allocator
/// can hand out bytes past [`LARGE_THRESHOLD`]'s arena end.
pub const HEAP_CTRL_BUMP_OFFSET: u64 = 0;
/// Heap control block: first freelist head sits at `ctrl + 16`.
///
/// `ctrl + 8` is reserved padding, which keeps every head cell 16-byte aligned
/// — `cmpxchg16b` faults the guest on a misaligned operand.
pub const HEAP_CTRL_HEAD_BASE: u64 = 16;
/// Heap control block: stride between freelist head cells.
///
/// Each cell is a 16-byte `{ head, tag }` pair: the tag makes the
/// compare-and-swap on the cell ABA-safe, because a block that is popped and
/// pushed back while a third thread holds a stale `{head, tag}` pair bumps the
/// tag and forces that thread to retry.
pub const HEAP_CTRL_HEAD_STRIDE: u64 = 16;
/// Heap control block: the tag word's offset within a head cell.
pub const HEAP_CTRL_TAG_OFFSET: u64 = 8;
/// Heap control block size in bytes (bump cursor + padding + every head cell).
pub const HEAP_CTRL_SIZE: usize = (HEAP_CTRL_HEAD_BASE as usize) + HEAP_SIZE_CLASS_COUNT * 16;
/// Per-block size header written at `payload - 8` (bump and size-class paths).
pub const HEAP_BLOCK_HEADER_SIZE: u64 = 8;
/// Payload alignment (16 bytes) applied by bump allocation.
pub const HEAP_PAYLOAD_ALIGN: u64 = 16;

// ── `HeapCreate` heaps (one control block per heap, handle == its VA) ──

/// Guest VA window holding the control blocks of `HeapCreate` heaps.
///
/// One 4 KiB page per heap, and the **handle value is the block's guest VA**,
/// as on Windows (where a heap `HANDLE` is the heap base too). That is what
/// lets the in-guest `HeapAlloc`/`HeapFree` stubs reach a heap's metadata from
/// `rcx` alone: a range check plus the magic word at
/// [`HEAP_CTL_MAGIC_OFFSET`] replaces a host handle-table lookup under a lock.
///
/// Placement: above the static-TLS arena (ends `0x7000_0091_0000`), the
/// per-thread heap caches (end `0x7000_00A1_1000`) and the per-thread stack
/// slots, and clear of the hook window that ends at `0x7000_0014_0000`. The
/// window is mapped (and so reserved from the guest's `VirtualAlloc`) at heap
/// accelerator install, before any guest code runs.
pub const HEAP_CTL_WINDOW_BASE: u64 = 0x0000_7000_00B0_0000;

/// Bytes per control block: one page, page-aligned so `VirtualQuery` and the
/// guest's own heap arithmetic see a sane object.
pub const HEAP_CTL_BLOCK_SIZE: u64 = 0x1000;

/// Control blocks in [`HEAP_CTL_WINDOW_BASE`] — the most `HeapCreate` heaps a
/// process may hold live at once.
///
/// Generous against the observed population (UCRT's private heap, a handful of
/// COM/CRT scratch heaps, Chromium's IPC arenas) and refused cleanly with
/// `NULL` + `ERROR_NOT_ENOUGH_MEMORY` beyond it, rather than reaching for a
/// region that has to grow behind the stubs' backs.
pub const HEAP_CTL_BLOCK_COUNT: usize = 128;

/// Size of the control-block window in bytes.
pub const HEAP_CTL_WINDOW_SIZE: u64 = HEAP_CTL_BLOCK_COUNT as u64 * HEAP_CTL_BLOCK_SIZE;

/// Magic written at [`HEAP_CTL_MAGIC_OFFSET`] of a live created heap.
///
/// The value a stub compares against to answer "is this handle one of ours and
/// still alive" in O(1). `HeapDestroy` clears it *before* releasing the arena,
/// so a stale handle falls back to the host and fails there instead of being
/// dereferenced.
pub const HEAP_CTL_MAGIC: u64 = 0x5749_4548_5F43_544C;

/// Offset of the bump limit (the end of the committed part of the arena).
///
/// Also planted in the **process heap's** control block, which is what lets the
/// stubs load it with one instruction for either kind of heap. It doubles as
/// the upper bound of the "is this block mine" check the stubs make on a
/// free-list head: every block of a heap lives below its committed top.
pub const HEAP_CTL_LIMIT_OFFSET: u64 = 0x1F0;

/// Offset of [`HEAP_CTL_MAGIC`]. Zero in the process heap's block — the process
/// heap's handle never has to be validated against a magic.
pub const HEAP_CTL_MAGIC_OFFSET: u64 = 0x1F8;

/// Offset of the heap's creation flags (`HEAP_NO_SERIALIZE`,
/// `HEAP_GENERATE_EXCEPTIONS`, `HEAP_ZERO_MEMORY`, `HEAP_CREATE_ENABLE_EXECUTE`).
///
/// The stubs OR this word into the per-call flags, so a heap created with
/// `HEAP_ZERO_MEMORY` zeroes every block without the caller asking. Zero in the
/// process heap's block, which has no default flags.
pub const HEAP_CTL_FLAGS_OFFSET: u64 = 0x200;

/// Offset of the arena's lowest address (the stubs' lower block bound).
pub const HEAP_CTL_LO_OFFSET: u64 = 0x208;

/// Offset of the arena reservation's exclusive top.
///
/// A growable heap reserves [`HEAP_GROWABLE_WINDOW`] and commits it in
/// [`HEAP_SEGMENT_GROW`] chunks; growth past this is refused.
pub const HEAP_CTL_WINDOW_END_OFFSET: u64 = 0x210;

/// Offset of `dwMaximumSize` (`0` = growable).
pub const HEAP_CTL_MAX_OFFSET: u64 = 0x218;

/// Offset of the heap's creation sequence number (host-side bookkeeping order).
pub const HEAP_CTL_SEQ_OFFSET: u64 = 0x228;

/// `HEAP_NO_SERIALIZE` (heapapi.h).
pub const HEAP_NO_SERIALIZE: u64 = 0x0000_0001;
/// `HEAP_GENERATE_EXCEPTIONS` (heapapi.h).
pub const HEAP_GENERATE_EXCEPTIONS: u64 = 0x0000_0002;
/// `HEAP_ZERO_MEMORY` (heapapi.h).
pub const HEAP_ZERO_MEMORY: u64 = 0x0000_0008;
/// `HEAP_CREATE_ENABLE_EXECUTE` (heapapi.h).
pub const HEAP_CREATE_ENABLE_EXECUTE: u64 = 0x0004_0000;

/// Every flag `HeapCreate` accepts; anything else is `ERROR_INVALID_PARAMETER`.
pub const HEAP_CREATE_FLAGS: u64 =
    HEAP_NO_SERIALIZE | HEAP_GENERATE_EXCEPTIONS | HEAP_ZERO_MEMORY | HEAP_CREATE_ENABLE_EXECUTE;

/// Bytes of guest VA the created heaps' arenas are carved out of.
///
/// One reservation for every private heap, sub-allocated on the host, for the
/// same reason the worker stacks have their own window: an arena taken from the
/// general `VirtualAlloc` address space can land in a range another subsystem
/// owns (the stack window is the one that bit) and the failure then looks like
/// an unrelated thread-creation error.
///
/// Placement: directly above the default shadow heap, which ends at
/// `0x2_8000_0000` (the process heap's base, plus its 1 GiB shadow delta, plus
/// the 512 MiB arena), so a private heap's blocks stay in the same
/// neighbourhood as the process heap's — guests that truncate heap addresses
/// are why the shadow heap exists at all. Reserved, not committed: this costs
/// address space and no RSS.
pub const HEAP_ARENA_WINDOW_BASE: u64 = 0x0000_0002_8000_0000;

/// Size of [`HEAP_ARENA_WINDOW_BASE`]: 2 GiB, sixteen growable heaps.
pub const HEAP_ARENA_WINDOW_SIZE: u64 = 0x0000_0000_8000_0000;

/// Bytes a growable heap reserves up front (never committed wholesale).
///
/// Reserved, not committed: the host arena is demand-zero, so this costs
/// address space and no RSS. It bounds how far one `HeapCreate(0, …)` heap can
/// grow; Windows' own heaps grow without a documented cap, so this is a stated
/// deviation — 128 MiB is above what any guest in the suite asks a private heap
/// for, sixteen of them fit the arena window, and an exhaustion is reported the
/// way Windows reports a full heap (`NULL` + `ERROR_NOT_ENOUGH_MEMORY`).
pub const HEAP_GROWABLE_WINDOW: u64 = 0x0800_0000;

/// Smallest arena a fixed-size heap reserves (Windows rounds small heaps up to
/// a page; a `HeapCreate(0, 0, 1)` is legal and must not divide by zero).
pub const HEAP_FIXED_WINDOW_MIN: u64 = 0x1_0000;

/// Bytes committed when a heap first grows, and on each subsequent growth.
///
/// One host stop per chunk: at 1 MiB a chunk serves thousands of class-sized
/// allocations, so growth is invisible next to the per-allocation cost it
/// replaces.
pub const HEAP_SEGMENT_GROW: u64 = 0x10_0000;

/// Largest block a fixed-size heap will ever hand out (Windows:
/// `0x7FFF8` on a `dwMaximumSize` heap).
pub const HEAP_FIXED_MAX_BLOCK: u64 = 0x7_FFF8;

/// Guest VA of the page holding the in-guest heap helper bodies.
///
/// The layout's own `guest_heap_code` page (`wie-runtime::memory`) predates the
/// created-heap dispatch: one 4 KiB page split in half no longer holds two
/// bodies that each validate a handle, so the helpers moved to their own
/// window, one page each, mapped at install. Defined here because the constants
/// are guest-visible addresses shared by the runtime's emitter and the layout
/// docs.
pub const HEAP_ACCEL_CODE_BASE: u64 = 0x0000_7000_00E0_0000;

/// Bytes reserved for one heap helper body (its own page).
///
/// A compile-checked budget rather than a guess: the emitter fails the session
/// when a body outgrows it, and a helper that silently ran into the next page
/// would be an unexplainable guest fault.
pub const HEAP_STUB_MAX_BYTES: u64 = 0x1000;

/// Page stride between the helper bodies.
pub const HEAP_ACCEL_CODE_STRIDE: u64 = 0x1000;

/// Size of the helper code window: `HeapAlloc`, `HeapFree`, two spare pages.
pub const HEAP_ACCEL_CODE_SIZE: u64 = 4 * HEAP_ACCEL_CODE_STRIDE;

// ── per-thread heap cache (thread-local freelists) ────────────────────

/// Number of heap cache blocks: one per TEB slot (the primary thread plus one
/// per worker TEB), so a cache block is recycled exactly when its thread's TEB
/// page is.
pub const HEAP_TCACHE_SLOT_COUNT: usize = 65;

/// Bytes between two cache blocks.
///
/// Larger than [`HEAP_TCACHE_BLOCK_SIZE`] on purpose: a block starts on a
/// 1 KiB boundary, which keeps every `{ head, tail, count }` entry 32-byte
/// aligned and clear of the next block's entries.
pub const HEAP_TCACHE_SLOT_STRIDE: u64 = 0x400;

/// Size of one thread's cache block: one `{ head, tail, count, pad }` entry per
/// size class.
pub const HEAP_TCACHE_BLOCK_SIZE: u64 = HEAP_SIZE_CLASS_COUNT as u64 * HEAP_TCACHE_ENTRY_STRIDE;

/// Bytes per class entry inside a cache block.
pub const HEAP_TCACHE_ENTRY_STRIDE: u64 = 32;

/// Cache-block offset of a class entry's list head (the newest cached block).
pub const HEAP_TCACHE_HEAD_OFFSET: u64 = 0;

/// Cache-block offset of a class entry's list tail (the oldest cached block).
///
/// Kept so a flush is one `cmpxchg16b` push: the tail's link is the only
/// pointer that has to be spliced onto the shared head, and walking to the last
/// block instead would make the flush O(cache length) in the stub.
pub const HEAP_TCACHE_TAIL_OFFSET: u64 = 8;

/// Cache-block offset of a class entry's block count.
pub const HEAP_TCACHE_COUNT_OFFSET: u64 = 16;

/// Blocks a class may hold before the stub flushes the whole list back to the
/// shared freelist in one push.
///
/// The trade: a deeper cache misses the shared list less often and strands more
/// blocks that other threads could be using, and a flush is one CAS regardless
/// of depth. 32 is two refill batches, so a class that allocates and frees
/// steadily still amortises one shared-list operation over 32 blocks.
pub const HEAP_TCACHE_CAP: u64 = 32;

/// Blocks a stub tries to take from the shared freelist when its cache misses.
///
/// Each refill pop is one `cmpxchg16b`; taking a batch amortises the shared
/// head over `HEAP_TCACHE_REFILL` allocations on the hot path.
pub const HEAP_TCACHE_REFILL: u64 = 16;

const _: () = assert!(HEAP_TCACHE_BLOCK_SIZE <= HEAP_TCACHE_SLOT_STRIDE);
const _: () = assert!(HEAP_TCACHE_HEAD_OFFSET % 8 == 0);
const _: () = assert!(HEAP_TCACHE_TAIL_OFFSET == 8);
const _: () = assert!(HEAP_TCACHE_COUNT_OFFSET == 16);
const _: () = assert!(HEAP_TCACHE_COUNT_OFFSET + 8 <= HEAP_TCACHE_ENTRY_STRIDE);
// The whole cache block for every TEB slot fits one region.
const _: () =
    assert!(HEAP_TCACHE_SLOT_COUNT as u64 * HEAP_TCACHE_SLOT_STRIDE >= HEAP_TCACHE_BLOCK_SIZE);
// The TEB slot is a qword inside the first page, below WIE's TLS array.
const _: () = assert!(TEB_HEAP_TCACHE_OFFSET % 8 == 0);
const _: () = assert!(TEB_HEAP_TCACHE_OFFSET + 8 <= TEB_TLS_SLOTS_OFFSET);

// Compile-time drift gates: every constant is pinned to the guest ABI value
// it encodes, so a mistyped edit fails the build instead of corrupting a
// guest layout (same pattern as `RuntimeMemoryLayout`'s const gate).
const _: () = assert!(TEB_LAST_ERROR_OFFSET == 0x68);
const _: () = assert!(TEB_LAST_ERROR_VA == GS_BASE + 0x68);
const _: () = assert!(TEB_STACK_BASE_OFFSET == 0x08);
const _: () = assert!(TEB_STACK_LIMIT_OFFSET == 0x10);
const _: () = assert!(TEB_SELF_OFFSET == 0x30);
const _: () = assert!(TEB_PEB_OFFSET == 0x60);
const _: () = assert!(TEB_PAGE_SIZE == 0x2000);
// Field offsets are strictly ordered and each is a distinct slot in the page.
const _: () = assert!(TEB_STACK_BASE_OFFSET < TEB_STACK_LIMIT_OFFSET);
const _: () = assert!(TEB_STACK_LIMIT_OFFSET < TEB_SELF_OFFSET);
const _: () = assert!(TEB_SELF_OFFSET < TEB_PEB_OFFSET);
const _: () = assert!(TEB_CLIENT_ID_PROCESS_OFFSET == 0x40);
const _: () = assert!(TEB_CLIENT_ID_THREAD_OFFSET == 0x48);
const _: () = assert!(TEB_SELF_OFFSET < TEB_CLIENT_ID_PROCESS_OFFSET);
const _: () = assert!(TEB_SELF_OFFSET < TEB_TLS_POINTER_OFFSET);
const _: () = assert!(TEB_TLS_POINTER_OFFSET < TEB_PEB_OFFSET);
const _: () = assert!(TEB_PEB_OFFSET < TEB_LAST_ERROR_OFFSET);
// The FLS array starts after every guest-read TEB field (`ReservedForOle` at
// `0x1758` is the last) and ends exactly at the end of the TEB region.
const _: () = assert!(TEB_FLS_SLOTS_OFFSET > 0x1758 + 8);
const _: () = assert!(TEB_FLS_SLOTS_OFFSET > TEB_TLS_SLOTS_OFFSET + TEB_TLS_SLOT_COUNT * 8);
const _: () = assert!(CRT_GUEST_BASE == 0x0000_0000_6800_0000);
const _: () = assert!(CRT_FILE_STDIN == CRT_GUEST_BASE);
const _: () = assert!(CRT_FILE_STDOUT == CRT_GUEST_BASE + 0x100);
const _: () = assert!(CRT_FILE_STDERR == CRT_GUEST_BASE + 0x200);
const _: () = assert!(CRT_ENVIRON_PTR_SLOT == CRT_GUEST_BASE + 0x300);
const _: () = assert!(CRT_ARGV_PTR_SLOT == CRT_GUEST_BASE + 0x308);
const _: () = assert!(CRT_ARGC_SLOT == CRT_GUEST_BASE + 0x310);
const _: () = assert!(CRT_COMMODE_SLOT == CRT_GUEST_BASE + 0x318);
const _: () = assert!(CRT_FMODE_SLOT == CRT_GUEST_BASE + 0x320);
const _: () = assert!(CRT_ACMDLN_PTR_SLOT == CRT_GUEST_BASE + 0x328);
const _: () = assert!(CRT_WARGV_PTR_SLOT == CRT_GUEST_BASE + 0x330);
const _: () = assert!(CRT_WENVIRON_PTR_SLOT == CRT_GUEST_BASE + 0x338);
const _: () = assert!(CRT_FORMAT_SCRATCH == CRT_GUEST_BASE + 0x340);
const _: () = assert!(CRT_ARGV_TABLE == CRT_GUEST_BASE + 0x400);
const _: () = assert!(CRT_ARGV_STRINGS == CRT_GUEST_BASE + 0x500);
const _: () = assert!(CRT_PAGE_END == CRT_GUEST_BASE + 0x1000);
const _: () = assert!(LARGE_THRESHOLD == 65_536);
const _: () = assert!(HEAP_CTRL_BUMP_OFFSET == 0);
const _: () = assert!(HEAP_CTRL_HEAD_BASE == 16);
const _: () = assert!(HEAP_CTRL_HEAD_STRIDE == 16);
const _: () = assert!(HEAP_CTRL_TAG_OFFSET == 8);
const _: () = assert!(HEAP_CTRL_SIZE == 16 + HEAP_SIZE_CLASS_COUNT * 16);
// Every head cell is 16-byte aligned inside the control page, which is what
// `cmpxchg16b` requires, and the whole block fits that page (`guest_heap_ctrl`
// is one 4 KiB region).
const _: () = assert!(HEAP_CTRL_HEAD_BASE % 16 == 0);
const _: () = assert!(HEAP_CTRL_HEAD_STRIDE % 16 == 0);
const _: () = assert!(HEAP_CTRL_SIZE <= 0x1000);
const _: () = assert!(HEAP_BLOCK_HEADER_SIZE == 8);
const _: () = assert!(HEAP_PAYLOAD_ALIGN == 16);
// Created-heap metadata: the stubs reach every field with a `disp32` off the
// handle, so the offsets are pinned here.
const _: () = assert!(HEAP_CTL_LIMIT_OFFSET == 0x1F0);
const _: () = assert!(HEAP_CTL_MAGIC_OFFSET == 0x1F8);
const _: () = assert!(HEAP_CTL_FLAGS_OFFSET == 0x200);
const _: () = assert!(HEAP_CTL_LO_OFFSET == 0x208);
const _: () = assert!(HEAP_CTL_WINDOW_END_OFFSET == 0x210);
const _: () = assert!(HEAP_CTL_MAX_OFFSET == 0x218);
const _: () = assert!(HEAP_CTL_SEQ_OFFSET == 0x228);
// The metadata tail starts above the allocator core (heads end at
// `HEAP_CTRL_SIZE`) and the whole block stays inside one page, which is what
// makes a handle through `+0x228` readable without a fault on any in-window
// value.
const _: () = assert!(HEAP_CTL_LIMIT_OFFSET >= HEAP_CTRL_SIZE as u64);
const _: () = assert!(HEAP_CTL_SEQ_OFFSET + 8 <= HEAP_CTL_BLOCK_SIZE);
// `cmpxchg16b` on a head cell requires a 16-byte-aligned operand, and the
// block base is the only thing that decides a cell's alignment.
const _: () = assert!(HEAP_CTL_BLOCK_SIZE % HEAP_CTRL_HEAD_STRIDE == 0);
const _: () = assert!(HEAP_CTL_BLOCK_SIZE % 16 == 0);
const _: () = assert!(HEAP_CTL_WINDOW_BASE % 0x1000 == 0);
const _: () = assert!(HEAP_CTL_WINDOW_SIZE == 0x8_0000);
const _: () = assert!(HEAP_CTL_WINDOW_BASE + HEAP_CTL_WINDOW_SIZE <= HEAP_ACCEL_CODE_BASE);
const _: () = assert!(HEAP_ACCEL_CODE_BASE % 0x1000 == 0);
const _: () = assert!(HEAP_STUB_MAX_BYTES == HEAP_ACCEL_CODE_STRIDE);
const _: () = assert!(HEAP_ACCEL_CODE_SIZE == 4 * HEAP_ACCEL_CODE_STRIDE);
const _: () = assert!(HEAP_GROWABLE_WINDOW % HEAP_SEGMENT_GROW == 0);
// The arena window starts exactly where the default shadow heap ends and does
// not reach into the 0x7000_… area WIE's hook window and stub tables live in.
const _: () = assert!(HEAP_ARENA_WINDOW_BASE == 0x2_8000_0000);
const _: () = assert!(HEAP_ARENA_WINDOW_BASE + HEAP_ARENA_WINDOW_SIZE < 0x7000_0000_0000);
const _: () = assert!(HEAP_ARENA_WINDOW_BASE % 0x1_0000 == 0);
const _: () = assert!(HEAP_ARENA_WINDOW_SIZE % HEAP_GROWABLE_WINDOW == 0);
const _: () = assert!(HEAP_SEGMENT_GROW % 0x1000 == 0);
const _: () = assert!(HEAP_FIXED_WINDOW_MIN % 0x1000 == 0);
const _: () = assert!(HEAP_FIXED_WINDOW_MIN >= HEAP_SEGMENT_GROW / 16);
const _: () = assert!(HEAP_FIXED_MAX_BLOCK > LARGE_THRESHOLD);
const _: () = assert!(
    HEAP_CREATE_FLAGS
        == HEAP_NO_SERIALIZE
            | HEAP_GENERATE_EXCEPTIONS
            | HEAP_ZERO_MEMORY
            | HEAP_CREATE_ENABLE_EXECUTE
);
const _: () = assert!(HEAP_CTL_MAGIC == 0x5749_4548_5F43_544C);
const _: () = assert!(matches!(
    SIZE_CLASSES,
    [
        16, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 3072, 4096, 6144, 8192,
        12288, 16384, 24576, 32768, 49152, 65536
    ]
));

#[cfg(test)]
mod tests {
    use super::*;

    /// TEB layout: last-error slot sits at GS base + 0x68, exactly as the
    /// micro-stub matcher and the guest-stub table expect.
    #[test]
    fn teb_last_error_va_matches_guest_abi() {
        assert_eq!(TEB_LAST_ERROR_OFFSET, 0x68);
        assert_eq!(TEB_LAST_ERROR_VA, GS_BASE + 0x68);
    }

    /// TEB field offsets: the standard x64 NT_TIB/TEB layout that the session
    /// initializer and the per-thread TEB init (`crate::teb`) both write.
    /// Ordering and in-page placement are pinned by the module-level const
    /// gates; this test documents the values.
    #[test]
    fn teb_field_offsets_match_guest_abi() {
        assert_eq!(TEB_STACK_BASE_OFFSET, 0x08);
        assert_eq!(TEB_STACK_LIMIT_OFFSET, 0x10);
        assert_eq!(TEB_SELF_OFFSET, 0x30);
        assert_eq!(TEB_CLIENT_ID_PROCESS_OFFSET, 0x40);
        assert_eq!(TEB_CLIENT_ID_THREAD_OFFSET, 0x48);
        assert_eq!(TEB_TLS_POINTER_OFFSET, 0x58);
        assert_eq!(TEB_PEB_OFFSET, 0x60);
        assert_eq!(TEB_PAGE_SIZE, 0x2000);
    }

    /// The per-thread FLS array: 256 eight-byte slots in the tail of the TEB's
    /// second page, clear of every guest-read TEB field.
    #[test]
    fn teb_fls_slots_fill_the_second_page_tail() {
        assert_eq!(TEB_FLS_SLOTS_OFFSET, 0x1800);
        assert_eq!(TEB_FLS_SLOT_COUNT, 256);
        assert_eq!(TEB_FLS_SLOTS_OFFSET + TEB_FLS_SLOT_COUNT * 8, 0x2000);
        assert_eq!(
            TEB_PAGE_SIZE,
            usize::try_from(TEB_PAGE_SIZE_U64).unwrap_or(0x2000)
        );
        // No overlap with the `ReservedForOle` handle the guest DLLs read (the
        // module-level const gate pins this; the test documents it).
        assert_eq!(TEB_FLS_SLOTS_OFFSET - 0x1758, 0xa8);
    }

    /// CRT data page: every named slot lands at the offset the runtime session,
    /// the UCRT handlers, and the FILE* cookie stubs all assume.
    #[test]
    fn crt_page_slots_match_guest_abi() {
        assert_eq!(CRT_FILE_STDIN, CRT_GUEST_BASE);
        assert_eq!(CRT_FILE_STDOUT, CRT_GUEST_BASE + 0x100);
        assert_eq!(CRT_FILE_STDERR, CRT_GUEST_BASE + 0x200);
        assert_eq!(CRT_ENVIRON_PTR_SLOT, CRT_GUEST_BASE + 0x300);
        assert_eq!(CRT_ARGV_PTR_SLOT, CRT_GUEST_BASE + 0x308);
        assert_eq!(CRT_ARGC_SLOT, CRT_GUEST_BASE + 0x310);
        assert_eq!(CRT_COMMODE_SLOT, CRT_GUEST_BASE + 0x318);
        assert_eq!(CRT_FMODE_SLOT, CRT_GUEST_BASE + 0x320);
        assert_eq!(CRT_ACMDLN_PTR_SLOT, CRT_GUEST_BASE + 0x328);
        assert_eq!(CRT_WARGV_PTR_SLOT, CRT_GUEST_BASE + 0x330);
        assert_eq!(CRT_WENVIRON_PTR_SLOT, CRT_GUEST_BASE + 0x338);
        assert_eq!(CRT_FORMAT_SCRATCH, CRT_GUEST_BASE + 0x340);
        assert_eq!(CRT_ARGV_TABLE, CRT_GUEST_BASE + 0x400);
        assert_eq!(CRT_ARGV_STRINGS, CRT_GUEST_BASE + 0x500);
        assert_eq!(CRT_PAGE_END, CRT_GUEST_BASE + 0x1000);
    }

    /// Heap size classes: the exact ladder both `GuestHeap` (winapi) and the
    /// in-guest `malloc`/`free` helpers round against; the last class equals
    /// the large threshold.
    #[test]
    fn heap_size_classes_are_canonical() {
        let expected: [u64; 24] = [
            16, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048, 3072, 4096, 6144,
            8192, 12288, 16384, 24576, 32768, 49152, 65536,
        ];
        assert_eq!(SIZE_CLASSES, expected);
        assert_eq!(HEAP_SIZE_CLASS_COUNT, 24);
        assert!(SIZE_CLASSES.iter().all(|&c| c >= 16 && c % 16 == 0));
        assert!(SIZE_CLASSES.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(SIZE_CLASSES.last().copied(), Some(LARGE_THRESHOLD));
        assert_eq!(LARGE_THRESHOLD, 65_536);
    }

    /// Heap control block geometry shared by the host `GuestHeap` and the
    /// in-guest heap accelerator: an atomic bump cursor, padding, and one
    /// 16-byte `{ head, tag }` cell per size class.
    #[test]
    fn heap_control_block_layout_matches() {
        assert_eq!(HEAP_CTRL_BUMP_OFFSET, 0);
        assert_eq!(HEAP_CTRL_HEAD_BASE, 16);
        assert_eq!(HEAP_CTRL_HEAD_STRIDE, 16);
        assert_eq!(HEAP_CTRL_TAG_OFFSET, 8);
        assert_eq!(HEAP_CTRL_SIZE, 16 + 24 * 16);
        assert_eq!(HEAP_BLOCK_HEADER_SIZE, 8);
        assert_eq!(HEAP_PAYLOAD_ALIGN, 16);
    }

    /// A created heap's control block: the same allocator core as the process
    /// heap (bump cursor at +0, 24 `{ head, tag }` cells from +0x10), with the
    /// per-heap metadata in the page's tail so one instruction per field can be
    /// emitted for either kind of heap.
    #[test]
    fn created_heap_control_block_matches_the_stub_layout() {
        assert_eq!(HEAP_CTL_WINDOW_BASE, 0x0000_7000_00B0_0000);
        assert_eq!(HEAP_CTL_BLOCK_SIZE, 0x1000);
        assert_eq!(HEAP_CTL_BLOCK_COUNT, 128);
        assert_eq!(HEAP_CTL_WINDOW_SIZE, 0x8_0000);
        // The core is the process heap's, unchanged: a stub that has an address
        // in `r13` uses the same displacements for both heaps.
        assert_eq!(HEAP_CTRL_BUMP_OFFSET, 0);
        assert_eq!(HEAP_CTRL_HEAD_BASE, 16);
        assert_eq!(HEAP_CTRL_SIZE, 400);
        assert!(HEAP_CTL_LIMIT_OFFSET >= HEAP_CTRL_SIZE as u64);
        // Field offsets the emitters hard-code as displacements.
        assert_eq!(HEAP_CTL_LIMIT_OFFSET, 0x1F0);
        assert_eq!(HEAP_CTL_MAGIC_OFFSET, 0x1F8);
        assert_eq!(HEAP_CTL_FLAGS_OFFSET, 0x200);
        assert_eq!(HEAP_CTL_LO_OFFSET, 0x208);
        assert_eq!(HEAP_CTL_WINDOW_END_OFFSET, 0x210);
        assert_eq!(HEAP_CTL_MAX_OFFSET, 0x218);
        assert_eq!(HEAP_CTL_SEQ_OFFSET, 0x228);
        assert!(HEAP_CTL_SEQ_OFFSET + 8 <= HEAP_CTL_BLOCK_SIZE);
        // Arena growth granularity: a growable window that is a whole number of
        // growth chunks, and chunks that are page multiples.
        assert_eq!(HEAP_GROWABLE_WINDOW, 0x0800_0000);
        assert_eq!(HEAP_ARENA_WINDOW_BASE, 0x0000_0002_8000_0000);
        assert_eq!(HEAP_ARENA_WINDOW_SIZE, 0x8000_0000);
        // Sixteen growable heaps fit, and the window sits above the shadow heap.
        assert_eq!(HEAP_ARENA_WINDOW_SIZE / HEAP_GROWABLE_WINDOW, 16);
        assert!(HEAP_ARENA_WINDOW_BASE + HEAP_ARENA_WINDOW_SIZE < 0x7000_0000_0000);
        assert_eq!(HEAP_SEGMENT_GROW, 0x10_0000);
        assert!(HEAP_GROWABLE_WINDOW.is_multiple_of(HEAP_SEGMENT_GROW));
        assert!(HEAP_SEGMENT_GROW.is_multiple_of(0x1000));
        assert!(HEAP_FIXED_WINDOW_MIN.is_multiple_of(0x1000));
        assert_eq!(HEAP_FIXED_MAX_BLOCK, 0x7_FFF8);
        // The helper bodies own one page each, and the code window is clear of
        // the control-block window.
        assert_eq!(HEAP_ACCEL_CODE_BASE, 0x0000_7000_00E0_0000);
        assert!(HEAP_CTL_WINDOW_BASE + HEAP_CTL_WINDOW_SIZE <= HEAP_ACCEL_CODE_BASE);
        assert_eq!(HEAP_STUB_MAX_BYTES, HEAP_ACCEL_CODE_STRIDE);
        assert!(HEAP_ACCEL_CODE_SIZE >= 2 * HEAP_ACCEL_CODE_STRIDE);
        assert_eq!(HEAP_CTL_MAGIC, 0x5749_4548_5F43_544C);
        assert_eq!(HEAP_CREATE_FLAGS, 0x0004_000B);
        assert_eq!(HEAP_ZERO_MEMORY, 0x8);
    }

    /// Per-thread cache geometry, and the TEB slot that points at it: the
    /// block fits its slot, every entry is aligned for the host's u64 atomics,
    /// and the pointer slot stays inside the span WIE owns in the TEB.
    #[test]
    fn heap_thread_cache_layout_matches() {
        assert_eq!(HEAP_TCACHE_SLOT_COUNT, 65);
        assert_eq!(HEAP_TCACHE_ENTRY_STRIDE, 32);
        assert_eq!(HEAP_TCACHE_BLOCK_SIZE, 24 * 32);
        assert_eq!(HEAP_TCACHE_SLOT_STRIDE, 0x400);
        assert!(HEAP_TCACHE_BLOCK_SIZE <= HEAP_TCACHE_SLOT_STRIDE);
        assert_eq!(HEAP_TCACHE_HEAD_OFFSET, 0);
        assert_eq!(HEAP_TCACHE_TAIL_OFFSET, 8);
        assert_eq!(HEAP_TCACHE_COUNT_OFFSET, 16);
        assert_eq!(HEAP_TCACHE_CAP, 32);
        assert_eq!(HEAP_TCACHE_REFILL, 16);
        // The flush leaves head == 0 and tail must agree, so a refill batch
        // smaller than the cap is what keeps a flush from landing on an empty
        // list.
        assert!(HEAP_TCACHE_REFILL <= HEAP_TCACHE_CAP);
        assert_eq!(TEB_HEAP_TCACHE_OFFSET, 0xDF8);
        assert!(TEB_HEAP_TCACHE_OFFSET + 8 <= TEB_TLS_SLOTS_OFFSET);
        assert!(TEB_HEAP_TCACHE_OFFSET + 8 <= TEB_PAGE_SIZE_U64);
    }
}
