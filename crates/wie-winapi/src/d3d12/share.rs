//! `CreateSharedHandle`, `OpenSharedHandle` and `OpenSharedHandleByName` — the
//! in-process half of D3D12's NT handle sharing.
//!
//! # What a handle is here
//!
//! On Windows a shared handle is a kernel object: `CreateSharedHandle` asks the
//! D3D12 runtime for one, and every process that hands it to `OpenSharedHandle`
//! receives a COM object for the same underlying resource. WIE has one guest
//! process and one object table, so a handle is a *token* — an opaque value in
//! [`SHARED_HANDLE_BASE`]`..` — that names an entry of
//! [`D3D12State::shared_handles`]. The two operations keep the contract a guest
//! can observe:
//!
//! | call | answer |
//! |---|---|
//! | `CreateSharedHandle` | a fresh non-zero token, plus the optional name |
//! | `OpenSharedHandle` | the object, with one more reference |
//! | `OpenSharedHandleByName` | a fresh token for the named object |
//!
//! # What is refused, and why
//!
//! * An object that is not a resource, heap or fence has no shareable
//!   representation in D3D12 at all, so it is `E_INVALIDARG`.
//! * A name another live handle already carries is
//!   `DXGI_ERROR_NAME_ALREADY_EXISTS`: silently returning the first handle would
//!   hand a second guest module an object the first one owns.
//! * A token WIE never handed out, or whose object has been released, is
//!   `E_INVALIDARG` — a stale handle must not resurrect an object.
//!
//! Cross-process sharing does not exist here (there is one process), and the
//! handle is never a real kernel handle, so a guest that called
//! `CloseHandle` on it would be closing a value only WIE knows.

use anyhow::Result;

use crate::d3d12::{
    DXGI_ERROR_NOT_FOUND, E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, ObjectPayload,
    S_OK, iid_ok,
};
use crate::guest_memory::write_u64;
use crate::guest_string::read_utf16_lossy;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// First token a shared handle takes. Far above every guest address WIE hands
/// out for an object, and never zero.
pub(crate) const SHARED_HANDLE_BASE: u64 = 0x7D3D_1200_0000_0000;

/// Most shared handles one session may hold, and the extent of the token space.
pub(crate) const MAX_SHARED_HANDLES: u32 = 65_536;

/// Longest shareable name WIE reads, in UTF-16 units.
const MAX_NAME_UNITS: usize = 256;

/// `DXGI_ERROR_NAME_ALREADY_EXISTS` — a name another live handle carries.
pub(crate) const DXGI_ERROR_NAME_ALREADY_EXISTS: u64 = 0x887A_002C;

/// What a shared handle names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SharedKind {
    /// `ID3D12Resource`.
    Resource,
    /// `ID3D12Heap`.
    Heap,
    /// `ID3D12Fence`.
    Fence,
}

impl SharedKind {
    /// The kind of the object at `object`, or `None` when D3D12 does not share
    /// objects of that type.
    pub(crate) fn of(payload: &ObjectPayload) -> Option<Self> {
        match payload {
            ObjectPayload::Resource(_) => Some(Self::Resource),
            ObjectPayload::Heap(_) => Some(Self::Heap),
            ObjectPayload::Fence(_) => Some(Self::Fence),
            _ => None,
        }
    }
}

/// One live shared handle.
#[derive(Debug)]
pub(crate) struct SharedHandleRecord {
    /// The COM object the handle names.
    object: u64,
    /// What that object is.
    kind: SharedKind,
    /// The name the creator gave it, for `OpenSharedHandleByName`.
    name: Option<String>,
}

impl SharedHandleRecord {
    /// A handle for `object`, optionally named.
    pub(crate) const fn new(object: u64, kind: SharedKind, name: Option<String>) -> Self {
        Self { object, kind, name }
    }

    /// The object the handle names.
    pub(crate) const fn object(&self) -> u64 {
        self.object
    }

    /// What that object is.
    pub(crate) const fn kind(&self) -> SharedKind {
        self.kind
    }
}

