//! `rpcrt4.dll`: local (LRPC) RPC endpoints, string bindings and binding
//! handles, shared across the sessions of one emulator.
//!
//! # What this implements, and what it deliberately does not
//!
//! Windows RPC has two halves: the *binding* surface (compose a string binding,
//! make a binding handle, register a protocol sequence endpoint, register an
//! interface, listen) and the *marshalling* surface (`NdrClientCall2` walks the
//! MIDL format string and picks the call apart).
//!
//! The binding half is real here. Endpoints, interfaces and bindings live in a
//! process-wide registry ([`lock_rpc`]), so a server in one guest process and a
//! client in another resolve the same `ncalrpc` endpoint — which is exactly what
//! `RpcServerUseProtseqEp(..., "ncalrpc", endpoint)` plus
//! `RpcStringBindingCompose` is for.
//!
//! The marshalling half is a *reachability* check, not a stub interpreter: WIE
//! cannot decode a MIDL format string into an argument list, so `NdrClientCall*`
//! does not execute a guest interface's procedures. It reports the error the
//! client would have received anyway when the call cannot be delivered —
//! `RPC_S_SERVER_UNAVAILABLE` with no endpoint listening, `RPC_S_UNKNOWN_IF`
//! when endpoints exist but no interface was registered — instead of returning
//! garbage or trapping. Anything a caller does after a successful dispatch is
//! therefore out of reach; anything it does on the failure path is not.

use foldhash::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use crate::guest_string::read_arg_string;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};
use anyhow::{Context, Result};

/// `RPC_S_OK`.
pub const RPC_S_OK: u32 = 0;
/// `RPC_S_INVALID_STRING_BINDING`.
const RPC_S_INVALID_STRING_BINDING: u32 = 1700;
/// `RPC_S_INVALID_BINDING`.
const RPC_S_INVALID_BINDING: u32 = 1702;
/// `RPC_S_PROTSEQ_NOT_SUPPORTED`.
const RPC_S_PROTSEQ_NOT_SUPPORTED: u32 = 1703;
/// `RPC_S_UNKNOWN_IF` — no interface is registered for the endpoint.
const RPC_S_UNKNOWN_IF: u32 = 1718;
/// `RPC_S_SERVER_UNAVAILABLE` — nothing is listening.
pub const RPC_S_SERVER_UNAVAILABLE: u32 = 1722;
/// `RPC_S_OUT_OF_MEMORY`.
const RPC_S_OUT_OF_MEMORY: u32 = 14;

/// One registered `RpcServerUseProtseqEp` endpoint.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// Protocol sequence (`ncalrpc`, `ncacn_np`, …).
    pub protseq: String,
    /// Endpoint name (`\pipe\…` for LRPC).
    pub endpoint: String,
    /// Security descriptor the registration carried (opaque, 0 = default).
    pub security: u64,
}

/// One interface registered against the server (`RpcServerRegisterIf*`).
#[derive(Debug, Clone, Copy)]
pub struct RegisteredInterface {
    /// Guest `RPC_IF_HANDLE` — the MIDL-generated interface spec.
    pub interface_spec: u64,
    /// `MgrTypeUuid` argument (0 when the caller passed `NULL`).
    pub manager_type: u64,
    /// `MgrEpv` argument — the manager's entry-point vector.
    pub manager_epv: u64,
    /// `RpcServerRegisterIfEx`'s flags.
    pub flags: u32,
    /// `RpcServerRegisterIfEx`'s `MaxCalls`.
    pub max_calls: u32,
}

/// One binding handle (`RpcBindingFromStringBinding`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// Protocol sequence parsed out of the string binding.
    pub protseq: String,
    /// Network address (`ncacn_np` host), empty for LRPC.
    pub network: String,
    /// Endpoint name.
    pub endpoint: String,
    /// Object UUID, if the string carried one.
    pub object_uuid: String,
}

/// The process-wide RPC registry.
#[derive(Debug, Default)]
pub struct RpcRegistry {
    endpoints: HashMap<(String, String), Endpoint>,
    interfaces: Vec<RegisteredInterface>,
    bindings: HashMap<u64, Binding>,
    next_binding: u64,
    listening: bool,
}

