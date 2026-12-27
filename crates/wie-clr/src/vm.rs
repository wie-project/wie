//! The CIL execution engine: modules, call frames, and call resolution.
//!
//! [`ClrVm`] owns the managed heap, a stack of call frames, and one flat slot
//! arena holding every live frame's locals and arguments. Managed pointers
//! (`ldloca`, `ldarga`, `unbox`) are indices into that arena, which is why
//! `ldind`/`stind` need no raw addresses and the crate stays `unsafe`-free.
//!
//! Execution is an explicit loop over frames ([`crate::dispatch`]), never host
//! recursion, so a guest call depth cannot overflow the host stack. This module
//! owns module loading, frame setup and call-token resolution; the instruction
//! semantics live in [`crate::exec`], [`crate::objects`] and
//! [`crate::exceptions`].
//!
//! # What is deliberately shallow
//!
//! * `callvirt` dispatches statically — the token names the method and there is
//!   no vtable, so interface dispatch picks the statically named method.
//! * Generic instantiations are decoded and carried, but a `MethodSpec` runs the
//!   underlying `MethodDef` with type parameters erased.
//! * `try`/`catch`/`finally`/`fault` unwinding runs the `finally` clauses of each
//!   frame the exception passes through, innermost clause first.

use std::rc::Rc;

use ahash::HashMap;

use crate::cil::{MethodBody, Operand};
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcHeap, GcId, GcStats};
use crate::metadata::{Metadata, table};
use crate::types::{ClrType, ClrValue, LocalVarSig, MethodSignature, TypeId};

/// Services the CLR needs from the Windows side of the emulator.
///
/// Implemented by `wie-winapi` (Wave 2); `wie-clr` never depends on it, which
/// keeps the dependency arrow pointing one way (see `scripts/check.sh`).
pub trait HostBridge {
    /// Call an unmanaged function (`kernel32.dll!GetTickCount`, ...).
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, args: &[ClrValue]) -> ClrResult<ClrValue>;

    /// Write to the guest console (`System.Console.Write*`).
    fn write_console(&mut self, text: &str);

    /// Load an assembly by name; `None` when the host cannot find it.
    fn load_assembly(&mut self, name: &str) -> Option<Vec<u8>>;
}

/// A [`HostBridge`] that satisfies nothing: P/Invoke fails, console writes are
/// dropped, and no assembly resolves. Enough for pure managed code and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NullHost;

impl HostBridge for NullHost {
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, _args: &[ClrValue]) -> ClrResult<ClrValue> {
        Err(ClrError::host(format!("{dll}!{func} cannot be resolved")))
    }

    fn write_console(&mut self, _text: &str) {}

    fn load_assembly(&mut self, _name: &str) -> Option<Vec<u8>> {
        None
    }
}

/// A loaded module (one managed PE image).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleHandle(pub usize);

/// A method: which module, which one-based `MethodDef` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MethodHandle {
    /// Index into the VM's module list.
    pub module: usize,
    /// `MethodDef` row.
    pub row: u32,
}

/// One section of a loaded image, kept for RVA → file offset mapping.
#[derive(Debug, Clone, Copy)]
struct SectionMap {
    virtual_address: u32,
    virtual_size: u32,
    pointer_to_raw_data: u32,
    size_of_raw_data: u32,
}

/// A loaded module's bytes plus the location of its metadata.
#[derive(Debug, Clone)]
pub(crate) struct LoadedModule {
    name: String,
    bytes: Vec<u8>,
    metadata_offset: usize,
    metadata_size: usize,
    sections: Vec<SectionMap>,
}

impl LoadedModule {
    pub(crate) fn metadata(&self) -> ClrResult<Metadata<'_>> {
        let end = self
            .metadata_offset
            .checked_add(self.metadata_size)
            .ok_or_else(|| ClrError::metadata("metadata range overflow"))?;
        let slice = self.bytes.get(self.metadata_offset..end).ok_or_else(|| {
            ClrError::metadata(format!("{}: metadata runs past the image", self.name))
        })?;
        Metadata::parse(slice)
    }

    fn rva_to_offset(&self, rva: u32) -> ClrResult<usize> {
        map_rva(&self.sections, rva).ok_or_else(|| {
            ClrError::metadata(format!(
                "{}: RVA {rva:#010x} is not inside any section",
                self.name
            ))
        })
    }

    fn method_body(&self, rva: u32) -> ClrResult<MethodBody> {
        let offset = self.rva_to_offset(rva)?;
        let tail = self.bytes.get(offset..).ok_or_else(|| {
            ClrError::cil(format!("{}: method body is past the image", self.name))
        })?;
        MethodBody::parse(tail)
    }
}

