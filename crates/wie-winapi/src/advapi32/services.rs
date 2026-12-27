//! `ADVAPI32.dll` Service Control Manager: a stateful, process-wide SCM.
//!
//! Windows puts the SCM in a separate process and services in others; WIE has
//! no such process, so the SCM is a process-wide registry ([`lock_scm`]) and
//! the *handles* are per session ([`ServicesState`]). Two guest processes in
//! the same emulator therefore see one service database — create in one, query
//! from the other — which is what a launcher/service pair expects.
//!
//! # What a service is here
//!
//! A [`ServiceRecord`]: the type/start/error-control triple `CreateService`
//! stored, the `SERVICE_STATUS` the service itself reports through
//! `SetServiceStatus`, and the binary path. `StartService*` marks it RUNNING
//! and records the start as accepted; WIE does not spawn the service binary
//! (a service is normally started BY the SCM, not by a guest `CreateProcess`).
//! `StartServiceCtrlDispatcher*` is the other direction — the guest *is* the
//! service — and it really does run: the dispatcher starts the service main on
//! a guest thread and returns only once it exits.
//!
//! # Blocking
//!
//! The dispatcher cannot wait for a guest thread while holding the state lock,
//! so it parks and re-enters (the same cooperative scheme named pipes use) and
//! returns `TRUE` on the re-entry that finds the service main finished.

use ahash::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Win32 `ERROR_INVALID_HANDLE`.
const ERROR_INVALID_HANDLE: u32 = 6;
/// Win32 `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;

use crate::win64_args::arg;

use crate::guest_memory::write_u32 as write_guest_u32;
use crate::guest_string::read_arg_string;
use crate::{HandlerContext, WinApiHandlerResult};
use anyhow::Result;

/// `SERVICE_WIN32_OWN_PROCESS` — the default service type.
const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
/// `SERVICE_DEMAND_START` — the default start type.
const SERVICE_DEMAND_START: u32 = 0x0000_0003;
/// `SERVICE_ERROR_NORMAL` — the default error control.
const SERVICE_ERROR_NORMAL: u32 = 0x0000_0001;
/// `SERVICE_ACCEPT_STOP` — what a started service reports it accepts.
const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;

/// `SERVICE_STOPPED`.
pub const SERVICE_STOPPED: u32 = 1;
/// `SERVICE_START_PENDING`.
pub const SERVICE_START_PENDING: u32 = 2;
/// `SERVICE_STOP_PENDING`.
pub const SERVICE_STOP_PENDING: u32 = 3;
/// `SERVICE_RUNNING`.
pub const SERVICE_RUNNING: u32 = 4;

/// `SERVICE_CONTROL_STOP`.
const SERVICE_CONTROL_STOP: u32 = 1;
/// `SERVICE_CONTROL_INTERROGATE` — report the status to `lpServiceStatus`.
const SERVICE_CONTROL_INTERROGATE: u32 = 4;

/// Win32 `ERROR_INSUFFICIENT_BUFFER`.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
/// Win32 `ERROR_MORE_DATA` — enumeration continues at `lpResumeHandle`.
const ERROR_MORE_DATA: u32 = 234;
/// Win32 `ERROR_SERVICE_DOES_NOT_EXIST`.
const ERROR_SERVICE_DOES_NOT_EXIST: u32 = 1060;
/// Win32 `ERROR_SERVICE_CANNOT_ACCEPT_CTRL`.
const ERROR_SERVICE_CANNOT_ACCEPT_CTRL: u32 = 1061;
/// Win32 `ERROR_SERVICE_NOT_ACTIVE`.
const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;
/// Win32 `ERROR_SERVICE_EXISTS`.
const ERROR_SERVICE_EXISTS: u32 = 1073;

/// One service in the SCM database.
#[derive(Debug, Clone)]
pub struct ServiceRecord {
    /// Service name (`CreateService`'s `lpServiceName`).
    pub name: String,
    /// Display name (`lpDisplayName`).
    pub display_name: String,
    /// Binary path passed to `CreateService`.
    pub binary_path: String,
    /// `dwServiceType`.
    pub service_type: u32,
    /// `dwStartType`.
    pub start_type: u32,
    /// `dwErrorControl`.
    pub error_control: u32,
    /// Current `SERVICE_STATUS.dwCurrentState`.
    pub current_state: u32,
    /// `dwWin32ExitCode`.
    pub exit_code: u32,
    /// `dwCheckPoint`.
    pub checkpoint: u32,
    /// `dwWaitHint` (ms).
    pub wait_hint: u32,
    /// `dwControlsAccepted`.
    pub controls_accepted: u32,
}

