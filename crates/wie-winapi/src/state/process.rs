//! Process, file-I/O, module, and environment state types.

use foldhash::HashMap;
use std::sync::{Arc, Mutex};

use crate::dll_loader;
use crate::guest_heap::GuestHeap;
use crate::vfs::{self, VolumeConfig};

use super::handle_newtype;
use super::window::{FindHandle, ResourceRecord};

// ── Fake-handle newtypes (ADR-003) ─────────────────────────────────────
//
// Zero-cost wrappers over the guest-visible `u64` handle values. They exist so
// the *host-side* allocator counters and lookups cannot mix handle namespaces —
// passing a `ModuleHandle` where a `FileHandle` belongs is a compile error.
// Conversions happen exactly where a `u64` meets the typed store; the guest
// never sees these types (handlers keep raw `u64` registers).

handle_newtype! {
    /// A fake find-file handle (`FindFirstFile` / `FindNextFile`).
    FindFileHandle
}

handle_newtype! {
    /// A fake resource handle (`FindResource` / `LoadResource`).
    ResourceHandle
}

handle_newtype! {
    /// A fake module handle (`LoadLibrary` / `GetModuleHandle`).
    ModuleHandle
}

handle_newtype! {
    /// A fake registry-key handle (`RegOpenKey` / `RegCreateKey`).
    RegistryKeyHandle
}

/// Runtime environment values visible to WinAPI handlers.
#[derive(Debug, Clone, Copy)]
pub struct WinApiEnvironment {
    /// Main module image base.
    pub image_base: u64,

    /// Pointer to ANSI command line string in emulated memory.
    pub command_line_a_ptr: u64,

    /// Pointer to UTF-16 command line string in emulated memory.
    pub command_line_w_ptr: u64,

    /// Pointer to UTF-16 environment strings block in emulated memory.
    pub environment_strings_w_ptr: u64,

    /// Pointer to ANSI module file name string in emulated memory.
    pub module_file_name_a_ptr: u64,

    /// Pointer to UTF-16 module file name string in emulated memory.
    pub module_file_name_w_ptr: u64,

    /// Fake process heap handle.
    pub process_heap_handle: u64,
}

/// Heap and FLS (Fiber-Local Storage) state.
///
/// The process heap itself (`GuestHeap`) lives in a dedicated
/// `Arc<Mutex<GuestHeap>>` shard at the session level (see
/// `wie_runtime::session`), next to the `Mutex<WinApiState>`. `HeapState`
/// keeps a clone of that shard so legacy call sites that only have
/// `&mut WinApiState` still resolve the same heap, but new handlers use
/// `ctx.heap` directly (order `global -> heap` when both are taken).
#[derive(Debug, Clone)]
pub struct HeapState {
    /// Session-level heap shard (clone of `ProcessResources::shared_heap`).
    pub heap: Arc<Mutex<GuestHeap>>,
    /// Next fake `FLS` index.
    pub next_fls_index: u32,
    /// Fake `FLS` slots.
    pub fls_slots: Vec<FlsSlot>,
}