/// Map an RVA through the section table, using `wie_pe`'s rule: the mapped
/// extent is `max(VirtualSize, SizeOfRawData)`.
fn map_rva(sections: &[SectionMap], rva: u32) -> Option<usize> {
    for section in sections {
        let Some(delta) = rva.checked_sub(section.virtual_address) else {
            continue;
        };
        if delta >= section.virtual_size.max(section.size_of_raw_data) {
            continue;
        }
        return usize::try_from(section.pointer_to_raw_data.checked_add(delta)?).ok();
    }
    None
}

/// What a call token resolved to.
#[derive(Debug, Clone)]
pub(crate) enum CallTarget {
    /// A CIL method in a loaded module.
    Method {
        handle: MethodHandle,
        signature: MethodSignature,
    },
    /// A P/Invoke into an unmanaged DLL.
    PInvoke {
        dll: String,
        func: String,
        signature: MethodSignature,
    },
    /// A CLR intrinsic implemented in Rust (`System.Console::WriteLine`).
    Intrinsic {
        type_name: String,
        method: String,
        signature: MethodSignature,
    },
}

/// One call frame.
///
/// Exception handlers are entered by moving `ip` inside the same frame — the
/// handler is code in the same method body — so a frame never has to remember a
/// "handler mode". What it does remember is where to resume after a `finally`
/// (`resume_ip`) and, when that `finally` is running because an exception is
/// unwinding, which exception to keep unwinding (`unwinding`).
#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) method: MethodHandle,
    pub(crate) body: Rc<MethodBody>,
    pub(crate) ip: usize,
    pub(crate) last_offset: u32,
    pub(crate) stack: Vec<ClrValue>,
    pub(crate) slot_base: usize,
    pub(crate) local_count: usize,
    pub(crate) arg_count: usize,
    pub(crate) returns_void: bool,
    /// Whether the callee's result is dropped instead of pushed (`newobj` runs a
    /// constructor whose object it already pushed).
    pub(crate) discard_return: bool,
    /// Instruction index to jump to when the running `finally` ends.
    pub(crate) resume_ip: Option<usize>,
    /// The exception still unwinding once the running `finally` ends.
    pub(crate) unwinding: Option<GcId>,
    /// Clause indices whose `finally` already ran, so it cannot run twice.
    pub(crate) finished_finallys: Vec<usize>,
}

/// An internal step failure: a managed exception or a runtime error.
pub(crate) enum Control {
    Guest(GcId),
    Error(ClrError),
}

impl From<ClrError> for Control {
    fn from(error: ClrError) -> Self {
        Self::Error(error)
    }
}

impl Control {
    /// A stack-shaped runtime error.
    pub(crate) fn stack(message: impl Into<String>) -> Self {
        Self::Error(ClrError::Stack(message.into()))
    }
}

/// Maximum call depth before the VM reports an overflow.
pub(crate) const MAX_FRAMES: usize = 1024;

/// The CLR virtual machine.
#[derive(Debug)]
pub struct ClrVm<H: HostBridge> {
    pub(crate) heap: GcHeap,
    pub(crate) host: H,
    pub(crate) modules: Vec<LoadedModule>,
    bodies: HashMap<(usize, u32), Rc<MethodBody>>,
    pub(crate) frames: Vec<Frame>,
    pub(crate) slots: Vec<ClrValue>,
    type_names: Vec<String>,
    type_ids: HashMap<String, TypeId>,
    pub(crate) return_value: Option<ClrValue>,
    pub(crate) current_exception: Option<GcId>,
}

impl<H: HostBridge> ClrVm<H> {
    /// A VM with an empty heap and no modules.
    pub fn new(host: H) -> Self {
        Self {
            heap: GcHeap::new(),
            host,
            modules: Vec::new(),
            bodies: HashMap::default(),
            frames: Vec::new(),
            slots: Vec::new(),
            type_names: Vec::new(),
            type_ids: HashMap::default(),
            return_value: None,
            current_exception: None,
        }
    }

    /// The managed heap.
    #[must_use]
    pub fn heap(&self) -> &GcHeap {
        &self.heap
    }

