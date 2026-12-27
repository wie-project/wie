//! Loader-provided static TLS ("`__declspec(thread)`") for guest images.
//!
//! A guest module with an `IMAGE_DIRECTORY_ENTRY_TLS` accesses its thread-local
//! data through the layout the Windows loader builds for it:
//!
//! ```text
//! mov rdx, gs:[58h]        ; TEB.ThreadLocalStoragePointer → the slot array
//! mov rcx, _tls_index      ; this image's process TLS index
//! mov rcx, [rdx + rcx*8]   ; this thread's data block for that image
//! lea rax, [rcx + offset]  ; the variable itself
//! ```
//!
//! Both halves are the loader's job: the index (`AddressOfIndex` in the TLS
//! directory, and the same process-wide index space `TlsAlloc` draws from), and
//! the per-thread block (template bytes + `SizeOfZeroFill` zeros). A loader that
//! skips them hands the guest a NULL `ThreadLocalStoragePointer` and the first
//! `thread_local` access in the image dies on `read of 8 bytes at 0x0` — the
//! fault Electron/VSCodium reported at `+0x34c3077`.
//!
//! The slot array itself is inside the TEB ([`TEB_TLS_SLOTS_OFFSET`], 64 slots),
//! which [`wie_cpu::PerThreadTeb::init`] points
//! `TEB.ThreadLocalStoragePointer` at, so no separate first-level array is
//! needed and an image index is also usable by `TlsGetValue`/`TlsSetValue`.
//!
//! Blocks are carved from one arena ([`RuntimeMemoryLayout::tls_blocks`]) with
//! [`TLS_THREAD_AREA_SIZE`] per thread; a recycled TEB
//! ([`wie_cpu::TebPool::release`]) reuses its own area, so the arena bounds
//! threads (65 TEB slots), not the number of threads ever created.
//!
//! [`callbacks`] lists an image's TLS callbacks (`AddressOfCallbacks`), which
//! `dll_lifecycle` calls when a thread starts and ends: the C++ runtime
//! destroys a thread's `thread_local` objects from one.
//!
//! shortcut: they are not called for the process, whose C runtime start-up code
//! does the same work; call them there when a guest registers its own.

use anyhow::{Context, Result};
use foldhash::HashMap;
use foldhash::HashMapExt;
use wie_cpu::guest_layout::{TEB_TLS_SLOT_COUNT, TEB_TLS_SLOTS_OFFSET};
use wie_cpu::{CpuEngine, PerThreadTeb};

use crate::state::WinApiState;

/// Guest window owned by one thread: the first-level array's targets (one block
/// per image with a TLS directory) come from here.
///
/// 64 KiB fits 65 TEB slots into a 4 MiB arena while leaving room for tens of
/// images per thread; the VSCodium image's own template is 2000 bytes.
pub const TLS_THREAD_AREA_SIZE: usize = 64 * 1024;

/// Alignment of a carved TLS block (the x64 ABI's largest scalar alignment).
const TLS_BLOCK_ALIGN: u64 = 16;

/// [`TLS_THREAD_AREA_SIZE`] as `u64`.
fn thread_area_size() -> u64 {
    u64::try_from(TLS_THREAD_AREA_SIZE).unwrap_or(0)
}

/// One image that owns a process TLS index.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageTls {
    /// The process TLS index written into the image's `_tls_index` slot.
    index: u32,
    /// Template plus zero fill: exactly what every thread's block is seeded
    /// with. Read out of the *mapped* image, so it already carries this load's
    /// relocations.
    seed: Vec<u8>,
    /// Runtime base of the image, 0 once it is unloaded.
    image_base: u64,
    /// Guest address of its null-terminated callback array, or 0.
    callbacks_va: u64,
}

/// One thread's window of TLS blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadTls {
    /// First VA of the thread's [`TLS_THREAD_AREA_SIZE`] window.
    base: u64,
    /// Next free byte in that window.
    next: u64,
    /// Block VA per registered image, position-aligned with
    /// [`TlsRegistry::images`] (`None` until this thread has one).
    ///
    /// Keyed by image *slot*, never by the image's process TLS index: that index
    /// shares `TlsAlloc`'s space and is dense only if no guest allocated a
    /// dynamic slot first.
    blocks: Vec<Option<u64>>,
}

