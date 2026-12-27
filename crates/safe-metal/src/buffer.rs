//! A GPU buffer.
//!
//! # GPU hazards are the caller's job
//!
//! Metal does not synchronize CPU writes against GPU reads. Writing a buffer
//! while a committed command buffer may still read it is a data race on the GPU
//! side, and nothing in this type can see it: [`Buffer::write`] is a plain
//! `memcpy` into unified memory the GPU also maps. A frame's uploads therefore
//! belong in a per-frame region of a [`crate::ring::RingBuffer`] slot, and that
//! slot may only be reused once [`crate::command::FramesInFlight`] reports the
//! command buffer that read it has finished.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{MTLBuffer, MTLDevice, MTLResource, MTLResourceOptions, MTLStorageMode};

use crate::device::Device;
use crate::error::{Error, Result, check_range};

/// Where a buffer's storage lives.
///
/// Apple Silicon has a single unified memory pool, so `MTLStorageModeManaged`
/// (an Intel-Mac concept: explicitly synchronizing CPU and GPU copies) does not
/// exist here and is not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageMode {
    /// Unified memory the CPU and the GPU both map. [`Buffer::write`] and
    /// [`Buffer::read`] work on it; the usual choice for uploads and per-frame
    /// constants.
    Shared,
    /// GPU-only memory. The fastest place for render targets and static data the
    /// CPU never touches; [`Buffer::write`] and [`Buffer::read`] return
    /// [`Error::InvalidArgument`] for it.
    Private,
}

impl StorageMode {
    pub(crate) fn to_resource_options(self) -> MTLResourceOptions {
        match self {
            Self::Shared => MTLResourceOptions::StorageModeShared,
            Self::Private => MTLResourceOptions::StorageModePrivate,
        }
    }

    fn resource_options(self) -> MTLResourceOptions {
        self.to_resource_options()
    }
}

/// A GPU buffer.
pub struct Buffer {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLBuffer>>,
    /// Length in bytes, cached so bounds checks need no Metal call.
    pub(crate) len: u64,
}

#[expect(
    unsafe_code,
    reason = "MTLBuffer's documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: MTLBuffer is documented as safe to use from multiple threads —
// `-[MTLDevice newBufferWithLength:options:]` may be called concurrently and a
// buffer may be read from any thread. Synchronization between a CPU write and a
// GPU read is not part of that guarantee and is the caller's job (see the
// module docs); missing it is a data race, not a memory-safety violation of
// this type.
unsafe impl Send for Buffer {}

#[expect(
    unsafe_code,
    reason = "MTLBuffer's documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above. `&Buffer` only ever starts a Metal copy or a `memcpy` into
// storage Metal itself keeps alive for the buffer's lifetime.
unsafe impl Sync for Buffer {}

impl Buffer {
    /// Allocate `len` zeroed-or-undefined bytes in `storage`.
    ///
    /// `len` must be non-zero (Metal refuses to create a zero-length buffer) and
    /// must not exceed the device's maximum buffer length.
    pub fn new(device: &Device, len: u64, storage: StorageMode) -> Result<Self> {
        check_allocation(device, len)?;
        let ns_len = to_ns(len)?;
        let raw = device
            .raw()
            .newBufferWithLength_options(ns_len, storage.resource_options())
            .ok_or(Error::Creation("buffer"))?;
        Ok(Self { raw, len })
    }

    /// Allocate a buffer holding a copy of `data`, in `storage`.
    ///
    /// `data` must be non-empty. Requires [`StorageMode::Shared`]: Metal's
    /// `newBufferWithBytes:length:options:` cannot populate
    /// [`StorageMode::Private`] directly (passing `Private` returns
    /// [`Error::InvalidArgument`]; allocate a `Private` buffer with
    /// [`Self::new`] and upload via [`crate::blit::BlitEncoder`] instead).
    pub fn with_data<T: bytemuck::Pod>(
        device: &Device,
        data: &[T],
        storage: StorageMode,
    ) -> Result<Self> {
        if storage == StorageMode::Private {
            return Err(Error::InvalidArgument(
                "Buffer::with_data requires StorageMode::Shared; blit into a Private buffer instead",
            ));
        }
        let bytes = bytemuck::cast_slice(data);
        let len = bytes_len(bytes)?;
        check_allocation(device, len)?;
        let raw = alloc_with_bytes(device, bytes, storage)?;
        Ok(Self { raw, len })
    }

