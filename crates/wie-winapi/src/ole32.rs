//! `ole32.dll` local-server COM class registration.
//!
//! `CoRegisterClassObject` is how an EXE publishes a class factory to other
//! processes; `CoGetClassObject` is how they find it. In WIE both sides are
//! guest code in different `RuntimeSession`s, so the registration lives in one
//! process-wide registry ([`lock_classes`]): a class object registered by one
//! session is visible to `CoGetClassObject` in any other, which is the whole
//! point of an out-of-proc (here: out-of-session) server.
//!
//! Only the three verbs the registration surface needs are hosted:
//! `CoRegisterClassObject`, `CoRevokeClassObject`, `CoGetClassObject`. Every
//! other `ole32` export stays with Wine's PE `ole32.dll`, which runs as guest
//! code, so this module claims three names of a module it does not own.

use foldhash::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Process-wide COM server reference count (`CoAddRefServerProcess` / `CoReleaseServerProcess`).
static SERVER_PROCESS_REFS: AtomicU32 = AtomicU32::new(0);

use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};
use anyhow::{Context, Result};

/// `S_OK`.
const S_OK: u32 = 0;
/// `E_INVALIDARG`.
const E_INVALIDARG: u32 = 0x8007_0057;
/// `REGDB_E_CLASSNOTREG` — no class object is registered for the CLSID.
const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;
/// `CO_E_OBJNOTREG` — the cookie is not a live registration.
const CO_E_OBJNOTREG: u32 = 0x8004_01DF;

/// `CLSCTX_LOCAL_SERVER` — the context an out-of-proc server registers in.
pub const CLSCTX_LOCAL_SERVER: u32 = 0x0000_0004;
/// `CLSCTX_INPROC_SERVER`.
pub const CLSCTX_INPROC_SERVER: u32 = 0x0000_0001;

/// One registered class object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredClass {
    /// `CLSID` in canonical lower-case `{…}` form.
    pub class_id: String,
    /// `dwClsContext` the server registered for.
    pub class_context: u32,
    /// `REGCLS` flags the server passed.
    pub flags: u32,
    /// The guest `LPUNKNOWN` class factory the server published.
    pub factory: u64,
    /// `lpdwRegister` cookie returned to the server.
    pub cookie: u64,
}

/// The process-wide class-object registry.
#[derive(Debug, Default)]
pub struct ClassObjectRegistry {
    classes: HashMap<String, Vec<RegisteredClass>>,
    next_cookie: u64,
}

/// First registration cookie handed out.
const FIRST_COOKIE: u64 = 0x0000_0000_5F00_0001;

/// Render the 16 bytes of a guest `CLSID` in canonical form.
///
/// The on-the-wire layout is the Windows `GUID` one: `Data1`/`Data2`/`Data3`
/// are little-endian, the last eight bytes are in memory order.
#[must_use]
pub fn format_guid(bytes: &[u8; 16]) -> String {
    let data1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let data2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let data3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let tail: String = bytes[8..]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!(
        "{{{data1:08x}-{data2:04x}-{data3:04x}-{}-{}}}",
        tail.get(..4).unwrap_or(""),
        tail.get(4..).unwrap_or("")
    )
}

impl ClassObjectRegistry {
    /// `CoRegisterClassObject` — publish a factory and return its cookie.
    pub fn register(
        &mut self,
        class_id: &str,
        factory: u64,
        class_context: u32,
        flags: u32,
    ) -> u64 {
        self.next_cookie = if self.next_cookie == 0 {
            FIRST_COOKIE
        } else {
            self.next_cookie.saturating_add(1)
        };
        let cookie = self.next_cookie;
        self.classes
            .entry(class_id.to_ascii_lowercase())
            .or_default()
            .push(RegisteredClass {
                class_id: class_id.to_ascii_lowercase(),
                class_context,
                flags,
                factory,
                cookie,
            });
        cookie
    }