    /// The managed heap, mutably.
    pub fn heap_mut(&mut self) -> &mut GcHeap {
        &mut self.heap
    }

    /// The host bridge.
    #[must_use]
    pub fn host(&self) -> &H {
        &self.host
    }

    /// The host bridge, mutably.
    pub fn host_mut(&mut self) -> &mut H {
        &mut self.host
    }

    /// How many call frames are live (0 between guest calls).
    #[must_use]
    pub fn frame_depth(&self) -> usize {
        self.frames.len()
    }

    /// Number of loaded modules.
    #[must_use]
    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    /// A loaded module's name.
    #[must_use]
    pub fn module_name(&self, module: ModuleHandle) -> Option<&str> {
        self.modules
            .get(module.0)
            .map(|loaded| loaded.name.as_str())
    }

    /// Register (or look up) a runtime type by name.
    pub fn type_id_for(&mut self, full_name: &str) -> TypeId {
        if let Some(id) = self.type_ids.get(full_name) {
            return *id;
        }
        let id = TypeId(u32::try_from(self.type_names.len()).unwrap_or(u32::MAX));
        self.type_names.push(full_name.to_owned());
        self.type_ids.insert(full_name.to_owned(), id);
        id
    }

    /// The name of a registered type.
    #[must_use]
    pub fn type_name(&self, id: TypeId) -> Option<&str> {
        self.type_names
            .get(usize::try_from(id.index()).ok()?)
            .map(String::as_str)
    }

    /// Allocate a managed string.
    pub fn allocate_string(&mut self, text: impl Into<String>) -> GcId {
        self.heap.allocate(ClrObject::String(text.into()))
    }

    /// The text of a managed string.
    #[must_use]
    pub fn string_value(&self, id: GcId) -> Option<&str> {
        self.heap.try_get(id)?.as_str()
    }

    /// Load a managed PE image (a .NET assembly) from memory.
    pub fn load_module_bytes(&mut self, name: &str, bytes: Vec<u8>) -> ClrResult<ModuleHandle> {
        let (metadata_offset, metadata_size, sections, entry) = {
            let image = wie_pe::PeImage::parse(&bytes)
                .map_err(|error| ClrError::metadata(format!("{name}: not a PE image ({error})")))?;
            let header = image.clr_header().ok_or_else(|| {
                ClrError::metadata(format!(
                    "{name}: no IMAGE_COR20_HEADER (not a .NET assembly)"
                ))
            })?;
            let (metadata_rva, metadata_size) = header.metadata_range().ok_or_else(|| {
                ClrError::metadata(format!("{name}: CLR header has no metadata directory"))
            })?;
            let plan = wie_pe::pe_map_plan_from_bytes(&bytes).map_err(|error| {
                ClrError::metadata(format!("{name}: failed to map sections ({error})"))
            })?;
            let sections: Vec<SectionMap> = plan
                .sections
                .iter()
                .map(|section| SectionMap {
                    virtual_address: section.va,
                    virtual_size: section.virtual_size,
                    pointer_to_raw_data: section.pointer_to_raw_data,
                    size_of_raw_data: section.size_of_raw_data,
                })
                .collect();
            let metadata_offset = map_rva(&sections, metadata_rva).ok_or_else(|| {
                ClrError::metadata(format!(
                    "{name}: metadata RVA {metadata_rva:#010x} is outside every section"
                ))
            })?;
            let entry = if header.entry_point_is_token() {
                Some(header.entry_point_token)
            } else {
                None
            };
            (
                metadata_offset,
                usize::try_from(metadata_size).unwrap_or(0),
                sections,
                entry,
            )
        };

        let module = LoadedModule {
            name: name.to_owned(),
            bytes,
            metadata_offset,
            metadata_size,
            sections,
        };
        // Parse eagerly: a malformed image must fail at load, not at first call.
        module.metadata()?;
        self.modules.push(module);
        tracing::debug!(module = name, ?entry, "loaded .NET assembly");
        Ok(ModuleHandle(self.modules.len() - 1))
    }

    /// Ask the host for an assembly by name and load it.
    pub fn load_assembly(&mut self, name: &str) -> ClrResult<Option<ModuleHandle>> {
        let Some(bytes) = self.host.load_assembly(name) else {
            return Ok(None);
        };
        self.load_module_bytes(name, bytes).map(Some)
    }