impl ServiceRecord {
    fn new(name: &str, display_name: &str, binary_path: &str) -> Self {
        Self {
            name: name.to_owned(),
            display_name: if display_name.is_empty() {
                name.to_owned()
            } else {
                display_name.to_owned()
            },
            binary_path: binary_path.to_owned(),
            service_type: SERVICE_WIN32_OWN_PROCESS,
            start_type: SERVICE_DEMAND_START,
            error_control: SERVICE_ERROR_NORMAL,
            current_state: SERVICE_STOPPED,
            exit_code: 0,
            checkpoint: 0,
            wait_hint: 0,
            controls_accepted: 0,
        }
    }
}

/// What an SCM handle refers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceTarget {
    /// An `OpenSCManager` handle: a database name.
    Manager {
        /// `lpDatabaseName` (`None` = the active database).
        database: Option<String>,
    },
    /// An `OpenService`/`CreateService` handle.
    Service {
        /// Database the service lives in.
        database: Option<String>,
        /// Service name.
        name: String,
    },
}

/// The process-wide SCM: the service database plus the handle table.
///
/// Handles are process-wide too (a service handle is meaningful in any
/// session), which is what makes "the launcher opened the service, the worker
/// queried it" work without any handle transfer.
#[derive(Debug, Default)]
pub struct ScmRegistry {
    services: HashMap<(Option<String>, String), ServiceRecord>,
    handles: HashMap<u64, ServiceTarget>,
    next_handle: u64,
    next_service_handle: u64,
}

/// First handle this registry hands out.
const FIRST_SCM_HANDLE: u64 = 0x0000_0000_5C00_0001;