    /// `CoRevokeClassObject` — drop a registration by cookie.
    pub fn revoke(&mut self, cookie: u64) -> bool {
        let mut revoked = false;
        for entries in self.classes.values_mut() {
            let before = entries.len();
            entries.retain(|entry| entry.cookie != cookie);
            revoked |= entries.len() != before;
        }
        self.classes.retain(|_, entries| !entries.is_empty());
        revoked
    }

    /// `CoGetClassObject` — the live registration for `class_id`, if any.
    ///
    /// `class_context` filters the way COM does: a caller asking for
    /// `CLSCTX_LOCAL_SERVER` must not be answered by an in-proc registration.
    #[must_use]
    pub fn get(&self, class_id: &str, class_context: u32) -> Option<&RegisteredClass> {
        let entries = self.classes.get(&class_id.to_ascii_lowercase())?;
        if class_context == CLSCTX_ALL {
            // `CLSCTX_ALL` asks for every server kind: any registration answers.
            return entries.first();
        }
        entries
            .iter()
            .find(|entry| entry.class_context & class_context != 0)
    }

    /// Number of live registrations (test and diagnostics).
    #[must_use]
    pub fn len(&self) -> usize {
        self.classes.values().map(Vec::len).sum()
    }

    /// Whether nothing is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `CLSCTX_ALL` — every server context.
pub const CLSCTX_ALL: u32 = 0x0000_0017;

/// Lock the process-wide class registry, recovering a poisoned guard.
pub fn lock_classes() -> MutexGuard<'static, ClassObjectRegistry> {
    static CLASSES: OnceLock<Mutex<ClassObjectRegistry>> = OnceLock::new();
    CLASSES
        .get_or_init(|| Mutex::new(ClassObjectRegistry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Read a guest `CLSID*`.
fn read_guid(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<String> {
    if address == 0 {
        return Err(anyhow::anyhow!("null CLSID pointer"));
    }
    let mut bytes = [0_u8; 16];
    engine
        .mem_read(address, &mut bytes)
        .context("failed to read CLSID")?;
    Ok(format_guid(&bytes))
}

/// Handles `OLE32.dll!CoRegisterClassObject`.
pub fn handle_co_register_class_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let class_id_va = engine.read_rcx()?;
    let factory = engine.read_rdx()?;
    let class_context = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let flags = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let cookie_va = arg(engine, 4).unwrap_or(0);

    let Ok(class_id) = read_guid(engine, class_id_va) else {
        ctx.last_error().set_process_last_error(E_INVALIDARG);
        return ctx.finish(u64::from(E_INVALIDARG));
    };
    if cookie_va == 0 {
        ctx.last_error().set_process_last_error(E_INVALIDARG);
        return ctx.finish(u64::from(E_INVALIDARG));
    }
    let cookie = lock_classes().register(&class_id, factory, class_context, flags);
    let cookie_low =
        u32::try_from(cookie & 0xffff_ffff).context("class cookie does not fit u32")?;
    crate::guest_memory::write_u32(engine, cookie_va, cookie_low)
        .context("failed to write the class registration cookie")?;
    tracing::debug!(class_id = %class_id, factory, class_context, "CoRegisterClassObject");
    ctx.last_error().set_process_last_error(S_OK);
    ctx.finish(u64::from(S_OK))
}

/// Handles `OLE32.dll!CoRevokeClassObject`.
pub fn handle_co_revoke_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cookie_raw = ctx.engine.read_rcx()?;
    let cookie = cookie_raw & 0xffff_ffff;
    let status = if lock_classes().revoke(cookie) {
        S_OK
    } else {
        CO_E_OBJNOTREG
    };
    ctx.last_error().set_process_last_error(status);
    ctx.finish(u64::from(status))
}

/// Handles `OLE32.dll!CoGetClassObject`.
///
/// Answers with the factory the registering session published. The `riid` is
/// not consulted: WIE has no interface table for a guest object, and returning
/// the factory unchanged is what a local-server client does with it next.
pub fn handle_co_get_class_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let class_id_va = engine.read_rcx()?;
    let class_context = u32::try_from(engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let _server_info = engine.read_r8()?;
    let _interface_id = engine.read_r9()?;
    let out_va = arg(engine, 4).unwrap_or(0);

    let Ok(class_id) = read_guid(engine, class_id_va) else {
        ctx.last_error().set_process_last_error(E_INVALIDARG);
        return ctx.finish(u64::from(E_INVALIDARG));
    };
    if out_va == 0 {
        ctx.last_error().set_process_last_error(E_INVALIDARG);
        return ctx.finish(u64::from(E_INVALIDARG));
    }
    let registry = lock_classes();
    let Some(registered) = registry.get(&class_id, class_context) else {
        drop(registry);
        ctx.last_error().set_process_last_error(REGDB_E_CLASSNOTREG);
        return ctx.finish(u64::from(REGDB_E_CLASSNOTREG));
    };
    let factory = registered.factory;
    drop(registry);
    engine
        .mem_write(out_va, &factory.to_le_bytes())
        .context("failed to write the class factory pointer")?;
    tracing::debug!(class_id = %class_id, factory, "CoGetClassObject");
    ctx.last_error().set_process_last_error(S_OK);
    ctx.finish(u64::from(S_OK))
}

/// Handles `OLE32.dll!CoResumeClassObjects`.
pub fn handle_co_resume_class_objects(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.last_error().set_process_last_error(S_OK);
    ctx.finish(u64::from(S_OK))
}

/// Handles `OLE32.dll!CoAddRefServerProcess`.
pub fn handle_co_add_ref_server_process(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let next = SERVER_PROCESS_REFS
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    ctx.finish(u64::from(next))
}

/// Handles `OLE32.dll!CoReleaseServerProcess`.
pub fn handle_co_release_server_process(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let prev = SERVER_PROCESS_REFS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(1))
        })
        .unwrap_or(0);
    ctx.finish(u64::from(prev.saturating_sub(1)))
}