/// File I/O, VFS, and console stdin state.
#[derive(Debug, Clone)]
pub struct FileIoState {
    pub executable_file_size: u64,
    /// Raw main-module file bytes, shared (Arc) — readers only slice them.
    pub executable_file_bytes: Arc<crate::image_file::ImageFile>,
    pub executable_file_cursor: u64,
    pub next_find_handle: FindFileHandle,
    pub find_handles: Vec<FindHandle>,
    pub host_file_mounts: Vec<HostFileMount>,
    pub virtual_files: Vec<VirtualGuestFile>,
    /// Live `MapViewOfFile` views of files, keyed by the view's guest VA. A view
    /// is a private guest copy of the file range, so this record is what keeps
    /// it coherent with the file: handle writes are copied into it, and its own
    /// writes go back to the file on `FlushViewOfFile` / `UnmapViewOfFile`.
    pub file_views: HashMap<u64, FileView>,
    /// Byte-range locks held through `LockFile` / `LockFileEx`.
    ///
    /// WIE runs one guest process over one host filesystem, so this table *is*
    /// the lock manager: two overlapping ranges conflict only if both are
    /// records here. A conflict is what a guest's single-instance check
    /// observes (`ERROR_LOCK_VIOLATION`), and it is the whole point of
    /// implementing the pair rather than returning TRUE unconditionally.
    pub file_locks: Vec<FileByteLock>,
    pub next_resource_handle: ResourceHandle,
    pub resources: Vec<ResourceRecord>,
    pub current_directory_wide: Vec<u16>,
    pub bottle_root: Option<std::path::PathBuf>,
    pub volumes: VolumeConfig,
    pub guest_file_data_next: u64,
    pub guest_io: Option<GuestIoRuntimeConfig>,
    pub stdin_bytes: Vec<u8>,
    pub stdin_cursor: usize,
    pub stdin_mode: GuestStdinMode,
    /// Cached `RT_VERSION` blocks, keyed by lowercase guest path.
    ///
    /// `GetFileVersionInfoSize*` and `GetFileVersionInfo*` are called as a pair
    /// and each reads and parses the whole file; `VerQueryValue` follows. Each
    /// entry carries the host path and the `(len, mtime)` it was read at, so a
    /// file the guest rewrote is re-read instead of served stale (see
    /// [`crate::version::CachedVersionBlock`]).
    pub version_blocks: HashMap<String, crate::version::CachedVersionBlock>,
}

impl FileIoState {
    /// The stored guest current directory as a host string (lossy UTF-16
    /// decode of [`Self::current_directory_wide`]).
    pub(crate) fn cwd_utf8(&self) -> String {
        String::from_utf16_lossy(&self.current_directory_wide)
    }

    /// Re-sync the VFS volume config with the legacy single-volume field.
    ///
    /// `bottle_root` predates the multi-volume [`VolumeConfig`]; both are still
    /// written, so every VFS consumer refreshes the shared view first.
    pub(crate) fn sync_volumes(&mut self) {
        if self.volumes.bottle_root != self.bottle_root {
            self.volumes.bottle_root = self.bottle_root.clone();
        }
    }
}

/// Guest IAT resolver callback: (module name, import name, IAT slot) → fake VA.
type ResolveFn = Box<dyn FnMut(&str, &str, u64) -> anyhow::Result<u64> + Send>;

/// Thread-safe resolver for dynamic DLL imports.
///
/// Wraps a closure behind `Arc<Mutex<…>>` so [`ModuleState`] can derive
/// `Clone` and `Debug` without losing the closure's captured state.
type ImportResolverInner = std::sync::Arc<std::sync::Mutex<ResolveFn>>;

#[derive(Clone)]
pub struct ImportResolver {
    inner: ImportResolverInner,
}

impl std::fmt::Debug for ImportResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportResolver").finish()
    }
}

impl ImportResolver {
    pub fn new(f: ResolveFn) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(f)),
        }
    }

    pub fn resolve(&mut self, lib: &str, name: &str, slot: u64) -> anyhow::Result<u64> {
        // unwrap: the Mutex is not poisoned in practice (single-threaded use).
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)(lib, name, slot)
    }
}