impl ScmRegistry {
    fn normalize_database(database: &str) -> Option<String> {
        let trimmed = database.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_ascii_uppercase())
        }
    }

    fn normalize_service(name: &str) -> String {
        name.trim().to_ascii_lowercase()
    }

    /// Hand out the next SCM handle value. The caller records what it names.
    fn alloc_handle(&mut self) -> u64 {
        self.next_handle = if self.next_handle == 0 {
            FIRST_SCM_HANDLE
        } else {
            self.next_handle.saturating_add(1)
        };
        self.next_handle
    }

    /// `OpenSCManager` — return a manager handle for `database`.
    pub fn open_manager(&mut self, database: &str) -> u64 {
        let database = Self::normalize_database(database);
        let handle = self.alloc_handle();
        self.handles.insert(
            handle,
            ServiceTarget::Manager {
                database: database.clone(),
            },
        );
        handle
    }

    /// `CreateService` — create or fail with `ERROR_SERVICE_EXISTS`.
    ///
    /// The argument list mirrors the Win32 call one-to-one; splitting it into a
    /// request struct would hide which `CreateServiceW` parameter is which.
    #[allow(clippy::too_many_arguments)]
    pub fn create_service(
        &mut self,
        manager: u64,
        name: &str,
        display_name: &str,
        binary_path: &str,
        service_type: u32,
        start_type: u32,
        error_control: u32,
    ) -> std::result::Result<u64, u32> {
        let Some(ServiceTarget::Manager { database }) = self.handles.get(&manager).cloned() else {
            return Err(ERROR_INVALID_HANDLE);
        };
        let key = (database.clone(), Self::normalize_service(name));
        if self.services.contains_key(&key) {
            return Err(ERROR_SERVICE_EXISTS);
        }
        let mut record = ServiceRecord::new(name, display_name, binary_path);
        record.service_type = service_type;
        record.start_type = start_type;
        record.error_control = error_control;
        self.services.insert(key, record);
        Ok(self.open_service_handle(database, name))
    }

    fn open_service_handle(&mut self, database: Option<String>, name: &str) -> u64 {
        self.next_service_handle = self.next_service_handle.saturating_add(1);
        let handle = FIRST_SCM_HANDLE
            .saturating_add(0x1_0000)
            .saturating_add(self.next_service_handle);
        self.handles.insert(
            handle,
            ServiceTarget::Service {
                database,
                name: name.to_owned(),
            },
        );
        handle
    }

    /// `OpenService` — handle for an existing service.
    pub fn open_service(&mut self, manager: u64, name: &str) -> std::result::Result<u64, u32> {
        let Some(ServiceTarget::Manager { database }) = self.handles.get(&manager).cloned() else {
            return Err(ERROR_INVALID_HANDLE);
        };
        let key = (database.clone(), Self::normalize_service(name));
        if !self.services.contains_key(&key) {
            return Err(ERROR_SERVICE_DOES_NOT_EXIST);
        }
        Ok(self.open_service_handle(database, name))
    }

    /// The database key a service handle names.
    ///
    /// `&self`, not a `lock_scm()` call: every caller already holds the guard,
    /// and a second lock on the same thread would deadlock.
    fn service_key(&self, handle: u64) -> Option<(Option<String>, String)> {
        match self.handles.get(&handle)? {
            ServiceTarget::Service { database, name } => {
                Some((database.clone(), Self::normalize_service(name)))
            }
            ServiceTarget::Manager { .. } => None,
        }
    }

    /// `DeleteService` — remove the record and drop the handle.
    pub fn delete_service(&mut self, handle: u64) -> std::result::Result<(), u32> {
        let Some(ServiceTarget::Service { database, name }) = self.handles.get(&handle).cloned()
        else {
            return Err(ERROR_INVALID_HANDLE);
        };
        let key = (database, Self::normalize_service(&name));
        if self.services.remove(&key).is_none() {
            return Err(ERROR_SERVICE_DOES_NOT_EXIST);
        }
        self.handles.remove(&handle);
        Ok(())
    }

    /// `StartService` — mark the service running.
    pub fn start_service(&mut self, handle: u64) -> std::result::Result<(), u32> {
        let key = self.service_key(handle).ok_or(ERROR_INVALID_HANDLE)?;
        let Some(record) = self.services.get_mut(&key) else {
            return Err(ERROR_SERVICE_DOES_NOT_EXIST);
        };
        record.current_state = SERVICE_RUNNING;
        record.controls_accepted |= SERVICE_ACCEPT_STOP;
        record.checkpoint = 0;
        Ok(())
    }

    /// `ControlService` — apply a control code and return the new status.
    pub fn control_service(
        &mut self,
        handle: u64,
        control: u32,
    ) -> std::result::Result<ServiceRecord, u32> {
        let key = self.service_key(handle).ok_or(ERROR_INVALID_HANDLE)?;
        let Some(record) = self.services.get_mut(&key) else {
            return Err(ERROR_SERVICE_DOES_NOT_EXIST);
        };
        match control {
            SERVICE_CONTROL_STOP => {
                if record.current_state != SERVICE_RUNNING {
                    return Err(ERROR_SERVICE_NOT_ACTIVE);
                }
                record.current_state = SERVICE_STOPPED;
                record.controls_accepted = 0;
            }
            SERVICE_CONTROL_INTERROGATE => {}
            _ => {
                if record.current_state != SERVICE_RUNNING {
                    return Err(ERROR_SERVICE_CANNOT_ACCEPT_CTRL);
                }
            }
        }
        Ok(record.clone())
    }

    /// `QueryServiceStatus` — the stored status.
    pub fn query_status(&self, handle: u64) -> std::result::Result<ServiceRecord, u32> {
        let key = self.service_key(handle).ok_or(ERROR_INVALID_HANDLE)?;
        self.services
            .get(&key)
            .cloned()
            .ok_or(ERROR_SERVICE_DOES_NOT_EXIST)
    }

    /// `SetServiceStatus` — store the status a guest service reported.
    pub fn set_service_status(&mut self, name: &str, status: &ServiceStatus) {
        let keys: Vec<(Option<String>, String)> = self
            .services
            .keys()
            .filter(|(_, service)| service == &Self::normalize_service(name))
            .cloned()
            .collect();
        for key in keys {
            if let Some(record) = self.services.get_mut(&key) {
                record.service_type = status.service_type;
                record.current_state = status.current_state;
                record.exit_code = status.exit_code;
                record.checkpoint = status.checkpoint;
                record.wait_hint = status.wait_hint;
                record.controls_accepted = status.controls_accepted;
            }
        }
    }

    /// `EnumServicesStatusEx` — services in `database`, in creation order.
    #[must_use]
    pub fn enumerate(&self, manager: u64, type_mask: u32, state_mask: u32) -> Vec<ServiceRecord> {
        let database = match self.handles.get(&manager) {
            Some(ServiceTarget::Manager { database }) => database.clone(),
            Some(ServiceTarget::Service { .. }) | None => None,
        };
        let mut records: Vec<ServiceRecord> = self
            .services
            .iter()
            .filter(|((db, _), record)| {
                let same_database = db == &database;
                let type_ok = type_mask == 0 || (record.service_type & type_mask) != 0;
                // SERVICE_ACTIVE (1) / SERVICE_INACTIVE (2): the mask selects
                // which of the two the caller wants.
                let active = record.current_state != SERVICE_STOPPED;
                let state_ok = match state_mask {
                    1 => active,
                    2 => !active,
                    _ => true,
                };
                same_database && type_ok && state_ok
            })
            .map(|(_, record)| record.clone())
            .collect();
        records.sort_by(|left, right| left.name.cmp(&right.name));
        records
    }

    /// `CloseServiceHandle` — forget a handle. `false` when it was not ours.
    pub fn close(&mut self, handle: u64) -> bool {
        self.handles.remove(&handle).is_some()
    }
}