impl RpcRegistry {
    fn normalize_protseq(protseq: &str) -> String {
        protseq.trim().to_ascii_lowercase()
    }

    fn normalize_endpoint(endpoint: &str) -> String {
        endpoint.trim().to_ascii_lowercase()
    }

    /// Register an endpoint (`RpcServerUseProtseqEp*`).
    pub fn use_protseq_endpoint(&mut self, protseq: &str, endpoint: &str, security: u64) {
        let key = (
            Self::normalize_protseq(protseq),
            Self::normalize_endpoint(endpoint),
        );
        self.endpoints.entry(key).or_insert_with(|| Endpoint {
            protseq: protseq.trim().to_owned(),
            endpoint: endpoint.trim().to_owned(),
            security,
        });
    }

    /// Whether `protseq` is one this emulator carries.
    ///
    /// Both local sequences are accepted: `ncalrpc` (ALPC, endpoint is a name)
    /// and `ncacn_np` (named pipes, endpoint is a pipe name).
    #[must_use]
    pub fn supports_protseq(protseq: &str) -> bool {
        matches!(
            Self::normalize_protseq(protseq).as_str(),
            "ncalrpc" | "ncacn_np"
        )
    }

    /// Register an interface for the listening server.
    pub fn register_interface(&mut self, interface: RegisteredInterface) {
        self.interfaces.push(interface);
    }

    /// Number of registered interfaces.
    #[must_use]
    pub fn interface_count(&self) -> usize {
        self.interfaces.len()
    }

    /// Start listening (`RpcServerListen`).
    ///
    /// `listen` never blocks: WIE returns to the guest once the endpoint is
    /// registered, and the server's own receive loop is what a real caller would
    /// sit in — which the emulator has nothing to accept.
    pub fn listen(&mut self) {
        self.listening = true;
    }

    /// Stop listening (`RpcMgmtStopServerListening`).
    pub fn stop_listening(&mut self) {
        self.listening = false;
    }

    /// Whether a server is listening.
    #[must_use]
    pub fn is_listening(&self) -> bool {
        self.listening
    }

    /// Create a binding handle from a parsed binding.
    pub fn bind(&mut self, binding: Binding) -> u64 {
        self.next_binding = self.next_binding.saturating_add(1);
        let handle = FIRST_BINDING_HANDLE.saturating_add(self.next_binding);
        self.bindings.insert(handle, binding);
        handle
    }

    /// The binding a handle names.
    #[must_use]
    pub fn binding(&self, handle: u64) -> Option<&Binding> {
        self.bindings.get(&handle)
    }

    /// Drop a binding handle.
    pub fn release_binding(&mut self, handle: u64) -> bool {
        self.bindings.remove(&handle).is_some()
    }

    /// The error a local dispatch would report for this binding.
    ///
    /// `None` means "a server that could accept this call exists in this
    /// emulator"; see the module docs for why the call itself is not run.
    #[must_use]
    pub fn dispatch_status(&self, handle: u64) -> Option<u32> {
        let Some(binding) = self.bindings.get(&handle) else {
            return Some(RPC_S_INVALID_BINDING);
        };
        let key = (
            Self::normalize_protseq(&binding.protseq),
            Self::normalize_endpoint(&binding.endpoint),
        );
        if !self.endpoints.contains_key(&key) {
            return Some(RPC_S_SERVER_UNAVAILABLE);
        }
        if self.interfaces.is_empty() {
            return Some(RPC_S_UNKNOWN_IF);
        }
        None
    }
}

/// First binding-handle value this registry hands out.
const FIRST_BINDING_HANDLE: u64 = 0x0000_0000_5E00_0001;

