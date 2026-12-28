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
//! directory; not one of `TlsAlloc`'s, as on Windows), and the per-thread block (template bytes + `SizeOfZeroFill` zeros). A loader that
//! skips them hands the guest a NULL `ThreadLocalStoragePointer` and the first
//! `thread_local` access in the image dies on `read of 8 bytes at 0x0` — the
//! fault Electron/VSCodium reported at `+0x34c3077`.
//!
//! The slot array is at the start of the thread's window and has
//! [`MAX_IMAGES`] entries: VLC loads more plugins with TLS than the 64 slots
//! the TEB has for `TlsAlloc`.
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

/// Entries of a thread's slot array.
const MAX_IMAGES: usize = 512;

/// Bytes of a thread's slot array.
const SLOT_ARRAY_SIZE: u64 = 512 * 8;
const _: () = assert!(SLOT_ARRAY_SIZE as usize == MAX_IMAGES * 8);

/// [`TLS_THREAD_AREA_SIZE`] as `u64`.
fn thread_area_size() -> u64 {
    u64::try_from(TLS_THREAD_AREA_SIZE).unwrap_or(0)
}

/// One image with a TLS directory. Its index is its position in
/// [`TlsRegistry::images`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageTls {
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
    /// Block VA per registered image, by index (`None` until this thread has
    /// one).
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
                next: base.saturating_add(SLOT_ARRAY_SIZE),
                blocks: Vec::new(),
            },
        );
        Ok(base)
    }
}