/// Lock the process-wide SCM, recovering a poisoned guard.
pub fn lock_scm() -> MutexGuard<'static, ScmRegistry> {
    static SCM: OnceLock<Mutex<ScmRegistry>> = OnceLock::new();
    SCM.get_or_init(|| {
        Mutex::new(ScmRegistry {
            next_handle: FIRST_SCM_HANDLE.saturating_sub(1),
            ..ScmRegistry::default()
        })
    })
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `SERVICE_STATUS` body in guest memory (7 `DWORD`s).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceStatus {
    /// `dwServiceType`.
    pub service_type: u32,
    /// `dwCurrentState`.
    pub current_state: u32,
    /// `dwControlsAccepted`.
    pub controls_accepted: u32,
    /// `dwWin32ExitCode`.
    pub exit_code: u32,
    /// `dwServiceSpecificExitCode`.
    pub specific_exit_code: u32,
    /// `dwCheckPoint`.
    pub checkpoint: u32,
    /// `dwWaitHint`.
    pub wait_hint: u32,
}

impl ServiceStatus {
    fn from_record(record: &ServiceRecord) -> Self {
        Self {
            service_type: record.service_type,
            current_state: record.current_state,
            controls_accepted: record.controls_accepted,
            exit_code: record.exit_code,
            specific_exit_code: 0,
            checkpoint: record.checkpoint,
            wait_hint: record.wait_hint,
        }
    }
}

/// A `SERVICE_STATUS_HANDLE` registered by `RegisterServiceCtrlHandler*`.
#[derive(Debug, Clone)]
pub struct StatusHandle {
    /// Service the handle belongs to.
    pub service: String,
    /// Guest `LPHANDLER_FUNCTION`/`LPHANDLER_FUNCTION_EX` address.
    pub handler: u64,
    /// `RegisterServiceCtrlHandlerEx`'s `lpContext`.
    pub context: u64,
}

/// An in-flight `StartServiceCtrlDispatcher` run.
#[derive(Debug, Clone)]
pub struct DispatcherRun {
    /// Service name from the table.
    pub service: String,
    /// Guest thread running the service main.
    pub tid: u32,
    /// Kernel handle of that thread (for the finished check).
    pub thread_handle: u64,
}

/// Per-session SCM state: the dispatcher and the status handles.
#[derive(Debug, Default)]
pub struct ServicesState {
    /// The service main `StartServiceCtrlDispatcher` is running.
    pub dispatcher: Option<DispatcherRun>,
    /// `SERVICE_STATUS_HANDLE` → where it came from.
    pub status_handles: HashMap<u64, StatusHandle>,
    next_status_handle: u64,
}

impl ServicesState {
    /// First `SERVICE_STATUS_HANDLE` value.
    const FIRST_STATUS_HANDLE: u64 = 0x0000_0000_5D00_0001;

    fn register_status_handle(&mut self, status: StatusHandle) -> u64 {
        self.next_status_handle = if self.next_status_handle == 0 {
            Self::FIRST_STATUS_HANDLE
        } else {
            self.next_status_handle.saturating_add(1)
        };
        let handle = self.next_status_handle;
        self.status_handles.insert(handle, status);
        handle
    }
}

// ── Handlers ────────────────────────────────────────────────────────────────

/// Read an optional name argument from a register-value.
fn name_arg(
    engine: &mut dyn wie_cpu::CpuEngine,
    va: u64,
    wide: bool,
) -> Result<String> {
    if va == 0 {
        return Ok(String::new());
    }
    read_arg_string(engine, va, wide)
}

/// Shared body of `OpenSCManagerA/W`.
fn open_sc_manager(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _machine = engine.read_rcx()?;
    let database_va = engine.read_rdx()?;
    let _access = engine.read_r8()?;
    let database = name_arg(engine, database_va, wide)?;
    let handle = lock_scm().open_manager(&database);
    ctx.last_error().set_process_last_error(0);
    ctx.finish(handle)
}

/// Handles `ADVAPI32.dll!OpenSCManagerW`.
pub fn handle_open_sc_manager_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_sc_manager(ctx, true)
}