impl crate::d3d12::D3D12State {
    /// Record a handle for `object` and return the token a guest holds.
    ///
    /// `Ok(0)` when the token space is exhausted, which the caller reports as
    /// `E_OUTOFMEMORY`.
    pub(crate) fn insert_shared_handle(
        &mut self,
        object: u64,
        kind: SharedKind,
        name: Option<String>,
    ) -> u64 {
        let ordinal = self.next_shared_handle;
        if ordinal >= MAX_SHARED_HANDLES {
            return 0;
        }
        self.next_shared_handle = ordinal.saturating_add(1);
        let token = SHARED_HANDLE_BASE.saturating_add(u64::from(ordinal));
        self.shared_handles
            .insert(token, SharedHandleRecord::new(object, kind, name));
        token
    }

    /// The handle record behind `token`, when WIE handed that value out.
    pub(crate) fn shared_handle(&self, token: u64) -> Option<&SharedHandleRecord> {
        self.shared_handles.get(&token)
    }

    /// A token naming the object `name` was given, when one exists.
    ///
    /// A linear scan: a guest names a handful of objects, and an index would need
    /// the same bookkeeping on every creation to save a comparison count nothing
    /// measures.
    pub(crate) fn shared_handle_by_name(&self, name: &str) -> Option<u64> {
        self.shared_handles
            .iter()
            .find(|(_, record)| record.name.as_deref() == Some(name))
            .map(|(token, _)| *token)
    }

    /// Whether any live handle already carries `name`.
    fn name_taken(&self, name: &str) -> bool {
        self.shared_handle_by_name(name).is_some()
    }
}

/// `ID3D12Device::CreateSharedHandle(pObject, pAttributes, Access, lpName,
/// pHandle)`.
pub(crate) fn create_shared_handle(
    ctx: &mut HandlerContext<'_>,
    object: u64,
    name_pointer: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let kind = match ctx.state.d3d12().payload(object) {
        Some(payload) => match SharedKind::of(payload) {
            Some(kind) => kind,
            None => return ctx.finish(E_INVALIDARG),
        },
        None => return ctx.finish(E_INVALIDARG),
    };
    let name = if name_pointer == 0 {
        None
    } else {
        Some(read_utf16_lossy(
            &mut *ctx.engine,
            name_pointer,
            MAX_NAME_UNITS,
        )?)
    };
    if let Some(name) = name.as_deref()
        && ctx.state.d3d12().name_taken(name)
    {
        return ctx.finish(DXGI_ERROR_NAME_ALREADY_EXISTS);
    }
    let token = ctx.state.d3d12().insert_shared_handle(object, kind, name);
    if token == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, token)?;
    ctx.finish(S_OK)
}

/// `ID3D12Device::OpenSharedHandle(NTHANDLE, REFIID, void **ppvObj)`.
///
/// The object is the one the handle names, with one more reference — D3D12's
/// contract, since the caller owns what it opens.
pub(crate) fn open_shared_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let token = arg(&mut *ctx.engine, 1)?;
    let riid = arg(&mut *ctx.engine, 2)?;
    let out = arg(&mut *ctx.engine, 3)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let object = match ctx.state.d3d12().shared_handle(token) {
        Some(record) if record.object() != 0 => record.object(),
        _ => return ctx.finish(E_INVALIDARG),
    };
    // The object may have been released between the two calls: a handle alone
    // keeps no reference in D3D12, so the open fails rather than resurrecting it.
    let family = ctx.state.d3d12().answered_iids(object);
    if !iid_ok(ctx, riid, family)? {
        return ctx.finish(E_NOINTERFACE);
    }
    ctx.state.d3d12().add_ref(object);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `ID3D12Device::OpenSharedHandleByName(LPCWSTR Name, DWORD Access,
/// HANDLE *pNTHandle)`.
///
/// Answers a *new* token for the named object, which the guest then passes to
/// [`open_shared_handle`] — exactly the two-step Windows contract.
pub(crate) fn open_shared_handle_by_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_pointer = arg(&mut *ctx.engine, 1)?;
    let out = arg(&mut *ctx.engine, 3)?;
    if name_pointer == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let name = read_utf16_lossy(&mut *ctx.engine, name_pointer, MAX_NAME_UNITS)?;
    let (object, kind) = match ctx
        .state
        .d3d12()
        .shared_handle_by_name(&name)
        .and_then(|token| ctx.state.d3d12().shared_handle(token))
    {
        Some(record) => (record.object(), record.kind()),
        None => return ctx.finish(DXGI_ERROR_NOT_FOUND),
    };
    let token = ctx.state.d3d12().insert_shared_handle(object, kind, None);
    if token == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, token)?;
    ctx.finish(S_OK)
}