    /// Let the GPU use `len` bytes of host memory at `base` in place, without a
    /// copy. `owner` keeps that memory alive and is dropped when Metal is done
    /// with the buffer, which can be after this value is gone.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `len` is zero, and [`Error::Creation`]
    /// when Metal refuses the range: both ends must be page-aligned.
    ///
    /// # Safety
    ///
    /// `base..base + len` must stay mapped readable and writable for as long as
    /// `owner` lives.
    #[expect(unsafe_code, reason = "Metal takes the caller's memory by raw pointer")]
    pub unsafe fn over_pages<T: Send + Sync + 'static>(
        device: &Device,
        base: std::ptr::NonNull<u8>,
        len: u64,
        owner: T,
    ) -> Result<Self> {
        check_allocation(device, len)?;
        let owner = std::sync::Mutex::new(Some(owner));
        let release = block2::RcBlock::new(move |_: std::ptr::NonNull<std::ffi::c_void>, _| {
            drop(
                owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take(),
            );
        });
        // SAFETY: the caller promises the range outlives `owner`, which the
        // deallocator block holds until Metal has released the buffer.
        let raw = unsafe {
            device
                .raw()
                .newBufferWithBytesNoCopy_length_options_deallocator(
                    base.cast(),
                    to_ns(len)?,
                    StorageMode::Shared.resource_options(),
                    Some(&release),
                )
        }
        .ok_or(Error::Creation("buffer over host pages"))?;
        Ok(Self { raw, len })
    }

    /// Wrap an already-allocated `MTLBuffer` (e.g. sub-allocated from a `Heap`).
    pub(crate) fn from_raw(raw: Retained<ProtocolObject<dyn MTLBuffer>>, len: u64) -> Self {
        Self { raw, len }
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLBuffer> {
        &self.raw
    }

    /// Length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the buffer has zero length.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copy `data` into the buffer at byte `offset`.
    ///
    /// The copy is a byte copy, so `offset` need not be aligned to
    /// `align_of::<T>()` — only the byte range is validated. Needs
    /// [`StorageMode::Shared`]; a `Private` buffer returns
    /// [`Error::InvalidArgument`].
    ///
    /// Writing a range a committed command buffer still reads is a GPU-side data
    /// race this type cannot detect; see the module docs.
    pub fn write<T: bytemuck::Pod>(&self, offset: u64, data: &[T]) -> Result<()> {
        self.write_bytes(offset, bytemuck::cast_slice(data))
    }

    /// Copy the buffer's bytes at `offset` into `out`.
    ///
    /// The copy is a byte copy, so `offset` need not be aligned to
    /// `align_of::<T>()`. Needs [`StorageMode::Shared`]; a `Private` buffer
    /// returns [`Error::InvalidArgument`].
    ///
    /// Reading a range a committed command buffer is writing returns whatever
    /// the GPU has produced so far, on top of the hazard in the module docs:
    /// only read after [`crate::command::FramesInFlight`] says the work landed.
    pub fn read<T: bytemuck::Pod>(&self, offset: u64, out: &mut [T]) -> Result<()> {
        self.read_bytes(offset, bytemuck::cast_slice_mut(out))
    }

    /// Copy `src` into the buffer at byte `offset`.
    ///
    /// The byte-level form of [`Buffer::write`], for data that is not
    /// `bytemuck::Pod`. Needs [`StorageMode::Shared`]; a `Private` buffer
    /// returns [`Error::InvalidArgument`]. The same GPU-side hazard applies.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] when `offset + src.len()` leaves the buffer.
    pub fn write_bytes(&self, offset: u64, src: &[u8]) -> Result<()> {
        self.check_cpu_visible()?;
        check_range("buffer write", offset, bytes_len(src)?, self.len)?;
        copy_in(&self.raw, offset, src)
    }

    /// Copy the buffer's bytes at `offset` into `dst`.
    ///
    /// The byte-level form of [`Buffer::read`], for data that is not
    /// `bytemuck::Pod`. Needs [`StorageMode::Shared`]; a `Private` buffer
    /// returns [`Error::InvalidArgument`].
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] when `offset + dst.len()` leaves the buffer.
    pub fn read_bytes(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        self.check_cpu_visible()?;
        check_range("buffer read", offset, bytes_len(dst)?, self.len)?;
        copy_out(&self.raw, offset, dst)
    }

    /// The GPU virtual address Metal currently maps this buffer at
    /// (`gpuAddress`).
    ///
    /// Stable for the buffer's lifetime and usable as a shader's
    /// `device`-pointer argument; it belongs to the GPU's address space, so a
    /// CPU dereference of it is undefined. Requires macOS 15 or later, where
    /// Metal added the query.
    pub fn gpu_address(&self) -> u64 {
        self.raw.gpuAddress()
    }

    /// Set the debug label Metal shows in a GPU capture.
    pub fn set_label(&self, label: Option<&str>) {
        let ns_label = label.map(NSString::from_str);
        self.raw.setLabel(ns_label.as_deref());
    }

    /// Reject CPU access to storage the CPU cannot address.
    fn check_cpu_visible(&self) -> Result<()> {
        if self.raw.storageMode() == MTLStorageMode::Shared {
            Ok(())
        } else {
            Err(Error::InvalidArgument(
                "buffer storage is not CPU-visible; use a Shared buffer",
            ))
        }
    }
}