/// Lock the process-wide RPC registry, recovering a poisoned guard.
pub fn lock_rpc() -> MutexGuard<'static, RpcRegistry> {
    static RPC: OnceLock<Mutex<RpcRegistry>> = OnceLock::new();
    RPC.get_or_init(|| Mutex::new(RpcRegistry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Parse a string binding (`protseq:network@endpoint[options]`).
///
/// The grammar is the documented one; the emulator ignores the option list
/// because every option it would honour (endpoint, network address) is already
/// in the string.
#[must_use]
pub fn parse_string_binding(text: &str) -> Option<Binding> {
    let trimmed = text.trim();
    let (protseq, rest) = trimmed.split_once(':')?;
    if protseq.is_empty() {
        return None;
    }
    // `[options]` never carries an endpoint; strip it before splitting on `@`.
    let without_options = rest.split_once('[').map_or(rest, |(head, _)| head);
    let (network, endpoint) = without_options
        .split_once('@')
        .map_or(("", without_options), |(network, endpoint)| {
            (network, endpoint)
        });
    Some(Binding {
        protseq: protseq.to_ascii_lowercase(),
        network: network.to_owned(),
        endpoint: endpoint.to_owned(),
        object_uuid: String::new(),
    })
}

/// Compose a string binding from its parts (`RpcStringBindingCompose*`).
#[must_use]
pub fn compose_string_binding(
    object_uuid: &str,
    protseq: &str,
    network: &str,
    endpoint: &str,
    options: &str,
) -> Option<String> {
    if protseq.trim().is_empty() {
        return None;
    }
    let mut composed = protseq.trim().to_owned();
    composed.push(':');
    if !object_uuid.trim().is_empty() {
        composed.push_str(object_uuid.trim());
        composed.push('@');
    }
    composed.push_str(network.trim());
    composed.push('@');
    composed.push_str(endpoint.trim());
    if !options.trim().is_empty() {
        composed.push('[');
        composed.push_str(options.trim());
        composed.push(']');
    }
    Some(composed)
}

/// Copy `text` into a guest heap block as a NUL-terminated string of `wide`
/// width, and return its address.
fn alloc_guest_string(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    text: &str,
    wide: bool,
) -> Result<u64> {
    let mut bytes: Vec<u8> = if wide {
        text.encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect()
    } else {
        text.as_bytes().to_vec()
    };
    bytes.extend_from_slice(if wide { &[0, 0] } else { &[0] });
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

/// Read an optional string argument.
fn opt_string(engine: &mut dyn wie_cpu::CpuEngine, va: u64, wide: bool) -> Result<String> {
    if va == 0 {
        return Ok(String::new());
    }
    read_arg_string(engine, va, wide)
}

/// Handles `RPCRT4.dll!RpcStringBindingComposeW`.
pub fn handle_string_binding_compose_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    string_binding_compose(ctx, true)
}

/// Handles `RPCRT4.dll!RpcStringBindingComposeA`.
pub fn handle_string_binding_compose_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    string_binding_compose(ctx, false)
}

fn string_binding_compose(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let object_va = engine.read_rcx()?;
    let protseq_va = engine.read_rdx()?;
    let network_va = engine.read_r8()?;
    let endpoint_va = engine.read_r9()?;
    let options_va = arg(engine, 4).unwrap_or(0);
    let out_va = arg(engine, 5).unwrap_or(0);

    let object_uuid = opt_string(engine, object_va, wide)?;
    let protseq = opt_string(engine, protseq_va, wide)?;
    let network = opt_string(engine, network_va, wide)?;
    let endpoint = opt_string(engine, endpoint_va, wide)?;
    let options = opt_string(engine, options_va, wide)?;

    let Some(composed) =
        compose_string_binding(&object_uuid, &protseq, &network, &endpoint, &options)
    else {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_STRING_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_STRING_BINDING));
    };
    if out_va == 0 {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_STRING_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_STRING_BINDING));
    }
    let state = &mut *ctx.state;
    let address = alloc_guest_string(engine, state, &composed, wide)?;
    if address == 0 {
        ctx.last_error().set_process_last_error(RPC_S_OUT_OF_MEMORY);
        return ctx.finish(u64::from(RPC_S_OUT_OF_MEMORY));
    }
    engine
        .mem_write(out_va, &address.to_le_bytes())
        .context("failed to write RpcStringBindingCompose string binding")?;
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcStringFreeW` / `RpcStringFreeA` — the pointer was
/// host heap the guest heap owns, so the free is the guest's own business.
pub fn handle_string_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_va = engine.read_rcx()?;
    if out_va != 0 {
        engine
            .mem_write(out_va, &0_u64.to_le_bytes())
            .context("failed to clear the freed string binding")?;
    }
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcBindingFromStringBindingW`.
pub fn handle_binding_from_string_binding_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    binding_from_string_binding(ctx, true)
}