    /// Invoke a method by type and method name.
    ///
    /// `args` must match the method's parameters (`this` first for an instance
    /// method).
    pub fn invoke(
        &mut self,
        module: ModuleHandle,
        type_name: &str,
        method: &str,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        let handle = {
            let loaded = self
                .modules
                .get(module.0)
                .ok_or_else(|| ClrError::not_found("module handle is not loaded"))?;
            let metadata = loaded.metadata()?;
            let type_def = metadata.find_type_def(type_name)?.ok_or_else(|| {
                ClrError::not_found(format!("type `{type_name}` is not in {}", loaded.name))
            })?;
            let row = metadata.find_method(type_def, method)?.ok_or_else(|| {
                ClrError::not_found(format!("method `{type_name}::{method}` is not defined"))
            })?;
            MethodHandle {
                module: module.0,
                row,
            }
        };
        self.invoke_method(handle, args)
    }

    /// Invoke a method by handle.
    pub fn invoke_method(
        &mut self,
        method: MethodHandle,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        if !self.frames.is_empty() {
            return Err(ClrError::stack(
                "invoke_method called while a guest call is in progress",
            ));
        }
        let signature = self.method_signature(method)?;
        let expected = signature.params.len() + usize::from(signature.has_this);
        if args.len() != expected {
            return Err(ClrError::type_error(format!(
                "method takes {expected} arguments, {} given",
                args.len()
            )));
        }

        let rva = {
            let loaded = self.module(method.module)?;
            let metadata = loaded.metadata()?;
            metadata.method_def(method.row)?.rva
        };
        if rva == 0 {
            // A P/Invoke or runtime-implemented method: dispatch without a frame.
            let target = self.resolve_method_def(method.module, method.row)?;
            return self.invoke_leaf(target, args.to_vec());
        }
        self.push_frame(method, signature, args.to_vec())?;
        self.run()
    }

    /// The CLR entry point of an image, when it declares a managed one.
    pub fn entry_point(&mut self, module: ModuleHandle) -> ClrResult<Option<MethodHandle>> {
        let loaded = self.module(module.0)?;
        let image = wie_pe::PeImage::parse(&loaded.bytes)
            .map_err(|error| ClrError::metadata(format!("failed to re-parse image: {error}")))?;
        let Some(header) = image.clr_header() else {
            return Ok(None);
        };
        if !header.entry_point_is_token() {
            return Ok(None);
        }
        let token = header.entry_point_token;
        if token >> 24 != u32::from(table::METHOD_DEF) {
            return Ok(None);
        }
        Ok(Some(MethodHandle {
            module: module.0,
            row: token & 0x00FF_FFFF,
        }))
    }

    /// Collect unreachable managed objects.
    pub fn collect_garbage(&mut self) -> GcStats {
        let mut roots = self.slots.clone();
        for frame in &self.frames {
            roots.extend(frame.stack.iter().cloned());
        }
        if let Some(value) = &self.return_value {
            roots.push(value.clone());
        }
        if let Some(exception) = self.current_exception {
            roots.push(ClrValue::ObjectRef(exception));
        }
        self.heap.collect(&roots)
    }

    // ── module and metadata helpers ──────────────────────────────────────────

    pub(crate) fn module(&self, index: usize) -> ClrResult<&LoadedModule> {
        self.modules
            .get(index)
            .ok_or_else(|| ClrError::not_found(format!("module {index} is not loaded")))
    }