impl std::fmt::Debug for Buffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Buffer")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// Reject lengths Metal would either refuse (zero) or truncate (past the
/// device's maximum).
fn check_allocation(device: &Device, len: u64) -> Result<()> {
    if len == 0 {
        return Err(Error::InvalidArgument("buffer length must be non-zero"));
    }
    let max_len = u64::try_from(device.raw().maxBufferLength()).unwrap_or(u64::MAX);
    check_range("buffer allocation", 0, len, max_len)
}

fn bytes_len(bytes: &[u8]) -> Result<u64> {
    u64::try_from(bytes.len()).map_err(|_| Error::InvalidArgument("byte count exceeds u64"))
}

fn to_ns(value: u64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| Error::InvalidArgument("byte count does not fit the platform's NSUInteger"))
}

#[expect(
    unsafe_code,
    reason = "Metal copies the initial contents straight out of a Rust slice"
)]
fn alloc_with_bytes(
    device: &Device,
    bytes: &[u8],
    storage: StorageMode,
) -> Result<Retained<ProtocolObject<dyn MTLBuffer>>> {
    let ptr = std::ptr::NonNull::new(bytes.as_ptr().cast_mut().cast())
        .ok_or(Error::InvalidArgument("buffer data must be non-empty"))?;
    let ns_len = to_ns(bytes_len(bytes)?)?;
    // SAFETY: `ptr` points at `bytes.len()` initialized bytes that outlive this
    // call, and Metal copies them before returning; `storage` only decides where
    // the copy lands.
    unsafe {
        device
            .raw()
            .newBufferWithBytes_length_options(ptr, ns_len, storage.resource_options())
    }
    .ok_or(Error::Creation("buffer"))
}

