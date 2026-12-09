//! `System.Threading`: `Thread`, `Monitor`, `Interlocked`, and the task surface.
//!
//! The CLR here is single-threaded, and saying so is the honest model: a
//! `Thread` starts and immediately runs its delegate to completion on the
//! current frame, `Monitor` is a no-op lock (nothing to contend with), and
//! `Interlocked` still performs the atomic operation because a guest can observe
//! its result even with one thread.

use crate::error::ClrResult;
use crate::heap::ClrObject;
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{int_at, object_at};

/// `System.Threading.Thread`.
pub(crate) fn thread<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Start" => {
            // A thread body runs to completion here, because this CLR is
            // single-threaded; the delegate is invoked, not scheduled.
            if let Some(id) = object_at(args, 0)
                && let Some(fields) = vm.heap().try_get(id).and_then(ClrObject::fields)
                && let Some(ClrValue::ObjectRef(delegate)) = fields.first().cloned()
            {
                drop(vm.invoke_delegate(delegate, &[])?);
            }
            ClrValue::Null
        }
        "Join" => ClrValue::Null,
        "Sleep" => ClrValue::Null,
        "get_CurrentThread" => {
            let type_id = vm.type_id_by_name("System.Threading.Thread");
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: Vec::new(),
            }))
        }
        "get_ManagedThreadId" | "get_CurrentThreadId" => ClrValue::I4(1),
        "get_IsAlive" => ClrValue::Bool(false),
        "get_IsBackground" | "get_IsThreadPoolThread" => ClrValue::Bool(false),
        "set_IsBackground" | "set_Name" | "Abort" | "Interrupt" => ClrValue::Null,
        "get_Name" => ClrValue::ObjectRef(vm.allocate_string("main")),
        "get_Priority" => ClrValue::I4(2),
        "Yield" | "SpinWait" | "MemoryBarrier" => ClrValue::Null,
        "VolatileRead" => args.first().cloned().unwrap_or(ClrValue::Null),
        "VolatileWrite" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Threading.Monitor`.
pub(crate) fn monitor<H: HostBridge>(
    _vm: &mut ClrVm<H>,
    site: &CallSite,
    _args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Enter" | "Exit" | "Pulse" | "PulseAll" => ClrValue::Null,
        "TryEnter" => ClrValue::Bool(true),
        "Wait" => ClrValue::Bool(true),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Threading.Interlocked`.
pub(crate) fn interlocked<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Increment" => compare_exchange(vm, args, |value| value.wrapping_add(1))?,
        "Decrement" => compare_exchange(vm, args, |value| value.wrapping_sub(1))?,
        "Add" => compare_exchange(vm, args, |value| value.wrapping_add(int_at(args, 1)))?,
        "Exchange" => {
            if let Some(ClrValue::ManagedPtr(handle)) = args.first().cloned() {
                let previous = vm.read_address(handle)?;
                vm.write_address(handle, args.get(1).cloned().unwrap_or(ClrValue::Null))?;
                previous
            } else {
                args.get(1).cloned().unwrap_or(ClrValue::Null)
            }
        }
        "CompareExchange" => {
            if let Some(ClrValue::ManagedPtr(handle)) = args.first().cloned() {
                let current = vm.read_address(handle)?;
                let comparand = args.get(2).cloned().unwrap_or(ClrValue::Null);
                if current == comparand {
                    vm.write_address(handle, args.get(1).cloned().unwrap_or(ClrValue::Null))?;
                }
                current
            } else {
                args.get(2).cloned().unwrap_or(ClrValue::Null)
            }
        }
        "MemoryBarrier" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// Apply `update` to the value behind the `ref` first argument, returning the
/// new value (that is what `Interlocked.Increment` returns).
fn compare_exchange<H: HostBridge>(
    vm: &mut ClrVm<H>,
    args: &[ClrValue],
    update: impl Fn(i64) -> i64,
) -> ClrResult<ClrValue> {
    let Some(ClrValue::ManagedPtr(handle)) = args.first().cloned() else {
        return Ok(ClrValue::I4(0));
    };
    let current = vm.read_address(handle)?;
    let wide = matches!(current, ClrValue::I8(_));
    let number = update(current.as_i8().unwrap_or(0));
    let value = if wide {
        ClrValue::I8(number)
    } else {
        ClrValue::I4(number as i32)
    };
    vm.write_address(handle, value.clone())?;
    Ok(value)
}

/// `System.Threading.Tasks.Task` and the thread pool: run inline, in order.
pub(crate) fn tasks<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Run" | "QueueUserWorkItem" | "StartNew" => {
            if let Some(ClrValue::ObjectRef(delegate)) = args.first().cloned()
                && vm.heap().try_get(delegate).is_some()
                && matches!(vm.heap().try_get(delegate), Some(ClrObject::Delegate(_)))
            {
                drop(vm.invoke_delegate(delegate, &[])?);
            }
            let type_id = vm.type_id_by_name("System.Threading.Tasks.Task");
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: Vec::new(),
            }))
        }
        "Wait" | "WaitAll" | "WaitAny" => ClrValue::Null,
        "get_IsCompleted" | "get_IsCompletedSuccessfully" => ClrValue::Bool(true),
        "GetAwaiter" | "ConfigureAwait" => args.first().cloned().unwrap_or(ClrValue::Null),
        "get_Result" => ClrValue::Null,
        "FromResult" => args.first().cloned().unwrap_or(ClrValue::Null),
        "Delay" | "Yield" => ClrValue::Null,
        "get_CompletedTask" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}