/// Handles `RPCRT4.dll!RpcBindingFromStringBindingA`.
pub fn handle_binding_from_string_binding_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    binding_from_string_binding(ctx, false)
}

fn binding_from_string_binding(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let string_va = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    let text = opt_string(engine, string_va, wide)?;
    let Some(binding) = parse_string_binding(&text) else {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_STRING_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_STRING_BINDING));
    };
    if out_va == 0 {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_STRING_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_STRING_BINDING));
    }
    let handle = lock_rpc().bind(binding);
    engine
        .mem_write(out_va, &handle.to_le_bytes())
        .context("failed to write RpcBindingFromStringBinding handle")?;
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcBindingFree` — clears the caller's handle.
pub fn handle_binding_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle_va = engine.read_rcx()?;
    if handle_va == 0 {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_BINDING));
    }
    let handle = crate::guest_memory::read_u64(engine, handle_va)?;
    let released = lock_rpc().release_binding(handle);
    engine
        .mem_write(handle_va, &0_u64.to_le_bytes())
        .context("failed to clear the freed binding handle")?;
    let status = if released {
        RPC_S_OK
    } else {
        RPC_S_INVALID_BINDING
    };
    ctx.last_error().set_process_last_error(status);
    ctx.finish(u64::from(status))
}

/// Handles `RPCRT4.dll!RpcServerUseProtseqEpW`.
pub fn handle_server_use_protseq_ep_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    server_use_protseq_ep(ctx, true)
}

/// Handles `RPCRT4.dll!RpcServerUseProtseqEpA`.
pub fn handle_server_use_protseq_ep_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    server_use_protseq_ep(ctx, false)
}

fn server_use_protseq_ep(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let protseq_va = engine.read_rcx()?;
    let _max_calls = engine.read_rdx()?;
    let endpoint_va = engine.read_r8()?;
    let security = engine.read_r9()?;
    let protseq = opt_string(engine, protseq_va, wide)?;
    let endpoint = opt_string(engine, endpoint_va, wide)?;
    if protseq.is_empty() || endpoint.is_empty() {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_STRING_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_STRING_BINDING));
    }
    if !RpcRegistry::supports_protseq(&protseq) {
        ctx.last_error()
            .set_process_last_error(RPC_S_PROTSEQ_NOT_SUPPORTED);
        return ctx.finish(u64::from(RPC_S_PROTSEQ_NOT_SUPPORTED));
    }
    lock_rpc().use_protseq_endpoint(&protseq, &endpoint, security);
    tracing::debug!(protseq = %protseq, endpoint = %endpoint, "RpcServerUseProtseqEp");
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcServerRegisterIf`, `RpcServerRegisterIfEx` and
/// `RpcServerRegisterIf2`.
///
/// All three register the same triple; only the optional `MgrEpv`/flags differ,
/// and the emulator carries flags through for inspection without acting on them.
pub fn handle_server_register_if(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let interface_spec = engine.read_rcx()?;
    let manager_type = engine.read_rdx()?;
    let manager_epv = engine.read_r8()?;
    let flags = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let max_calls = arg(engine, 4).map_or(0, |raw| u32::try_from(raw & 0xffff_ffff).unwrap_or(0));
    if interface_spec == 0 {
        ctx.last_error()
            .set_process_last_error(RPC_S_INVALID_BINDING);
        return ctx.finish(u64::from(RPC_S_INVALID_BINDING));
    }
    lock_rpc().register_interface(RegisteredInterface {
        interface_spec,
        manager_type,
        manager_epv,
        flags,
        max_calls,
    });
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcServerListen`.
///
/// `DontWait == FALSE` means "block until stopped"; WIE returns immediately
/// after marking the server listening, because the host thread is what the
/// guest would be blocking, and guest code cannot run on it.
pub fn handle_server_listen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _min_threads = engine.read_rcx()?;
    let _max_calls = engine.read_rdx()?;
    let dont_wait = engine.read_r8()? != 0;
    let mut registry = lock_rpc();
    registry.listen();
    tracing::debug!(dont_wait, "RpcServerListen: server marked listening");
    drop(registry);
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!RpcMgmtStopServerListening`.
pub fn handle_mgmt_stop_server_listening(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _binding = ctx.engine.read_rcx()?;
    lock_rpc().stop_listening();
    ctx.last_error().set_process_last_error(RPC_S_OK);
    ctx.finish(u64::from(RPC_S_OK))
}

/// Handles `RPCRT4.dll!NdrClientCall2` and `NdrClientCall3`.
///
/// Reports the status a local dispatch would produce (see the module docs for
/// the marshalling limit): the call is delivered only as far as the endpoint
/// check, and a caller that gets `RPC_S_OK` back is talking to a listening
/// server registered in this emulator.
pub fn handle_ndr_client_call(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // `NdrClientCall2(MIDL_STUB_DESC* pStubDesc, PFORMAT_STRING pFormat, ...)`
    // and `NdrClientCall3(MIDL_STUBLESS_PROXY_INFO* pProxyInfo, ...)`: either
    // way the first argument is the stub description, whose `RpcInterface-
    // Information` the emulator cannot interpret. The binding handle lives in
    // the format string, so the *reachability* answer comes from the registry
    // as a whole.
    let _stub = engine.read_rcx()?;
    let _format = engine.read_rdx()?;
    let registry = lock_rpc();
    let status = if !registry.is_listening() {
        RPC_S_SERVER_UNAVAILABLE
    } else if registry.interface_count() == 0 {
        RPC_S_UNKNOWN_IF
    } else {
        RPC_S_OK
    };
    drop(registry);
    ctx.last_error().set_process_last_error(status);
    ctx.finish(u64::from(status))
}

/// Dispatch table for `rpcrt4.dll`.
const DISPATCH: &[(&str, crate::soft_dispatch::SoftHandler)] = &[
    ("rpcstringbindingcomposew", handle_string_binding_compose_w),
    ("rpcstringbindingcomposea", handle_string_binding_compose_a),
    ("rpcstringfreew", handle_string_free),
    ("rpcstringfreea", handle_string_free),
    (
        "rpcbindingfromstringbindingw",
        handle_binding_from_string_binding_w,
    ),
    (
        "rpcbindingfromstringbindinga",
        handle_binding_from_string_binding_a,
    ),
    ("rpcbindingfree", handle_binding_free),
    ("rpcserveruseprotseqepw", handle_server_use_protseq_ep_w),
    ("rpcserveruseprotseqepa", handle_server_use_protseq_ep_a),
    ("rpcserverregisterif", handle_server_register_if),
    ("rpcserverregisterifex", handle_server_register_if),
    ("rpcserverregisterif2", handle_server_register_if),
    ("rpcserverlisten", handle_server_listen),
    ("rpcserverlistenex", handle_server_listen),
    ("rpcserverregisterauthinfo", handle_server_listen),
    ("rpcserverinqbindings", handle_server_listen),
    (
        "rpcmgmtstopserverlistening",
        handle_mgmt_stop_server_listening,
    ),
    ("ndrclientcall2", handle_ndr_client_call),
    ("ndrclientcall3", handle_ndr_client_call),
];

/// The `rpcrt4.dll` export census.
pub(crate) const EXPORTS: &[&str] = &[
    "ndrclientcall2",
    "ndrclientcall3",
    "rpcmgmtstopserverlistening",
    "rpcbindingfree",
    "rpcbindingfromstringbindinga",
    "rpcbindingfromstringbindingw",
    "rpcserverinqbindings",
    "rpcserverlisten",
    "rpcserverlistenex",
    "rpcserverregisterauthinfo",
    "rpcserverregisterif",
    "rpcserverregisterif2",
    "rpcserverregisterifex",
    "rpcserveruseprotseqepa",
    "rpcserveruseprotseqepw",
    "rpcstringbindingcomposea",
    "rpcstringbindingcomposew",
    "rpcstringfreea",
    "rpcstringfreew",
];

/// Soft dispatch for `rpcrt4.dll`.
pub fn dispatch_rpcrt4(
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