/// Process-wide static-TLS state: the arena, the images that own an index, and
/// every attached thread's blocks.
///
/// Lives in [`crate::state::ModuleState`] beside `loaded_modules`, because both
/// halves are loader state: a newly loaded image has to reach every existing
/// thread, and every new thread has to reach every loaded image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TlsRegistry {
    /// Arena `[base, base + size)` the per-thread windows are carved from.
    base: u64,
    /// One past the arena's last byte.
    end: u64,
    /// Next uncarved VA.
    next: u64,
    /// Images with a TLS directory, in index order.
    images: Vec<ImageTls>,
    /// Per-thread windows, keyed by TEB VA (a recycled TEB reuses its window).
    threads: HashMap<u64, ThreadTls>,
}

impl TlsRegistry {
    /// Registry over an unallocated guest arena (mapped before first use).
    #[must_use]
    pub fn new(base: u64, size: usize) -> Self {
        let size = u64::try_from(size).unwrap_or(0);
        Self {
            base,
            end: base.saturating_add(size),
            next: base,
            images: Vec::new(),
            threads: HashMap::new(),
        }
    }

    /// Number of images that own a TLS index.
    #[must_use]
    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Number of threads with a TLS window.
    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.threads.len()
    }

    /// The image at `image_base` is unloaded: its callbacks are gone.
    pub(crate) fn forget_image(&mut self, image_base: u64) {
        for image in &mut self.images {
            if image.image_base == image_base {
                image.image_base = 0;
            }
        }
    }

    /// Base of every loaded image that has callbacks.
    pub(crate) fn images_with_callbacks(&self) -> impl Iterator<Item = u64> {
        self.images
            .iter()
            .filter(|image| image.image_base != 0 && image.callbacks_va != 0)
            .map(|image| image.image_base)
    }

    /// Carve one `bytes`-sized block for `image` in the thread window at
    /// `area_base`, growing the window if this is the first block.
    fn carve_block(&mut self, teb_va: u64, bytes: u64) -> Result<u64> {
        let limit = bytes
            .max(1)
            .checked_next_multiple_of(TLS_BLOCK_ALIGN)
            .context("TLS block size overflow")?;
        let area_base = self.ensure_area(teb_va)?;
        let area_end = area_base.saturating_add(thread_area_size());
        let Some(thread) = self.threads.get_mut(&teb_va) else {
            anyhow::bail!("TLS area for TEB {teb_va:#x} vanished after allocation");
        };
        let aligned = thread
            .next
            .checked_next_multiple_of(TLS_BLOCK_ALIGN)
            .context("TLS block alignment overflow")?;
        let block = aligned;
        let next = aligned
            .checked_add(limit)
            .context("TLS block end overflow")?;
        if next > area_end {
            anyhow::bail!(
                "thread TLS area exhausted at TEB {teb_va:#x}: needs {limit} more bytes past {next:#x} (area ends {area_end:#x})"
            );
        }
        thread.next = next;
        Ok(block)
    }

    /// The thread's window base, carving an untouched (zero-address) one when
    /// this is the thread's first registration.
    fn ensure_area(&mut self, teb_va: u64) -> Result<u64> {
        if let Some(thread) = self.threads.get(&teb_va) {
            return Ok(thread.base);
        }
        let base = self.next;
        let next = base
            .checked_add(thread_area_size())
            .context("TLS area end overflow")?;
        if next > self.end {
            anyhow::bail!(
                "static-TLS arena exhausted: no room for the {TLS_THREAD_AREA_SIZE}-byte window of TEB {teb_va:#x} in [{:#x}, {:#x})",
                self.base,
                self.end
            );
        }
        self.next = next;
        self.threads.insert(
            teb_va,
            ThreadTls {
                base,
                next: base,
                blocks: Vec::new(),
            },
        );
        Ok(base)
    }
}

