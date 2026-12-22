//! The session's handle table: one map from a handle value to the object it
//! names, whatever kind of object that is.
//!
//! The map is [`SyncState::objects`]. This module holds what is the same for
//! every kind (allocating a value, `HANDLE_FLAG_INHERIT`, closing, giving the
//! object to another process) and a typed view for each kind.

use std::sync::Arc;

use wie_cpu::CpuEngine;

use crate::ipc::{PipeDirection, PipeEnd, PipeObject, SectionHandle, SharedSection};
use crate::kernel32::os_floor::{IocpPort, JobObject, NamedPipeEnd};
use crate::state::{OpenGuestFile, WinApiState};
use crate::sync_obj::{KernelHandle, KernelObject, SyncState};

/// Generate the lookup of one kind of object.
macro_rules! typed {
    ($(#[$doc:meta])* $name:ident, $variant:ident => $kind:ty) => {
        $(#[$doc])*
        #[must_use]
        pub fn $name(&self, handle: u64) -> Option<&$kind> {
            match self.object(handle)? {
                KernelObject::$variant(object) => Some(object),
                _ => None,
            }
        }
    };
}

impl SyncState {
    typed!(
        /// The open file or directory `handle` names.
        file, File => OpenGuestFile
    );
    typed!(
        /// The `CreatePipe` end `handle` names.
        pipe_end, PipeEnd => PipeEnd
    );
    typed!(
        /// The pagefile-backed section `handle` names, with its access.
        section_handle, Section => SectionHandle
    );
    typed!(
        /// The named-pipe end `handle` names.
        named_pipe, NamedPipe => NamedPipeEnd
    );
    typed!(
        /// The completion port `handle` names.
        port, Port => Arc<IocpPort>
    );
    typed!(
        /// The job `handle` names.
        job, Job => Arc<JobObject>
    );

    /// The open file or directory `handle` names, to change.
    pub fn file_mut(&mut self, handle: u64) -> Option<&mut OpenGuestFile> {
        match self.objects.get_mut(&KernelHandle::from(handle))? {
            KernelObject::File(file) => Some(file),
            _ => None,
        }
    }

    /// The named-pipe end `handle` names, to change.
    pub(crate) fn named_pipe_mut(&mut self, handle: u64) -> Option<&mut NamedPipeEnd> {
        match self.objects.get_mut(&KernelHandle::from(handle))? {
            KernelObject::NamedPipe(pipe) => Some(pipe),
            _ => None,
        }
    }

    /// Every open file and directory.
    pub fn files(&self) -> impl Iterator<Item = (u64, &OpenGuestFile)> {
        self.objects.iter().filter_map(|(handle, object)| {
            let KernelObject::File(file) = object else {
                return None;
            };
            Some((handle.as_u64(), &**file))
        })
    }

    /// Every open file and directory, to change.
    pub fn files_mut(&mut self) -> impl Iterator<Item = (u64, &mut OpenGuestFile)> {
        self.objects.iter_mut().filter_map(|(handle, object)| {
            let KernelObject::File(file) = object else {
                return None;
            };
            Some((handle.as_u64(), &mut **file))
        })
    }

    /// The pagefile-backed section `handle` names.
    #[must_use]
    pub fn section(&self, handle: u64) -> Option<Arc<SharedSection>> {
        self.section_handle(handle)
            .map(|entry| Arc::clone(&entry.section))
    }

    /// Give `object` a handle.
    pub fn insert(&mut self, object: KernelObject) -> u64 {
        let handle = self.alloc_handle().as_u64();
        self.place(handle, object);
        handle
    }

    /// Give `object` the handle value it has in the parent process.
    pub(crate) fn insert_inherited(&mut self, handle: u64, object: KernelObject) {
        self.reserve_handle(handle);
        self.place(handle, object);
        self.inheritable.insert(handle);
    }

    fn place(&mut self, handle: u64, mut object: KernelObject) {
        match &mut object {
            KernelObject::File(file) => file.handle = handle,
            KernelObject::Process(process) => {
                self.process_by_pid.entry(process.pid).or_insert(handle);
            }
            // Each handle counts on its end: the peer sees the end of the pipe
            // when the last one closes.
            KernelObject::PipeEnd(end) => end.pipe.acquire(end.direction),
            KernelObject::NamedPipe(pipe) => pipe.acquire(),
            _ => {}
        }
        self.objects.insert(KernelHandle::from(handle), object);
    }

    /// Give a `CreatePipe` end a handle.
    pub fn open_pipe_end(&mut self, pipe: Arc<PipeObject>, direction: PipeDirection) -> u64 {
        self.insert(KernelObject::PipeEnd(PipeEnd { pipe, direction }))
    }

    /// Give a section a handle that grants `access`.
    pub fn open_section(&mut self, section: Arc<SharedSection>, access: u32) -> u64 {
        self.insert(KernelObject::Section(SectionHandle { section, access }))
    }

    /// Set or clear `HANDLE_FLAG_INHERIT` for a handle.
    pub fn set_inheritable(&mut self, handle: u64, inherit: bool) {
        if inherit {
            self.inheritable.insert(handle);
        } else {
            self.inheritable.remove(&handle);
        }
    }

    /// Whether a child process may inherit a handle.
    #[must_use]
    pub fn is_inheritable(&self, handle: u64) -> bool {
        self.inheritable.contains(&handle)
    }

    /// What a child started with `bInheritHandles` receives, in handle order.
    #[must_use]
    pub fn inherited_handles(&self) -> Vec<InheritedHandle> {
        let mut inherited: Vec<InheritedHandle> = self
            .inheritable
            .iter()
            .filter_map(|&handle| {
                let object = self.object(handle)?.for_other_process()?;
                Some(InheritedHandle { handle, object })
            })
            .collect();
        inherited.sort_by_key(|entry| entry.handle);
        inherited
    }

    /// Remove `handle` and give up what it alone held. The caller sees to the
    /// parts that need more than the table: see [`close`].
    pub(crate) fn release(&mut self, handle: u64) -> Option<KernelObject> {
        let object = self.objects.remove(&KernelHandle::from(handle))?;
        self.inheritable.remove(&handle);
        match &object {
            KernelObject::PipeEnd(end) => end.pipe.close(end.direction),
            KernelObject::NamedPipe(pipe) => pipe.release(),
            KernelObject::Event(_) => {
                self.waitable_timers.remove(&handle);
            }
            // The pid leaves the namespace with its LAST handle, not its first:
            // `OpenProcess` hands out an independent handle to the same process,
            // so an opener's `CloseHandle` must not take the pid with it.
            KernelObject::Process(process) => {
                let other = self.objects.iter().find_map(|(handle, object)| {
                    matches!(object, KernelObject::Process(other) if other.pid == process.pid)
                        .then(|| handle.as_u64())
                });
                match other {
                    Some(other) => self.process_by_pid.insert(process.pid, other),
                    None => self.process_by_pid.remove(&process.pid),
                };
            }
            _ => {}
        }
        Some(object)
    }
}

impl KernelObject {
    /// This object for a handle in another process, or `None` for a kind that
    /// cannot leave its own.
    #[must_use]
    pub fn for_other_process(&self) -> Option<Self> {
        match self {
            Self::File(file) if !file.null_device && file.host_path.is_none() => None,
            Self::FileMapping(_) | Self::DirectoryWatch(_) | Self::Port(_) | Self::Job(_) => None,
            _ => Some(self.for_new_handle()),
        }
    }

    /// This object for a second handle to it.
    pub(crate) fn for_new_handle(&self) -> Self {
        let mut copy = self.clone();
        if let Self::File(file) = &mut copy {
            file.guest_slot_index = None;
            file.delete_on_close = false;
            file.scan = None;
        }
        copy
    }
}

/// An object a parent hands to a child through `bInheritHandles`.
///
/// The handle value travels with it: Windows keeps the parent's value valid in
/// the child, and a child's command line often carries the number.
#[derive(Debug, Clone)]
pub struct InheritedHandle {
    /// The value the parent used and the child must keep.
    pub handle: u64,
    /// The shared object.
    pub object: KernelObject,
}

/// Close `handle`, whatever it names. `false` when it names nothing.
///
/// `engine` is the owner's; without one (another process closes the handle with
/// `DUPLICATE_CLOSE_SOURCE`) no completion of a pending operation is written.
pub(crate) fn close(
    engine: Option<&mut dyn CpuEngine>,
    state: &mut WinApiState,
    handle: u64,
) -> bool {
    let Some(object) = state.kernel.sync.object(handle) else {
        return false;
    };
    // An operation in flight completes as aborted while its handle still
    // exists: the guest is entitled to the packet of an operation it started.
    match object {
        KernelObject::File(_) => {
            crate::kernel32::file_io::before_close(engine, state, handle);
        }
        KernelObject::NamedPipe(_) => {
            if let Some(engine) = engine {
                crate::kernel32::os_floor::abort_pending_pipe_read(engine, state, handle);
            }
        }
        _ => {}
    }
    match state.kernel.sync.release(handle) {
        Some(KernelObject::File(file)) => {
            crate::kernel32::file_io::after_close(state, &file);
        }
        Some(KernelObject::Port(port)) => port.wake_getters(),
        _ => {}
    }
    crate::kernel32::os_floor::forget_port_of(state, handle);
    true
}