/// Attach one thread: give its TEB a data block for every image that owns a TLS
/// index, and point `ThreadLocalStoragePointer` at the thread's slot array.
///
/// The TEB is expected to be freshly initialized. Calling it twice for the same TEB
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
    let array = state.module_state.tls.ensure_area(teb_va)?;
    engine
        .mem_write(
            PerThreadTeb::new(teb_va).tls_pointer_va(),
            &array.to_le_bytes(),
        )
        .context("failed to publish the TLS slot array")?;
    let images: Vec<ImageTls> = state.module_state.tls.images.clone();
    for (index, image) in images.iter().enumerate() {
        publish_block(engine, state, teb_va, index, &image.seed)?;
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

/// Ensure `teb_va` has a block for one image and that its slot array points at
/// it.
fn publish_block(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    teb_va: u64,
    index: usize,
    seed: &[u8],
) -> Result<()> {
    let array = state.module_state.tls.ensure_area(teb_va)?;
    let slot = array.saturating_add(u64::try_from(index)?.saturating_mul(8));
    let existing = state
        .module_state
        .tls
        .threads
        .get(&teb_va)
        .and_then(|thread| thread.blocks.get(index))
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
            if thread.blocks.len() <= index {
                thread.blocks.resize(index.saturating_add(1), None);
            }
            let Some(entry) = thread.blocks.get_mut(index) else {
                anyhow::bail!("TLS block list for TEB {teb_va:#x} did not grow to slot {index}");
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

/// Register an image's `IMAGE_DIRECTORY_ENTRY_TLS`: allocate its TLS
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
/// The template or index slot is outside the image, or a guest write fails.
pub fn register_image(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    image_base: u64,
    directory: &wie_pe::PeTlsDirectory,
) -> Result<()> {
    let index = state.module_state.tls.images.len();
    if index >= MAX_IMAGES {
        tracing::warn!(
            limit = MAX_IMAGES,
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
        crate::guest_memory::write_u32(engine, index_va, u32::try_from(index)?)
            .with_context(|| format!("failed to write TLS index at {index_va:#x}"))?;
    }

    let callbacks_va = match directory.callbacks_rva {
        0 => 0,
        rva => image_base
            .checked_add(rva)
            .context("TLS callbacks VA overflow")?,
    };
    state.module_state.tls.images.push(ImageTls {
        seed: seed.clone(),
        image_base,
        callbacks_va,
    });
    // The calling thread always has a TEB; every other attached thread gets its
    // block here so none of them can run into a NULL slot.
    let threads: Vec<u64> = state.module_state.tls.threads.keys().copied().collect();
    for teb_va in threads {
        publish_block(engine, state, teb_va, index, &seed)?;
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

    /// The slot array the TEB points at.
    fn slot_array(cpu: &mut IcedCpu, teb_va: u64) -> u64 {
        read_u64(cpu, PerThreadTeb::new(teb_va).tls_pointer_va())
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

        // The image's `_tls_index` is the first one.
        assert_eq!(read_u64(&mut cpu, IMAGE_BASE + INDEX_RVA) & 0xffff_ffff, 0);
        assert_eq!(state.kernel.threads.tls_index_count, 0, "not TlsAlloc's");

        let tls_pointer = slot_array(&mut cpu, TEB_BASE);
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

        let array = slot_array(&mut cpu, TEB_BASE);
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

        // A thread that attaches later has its slot array filled by that.
        attach_thread(&mut cpu, &mut state, OTHER_TEB).expect("attach worker");
        let worker_array = slot_array(&mut cpu, OTHER_TEB);
        let worker_block = read_u64(&mut cpu, worker_array);
        assert_ne!(worker_block, 0, "late attach must publish the block");
        let primary_array = slot_array(&mut cpu, TEB_BASE);
        assert_ne!(
            worker_block,
            read_u64(&mut cpu, primary_array),
            "each thread owns its own block"
        );

        // Image loaded after both threads attached: both get a slot 1 block.
        let late = [0x33_u8, 0x44];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &late)
            .expect("write late template");
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&late, 0))
            .expect("register late image");
        for teb in [TEB_BASE, OTHER_TEB] {
            let array = slot_array(&mut cpu, teb);
            let block = read_u64(&mut cpu, array + 8);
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

        let array = slot_array(&mut cpu, TEB_BASE);
        let block = read_u64(&mut cpu, array);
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
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("re-attach");

        assert_eq!(slot_array(&mut cpu, TEB_BASE), array);
        let reused = read_u64(&mut cpu, array);
        assert_eq!(reused, block);
        let mut seeded = [0_u8; 4];
        cpu.mem_read(reused, &mut seeded).expect("read block");
        assert_eq!(seeded, template, "block must be re-seeded, not inherited");
    }

    /// VLC loads more than 64 plugins with TLS. Past the array an image is
    /// refused instead of written over the blocks.
    #[test]
    fn many_images_have_a_slot_and_none_is_past_the_array() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [7_u8; 4];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        for _ in 0..=MAX_IMAGES {
            register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
                .expect("register image");
        }
        assert_eq!(state.module_state.tls.image_count(), MAX_IMAGES);
        let array = slot_array(&mut cpu, TEB_BASE);
        let last = read_u64(&mut cpu, array + SLOT_ARRAY_SIZE - 8);
        let first = read_u64(&mut cpu, array);
        assert_eq!(first, array + SLOT_ARRAY_SIZE);
        for block in [first, last] {
            let mut seeded = [0_u8; 4];
            cpu.mem_read(block, &mut seeded).expect("read block");
            assert_eq!(seeded, template);
        }
    }

    /// `TlsAlloc`'s slots and the images' are different arrays: an image that
    /// loads after the guest took dynamic slots leaves them alone.
    #[test]
    fn dynamic_slots_and_images_do_not_share_indices() {
        let mut cpu = cpu();
        let mut state = state(&mut cpu);
        let template = [0x21_u8, 0x42, 0x63, 0x84];
        cpu.mem_write(IMAGE_BASE + TEMPLATE_RVA, &template)
            .expect("write template");
        attach_thread(&mut cpu, &mut state, TEB_BASE).expect("attach");
        state.kernel.threads.tls_index_count = 3;
        register_image(&mut cpu, &mut state, IMAGE_BASE, &directory(&template, 0))
            .expect("register image");
        assert_eq!(read_u64(&mut cpu, IMAGE_BASE + INDEX_RVA) & 0xffff_ffff, 0);
        let dynamic = PerThreadTeb::new(TEB_BASE).tls_slot_va(0).expect("slot 0");
        assert_eq!(read_u64(&mut cpu, dynamic), 0);
        assert_eq!(state.kernel.threads.tls_index_count, 3);
    }
}