/// DLL loading and export resolution cache.
#[derive(Debug, Clone)]
pub struct ModuleState {
    pub loaded_modules: HashMap<String, dll_loader::LoadedModule>,
    pub import_resolver: Option<ImportResolver>,
    pub get_proc_address_cache: foldhash::HashMap<String, GetProcAddressCacheEntry>,
    pub next_module_handle: ModuleHandle,
    /// Guest-DLL exports a host handler serves instead of the module's own
    /// code, keyed by lowercased `"library!name"`.
    ///
    /// Lives beside `loaded_modules` because it is per-module state: the entry
    /// records the module's own entry point (the fall-through target) and, when
    /// the build dispatches exports through a writable pointer, that slot.
    /// See [`crate::host_exports`].
    pub(crate) host_exports: foldhash::HashMap<String, crate::host_exports::HostExportSite>,
    /// Notifications, dependencies and unloading of the loaded modules.
    pub(crate) lifecycle: crate::dll_lifecycle::DllLifecycle,
    /// Loader-provided static TLS: the process TLS index of every image with a
    /// `IMAGE_DIRECTORY_ENTRY_TLS`, and one data block per thread per image.
    ///
    /// Beside `loaded_modules` because it is the same loader state: a newly
    /// loaded image must reach every existing thread, and every new thread must
    /// reach every loaded image (`gs:[0x58]` decode — see [`crate::tls`]).
    pub tls: crate::tls::TlsRegistry,
    /// What `AddDllDirectory` added; its cookie is the index plus one, so a
    /// removed one leaves its place empty.
    pub(crate) dll_directories: Vec<Option<String>>,
    /// The one of `SetDllDirectory`.
    pub(crate) dll_directory: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProcessState {
    /// This PROCESS's pid: what `GetCurrentProcessId`,
    /// `GetProcessId(GetCurrentProcess())`, `TEB.ClientId.UniqueProcess`,
    /// `PROCESS_BASIC_INFORMATION.UniqueProcessId` and a window's owning pid all
    /// report.
    ///
    /// One value, because a guest that sees two different answers from those
    /// gets it wrong in a way that is hard to attribute: Chromium and Electron
    /// key IPC channel names and shared-memory names on the pid, assert the
    /// child's `GetCurrentProcessId()` equals the parent's
    /// `PROCESS_INFORMATION.dwProcessId`, and log-prefix by it. Root sessions
    /// start at `ROOT_GUEST_PROCESS_ID`; a spawned child gets its own from the
    /// parent's `SyncState::alloc_child_pid`.
    pub process_id: u32,
    /// Pid of the process that spawned this one, or 0 for the root session
    /// (`InheritedFromUniqueProcessId`; Windows reports 0 for a process whose
    /// parent is gone, and the root has no parent in this emulator).
    pub parent_process_id: u32,
    pub last_error: u32,
    pub next_registry_key_handle: RegistryKeyHandle,
    pub registry_keys: Vec<RegistryKey>,
    pub main_module_file_name: String,
    pub main_module_path: String,
    pub main_module_host_dir: Option<std::path::PathBuf>,
    /// The main module's manifest depends on Common Controls 6, so
    /// `comctl32.dll` resolves to the side-by-side copy (see
    /// [`crate::dll_loader::resolve_process_dll_path`]).
    pub common_controls_v6: bool,
    /// The program is of the console subsystem.
    pub console_program: bool,
    pub error_mode: u32,
    /// Ctrl+C and who handles it.
    pub ctrl: crate::console::ctrl::CtrlState,
    /// Win32 process environment, as `(name, value)` in insertion order.
    ///
    /// Kept beside the guest-memory block that `GetEnvironmentStringsW`
    /// returns rather than inside it. Windows draws the same distinction: the
    /// block is a snapshot copy, so a later `SetEnvironmentVariable` is visible
    /// to `GetEnvironmentVariable` without rewriting memory the guest may still
    /// hold a pointer into.
    pub environment: Vec<(String, String)>,
    /// Parsed `RT_DIALOG` templates of the main EXE module.
    ///
    /// The main module does not go through `dll_loader::load_dll`, so its
    /// templates are parsed at session init (mirroring the `LoadedModule`
    /// construction site). `DialogBoxParam` resolves `hInstance == image base`
    /// against this list.
    pub main_module_dialogs: Vec<wie_pe::resources::DialogTemplate>,
    /// Parsed `RT_MENU` templates of the main EXE module.
    ///
    /// Same lifecycle as [`Self::main_module_dialogs`]; `LoadMenuW` resolves
    /// `hInstance == image base` against this list by resource id.
    pub main_module_menus: Vec<wie_pe::resources::MenuTemplate>,
    /// Parsed `RT_STRING` blocks of the main EXE module.
    ///
    /// Same lifecycle as [`Self::main_module_dialogs`]; `LoadStringA/W`
    /// resolves `hInstance == image base` against this list by string id
    /// (`block = (id >> 4) + 1`, `slot = id & 0xF` — block names are 1-based).
    pub main_module_strings: Vec<wie_pe::resources::StringBlock>,
    /// Parsed `RT_ACCELERATOR` tables of the main EXE module.
    ///
    /// Same lifecycle as [`Self::main_module_dialogs`]; `LoadAcceleratorsA/W`
    /// resolves `hInstance == image base` against this list by table id.
    pub main_module_accelerators: Vec<wie_pe::resources::AccelTemplate>,
}

/// Source policy for console `ReadFile(STD_INPUT_HANDLE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuestStdinMode {
    /// Serve only [`WinApiState::stdin_bytes`]; exhausted buffer → EOF (0 bytes).
    ///
    /// Used for `--stdin FILE` and deterministic micro-tests (no TTY hang).
    #[default]
    InjectOnly,
    /// When the buffer is empty, block-fill one host line (Microsoft Learn
    /// default console line input / `ENABLE_LINE_INPUT` approximation).
    LiveHost,
}