/// Dispatch table for `ole32.dll`.
const DISPATCH: &[(&str, crate::soft_dispatch::SoftHandler)] = &[
    ("coregisterclassobject", handle_co_register_class_object),
    ("corevokeclassobject", handle_co_revoke_class_object),
    ("cogetclassobject", handle_co_get_class_object),
    ("coresumeclassobjects", handle_co_resume_class_objects),
    ("coaddrefserverprocess", handle_co_add_ref_server_process),
    ("coreleaseserverprocess", handle_co_release_server_process),
];

/// The `ole32.dll` exports this module hosts.
pub(crate) const EXPORTS: &[&str] = &[
    "coaddrefserverprocess",
    "cogetclassobject",
    "coregisterclassobject",
    "coreleaseserverprocess",
    "coresumeclassobjects",
    "corevokeclassobject",
];

/// Is `library!name` a local-server COM registration export hosted here?
///
/// `CoGetClassObject` stays with Wine's guest `ole32.dll` for in-proc COM
/// servers; registration/revocation/resume/server-refcount are intercepted so
/// guest factories succeed without an external `rpcss` daemon.
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case("ole32.dll")
        && (name.eq_ignore_ascii_case("CoRegisterClassObject")
            || name.eq_ignore_ascii_case("CoRevokeClassObject")
            || name.eq_ignore_ascii_case("CoResumeClassObjects")
            || name.eq_ignore_ascii_case("CoAddRefServerProcess")
            || name.eq_ignore_ascii_case("CoReleaseServerProcess"))
}

/// Soft dispatch for the `ole32.dll` names WIE hosts.
pub fn dispatch_ole32(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    for (export, handler) in DISPATCH {
        if export.eq_ignore_ascii_case(name) {
            return handler(ctx).map(Some);
        }
    }
    Ok(None)
}