#[expect(
    unsafe_code,
    reason = "writing a Metal buffer is a raw memcpy into device memory"
)]
fn copy_in(raw: &ProtocolObject<dyn MTLBuffer>, offset: u64, bytes: &[u8]) -> Result<()> {
    let offset = to_ns(offset)?;
    // SAFETY: the caller checked `offset + bytes.len()` against the buffer's
    // length, and `contents` is valid for that many bytes in Shared storage.
    // `bytes` is a borrowed Rust slice, so it cannot alias this buffer's memory.
    unsafe {
        let base = raw.contents().as_ptr().cast::<u8>();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(offset), bytes.len());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "reading a Metal buffer is a raw memcpy out of device memory"
)]
fn copy_out(raw: &ProtocolObject<dyn MTLBuffer>, offset: u64, bytes: &mut [u8]) -> Result<()> {
    let offset = to_ns(offset)?;
    // SAFETY: the caller checked `offset + bytes.len()` against the buffer's
    // length, `contents` is valid for that many bytes in Shared storage, and
    // `bytes`—being a `&mut [u8]` from a different object—cannot overlap it.
    unsafe {
        let base = raw.contents().as_ptr().cast::<u8>();
        std::ptr::copy_nonoverlapping(base.add(offset), bytes.as_mut_ptr(), bytes.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    fn err(result: Result<()>) -> Error {
        match result {
            Ok(()) => panic!("expected an error"),
            Err(err) => err,
        }
    }

    #[test]
    fn write_read_round_trip() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 256, StorageMode::Shared).unwrap();
        let data = [1u32, 2, 3, 4];
        buffer.write(0, &data).unwrap();
        let mut back = [0u32; 4];
        buffer.read(0, &mut back).unwrap();
        assert_eq!(back, data);
        assert_eq!(buffer.len(), 256);
    }

    /// The GPU writes the caller's own memory, and that memory is let go only
    /// once Metal has dropped the buffer.
    #[test]
    #[expect(unsafe_code, reason = "the function under test is unsafe")]
    fn a_buffer_over_pages_is_the_callers_memory() {
        const PAGE: usize = 16 * 1024;
        let Some(device) = device() else {
            return;
        };
        #[repr(align(16384))]
        struct Pages([u8; PAGE]);
        let owner = std::sync::Arc::new(Pages([0; PAGE]));
        let base = std::ptr::NonNull::from(&owner.0).cast::<u8>();
        // SAFETY: `owner` keeps the page alive and is handed over.
        let buffer = unsafe {
            Buffer::over_pages(&device, base, 16_384, std::sync::Arc::clone(&owner)).unwrap()
        };
        let queue = device.new_command_queue().unwrap();
        let commands = queue.command_buffer().unwrap();
        let blit = crate::blit::begin(&commands).unwrap();
        blit.fill_buffer(&buffer, 0, 16_384, 0xAB).unwrap();
        blit.end();
        drop(buffer);
        assert!(std::sync::Arc::strong_count(&owner) == 2);
        commands.commit().wait_until_completed();
        // SAFETY: the page is alive and the GPU has finished writing it.
        assert_eq!(unsafe { base.add(PAGE - 1).read_volatile() }, 0xAB);
    }

    #[test]
    fn unaligned_offset_is_a_byte_copy() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 64, StorageMode::Shared).unwrap();
        buffer.write(2, &[0xABu16, 0xCD]).unwrap();
        let mut back = [0u16; 2];
        buffer.read(2, &mut back).unwrap();
        assert_eq!(back, [0xAB, 0xCD]);
    }

    #[test]
    fn write_out_of_bounds_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 16, StorageMode::Shared).unwrap();
        let error = err(buffer.write(12, &[0u32, 0]));
        assert!(
            matches!(
                error,
                Error::OutOfBounds {
                    start: 12,
                    len: 8,
                    limit: 16,
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn read_out_of_bounds_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 16, StorageMode::Shared).unwrap();
        let mut out = [0u32; 1];
        assert!(matches!(
            err(buffer.read(16, &mut out)),
            Error::OutOfBounds { .. }
        ));
    }

    #[test]
    fn offset_overflow_is_out_of_bounds_not_a_panic() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 16, StorageMode::Shared).unwrap();
        assert!(matches!(
            err(buffer.write(u64::MAX, &[0u32])),
            Error::OutOfBounds { .. }
        ));
        assert!(matches!(
            err(buffer.read(u64::MAX, &mut [0u32; 1])),
            Error::OutOfBounds { .. }
        ));
    }

    #[test]
    fn private_buffer_write_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 256, StorageMode::Private).unwrap();
        assert!(matches!(
            err(buffer.write(0, &[0u32])),
            Error::InvalidArgument(_)
        ));
        assert!(matches!(
            err(buffer.read(0, &mut [0u32; 1])),
            Error::InvalidArgument(_)
        ));
    }

    #[test]
    fn with_data_rejects_private_storage() {
        let Some(device) = device() else {
            return;
        };
        assert!(matches!(
            Buffer::with_data(&device, &[1u8, 2, 3, 4], StorageMode::Private),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn with_data_round_trip() {
        let Some(device) = device() else {
            return;
        };
        let data = [7u8, 8, 9];
        let buffer = Buffer::with_data(&device, &data, StorageMode::Shared).unwrap();
        assert_eq!(buffer.len(), 3);
        let mut back = [0u8; 3];
        buffer.read(0, &mut back).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn zero_length_is_rejected() {
        let Some(device) = device() else {
            return;
        };
        assert!(matches!(
            Buffer::new(&device, 0, StorageMode::Shared),
            Err(Error::InvalidArgument(_))
        ));
        let empty: [u32; 0] = [];
        assert!(matches!(
            Buffer::with_data(&device, &empty, StorageMode::Shared),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn byte_copies_round_trip_and_check_bounds() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 8, StorageMode::Shared).unwrap();
        // An unaligned, partial write: the byte form has no alignment rule.
        buffer.write_bytes(3, &[9, 8, 7]).unwrap();
        let mut back = [0u8; 8];
        buffer.read_bytes(0, &mut back).unwrap();
        assert_eq!(back, [0, 0, 0, 9, 8, 7, 0, 0]);

        assert!(matches!(
            buffer.write_bytes(6, &[1, 2, 3]),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            buffer.read_bytes(7, &mut [0u8; 2]),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            buffer.write_bytes(u64::MAX, &[0u8]),
            Err(Error::OutOfBounds { .. })
        ));

        let private = Buffer::new(&device, 8, StorageMode::Private).unwrap();
        assert!(matches!(
            err(private.write_bytes(0, &[1])),
            Error::InvalidArgument(_)
        ));
        assert!(matches!(
            err(private.read_bytes(0, &mut [0u8; 1])),
            Error::InvalidArgument(_)
        ));
    }

    #[test]
    fn gpu_address_is_unique_and_stable() {
        let Some(device) = device() else {
            return;
        };
        let buffer = Buffer::new(&device, 256, StorageMode::Shared).unwrap();
        let address = buffer.gpu_address();
        assert_ne!(address, 0, "Metal reported no GPU address");
        assert!(
            address.is_multiple_of(4),
            "GPU address {address} is not even four-byte aligned"
        );
        assert_eq!(
            address,
            buffer.gpu_address(),
            "the GPU address changed between calls"
        );
        let other = Buffer::new(&device, 256, StorageMode::Shared).unwrap();
        assert_ne!(
            address,
            other.gpu_address(),
            "two live buffers reported one GPU address"
        );
    }

    #[test]
    fn buffer_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Buffer>();
    }
}