/// Attach one thread: give its TEB a data block for every image that owns a TLS
/// index, and publish each block pointer in that TEB's slot array.
///
/// The TEB is expected to be freshly initialized ([`PerThreadTeb::init`] zeroes
/// the slot array and points `ThreadLocalStoragePointer` at it), so a recycled
/// TEB cannot inherit a peer's block pointers. Calling it twice for the same TEB
/// is idempotent in effect: the existing window and blocks are reused and
/// re-seeded from the templates.
///
/// # Errors
/// A guest-memory write fails, or the arena has no room for this thread.
pub fn attach_thread(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    teb_va: u64,
) -> Result<()> {
    // An image loaded later has to find this thread, so the window is claimed
    // even while no image owns an index yet.
    state.module_state.tls.ensure_area(teb_va)?;
    let images: Vec<ImageTls> = state.module_state.tls.images.clone();
    for (image_slot, image) in images.iter().enumerate() {
        publish_block(engine, state, teb_va, image_slot, image.index, &image.seed)?;
    }
    if !images.is_empty() {
        tracing::debug!(
            teb = format_args!("{teb_va:#x}"),
            images = images.len(),
            "static TLS attached"
        );
    }
    Ok(())
}

/// Ensure `teb_va` has a block for one image and that the TEB points at it.
///
/// `image_slot` is the image's position in [`TlsRegistry::images`], `index` its
/// process TLS index. The two differ whenever the guest called `TlsAlloc`
/// before the image loaded — the index space is shared — so the block list is
/// addressed by slot and the TEB's array entry by index.
fn publish_block(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    teb_va: u64,
    image_slot: usize,
    index: u32,
    seed: &[u8],
) -> Result<()> {
    let slot = PerThreadTeb::new(teb_va)
        .tls_slot_va(u64::from(index))
        .with_context(|| format!("static TLS index {index} exceeds the TEB slot array"))?;
    let existing = state
        .module_state
        .tls
        .threads
        .get(&teb_va)
        .and_then(|thread| thread.blocks.get(image_slot))
        .copied()
        .flatten();
    let block = match existing {
        Some(block) => {
            // A recycled TEB reuses its blocks, but the contents belong to the
            // previous thread: re-seed from the template.
            block
        }
        None => {
            let block = state
                .module_state
                .tls
                .carve_block(teb_va, u64::try_from(seed.len()).unwrap_or(0))?;
            let Some(thread) = state.module_state.tls.threads.get_mut(&teb_va) else {
                anyhow::bail!("TLS area for TEB {teb_va:#x} vanished after allocation");
            };
            if thread.blocks.len() <= image_slot {
                thread.blocks.resize(image_slot.saturating_add(1), None);
            }
            let Some(entry) = thread.blocks.get_mut(image_slot) else {
                anyhow::bail!(
                    "TLS block list for TEB {teb_va:#x} did not grow to slot {image_slot}"
                );
            };
            *entry = Some(block);
            block
        }
    };
    engine
        .mem_write(block, seed)
        .with_context(|| format!("failed to seed thread TLS block at {block:#x}"))?;
    engine
        .mem_write(slot, &block.to_le_bytes())
        .with_context(|| format!("failed to publish thread TLS slot at {slot:#x}"))?;
    Ok(())
}