/// Runtime-published guest I/O layout (filled by `wie-runtime` at session start).
#[derive(Debug, Clone)]
pub struct GuestIoRuntimeConfig {
    /// Guest VA of the open-file handle table.
    pub table_va: u64,
    /// Guest VA of the file-content mirror arena base.
    pub file_data_base: u64,
    /// Size in bytes of the file-content mirror arena.
    pub file_data_size: usize,
    /// The handle-table slots in use, one bit each.
    pub used_slots: u128,
}

/// One host file exposed to the guest under one or more Windows paths.
#[derive(Debug, Clone)]
pub struct HostFileMount {
    /// Preferred guest path (Windows-style), e.g. `C:\LunarMagic\game.sfc`.
    pub guest_path: String,

    /// Absolute path on the host filesystem.
    pub host_path: std::path::PathBuf,
}

/// NT directory enumeration behind one open directory handle.
///
/// `NtQueryDirectoryFile` is a cursor API: the first call matches the whole mask
/// and each later call on the same handle continues where the previous one
/// stopped, until `STATUS_NO_MORE_FILES`. The matches and the position between
/// calls live here, in [`OpenGuestFile::scan`], so they survive until
/// `CloseHandle` (or a `RestartScan` call re-matches the mask).
#[derive(Debug, Clone)]
pub struct DirScan {
    /// Entries the scan matched, in VFS order (`.` and `..` first).
    pub entries: Vec<vfs::DirEntry>,
    /// How many of them the caller has already received.
    pub cursor: usize,
}

/// One `MapViewOfFile` view of a file (see [`FileIoState::file_views`]).
#[derive(Debug, Clone)]
pub struct FileView {
    /// Guest path of the mapped file.
    pub path: Arc<str>,
    /// Host file behind it, where write-back lands even with no handle open.
    pub host_path: Option<std::path::PathBuf>,
    /// Host identity of the mapped file (see [`OpenGuestFile::host_id`]).
    pub host_id: Option<(u64, u64)>,
    /// File offset of the view's first byte.
    pub offset: u64,
    /// Length of the view in bytes.
    pub len: u64,
    /// Whose the view's bytes are.
    pub bytes: ViewBytes,
}

/// What a [`FileView`] is made of.
#[derive(Debug, Clone)]
pub enum ViewBytes {
    /// A copy nothing goes back to the file from (`FILE_MAP_COPY`).
    Private,
    /// A copy the guest may write through, with its bytes as the file last saw
    /// them. Write-back sends only the bytes the guest changed since, so it never
    /// overwrites file data written through a handle in the meantime.
    Written(Vec<u8>),
    /// Read-only pages that other views of the file may use too.
    Shared(Arc<wie_cpu::SharedPages>),
}

/// One open guest file handle returned by `CreateFile*`.
#[derive(Debug, Clone, Default)]
pub struct OpenGuestFile {
    /// Fake handle value.
    pub handle: u64,

    /// Guest path used to open the file.
    ///
    /// Stored as `Arc<str>` so the many `open_file.path.clone()` in Read/Write
    /// / SetFilePointer / SetEndOfFile hot loops are refcount bumps instead of
    /// full String copies. 100k-Read streams stop allocating 100k Strings.
    pub path: Arc<str>,

    /// The host file, open for as long as the guest's handle is, so a rename or
    /// a delete of its path changes nothing for the handle. `None` for a
    /// directory, the `NUL` device and a virtual file.
    pub file: Option<Arc<std::fs::File>>,

