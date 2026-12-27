//! Delegates: creation, invocation lists, and invocation.
//!
//! A delegate in the CLI is an object holding a target and a method pointer, and
//! `MulticastDelegate` extends that with a list. The two operations the IL
//! actually performs are:
//!
//! * `newobj MyDel::.ctor(object, native int)` — build one from an `ldftn`
//!   result (or from `ldvirtftn`, which resolves the override first), and
//! * `callvirt MyDel::Invoke(...)` — run every entry in order and return the
//!   last one's result.
//!
//! The invocation list is a `Vec` on the object ([`crate::heap::DelegateObject`]),
//! so `Combine` and `Remove` are list edits rather than a linked list of
//! delegate objects, and `GetInvocationList` can hand back real delegates.
//!
//! F# closures need nothing special here: `FSharpFunc<,>.Invoke` is an ordinary
//! virtual method, and a closure object overrides it, so `callvirt` resolves
//! through the vtable ([`crate::typesystem`]).

use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, DelegateEntry, DelegateObject, GcId};
use crate::types::{ClrValue, TypeId};
use crate::vm::{CallSite, ClrVm, HostBridge, MethodHandle, ReturnAction};

impl<H: HostBridge> ClrVm<H> {
    /// Build a single-cast delegate over `method`.
    pub(crate) fn create_delegate(
        &mut self,
        type_id: TypeId,
        target: Option<GcId>,
        method: MethodHandle,
    ) -> ClrResult<GcId> {
        let signature = self.method_signature(method)?;
        Ok(self.heap.allocate(ClrObject::Delegate(DelegateObject {
            type_id,
            signature,
            entries: vec![DelegateEntry { target, method }],
        })))
    }

    /// The entries of a delegate object.
    pub(crate) fn delegate_entries(&self, id: GcId) -> ClrResult<Vec<DelegateEntry>> {
        match self.heap.get(id)? {
            ClrObject::Delegate(delegate) => Ok(delegate.entries.clone()),
            other => Err(ClrError::type_error(format!(
                "{} is not a delegate",
                other.kind_name()
            ))),
        }
    }

    /// Whether a type is a delegate type (its base chain reaches
    /// `System.MulticastDelegate`).
    pub(crate) fn is_delegate_type(&mut self, type_id: TypeId) -> bool {
        let Ok(info) = self.type_info(type_id) else {
            return false;
        };
        if info.name.contains("MulticastDelegate") || info.name.contains("`System.Delegate`") {
            return true;
        }
        let mut current = info.base;
        let mut depth = 0;
        while let Some(base) = current {
            let Ok(base_info) = self.type_info(base) else {
                return false;
            };
            if base_info.name == "System.MulticastDelegate" || base_info.name == "System.Delegate" {
                return true;
            }
            current = base_info.base;
            depth += 1;
            if depth > 16 {
                return false;
            }
        }
        false
    }

    /// Run every entry of a delegate, returning the last result.
    ///
    /// Each entry runs as a nested execution bounded by the current depth, which
    /// is what lets one `callvirt Invoke` cover a multicast list without the
    /// host recursing.
    pub(crate) fn invoke_delegate(
        &mut self,
        delegate: GcId,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        let entries = self.delegate_entries(delegate)?;
        let base = self.frames.len();
        let mut result = ClrValue::Null;
        for entry in entries {
            let site = self.site_for_handle(entry.method)?;
            let mut call_args = Vec::with_capacity(args.len() + 1);
            if site.signature.has_this {
                call_args.push(match entry.target {
                    Some(target) => ClrValue::ObjectRef(target),
                    None => ClrValue::Null,
                });
            }
            call_args.extend(args.iter().cloned());
            self.push_frame_with(site, call_args, false, Some(ReturnAction::Capture))?;
            result = self.run_from(base)?;
        }
        if self.frames.len() < base {
            return Err(ClrError::stack(
                "a delegate invocation unwound past its caller",
            ));
        }
        Ok(result)
    }

    /// `Delegate.Combine`: a new delegate with both invocation lists.
    pub(crate) fn combine_delegates(
        &mut self,
        left: Option<GcId>,
        right: Option<GcId>,
    ) -> ClrResult<Option<GcId>> {
        match (left, right) {
            (None, None) => Ok(None),
            (Some(id), None) | (None, Some(id)) => Ok(Some(id)),
            (Some(left), Some(right)) => {
                let mut entries = self.delegate_entries(left)?;
                entries.extend(self.delegate_entries(right)?);
                let template = {
                    let object = self.heap.get(left)?;
                    match object {
                        ClrObject::Delegate(delegate) => delegate.clone(),
                        other => {
                            return Err(ClrError::type_error(format!(
                                "{} is not a delegate",
                                other.kind_name()
                            )));
                        }
                    }
                };
                Ok(Some(self.heap.allocate(ClrObject::Delegate(
                    DelegateObject {
                        entries,
                        ..template
                    },
                ))))
            }
        }
    }

    /// `Delegate.Remove`: the source's list without the last match of `value`.
    pub(crate) fn remove_delegate(
        &mut self,
        source: Option<GcId>,
        value: Option<GcId>,
    ) -> ClrResult<Option<GcId>> {
        let (Some(source), Some(value)) = (source, value) else {
            return Ok(source);
        };
        let entries = self.delegate_entries(source)?;
        let removed = self.delegate_entries(value)?;
        let Some(last) = removed.last().cloned() else {
            return Ok(Some(source));
        };
        let mut remaining = entries;
        if let Some(position) = remaining.iter().rposition(|entry| *entry == last) {
            remaining.remove(position);
        }
        if remaining.is_empty() {
            return Ok(None);
        }
        let template = {
            let object = self.heap.get(source)?;
            match object {
                ClrObject::Delegate(delegate) => delegate.clone(),
                other => {
                    return Err(ClrError::type_error(format!(
                        "{} is not a delegate",
                        other.kind_name()
                    )));
                }
            }
        };
        Ok(Some(self.heap.allocate(ClrObject::Delegate(
            DelegateObject {
                entries: remaining,
                ..template
            },
        ))))
    }

    /// Whether a call site names a delegate's `Invoke`.
    pub(crate) fn is_delegate_invoke(&mut self, site: &CallSite) -> bool {
        if site.method != "Invoke" {
            return false;
        }
        match site.type_id {
            Some(id) => self.is_delegate_type(id),
            None => site.type_name.contains("Delegate"),
        }
    }
}