/// Handles `ADVAPI32.dll!OpenSCManagerA`.
pub fn handle_open_sc_manager_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_sc_manager(ctx, false)
}

/// Shared body of `CreateServiceA/W`.
fn create_service(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let manager = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let display_va = engine.read_r8()?;
    let _access = engine.read_r9()?;
    let service_type = arg(engine, 4).map_or(SERVICE_WIN32_OWN_PROCESS, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(SERVICE_WIN32_OWN_PROCESS)
    });
    let start_type = arg(engine, 5).map_or(SERVICE_DEMAND_START, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(SERVICE_DEMAND_START)
    });
    let error_control = arg(engine, 6).map_or(SERVICE_ERROR_NORMAL, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(SERVICE_ERROR_NORMAL)
    });
    let path_va = arg(engine, 7).unwrap_or(0);
    let name = name_arg(engine, name_va, wide)?;
    let display = name_arg(engine, display_va, wide)?;
    let path = name_arg(engine, path_va, wide)?;

    let outcome = if name.is_empty() {
        Err(ERROR_INVALID_PARAMETER)
    } else {
        lock_scm().create_service(
            manager,
            &name,
            &display,
            &path,
            service_type,
            start_type,
            error_control,
        )
    };
    match outcome {
        Ok(handle) => {
            ctx.last_error().set_process_last_error(0);
            ctx.finish(handle)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Handles `ADVAPI32.dll!CreateServiceW`.
pub fn handle_create_service_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_service(ctx, true)
}

/// Handles `ADVAPI32.dll!CreateServiceA`.
pub fn handle_create_service_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_service(ctx, false)
}