    /// Contents of a virtual file (one with no host file behind it).
    pub bytes: Vec<u8>,

    /// Current read/write cursor.
    pub cursor: u64,

    /// Where the file is on the host, when it is on a mapped volume.
    ///
    /// `Arc<Path>` for the same reason as [`Self::path`].
    pub host_path: Option<Arc<std::path::Path>>,

    /// Index into the guest I/O handle table (if registered).
    pub guest_slot_index: Option<u32>,

    /// `FILE_FLAG_DELETE_ON_CLOSE`: the file is unlinked when its last handle
    /// closes (Microsoft Learn). Set by `CreateFileA/W`, honoured by every
    /// close path — the CRT's `tmpfile()` leaks a temp file per call without it.
    pub delete_on_close: bool,

    /// Access rights the handle was opened with, as `NtQueryObject` reports
    /// them: Chromium stops the process when a file it is about to hand out as
    /// read-only claims to be writable.
    pub granted_access: u32,

    /// The `NUL` device rather than a file: writes are discarded and the size
    /// stays zero, but the handle otherwise behaves like any other
    /// (`ReadFile` at EOF, seekable, closeable). Electron's Node bootstrap
    /// redirects node's stdio here and refuses to start without it.
    pub null_device: bool,

    /// Opened with `FILE_APPEND_DATA` but not `FILE_WRITE_DATA`: every write
    /// lands at the end of the file, whatever the file pointer says. This is
    /// how libuv opens Node's `'a'` files.
    pub append_only: bool,

    /// Host identity `(dev, inode)` of the file this handle opened, when it is
    /// host-backed. Two handles are the same file only if these match: a file
    /// deleted (or renamed away) and recreated under the same path is a new
    /// file, and the old handles must neither mirror into it nor overwrite it
    /// when they close.
    pub host_id: Option<(u64, u64)>,

    /// The `NtQueryDirectoryFile` enumeration in progress on a directory.
    pub scan: Option<DirScan>,

    /// The watch `ReadDirectoryChangesW` reads, on a directory opened with
    /// `FILE_LIST_DIRECTORY`.
    pub watch: Option<Arc<crate::sync_obj::DirectoryWatchObject>>,
}

impl OpenGuestFile {
    /// Logical file size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        match &self.file {
            Some(file) => file.metadata().map_or(0, |meta| meta.len()),
            None => u64::try_from(self.bytes.len()).unwrap_or(0),
        }
    }

    /// Fill `buffer` from `offset` and answer how many bytes there were.
    ///
    /// # Errors
    ///
    /// The host's, when the file cannot be read.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
        if let Some(file) = &self.file {
            return vfs::read_file_at(file, offset, buffer);
        }
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        let rest = self.bytes.get(start..).unwrap_or_default();
        let count = rest.len().min(buffer.len());
        for (to, from) in buffer.iter_mut().zip(rest) {
            *to = *from;
        }
        Ok(count)
    }

    /// Write `data` at `offset`, extending the file when it ends before that.
    ///
    /// # Errors
    ///
    /// The host's: a handle that may not write, a full disk.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        if let Some(file) = &self.file {
            return vfs::write_file_at(file, offset, data);
        }
        let too_large = || std::io::Error::from(std::io::ErrorKind::FileTooLarge);
        let start = usize::try_from(offset).map_err(|_| too_large())?;
        let end = start.checked_add(data.len()).ok_or_else(too_large)?;
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        if let Some(to) = self.bytes.get_mut(start..end) {
            to.copy_from_slice(data);
        }
        Ok(())
    }

    /// Truncate the file, or extend it with zeros, to `length`.
    ///
    /// # Errors
    ///
    /// The host's: a handle that may not write, a full disk.
    pub fn set_len(&mut self, length: u64) -> std::io::Result<()> {
        if let Some(file) = &self.file {
            return vfs::set_file_len(file, length);
        }
        let length = usize::try_from(length)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::FileTooLarge))?;
        self.bytes.resize(length, 0);
        Ok(())
    }

    /// Everything the file holds.
    ///
    /// # Errors
    ///
    /// The host's, when the file cannot be read.
    pub fn contents(&self) -> std::io::Result<Vec<u8>> {
        let mut contents = vec![0; usize::try_from(self.size()).unwrap_or(0)];
        let count = self.read_at(0, &mut contents)?;
        contents.truncate(count);
        Ok(contents)
    }

    /// Whether the handle names a directory (opened with
    /// `FILE_FLAG_BACKUP_SEMANTICS` or as a watch anchor), which `stat`-style
    /// queries must report as one.
    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.file.is_none() && self.host_path.as_ref().is_some_and(|p| p.is_dir())
    }

    /// The file's times, as the handle queries report them.
    #[must_use]
    pub fn times(&self) -> vfs::FileTimes {
        if let Some(meta) = self.file.as_ref().and_then(|file| file.metadata().ok()) {
            return vfs::FileTimes::from(&meta);
        }
        self.host_path
            .as_deref()
            .map_or_else(vfs::FileTimes::default, vfs::host_file_times)
    }

    /// The number that names the file on its volume: the host inode, so two
    /// opens of one file agree. A file with no host backing has only its handle.
    #[must_use]
    pub fn file_id(&self) -> u64 {
        self.host_id.map_or(self.handle, |(_, inode)| inode)
    }

    /// `FILE_ATTRIBUTE_*` for the handle, as the handle queries report it.
    #[must_use]
    pub fn attributes(&self) -> u32 {
        if self.is_directory() {
            vfs::FILE_ATTRIBUTE_DIRECTORY
        } else {
            vfs::FILE_ATTRIBUTE_ARCHIVE
        }
    }
}