    pub(crate) fn current_module(&self) -> ClrResult<usize> {
        self.frames
            .last()
            .map(|frame| frame.method.module)
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))
    }

    fn method_signature(&self, method: MethodHandle) -> ClrResult<MethodSignature> {
        let loaded = self.module(method.module)?;
        let metadata = loaded.metadata()?;
        let definition = metadata.method_def(method.row)?;
        MethodSignature::parse(definition.signature, &metadata)
    }

    /// Decode a method body once and cache it.
    fn method_body(&mut self, method: MethodHandle, rva: u32) -> ClrResult<Rc<MethodBody>> {
        let key = (method.module, method.row);
        if let Some(body) = self.bodies.get(&key) {
            return Ok(body.clone());
        }
        let body = Rc::new(self.module(method.module)?.method_body(rva)?);
        self.bodies.insert(key, body.clone());
        Ok(body)
    }

    // ── call resolution ──────────────────────────────────────────────────────

    /// Resolve a `MethodDef` row to an executable target.
    fn resolve_method_def(&self, module: usize, row: u32) -> ClrResult<CallTarget> {
        let loaded = self.module(module)?;
        let metadata = loaded.metadata()?;
        let definition = metadata.method_def(row)?;
        let signature = MethodSignature::parse(definition.signature, &metadata)?;

        let mapping = if definition.rva == 0 || definition.is_pinvoke() {
            metadata.impl_map_for_method(row)?
        } else {
            None
        };
        if let Some(mapping) = mapping {
            let dll = metadata.module_ref_name(mapping.import_scope)?;
            let func = if mapping.import_name.is_empty() {
                format!("#{row}")
            } else {
                mapping.import_name.clone()
            };
            return Ok(CallTarget::PInvoke {
                dll,
                func,
                signature,
            });
        }

        if definition.rva != 0 {
            return Ok(CallTarget::Method {
                handle: MethodHandle { module, row },
                signature,
            });
        }

        // No body and no ImplMap: a runtime-implemented method
        // (`System.Object::.ctor`, `System.String::get_Length`, ...).
        Ok(CallTarget::Intrinsic {
            type_name: self.method_owner(module, row)?,
            method: definition.name.clone(),
            signature,
        })
    }

    /// The type that declares a `MethodDef` row.
    pub(crate) fn method_owner(&self, module: usize, row: u32) -> ClrResult<String> {
        let loaded = self.module(module)?;
        let metadata = loaded.metadata()?;
        for type_def in 1..=metadata.row_count(table::TYPE_DEF) {
            let (start, end) = metadata.method_range(type_def)?;
            if row >= start && row < end {
                return Ok(metadata.type_def(type_def)?.full_name());
            }
        }
        Err(ClrError::not_found(format!(
            "method row {row} has no declaring type"
        )))
    }

    /// Resolve a call token (`MethodDef`, `MemberRef`, or `MethodSpec`).
    pub(crate) fn resolve_target(&self, module: usize, token: u32) -> ClrResult<CallTarget> {
        let table_id = u8::try_from(token >> 24)
            .map_err(|_| ClrError::not_found(format!("token {token:#010x} has no table")))?;
        let row = token & 0x00FF_FFFF;
        match table_id {
            table::METHOD_DEF => self.resolve_method_def(module, row),
            table::MEMBER_REF => self.resolve_member_ref(module, row),
            table::METHOD_SPEC => {
                let loaded = self.module(module)?;
                let metadata = loaded.metadata()?;
                let spec = metadata.method_spec(row)?;
                match spec.method.table {
                    table::METHOD_DEF => self.resolve_method_def(module, spec.method.row),
                    table::MEMBER_REF => self.resolve_member_ref(module, spec.method.row),
                    other => Err(ClrError::not_found(format!(
                        "MethodSpec points at table {other:#04x}"
                    ))),
                }
            }
            other => Err(ClrError::unsupported(format!(
                "call token table {other:#04x} is not callable"
            ))),
        }
    }

    /// Resolve a `MemberRef` row to an executable target.
    fn resolve_member_ref(&self, module: usize, row: u32) -> ClrResult<CallTarget> {
        let loaded = self.module(module)?;
        let metadata = loaded.metadata()?;
        let member = metadata.member_ref(row)?;
        let signature = MethodSignature::parse(member.signature, &metadata)?;

        // `[DllImport]`-style imports resolve through a `ModuleRef` parent.
        if member.class.table == table::MODULE_REF {
            return Ok(CallTarget::PInvoke {
                dll: metadata.module_ref_name(member.class.row)?,
                func: member.name.clone(),
                signature,
            });
        }

        let type_name = metadata.type_name_of(member.class)?;
        // A type defined by a loaded module dispatches to its own IL.
        for (index, candidate) in self.modules.iter().enumerate() {
            let candidate_metadata = candidate.metadata()?;
            let Some(type_def) = candidate_metadata.find_type_def(&type_name)? else {
                continue;
            };
            if let Some(method_row) = candidate_metadata.find_method(type_def, &member.name)? {
                if candidate_metadata.method_def(method_row)?.rva != 0 {
                    return Ok(CallTarget::Method {
                        handle: MethodHandle {
                            module: index,
                            row: method_row,
                        },
                        signature,
                    });
                }
                return self.resolve_method_def(index, method_row);
            }
        }

        Ok(CallTarget::Intrinsic {
            type_name,
            method: member.name.clone(),
            signature,
        })
    }

    /// Pop a signature's arguments off the current frame's stack, in order.
    pub(crate) fn pop_args(&mut self, signature: &MethodSignature) -> ClrResult<Vec<ClrValue>> {
        let total = signature.params.len() + usize::from(signature.has_this);
        let mut args = vec![ClrValue::Null; total];
        for index in (0..total).rev() {
            let value = self.pop()?;
            if let Some(slot) = args.get_mut(index) {
                *slot = value;
            }
        }
        Ok(args)
    }

    /// Execute a target that has no CIL body of its own.
    fn invoke_leaf(&mut self, target: CallTarget, args: Vec<ClrValue>) -> ClrResult<ClrValue> {
        match target {
            CallTarget::PInvoke { dll, func, .. } => self.host.invoke_pinvoke(&dll, &func, &args),
            CallTarget::Intrinsic {
                type_name, method, ..
            } => crate::intrinsics::dispatch(self, &type_name, &method, &args)?.ok_or_else(|| {
                ClrError::not_found(format!("no intrinsic for {type_name}::{method}"))
            }),
            CallTarget::Method { handle, signature } => {
                self.push_frame(handle, signature, args)?;
                self.run()
            }
        }
    }

    // ── frame management ─────────────────────────────────────────────────────

    pub(crate) fn push_frame(
        &mut self,
        method: MethodHandle,
        signature: MethodSignature,
        args: Vec<ClrValue>,
    ) -> ClrResult<()> {
        self.push_frame_discarding(method, signature, args, false)
    }

    /// Push a frame, optionally dropping whatever the method returns.
    ///
    /// `newobj` pushes the allocated object and then runs the constructor; the
    /// constructor's own (void) result must not land on the caller's stack.
    pub(crate) fn push_frame_discarding(
        &mut self,
        method: MethodHandle,
        signature: MethodSignature,
        args: Vec<ClrValue>,
        discard_return: bool,
    ) -> ClrResult<()> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(ClrError::stack(format!(
                "call depth {} exceeds {MAX_FRAMES}",
                self.frames.len()
            )));
        }
        let rva = {
            let loaded = self.module(method.module)?;
            let metadata = loaded.metadata()?;
            let definition = metadata.method_def(method.row)?;
            if definition.rva == 0 {
                return Err(ClrError::not_found(format!(
                    "method `{}` has no body",
                    definition.name
                )));
            }
            definition.rva
        };
        let body = self.method_body(method, rva)?;
        let defaults = {
            let loaded = self.module(method.module)?;
            let metadata = loaded.metadata()?;
            local_defaults(&metadata, &body)?
        };

        let local_count = defaults.len();
        let slot_base = self.slots.len();
        self.slots.extend(defaults);
        self.slots.extend(args.iter().cloned());
        let arg_count = args.len();
        let returns_void = signature.ret == ClrType::Void;

        self.frames.push(Frame {
            method,
            body,
            ip: 0,
            last_offset: 0,
            stack: Vec::new(),
            slot_base,
            local_count,
            arg_count,
            returns_void,
            discard_return,
            resume_ip: None,
            unwinding: None,
            finished_finallys: Vec::new(),
        });
        Ok(())
    }

    pub(crate) fn pop_frame(&mut self) -> Option<Frame> {
        let frame = self.frames.pop()?;
        self.slots.truncate(frame.slot_base);
        Some(frame)
    }

    pub(crate) fn frame(&self) -> ClrResult<&Frame> {
        self.frames
            .last()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))
    }

    pub(crate) fn frame_mut(&mut self) -> Result<&mut Frame, Control> {
        self.frames
            .last_mut()
            .ok_or_else(|| Control::stack("no frame is executing"))
    }

    pub(crate) fn pop(&mut self) -> ClrResult<ClrValue> {
        self.frames
            .last_mut()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))?
            .stack
            .pop()
            .ok_or_else(|| ClrError::Stack("evaluation stack underflow".to_owned()))
    }

    pub(crate) fn push(&mut self, value: ClrValue) -> ClrResult<()> {
        self.frames
            .last_mut()
            .ok_or_else(|| ClrError::Stack("no frame is executing".to_owned()))?
            .stack
            .push(value);
        Ok(())
    }

    /// The absolute slot index of local (or, with `arg`, argument) `index`.
    pub(crate) fn slot_index(&self, index: u32, arg: bool) -> ClrResult<usize> {
        let frame = self.frame()?;
        let index = usize::try_from(index).map_err(|_| ClrError::stack("slot index overflow"))?;
        if arg {
            if index >= frame.arg_count {
                return Err(ClrError::Stack(format!("argument {index} is out of range")));
            }
            Ok(frame.slot_base + frame.local_count + index)
        } else {
            if index >= frame.local_count {
                return Err(ClrError::Stack(format!("local {index} is out of range")));
            }
            Ok(frame.slot_base + index)
        }
    }

    pub(crate) fn slot(&self, index: usize) -> ClrResult<ClrValue> {
        self.slots
            .get(index)
            .cloned()
            .ok_or_else(|| ClrError::stack(format!("slot {index} is out of range")))
    }

    pub(crate) fn set_slot(&mut self, index: usize, value: ClrValue) -> ClrResult<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(|| ClrError::stack(format!("slot {index} is out of range")))?;
        *slot = value;
        Ok(())
    }
}