/// Register an image's `IMAGE_DIRECTORY_ENTRY_TLS`: allocate its process TLS
/// index, write that index into the image's `AddressOfIndex` slot, and give the
/// calling thread its data block.
///
/// Every already-attached thread gets its block too, which is what real Windows
/// does when a module with static TLS is loaded after threads started: their
/// GS-relative access must resolve as soon as the module is loaded, not on their
/// next spawn.
///
/// `image_base` is the image's *runtime* base (a relocated DLL's differs from
/// its preferred base), and the template is read from guest memory there — which
/// already carries this load's relocations.
///
/// # Errors
/// The template or index slot is outside the image, a guest write fails, or the
/// process already owns all [`TEB_TLS_SLOT_COUNT`] indices.
pub fn register_image(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    image_base: u64,
    directory: &wie_pe::PeTlsDirectory,
) -> Result<()> {
    let index = state.kernel.threads.tls_index_count;
    if index >= u32::try_from(TEB_TLS_SLOT_COUNT).unwrap_or(u32::MAX) {
        tracing::warn!(
            index,
            limit = TEB_TLS_SLOT_COUNT,
            "static TLS index space exhausted; image TLS left unallocated"
        );
        return Ok(());
    }

    // Template + zero fill, read out of the mapped image. Both are required to
    // already be inside the image: a directory pointing outside it is malformed.
    let raw_len = usize::try_from(directory.raw_data_size).context("TLS template size")?;
    let zero_fill = usize::try_from(directory.size_of_zero_fill).context("TLS zero fill")?;
    let mut seed = vec![0_u8; raw_len.saturating_add(zero_fill)];
    if raw_len > 0 {
        let template_va = image_base
            .checked_add(directory.raw_data_rva)
            .context("TLS template VA overflow")?;
        let template = seed.get_mut(..raw_len).context("TLS template slice")?;
        engine
            .mem_read(template_va, template)
            .with_context(|| format!("failed to read TLS template at {template_va:#x}"))?;
    }

    if directory.index_rva != 0 {
        let index_va = image_base
            .checked_add(directory.index_rva)
            .context("TLS index VA overflow")?;
        crate::guest_memory::write_u32(engine, index_va, index)
            .with_context(|| format!("failed to write TLS index at {index_va:#x}"))?;
    }

    let callbacks_va = match directory.callbacks_rva {
        0 => 0,
        rva => image_base
            .checked_add(rva)
            .context("TLS callbacks VA overflow")?,
    };
    state.module_state.tls.images.push(ImageTls {
        index,
        seed,
        image_base,
        callbacks_va,
    });
    state.kernel.threads.tls_index_count = index.saturating_add(1);

    // The block list is addressed by the image's slot, not its index: `index`
    // is the shared process TLS index and can be past the end of `images` as
    // soon as the guest called `TlsAlloc` (Audacity's Qt does, and qwindows.dll
    // then failed to load with "TLS image vanished after registration").
    let image_slot = state.module_state.tls.images.len().saturating_sub(1);
    let seed = state
        .module_state
        .tls
        .images
        .get(image_slot)
        .map(|image| image.seed.clone())
        .context("TLS image vanished after registration")?;

    // The calling thread always has a TEB; every other attached thread gets its
    // block here so none of them can run into a NULL slot.
    let threads: Vec<u64> = state.module_state.tls.threads.keys().copied().collect();
    for teb_va in threads {
        publish_block(engine, state, teb_va, image_slot, index, &seed)?;
    }

    tracing::debug!(
        image_base = format_args!("{image_base:#x}"),
        index,
        template = raw_len,
        zero_fill,
        threads = state.module_state.tls.thread_count(),
        "static TLS registered"
    );
    Ok(())
}

/// The TLS callbacks of the image at `image_base`, in call order.
pub(crate) fn callbacks(
    engine: &mut dyn CpuEngine,
    registry: &TlsRegistry,
    image_base: u64,
) -> Vec<u64> {
    /// More than any linker emits; a bound for an array without its end.
    const MAX_CALLBACKS: u64 = 64;
    let mut found = Vec::new();
    for image in &registry.images {
        if image.image_base != image_base || image.callbacks_va == 0 {
            continue;
        }
        let entries = (0..MAX_CALLBACKS).map_while(|index| {
            let va = image.callbacks_va.checked_add(index * 8)?;
            let entry = crate::guest_memory::read_u64(engine, va).ok()?;
            (entry != 0).then_some(entry)
        });
        found.extend(entries);
    }
    found
}