/// One byte-range lock held through `LockFile` / `LockFileEx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileByteLock {
    /// Handle the lock was taken through.
    pub handle: u64,
    /// First byte of the locked range.
    pub offset: u64,
    /// Byte length of the range; a request of 0 means "to end of file" and is
    /// stored as [`u64::MAX`], so overlap arithmetic needs no special case.
    pub length: u64,
    /// `LOCKFILE_EXCLUSIVE_LOCK`: an exclusive range excludes every other lock,
    /// a shared one only excludes exclusive ranges.
    pub exclusive: bool,
}

impl FileByteLock {
    /// Whether the two half-open ranges intersect.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.offset < other.offset.saturating_add(other.length)
            && other.offset < self.offset.saturating_add(self.length)
    }

    /// Whether a lock request conflicts with this one.
    #[must_use]
    pub fn conflicts_with(&self, other: &Self) -> bool {
        (self.exclusive || other.exclusive) && self.overlaps(other)
    }
}

/// A pure-guest virtual file (not backed by a host path).
#[derive(Debug, Clone)]
pub struct VirtualGuestFile {
    /// Guest Windows path.
    pub guest_path: String,

    /// Mutable contents.
    pub bytes: Vec<u8>,
}

/// One cached `GetProcAddress` resolution.
#[derive(Debug, Clone)]
pub struct GetProcAddressCacheEntry {
    /// Normalized (lowercase) export name.
    pub name: Arc<str>,

    /// Module handle that first requested this export.
    pub module_handle: u64,

    /// Resolved fake target VA (may be zero for probed-but-absent exports).
    pub address: u64,

    /// How many times this export was resolved.
    pub hit_count: u64,
}

/// Fake registry key.
#[derive(Debug, Clone)]
pub struct RegistryKey {
    /// Fake registry key handle.
    pub handle: u64,

    /// Parent key handle.
    pub parent: u64,

    /// Subkey path.
    pub subkey: String,
}

/// One allocated `FLS` index.
///
/// Only the *index space* is process-wide. The values are per-thread guest
/// memory ([`wie_cpu::guest_layout::TEB_FLS_SLOTS_OFFSET`]), so nothing about a
/// slot's contents belongs here: a thread reads and writes its own block, and
/// one thread cannot observe another's value.
#[derive(Debug, Clone)]
pub struct FlsSlot {
    /// Slot index.
    pub index: u32,
    /// `PFLS_CALLBACK_FUNCTION`, or 0: called with a thread's value when that
    /// thread ends.
    pub callback: u64,
}