/// Shared body of `OpenServiceA/W`.
fn open_service(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let manager = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let _access = engine.read_r8()?;
    let name = name_arg(engine, name_va, wide)?;
    match lock_scm().open_service(manager, &name) {
        Ok(handle) => {
            ctx.last_error().set_process_last_error(0);
            ctx.finish(handle)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Handles `ADVAPI32.dll!OpenServiceW`.
pub fn handle_open_service_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_service(ctx, true)
}

/// Handles `ADVAPI32.dll!OpenServiceA`.
pub fn handle_open_service_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_service(ctx, false)
}

/// Handles `ADVAPI32.dll!DeleteService`.
pub fn handle_delete_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    match lock_scm().delete_service(handle) {
        Ok(()) => {
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Shared body of `StartServiceA/W`.
///
/// The arguments after `hService` are accepted and ignored: WIE runs no service
/// binary of its own, so there is no argv to hand on.
fn start_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    match lock_scm().start_service(handle) {
        Ok(()) => {
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Handles `ADVAPI32.dll!StartServiceW`.
pub fn handle_start_service_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    start_service(ctx)
}

/// Handles `ADVAPI32.dll!StartServiceA`.
pub fn handle_start_service_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    start_service(ctx)
}

/// Write the seven `SERVICE_STATUS` words at `status_va`.
fn write_service_status(
    engine: &mut dyn wie_cpu::CpuEngine,
    status_va: u64,
    status: &ServiceStatus,
) -> Result<()> {
    if status_va == 0 {
        return Ok(());
    }
    for (index, value) in [
        status.service_type,
        status.current_state,
        status.controls_accepted,
        status.exit_code,
        status.specific_exit_code,
        status.checkpoint,
        status.wait_hint,
    ]
    .into_iter()
    .enumerate()
    {
        let slot = status_va
            .checked_add((index as u64).saturating_mul(4))
            .ok_or_else(|| anyhow::anyhow!("SERVICE_STATUS field address overflow"))?;
        write_guest_u32(engine, slot, value)?;
    }
    Ok(())
}

/// Handles `ADVAPI32.dll!ControlService`.
pub fn handle_control_service(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let control = u32::try_from(engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let status_va = engine.read_r8()?;
    match lock_scm().control_service(handle, control) {
        Ok(record) => {
            write_service_status(engine, status_va, &ServiceStatus::from_record(&record))?;
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Handles `ADVAPI32.dll!QueryServiceStatus`.
pub fn handle_query_service_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let status_va = engine.read_rdx()?;
    match lock_scm().query_status(handle) {
        Ok(record) => {
            write_service_status(engine, status_va, &ServiceStatus::from_record(&record))?;
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Byte size of `SERVICE_STATUS_PROCESS` (9 `DWORD`s).
const SERVICE_STATUS_PROCESS_SIZE: u32 = 36;

/// Handles `ADVAPI32.dll!QueryServiceStatusEx`.
pub fn handle_query_service_status_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let _level = engine.read_rdx()?;
    let buffer_va = engine.read_r8()?;
    let buffer_size = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let needed_va = arg(engine, 4).unwrap_or(0);

    if buffer_size < SERVICE_STATUS_PROCESS_SIZE || buffer_va == 0 {
        if needed_va != 0 {
            write_guest_u32(engine, needed_va, SERVICE_STATUS_PROCESS_SIZE)?;
        }
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let record = match lock_scm().query_status(handle) {
        Ok(record) => record,
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            return ctx.finish(0);
        }
    };
    let status = ServiceStatus::from_record(&record);
    write_service_status(engine, buffer_va, &status)?;
    // dwProcessId / dwServiceFlags follow the status body; the pid is the
    // session's own, since the service runs in it.
    let pid = u32::try_from(crate::kernel32::FAKE_CURRENT_PROCESS_ID & 0xffff_ffff).unwrap_or(0);
    write_guest_u32(engine, buffer_va.saturating_add(28), pid)?;
    write_guest_u32(engine, buffer_va.saturating_add(32), 0)?;
    if needed_va != 0 {
        write_guest_u32(engine, needed_va, SERVICE_STATUS_PROCESS_SIZE)?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Byte size of `QUERY_SERVICE_CONFIG{A,W}` (9 pointer-sized fields).
const QUERY_SERVICE_CONFIG_SIZE: u32 = 72;

/// Copy `text` into a fresh guest heap block and return its address.
fn alloc_guest_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    text: &str,
    wide: bool,
) -> Result<u64> {
    let bytes: Vec<u8> = if wide {
        let mut encoded: Vec<u8> = text
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        encoded.extend_from_slice(&0_u16.to_le_bytes());
        encoded
    } else {
        let mut encoded = text.as_bytes().to_vec();
        encoded.push(0);
        encoded
    };
    let length = u64::try_from(bytes.len()).unwrap_or(0);
    let address = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(engine, length);
    if address == 0 {
        return Ok(0);
    }
    engine
        .mem_write(address, &bytes)
        .map_err(|error| anyhow::anyhow!("failed to write guest string: {error}"))?;
    Ok(address)
}

/// Shared body of `QueryServiceConfigA/W`.
fn query_service_config(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let buffer_va = engine.read_rdx()?;
    let buffer_size = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let needed_va = engine.read_r9()?;

    if buffer_size < QUERY_SERVICE_CONFIG_SIZE || buffer_va == 0 {
        if needed_va != 0 {
            write_guest_u32(engine, needed_va, QUERY_SERVICE_CONFIG_SIZE)?;
        }
        ctx.last_error()
            .set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    let record = match lock_scm().query_status(handle) {
        Ok(record) => record,
        Err(error) => {
            ctx.last_error().set_process_last_error(error);
            return ctx.finish(0);
        }
    };
    let state = &mut *ctx.state;
    let binary = alloc_guest_string(engine, state, &record.binary_path, wide)?;
    let display = alloc_guest_string(engine, state, &record.display_name, wide)?;
    // Win64 `QUERY_SERVICE_CONFIG`: `dwServiceType` @0, `dwStartType` @4,
    // `dwErrorControl` @8, `lpBinaryPathName` @16 (8-byte aligned),
    // `lpLoadOrderGroup` @24, `dwTagId` @32, `lpDependencies` @40,
    // `lpServiceStartName` @48, `lpDisplayName` @56.
    write_guest_u32(engine, buffer_va, record.service_type)?;
    write_guest_u32(engine, buffer_va.saturating_add(4), record.start_type)?;
    write_guest_u32(engine, buffer_va.saturating_add(8), record.error_control)?;
    for (offset, value) in [
        (16_u64, binary),
        (24, 0),
        (32, 0),
        (40, 0),
        (48, 0),
        (56, display),
    ] {
        let slot = buffer_va.saturating_add(offset);
        engine
            .mem_write(slot, &value.to_le_bytes())
            .map_err(|error| anyhow::anyhow!("failed to write QUERY_SERVICE_CONFIG: {error}"))?;
    }
    if needed_va != 0 {
        write_guest_u32(engine, needed_va, QUERY_SERVICE_CONFIG_SIZE)?;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Handles `ADVAPI32.dll!QueryServiceConfigW`.
pub fn handle_query_service_config_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    query_service_config(ctx, true)
}

/// Handles `ADVAPI32.dll!QueryServiceConfigA`.
pub fn handle_query_service_config_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    query_service_config(ctx, false)
}

/// Byte size of one `ENUM_SERVICE_STATUS_PROCESS{A,W}` row when `wide`.
///
/// `lpServiceName` + `lpDisplayName` pointers (16) + `SERVICE_STATUS_PROCESS`
/// (36). Both spellings are pointer-sized on Win64, so one constant serves the
/// pair.
const ENUM_ROW_SIZE: u32 = 52;

/// Shared body of `EnumServicesStatusExA/W`.
fn enum_services_status_ex(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let manager = engine.read_rcx()?;
    let _level = engine.read_rdx()?;
    let type_mask = arg(engine, 4).map_or(0, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(0)
    });
    let state_mask = arg(engine, 5).map_or(0, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(0)
    });
    let buffer_va = arg(engine, 6).unwrap_or(0);
    let buffer_size = arg(engine, 7).map_or(0, |raw| {
        u32::try_from(raw & 0xffff_ffff).unwrap_or(0)
    });
    let needed_va = arg(engine, 8).unwrap_or(0);
    let returned_va = arg(engine, 9).unwrap_or(0);

    let records = lock_scm().enumerate(manager, type_mask, state_mask);
    let mut written = 0_u32;
    let mut offset = 0_u64;
    let mut more_data = false;
    let state = &mut *ctx.state;
    for record in records {
        let row_end = offset.saturating_add(u64::from(ENUM_ROW_SIZE));
        if buffer_va == 0 || row_end > u64::from(buffer_size) {
            // No room for the next row: Windows answers `ERROR_MORE_DATA` and
            // the caller resumes from `lpResumeHandle`.
            more_data = true;
            break;
        }
        let row = buffer_va.saturating_add(offset);
        let name_ptr = alloc_guest_string(engine, state, &record.name, wide)?;
        let display_ptr = alloc_guest_string(engine, state, &record.display_name, wide)?;
        engine
            .mem_write(row, &name_ptr.to_le_bytes())
            .map_err(|error| anyhow::anyhow!("failed to write ENUM_SERVICE_STATUS: {error}"))?;
        engine
            .mem_write(row.saturating_add(8), &display_ptr.to_le_bytes())
            .map_err(|error| anyhow::anyhow!("failed to write ENUM_SERVICE_STATUS: {error}"))?;
        let status = ServiceStatus::from_record(&record);
        write_service_status(engine, row.saturating_add(16), &status)?;
        let pid = u32::try_from(crate::kernel32::FAKE_CURRENT_PROCESS_ID & 0xffff_ffff).unwrap_or(0);
        write_guest_u32(engine, row.saturating_add(44), pid)?;
        write_guest_u32(engine, row.saturating_add(48), 0)?;
        offset = offset.saturating_add(u64::from(ENUM_ROW_SIZE));
        written = written.saturating_add(1);
    }
    if needed_va != 0 {
        write_guest_u32(engine, needed_va, written.saturating_mul(ENUM_ROW_SIZE))?;
    }
    if returned_va != 0 {
        write_guest_u32(engine, returned_va, written)?;
    }
    if more_data {
        ctx.last_error().set_process_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Handles `ADVAPI32.dll!EnumServicesStatusExW`.
pub fn handle_enum_services_status_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    enum_services_status_ex(ctx, true)
}

/// Handles `ADVAPI32.dll!EnumServicesStatusExA`.
pub fn handle_enum_services_status_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    enum_services_status_ex(ctx, false)
}

/// Handles `ADVAPI32.dll!CloseServiceHandle`.
pub fn handle_close_service_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let state = &mut *ctx.state;
    let known = lock_scm().close(handle) || state.services().status_handles.remove(&handle).is_some();
    if known {
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    state.process.last_error = ERROR_INVALID_HANDLE;
    ctx.finish(0)
}

/// Shared body of `RegisterServiceCtrlHandlerExA/W`.
///
/// `RegisterServiceCtrlHandler` is the same call with no context, so one body
/// serves all four spellings.
fn register_service_ctrl_handler(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    has_context: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name_va = engine.read_rcx()?;
    let handler = engine.read_rdx()?;
    let context = if has_context { engine.read_r8()? } else { 0 };
    let service = name_arg(engine, name_va, wide)?;
    if service.is_empty() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let handle = ctx.state.services().register_status_handle(StatusHandle {
        service,
        handler,
        context,
    });
    ctx.last_error().set_process_last_error(0);
    ctx.finish(handle)
}

/// Handles `ADVAPI32.dll!RegisterServiceCtrlHandlerW`.
pub fn handle_register_service_ctrl_handler_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    register_service_ctrl_handler(ctx, true, false)
}

/// Handles `ADVAPI32.dll!RegisterServiceCtrlHandlerA`.
pub fn handle_register_service_ctrl_handler_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    register_service_ctrl_handler(ctx, false, false)
}

/// Handles `ADVAPI32.dll!RegisterServiceCtrlHandlerExW`.
pub fn handle_register_service_ctrl_handler_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    register_service_ctrl_handler(ctx, true, true)
}

/// Handles `ADVAPI32.dll!RegisterServiceCtrlHandlerExA`.
pub fn handle_register_service_ctrl_handler_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    register_service_ctrl_handler(ctx, false, true)
}

/// Read a `SERVICE_STATUS` body out of guest memory.
fn read_service_status(
    engine: &mut dyn wie_cpu::CpuEngine,
    status_va: u64,
) -> Result<ServiceStatus> {
    let mut words = [0_u32; 7];
    for (index, slot) in words.iter_mut().enumerate() {
        let address = status_va
            .checked_add((index as u64).saturating_mul(4))
            .ok_or_else(|| anyhow::anyhow!("SERVICE_STATUS field address overflow"))?;
        *slot = crate::guest_memory::read_u32(engine, address)?;
    }
    Ok(ServiceStatus {
        service_type: words.first().copied().unwrap_or(0),
        current_state: words.get(1).copied().unwrap_or(0),
        controls_accepted: words.get(2).copied().unwrap_or(0),
        exit_code: words.get(3).copied().unwrap_or(0),
        specific_exit_code: words.get(4).copied().unwrap_or(0),
        checkpoint: words.get(5).copied().unwrap_or(0),
        wait_hint: words.get(6).copied().unwrap_or(0),
    })
}

/// Handles `ADVAPI32.dll!SetServiceStatus`.
pub fn handle_set_service_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let status_handle = engine.read_rcx()?;
    let status_va = engine.read_rdx()?;
    let state = &mut *ctx.state;
    let Some(handle) = state.services().status_handles.get(&status_handle).cloned() else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    let status = read_service_status(engine, status_va)?;
    lock_scm().set_service_status(&handle.service, &status);
    state.process.last_error = 0;
    ctx.finish(1)
}

/// Stop the host thread so the peer can run, then re-enter.
fn park_for_retry() -> Result<WinApiHandlerResult> {
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into())
}

/// Shared body of `StartServiceCtrlDispatcherA/W`.
///
/// The table's first row names the service and its `SERVICE_MAIN_FUNCTION`. The
/// service main runs on a real guest thread (the same machinery a threadpool
/// callback uses) and the dispatcher stays parked until that thread exits —
/// which is `StartServiceCtrlDispatcher`'s documented contract: it returns only
/// when the last service in the table has stopped.
fn start_service_ctrl_dispatcher(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let table_va = engine.read_rcx()?;
    let state = &mut *ctx.state;

    // Re-entry: the service main we started has finished → TRUE.
    if let Some(run) = state.services().dispatcher.clone() {
        let finished = state
            .kernel
            .sync
            .objects
            .values()
            .find_map(|object| match object {
                crate::KernelObject::Thread(thread) if thread.tid == run.tid => {
                    Some(thread.is_finished())
                }
                _ => None,
            })
            .unwrap_or(true);
        if finished {
            state.services().dispatcher = None;
            state.process.last_error = 0;
            return ctx.finish(1);
        }
        return park_for_retry();
    }

    if table_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    // `SERVICE_TABLE_ENTRY{ lpServiceName, lpServiceProc }` — 16 bytes on Win64.
    let name_va = crate::guest_memory::read_u64(engine, table_va)?;
    let service_main = crate::guest_memory::read_u64(engine, table_va.saturating_add(8))?;
    if service_main == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let service = name_arg(engine, name_va, wide)?;

    let (thread_handle, tid) = crate::kernel32::process_thread::create_guest_callback_thread(
        engine,
        state,
        service_main,
        crate::kernel32::process_thread::GuestEntryArgs {
            rcx: 1,
            rdx: 0,
            r8: 0,
            r9: 0,
        },
    )?;
    state.services().dispatcher = Some(DispatcherRun {
        service,
        tid,
        thread_handle,
    });
    park_for_retry()
}

/// Handles `ADVAPI32.dll!StartServiceCtrlDispatcherW`.
pub fn handle_start_service_ctrl_dispatcher_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    start_service_ctrl_dispatcher(ctx, true)
}

/// Handles `ADVAPI32.dll!StartServiceCtrlDispatcherA`.
pub fn handle_start_service_ctrl_dispatcher_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    start_service_ctrl_dispatcher(ctx, false)
}