/// Convert a [`Control`] into a [`ClrError`] for call sites outside the loop.
pub(crate) fn control_to_error(control: Control) -> ClrError {
    match control {
        Control::Error(error) => error,
        Control::Guest(exception) => {
            ClrError::UnhandledException(format!("managed exception {}", exception.raw()))
        }
    }
}

/// The arithmetic operations the interpreter implements.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    DivUn,
    Rem,
    RemUn,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    ShrUn,
}

/// The comparison operations, signed and unsigned variants.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Compare {
    Eq,
    NeUn,
    Gt,
    GtUn,
    GtEq,
    GtEqUn,
    Lt,
    LtUn,
    LtEq,
    LtEqUn,
}

/// The defaulted locals a method body declares.
fn local_defaults(metadata: &Metadata<'_>, body: &MethodBody) -> ClrResult<Vec<ClrValue>> {
    let Some(token) = body.local_var_sig_token else {
        return Ok(Vec::new());
    };
    if token >> 24 != u32::from(table::STAND_ALONE_SIG) {
        return Err(ClrError::cil(format!(
            "local variable signature token {token:#010x} is not a StandAloneSig"
        )));
    }
    let row = metadata.stand_alone_sig(token & 0x00FF_FFFF)?;
    let locals = LocalVarSig::parse(row.signature, metadata)?;
    Ok(locals
        .locals
        .iter()
        .map(|local| {
            if body.init_locals {
                ClrValue::default_of(local)
            } else {
                ClrValue::Null
            }
        })
        .collect())
}