/// Guest VA of the TEB's first-level TLS array for a thread at `teb_va`.
///
/// Exposed for tests and for handlers that want to inspect a slot without
/// going through [`PerThreadTeb`].
#[must_use]
pub const fn teb_tls_array_va(teb_va: u64) -> u64 {
    teb_va.saturating_add(TEB_TLS_SLOTS_OFFSET)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::state::tests::winapi_state_default;
    use wie_cpu::{IcedCpu, RwxPerms};

    const ARENA_BASE: u64 = 0x0000_7000_0050_0000;
    const TEB_BASE: u64 = 0x0000_0000_7EFD_0000;
    const IMAGE_BASE: u64 = 0x0000_0001_4000_0000;
    const TEMPLATE_RVA: u64 = 0x5000;
    const INDEX_RVA: u64 = 0x4000;

    /// A CPU with the TLS arena, a TEB and room for an image's template.
    fn cpu() -> IcedCpu {
        let mut cpu = IcedCpu::open_x86_64();
        cpu.mem_map(ARENA_BASE, 65 * TLS_THREAD_AREA_SIZE, RwxPerms::READ_WRITE)
            .expect("map TLS arena");
        cpu.mem_map(
            TEB_BASE,
            wie_cpu::guest_layout::TEB_PAGE_SIZE,
            RwxPerms::READ_WRITE,
        )
        .expect("map TEB");
        cpu.mem_map(IMAGE_BASE, 0x10_000, RwxPerms::READ_WRITE)
            .expect("map image");
        cpu
    }

    fn state(cpu: &mut IcedCpu) -> WinApiState {
        let mut state = winapi_state_default();
        state.module_state.tls = TlsRegistry::new(ARENA_BASE, 65 * TLS_THREAD_AREA_SIZE);
        let teb = PerThreadTeb::new(TEB_BASE);
        teb.init(
            cpu,
            &wie_cpu::TebInit {
                stack_top: 0x2000_0000,
                stack_limit: 0x1F80_0000,
                deallocation_stack: 0x1F80_0000,
                peb_va: 0x0000_0000_7EFD_2000,
                client_process_id: u64::from(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID),
                client_thread_id: 0x5678,
            },
        )
        .expect("init TEB");
        state
    }

    fn directory(template: &[u8], zero_fill: u32) -> wie_pe::PeTlsDirectory {
        wie_pe::PeTlsDirectory {
            raw_data_rva: TEMPLATE_RVA,
            raw_data_size: u64::try_from(template.len()).unwrap(),
            index_rva: INDEX_RVA,
            callbacks_rva: 0,
            size_of_zero_fill: u64::from(zero_fill),
        }
    }

    fn read_u64(cpu: &mut IcedCpu, va: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        cpu.mem_read(va, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }

    /// The primary-thread path end to end: registering an image writes its
    /// index into `AddressOfIndex`, and the GS-relative decode a compiler emits
    /// (`[gs:[0x58] + index*8]` → block) reaches the template bytes.
    #[test]
    fn register_image_publishes_index_and_block_for_the_attached_thread() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0xAA_u8, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");

        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach primary thread");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 8))
            .expect("register image");

        // The image's `_tls_index` is the process's first TLS index.
        assert_eq!(read_u64(&mut cpu, IMAGE_BASE + INDEX_RVA) & 0xffff_ffff, 0);
        assert_eq!(state.kernel.threads.tls_index_count, 1);

        let tls_pointer = read_u64(
            &mut cpu,
            TEB_BASE + wie_cpu::guest_layout::TEB_TLS_POINTER_OFFSET,
        );
        assert_eq!(
            tls_pointer,
            teb_tls_array_va(TEB_BASE),
            "TLS pointer → slot array"
        );
        let block = read_u64(&mut cpu, tls_pointer);
        assert_ne!(block, 0, "slot 0 must hold this thread's block");
        assert!(
            (ARENA_BASE..ARENA_BASE + 65 * thread_area_size()).contains(&block),
            "block {block:#x} must come from the TLS arena"
        );

        let mut seeded = vec![0_u8; template.len() + 8];
        cpu.mem_read(block, &mut seeded).expect("read block");
        assert_eq!(&seeded[..template.len()], &template);
        assert!(
            seeded[template.len()..].iter().all(|byte| *byte == 0),
            "SizeOfZeroFill bytes must be zero"
        );
    }

    /// A second image gets the next index and its own block, so two modules'
    /// thread-locals never alias one block.
    #[test]
    fn two_images_get_distinct_indices_and_blocks() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let first = [1_u8, 2, 3, 4];
        let second = [5_u8, 6, 7, 8];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &first)
            .expect("write first template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&first, 0))
            .expect("register first");
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &second)
            .expect("write second template");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&second, 0))
            .expect("register second");

        assert_eq!(state.kernel.threads.tls_index_count, 2);
        let array = teb_tls_array_va(TEB_BASE);
        let first_block = read_u64(&mut cpu, array);
        let second_block = read_u64(&mut cpu, array + 8);
        assert_ne!(first_block, 0);
        assert_ne!(second_block, 0);
        assert_ne!(first_block, second_block);
        let mut first_bytes = [0_u8; 4];
        cpu.mem_read(first_block, &mut first_bytes)
            .expect("read first block");
        assert_eq!(first_bytes, first);
        let mut second_bytes = [0_u8; 4];
        cpu.mem_read(second_block, &mut second_bytes)
            .expect("read second block");
        assert_eq!(second_bytes, second);
    }

    /// A worker that attaches after the image was registered still gets the
    /// block for it — and a worker that attached before another image loads
    /// gets the new block at load time.
    #[test]
    fn attach_after_registration_and_registration_after_attach_both_publish() {
        const OTHER_TEB: u64 = 0x0000_7000_0040_C000;
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0x11_u8, 0x22];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        cpu.mem_map(
            OTHER_TEB,
            wie_cpu::guest_layout::TEB_PAGE_SIZE,
            RwxPerms::READ_WRITE,
        )
        .expect("map worker TEB");
        PerThreadTeb::new(OTHER_TEB)
            .init(
                &mut cpu,
                &wie_cpu::TebInit {
                    stack_top: 0x2010_0000,
                    stack_limit: 0x2000_0000,
                    deallocation_stack: 0x2000_0000,
                    peb_va: 0x0000_0000_7EFD_2000,
                    client_process_id: u64::from(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID),
                    client_thread_id: 0x5678,
                },
            )
            .expect("init worker TEB");

        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach primary");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
            .expect("register image");

        // Thread that attaches later: its own slot array is empty at init and
        // filled by attach.
        let worker_array = teb_tls_array_va(OTHER_TEB);
        assert_eq!(read_u64(&mut cpu, worker_array), 0);
        attach_thread(&mut cpu, &mut state, OTHER_TEB).expect("attach worker");
        let worker_block = read_u64(&mut cpu, worker_array);
        assert_ne!(worker_block, 0, "late attach must publish the block");
        assert_ne!(
            worker_block,
            read_u64(&mut cpu, teb_tls_array_va(TEB_BASE)),
            "each thread owns its own block"
        );

        // Image loaded after both threads attached: both get a slot 1 block.
        let late = [0x33_u8, 0x44];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &late)
            .expect("write late template");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&late, 0))
            .expect("register late image");
        for teb in [TEB_BASE, OTHER_TEB] {
            let block = read_u64(&mut cpu, teb_tls_array_va(teb) + 8);
            assert_ne!(block, 0, "existing threads get the late image's block");
            let mut seeded = [0_u8; 2];
            cpu.mem_read(block, &mut seeded).expect("read late block");
            assert_eq!(seeded, late);
        }
        assert_eq!(state.module_state.tls.image_count(), 2);
        assert_eq!(state.module_state.tls.thread_count(), 2);
    }

    /// A recycled TEB re-seeds its blocks from the template instead of
    /// inheriting the previous thread's data.
    #[test]
    fn recycled_teb_reseeds_its_blocks() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0x5A_u8; 4];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
            .expect("register image");

        let block = read_u64(&mut cpu, teb_tls_array_va(TEB_BASE));
        cpu.mem_write(block, &[0xFF_u8; 4])
            .expect("dirty the block like the previous thread");
        PerThreadTeb::new(TEB_BASE)
            .init(
                &mut cpu,
                &wie_cpu::TebInit {
                    stack_top: 0x2000_0000,
                    stack_limit: 0x1F80_0000,
                    deallocation_stack: 0x1F80_0000,
                    peb_va: 0x0000_0000_7EFD_2000,
                    client_process_id: u64::from(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID),
                    client_thread_id: 0x5678,
                },
            )
            .expect("re-init the recycled TEB");
        assert_eq!(read_u64(&mut cpu, teb_tls_array_va(TEB_BASE)), 0);
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("re-attach");

        let reused = read_u64(&mut cpu, teb_tls_array_va(TEB_BASE));
        assert_ne!(reused, 0);
        let mut seeded = [0_u8; 4];
        cpu.mem_read(reused, &mut seeded).expect("read block");
        assert_eq!(seeded, template, "block must be re-seeded, not inherited");
    }

    /// The index space is the TEB's 64-slot array: a 65th image is refused
    /// instead of alias-indexed onto slot 0.
    #[test]
    fn index_space_is_capped_at_the_teb_slot_count() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0_u8; 4];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        for _ in 0..TEB_TLS_SLOT_COUNT {
            register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
                .expect("register image");
        }
        assert_eq!(
            u64::from(state.kernel.threads.tls_index_count),
            TEB_TLS_SLOT_COUNT
        );
        // The 65th registration is a no-op, not an aliased slot.
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
            .expect("over-cap registration must not fail the load");
        assert_eq!(
            u64::from(state.kernel.threads.tls_index_count),
            TEB_TLS_SLOT_COUNT
        );
        assert_eq!(state.module_state.tls.image_count(), 64);
    }

    /// Static image indices and `TlsAlloc` share one process index space, so an
    /// image loaded after the guest allocated dynamic slots has a TLS index past
    /// the end of the image list. Registration must file the block under the
    /// image's *slot* and publish it at its *index*: looking the image up by
    /// index is what made Audacity's `qwindows.dll` fail to load with
    /// "TLS image vanished after registration" once Qt had called `TlsAlloc`.
    #[test]
    fn registration_with_dynamic_tls_slots_taken_publishes_the_image_block() {
        const OTHER_TEB: u64 = 0x0000_7000_0040_C000;
        /// Dynamic slots the guest took before the image loaded.
        const TAKEN: u32 = 3;
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0x21_u8, 0x42, 0x63, 0x84];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        state.kernel.threads.tls_index_count = TAKEN;

        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
            .expect("register an image whose index is not its image count");

        // The image takes the next process index and writes it into its own
        // `AddressOfIndex`, so its `__declspec(thread)` accesses read slot 3.
        let index = read_u64(&mut cpu, IMAGE_BASE + INDEX_RVA) & 0xffff_ffff;
        assert_eq!(index, u64::from(TAKEN));
        let array = teb_tls_array_va(TEB_BASE);
        let block = read_u64(&mut cpu, array + u64::from(TAKEN) * 8);
        assert_ne!(block, 0, "slot {TAKEN} must hold this thread's block");
        for dynamic in 0..u64::from(TAKEN) {
            assert_eq!(
                read_u64(&mut cpu, array + dynamic * 8),
                0,
                "a dynamic slot must stay untouched"
            );
        }
        let mut seeded = [0_u8; 4];
        cpu.mem_read(block, &mut seeded).expect("read block");
        assert_eq!(seeded, template);

        // Re-attaching the same thread reuses that block instead of carving a
        // second one behind the image's back.
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("re-attach");
        assert_eq!(
            read_u64(&mut cpu, array + u64::from(TAKEN) * 8),
            block,
            "a re-attach must not move the block"
        );

        // A thread that attaches afterwards gets its own block at the same slot.
        cpu.mem_map(
            OTHER_TEB,
            wie_cpu::guest_layout::TEB_PAGE_SIZE,
            RwxPerms::READ_WRITE,
        )
        .expect("map worker TEB");
        PerThreadTeb::new(OTHER_TEB)
            .init(
                &mut cpu,
                &wie_cpu::TebInit {
                    stack_top: 0x2010_0000,
                    stack_limit: 0x2000_0000,
                    deallocation_stack: 0x2000_0000,
                    peb_va: 0x0000_0000_7EFD_2000,
                    client_process_id: u64::from(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID),
                    client_thread_id: 0x5678,
                },
            )
            .expect("init worker TEB");
        attach_thread(&mut cpu, &mut state, OTHER_TEB).expect("attach worker");
        let worker_block = read_u64(&mut cpu, teb_tls_array_va(OTHER_TEB) + u64::from(TAKEN) * 8);
        assert_ne!(worker_block, 0, "the late thread gets the image's block");
        assert_ne!(worker_block, block, "each thread owns its own block");
        let mut worker_seeded = [0_u8; 4];
        cpu.mem_read(worker_block, &mut worker_seeded)
            .expect("read worker block");
        assert_eq!(worker_seeded, template);
    }
}