/// Reader helpers for operands the decoder already validated.
pub(crate) fn i1(operand: &Operand) -> Result<i8, Control> {
    match operand {
        Operand::I1(value) => Ok(*value),
        other => Err(bad_operand("a 1-byte value", other)),
    }
}

pub(crate) fn u1(operand: &Operand) -> Result<u8, Control> {
    match operand {
        Operand::U1(value) => Ok(*value),
        other => Err(bad_operand("a 1-byte index", other)),
    }
}

pub(crate) fn u2(operand: &Operand) -> Result<u16, Control> {
    match operand {
        Operand::U2(value) => Ok(*value),
        other => Err(bad_operand("a 2-byte index", other)),
    }
}

pub(crate) fn i4(operand: &Operand) -> Result<i32, Control> {
    match operand {
        Operand::I4(value) => Ok(*value),
        other => Err(bad_operand("a 4-byte value", other)),
    }
}

pub(crate) fn i8(operand: &Operand) -> Result<i64, Control> {
    match operand {
        Operand::I8(value) => Ok(*value),
        other => Err(bad_operand("an 8-byte value", other)),
    }
}

pub(crate) fn r4(operand: &Operand) -> Result<f32, Control> {
    match operand {
        Operand::R4(value) => Ok(*value),
        other => Err(bad_operand("a float32 value", other)),
    }
}

pub(crate) fn r8(operand: &Operand) -> Result<f64, Control> {
    match operand {
        Operand::R8(value) => Ok(*value),
        other => Err(bad_operand("a float64 value", other)),
    }
}

pub(crate) fn token(operand: &Operand) -> Result<u32, Control> {
    match operand {
        Operand::Token(value) => Ok(*value),
        other => Err(bad_operand("a metadata token", other)),
    }
}

fn bad_operand(expected: &str, actual: &Operand) -> Control {
    Control::Error(ClrError::cil(format!(
        "expected {expected}, got {actual:?}"
    )))
}
