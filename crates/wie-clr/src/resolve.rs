//! Cross-assembly resolution: `AssemblyRef`, `TypeRef`, `MemberRef`,
//! `TypeSpec`, `MethodSpec`, and the call sites they resolve to.
//!
//! A compiled assembly is never self-contained: `ldstr` names a string in its
//! own module, but `newobj System.Exception::.ctor` names a `TypeRef` whose
//! `ResolutionScope` is an `AssemblyRef`. Resolving that means asking the host
//! for the referenced assembly, loading it if it exists, and failing into the
//! runtime's own `System.*` surface when it does not — the design decision this
//! crate is built on, because a real `mscorlib` is not available.
//!
//! # Two kinds of lookup, deliberately
//!
//! `TypeDefOrRef` resolution is *nominal*: a signature blob only carries the
//! name, so a name that a loaded module defines wins and a name nothing defines
//! becomes an intrinsic-backed identity. `MemberRef` resolution then asks the
//! resolved type for the member, walking its base chain, and only falls back to
//! an intrinsic when no definition exists.

use crate::error::{ClrError, ClrResult};
use crate::metadata::{CodedToken, table};
use crate::types::{
    ClrType, MethodSignature, TypeId, instantiation_from_blob, type_from_blob,
};
use crate::typesystem::method_key;
use crate::vm::{CallSite, CallTarget, ClrVm, HostBridge, MethodHandle};

/// A resolved field: which module declares it and which row it is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FieldRef {
    /// The declaring module.
    pub(crate) module: usize,
    /// The `Field` row.
    pub(crate) row: u32,
    /// The type instance the access goes through (a static field's storage key).
    pub(crate) owner: TypeId,
}

impl<H: HostBridge> ClrVm<H> {
    // ── assemblies ───────────────────────────────────────────────────────────

    /// Make sure the assembly an `AssemblyRef` row names is loaded.
    ///
    /// A missing assembly is not an error here: its types become intrinsic
    /// identities, which is how `System.Console` works without an `mscorlib`.
    pub(crate) fn ensure_assembly(&mut self, name: &str) -> ClrResult<Option<usize>> {
        let simple = simple_name(name);
        if let Some(cached) = self.assembly_cache.get(&simple) {
            return Ok(*cached);
        }
        if let Some(index) = self.module_by_assembly(&simple) {
            self.assembly_cache.insert(simple, Some(index));
            return Ok(Some(index));
        }
        // Provisional entry: an assembly that refers to itself must not recurse.
        self.assembly_cache.insert(simple.clone(), None);
        let loaded = self.load_assembly(name)?;
        let slot = loaded.map(|handle| handle.0);
        self.assembly_cache.insert(simple, slot);
        Ok(slot)
    }

    /// The loaded module that declares assembly `name`, if any.
    fn module_by_assembly(&self, name: &str) -> Option<usize> {
        let simple = simple_name(name);
        self.modules.iter().position(|loaded| {
            simple_name(loaded.assembly_name()) == simple || simple_name(loaded.name()) == simple
        })
    }

    /// The assembly name an `AssemblyRef` row names.
    fn assembly_ref_name(&self, module: usize, row: u32) -> ClrResult<String> {
        Ok(self.metadata(module)?.assembly_ref(row)?.name)
    }

    /// Load every assembly the module refers to, so that a type defined in one
    /// is found before the first call rather than at it.
    pub fn resolve_references(&mut self, module: crate::vm::ModuleHandle) -> ClrResult<()> {
        let references = {
            let metadata = self.metadata(module.0)?;
            let mut names = Vec::new();
            for row in 1..=metadata.row_count(table::ASSEMBLY_REF) {
                names.push(metadata.assembly_ref(row)?.name);
            }
            names
        };
        for name in references {
            self.ensure_assembly(&name)?;
        }
        Ok(())
    }

    // ── TypeDefOrRef ─────────────────────────────────────────────────────────

    /// Resolve a `TypeDefOrRef` coded token under an instantiation.
    pub(crate) fn resolve_type_in(
        &mut self,
        module: usize,
        coded: CodedToken,
        args: &[ClrType],
    ) -> ClrResult<TypeId> {
        match coded.table {
            table::TYPE_DEF => {
                let name = self.metadata(module)?.type_def_full_name(coded.row)?;
                Ok(self.intern_named(&name, args))
            }
            table::TYPE_REF => self.resolve_type_ref(module, coded.row, args),
            table::TYPE_SPEC => {
                let blob = self.metadata(module)?.type_spec(coded.row)?.to_vec();
                let ty = {
                    let metadata = self.metadata(module)?;
                    type_from_blob(&blob, &metadata)?
                };
                let ty = ty.substitute(args, &[]);
                Ok(self.type_id_of(&ty))
            }
            other => Err(ClrError::metadata(format!(
                "token {other:#04x}:{} is not a TypeDefOrRef",
                coded.row
            ))),
        }
    }

    /// Resolve a `TypeDefOrRef` coded token, defaulting the null encoding to
    /// `System.Object`.
    pub(crate) fn resolve_coded_type(
        &mut self,
        module: usize,
        coded: CodedToken,
        args: &[ClrType],
    ) -> ClrResult<TypeId> {
        if coded.is_null() {
            return Ok(self.type_id_by_name("System.Object"));
        }
        self.resolve_type_in(module, coded, args)
    }

    /// Resolve a full `TypeDef`/`TypeRef`/`TypeSpec` token (`0x02…`, `0x01…`,
    /// `0x1B…`), as the type-taking opcodes carry.
    pub(crate) fn resolve_type_token(
        &mut self,
        module: usize,
        token: u32,
        type_args: &[ClrType],
        method_args: &[ClrType],
    ) -> ClrResult<TypeId> {
        let table_id = u8::try_from(token >> 24)
            .map_err(|_| ClrError::not_found(format!("token {token:#010x} has no table")))?;
        let row = token & 0x00FF_FFFF;
        match table_id {
            table::TYPE_DEF => {
                let name = self.metadata(module)?.type_def_full_name(row)?;
                Ok(self.type_id_by_name(&name))
            }
            table::TYPE_REF => self.resolve_type_ref(module, row, &[]),
            table::TYPE_SPEC => {
                let blob = self.metadata(module)?.type_spec(row)?.to_vec();
                let ty = {
                    let metadata = self.metadata(module)?;
                    type_from_blob(&blob, &metadata)?
                };
                let ty = ty.substitute(type_args, method_args);
                Ok(self.type_id_of(&ty))
            }
            other => Err(ClrError::unsupported(format!(
                "token {other:#04x}:{row} does not name a type"
            ))),
        }
    }

    /// Resolve a `TypeRef` row, loading its assembly when it names one.
    fn resolve_type_ref(
        &mut self,
        module: usize,
        row: u32,
        args: &[ClrType],
    ) -> ClrResult<TypeId> {
        if args.is_empty()
            && let Some(cached) = self.type_ref_cache.get(&(module, row))
        {
            return Ok(*cached);
        }
        let (name, scope) = {
            let metadata = self.metadata(module)?;
            let name = metadata.type_ref_full_name(row)?;
            (name, metadata.type_ref(row)?.resolution_scope)
        };
        match scope.table {
            table::ASSEMBLY_REF => {
                let assembly = self.assembly_ref_name(module, scope.row)?;
                self.ensure_assembly(&assembly)?;
            }
            table::TYPE_REF => {
                // A nested type: resolving the outer one loads its assembly.
                let _ = self.resolve_type_ref(module, scope.row, &[]).ok();
            }
            _ => {}
        }
        let id = self.intern_named(&name, args);
        if args.is_empty() {
            self.type_ref_cache.insert((module, row), id);
        }
        Ok(id)
    }

    /// Intern a name (plus instantiation arguments) as a type identity.
    fn intern_named(&mut self, name: &str, args: &[ClrType]) -> TypeId {
        let base = self.type_id_by_name(name);
        if args.is_empty() {
            return base;
        }
        let base_type = self
            .clr_type_of(base)
            .unwrap_or_else(|_| ClrType::Class(name.to_owned()));
        self.type_id_of(&ClrType::GenericInst {
            base: Box::new(base_type),
            args: args.to_vec(),
        })
    }

    /// Resolve a type by name inside a module, loading a definition if the
    /// module only has a `TypeRef`.
    pub(crate) fn resolve_type_by_name(
        &mut self,
        module: usize,
        name: &str,
    ) -> ClrResult<TypeId> {
        if let Ok(Some(row)) = self.metadata(module)?.find_type_def(name) {
            let match_name = self.metadata(module)?.type_def_full_name(row)?;
            return Ok(self.type_id_by_name(&match_name));
        }
        // A `TypeRef` in this module may name it.
        let rows = self.metadata(module)?.row_count(table::TYPE_REF);
        for row in 1..=rows {
            let candidate = self.metadata(module)?.type_ref_full_name(row)?;
            if candidate == name {
                return Ok(self.type_id_by_name(&candidate));
            }
        }
        Ok(self.type_id_by_name(name))
    }

    // ── fields ───────────────────────────────────────────────────────────────

    /// The instantiated type that declares one `TypeDef` row.
    ///
    /// A token inside a method body names the *definition*: `Box<T>::Add` is one
    /// `MethodDef` row shared by every instantiation. When the executing frame's
    /// own type is that definition, the frame's instantiation is the right
    /// owner, which is what keeps `Box<int>.Created` and `Box<string>.Created`
    /// apart.
    fn declaring_owner(&mut self, module: usize, type_def_row: u32) -> ClrResult<TypeId> {
        let name = self.metadata(module)?.type_def_full_name(type_def_row)?;
        if let Some(owner) = self.frames.last().and_then(|frame| frame.owner)
            && self.types.name_of(owner) == Some(name.as_str())
        {
            return Ok(owner);
        }
        Ok(self.type_id_by_name(&name))
    }

    /// Resolve a `Field` or field-shaped `MemberRef` token.
    pub(crate) fn resolve_field_ref(
        &mut self,
        module: usize,
        token: u32,
    ) -> ClrResult<FieldRef> {
        let table_id = u8::try_from(token >> 24)
            .map_err(|_| ClrError::not_found(format!("token {token:#010x} has no table")))?;
        let row = token & 0x00FF_FFFF;
        match table_id {
            table::FIELD => {
                let owner_row = {
                    let metadata = self.metadata(module)?;
                    metadata
                        .field_owner(row)?
                        .map(|(type_def, _)| type_def)
                        .ok_or_else(|| {
                            ClrError::not_found(format!(
                                "field token {token:#010x} has no declaring type"
                            ))
                        })?
                };
                let owner = self.declaring_owner(module, owner_row)?;
                Ok(FieldRef {
                    module,
                    row,
                    owner,
                })
            }
            table::MEMBER_REF => {
                let (name, class, signature) = {
                    let metadata = self.metadata(module)?;
                    let member = metadata.member_ref(row)?;
                    (
                        member.name.clone(),
                        member.class,
                        member.signature.to_vec(),
                    )
                };
                if !is_field_signature(&signature) {
                    return Err(ClrError::type_error(format!(
                        "MemberRef {row} names `{name}`, which is not a field"
                    )));
                }
                if class.table == table::MODULE_REF {
                    return Err(ClrError::unsupported(format!(
                        "field `{name}` is a global in a module reference"
                    )));
                }
                let owner = self.resolve_coded_type(module, class, &[])?;
                let field_row = self.find_field_row(owner, &name)?;
                Ok(FieldRef {
                    module,
                    row: field_row,
                    owner,
                })
            }
            other => Err(ClrError::unsupported(format!(
                "token {other:#04x}:{row} does not name a field"
            ))),
        }
    }

    /// The `Field` row named `name` on `owner` or one of its base types.
    fn find_field_row(&mut self, owner: TypeId, name: &str) -> ClrResult<u32> {
        let mut current = Some(owner);
        let mut depth = 0;
        while let Some(id) = current {
            let info = self.type_info(id)?;
            for slot in info.instance_fields.iter().chain(info.statics.iter()) {
                if slot.name == name {
                    return Ok(slot.row);
                }
            }
            current = info.base;
            depth += 1;
            if depth > 64 {
                break;
            }
        }
        Err(ClrError::not_found(format!(
            "field `{name}` is not defined on {}",
            self.types.name_of(owner).unwrap_or("<unknown>")
        )))
    }

    // ── methods ──────────────────────────────────────────────────────────────

    /// Resolve a call token (`MethodDef`, `MemberRef`, or `MethodSpec`).
    pub(crate) fn resolve_call(&mut self, module: usize, token: u32) -> ClrResult<CallTarget> {
        let table_id = u8::try_from(token >> 24)
            .map_err(|_| ClrError::not_found(format!("token {token:#010x} has no table")))?;
        let row = token & 0x00FF_FFFF;
        match table_id {
            table::METHOD_DEF => {
                let owner = self.declaring_method_owner(module, row)?;
                self.resolve_method_def(module, row, Some(owner), Vec::new())
            }
            table::MEMBER_REF => self.resolve_member_ref_call(module, row, Vec::new()),
            table::METHOD_SPEC => {
                let (method, args) = {
                    let metadata = self.metadata(module)?;
                    let spec = metadata.method_spec(row)?;
                    let args = instantiation_from_blob(spec.instantiation, &metadata)?;
                    (spec.method, args)
                };
                let method_args = args.iter().map(|arg| self.type_id_of(arg)).collect();
                match method.table {
                    table::METHOD_DEF => {
                        let owner = self.declaring_method_owner(module, method.row)?;
                        self.resolve_method_def(module, method.row, Some(owner), method_args)
                    }
                    table::MEMBER_REF => {
                        let owner = self.frames.last().and_then(|frame| frame.owner);
                        self.resolve_member_ref_call_for(
                            module,
                            method.row,
                            method_args,
                            owner,
                            &args,
                        )
                    }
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

    /// The instantiated type that declares a `MethodDef` row.
    fn declaring_method_owner(&mut self, module: usize, row: u32) -> ClrResult<TypeId> {
        let type_def = {
            let metadata = self.metadata(module)?;
            let mut found = None;
            for candidate in 1..=metadata.row_count(table::TYPE_DEF) {
                let (start, end) = metadata.method_range(candidate)?;
                if row >= start && row < end {
                    found = Some(candidate);
                    break;
                }
            }
            found.ok_or_else(|| {
                ClrError::not_found(format!("method row {module}:{row} has no declaring type"))
            })?
        };
        self.declaring_owner(module, type_def)
    }

    /// Resolve a `MethodDef` row to an executable target.
    pub(crate) fn resolve_method_def(
        &mut self,
        module: usize,
        row: u32,
        owner: Option<TypeId>,
        method_args: Vec<TypeId>,
    ) -> ClrResult<CallTarget> {
        let (name, rva, mapping, signature) = {
            let metadata = self.metadata(module)?;
            let definition = metadata.method_def(row)?;
            let signature = MethodSignature::parse(definition.signature, &metadata)?;
            let mapping = if definition.rva == 0 || definition.is_pinvoke() {
                metadata.impl_map_for_method(row)?
            } else {
                None
            };
            (
                definition.name.clone(),
                definition.rva,
                mapping
                    .map(|mapping| {
                        (
                            metadata.module_ref_name(mapping.import_scope).unwrap_or_default(),
                            if mapping.import_name.is_empty() {
                                format!("#{row}")
                            } else {
                                mapping.import_name.clone()
                            },
                        )
                    }),
                signature,
            )
        };
        let handle = MethodHandle { module, row };
        let site = self.build_site(handle, owner, method_args, name, signature)?;
        if let Some((dll, func)) = mapping {
            return Ok(CallTarget::PInvoke { dll, func, site });
        }
        if rva != 0 {
            return Ok(CallTarget::Method(site));
        }
        Ok(CallTarget::Intrinsic(site))
    }

    /// Resolve a `MethodImpl`/`MethodDefOrRef` coded token to a handle.
    pub(crate) fn resolve_method_ref(
        &mut self,
        module: usize,
        coded: CodedToken,
        args: &[ClrType],
    ) -> ClrResult<Option<MethodHandle>> {
        match coded.table {
            table::METHOD_DEF => Ok(Some(MethodHandle {
                module,
                row: coded.row,
            })),
            table::MEMBER_REF => {
                let target = self.resolve_member_ref_impl(module, coded.row, Vec::new(), None, args)?;
                Ok(target.site().handle)
            }
            _ => Ok(None),
        }
    }

    /// Resolve a `MemberRef` that names a method.
    fn resolve_member_ref_call(
        &mut self,
        module: usize,
        row: u32,
        method_args: Vec<TypeId>,
    ) -> ClrResult<CallTarget> {
        let owner = self.frames.last().and_then(|frame| frame.owner);
        let target = self.resolve_member_ref_impl(module, row, method_args, owner, &[])?;
        Ok(target)
    }

    fn resolve_member_ref_call_for(
        &mut self,
        module: usize,
        row: u32,
        method_args: Vec<TypeId>,
        owner: Option<TypeId>,
        args: &[ClrType],
    ) -> ClrResult<CallTarget> {
        self.resolve_member_ref_impl(module, row, method_args, owner, args)
    }

    /// The shared `MemberRef` path: work out the declaring type, then find the
    /// method on it, on a base type, or in the intrinsic surface.
    fn resolve_member_ref_impl(
        &mut self,
        module: usize,
        row: u32,
        method_args: Vec<TypeId>,
        current_owner: Option<TypeId>,
        type_args: &[ClrType],
    ) -> ClrResult<CallTarget> {
        let (name, class, signature) = {
            let metadata = self.metadata(module)?;
            let member = metadata.member_ref(row)?;
            (
                member.name.clone(),
                member.class,
                member.signature.to_vec(),
            )
        };
        let signature = {
            let metadata = self.metadata(module)?;
            MethodSignature::parse(&signature, &metadata)?
        };

        // `[DllImport]`-style imports resolve through a `ModuleRef` parent.
        if class.table == table::MODULE_REF {
            let dll = self.metadata(module)?.module_ref_name(class.row)?;
            let site = self.build_site(
                MethodHandle {
                    module,
                    row: u32::MAX,
                },
                None,
                method_args,
                name.clone(),
                signature,
            )?;
            return Ok(CallTarget::PInvoke {
                dll,
                func: name,
                site,
            });
        }

        // A `MethodDef` parent means a vararg call site of that method.
        if class.table == table::METHOD_DEF {
            let owner = self.declaring_method_owner(module, class.row)?;
            return self.resolve_method_def(module, class.row, Some(owner), method_args);
        }
        let _ = current_owner;

        let owner = self.resolve_coded_type(module, class, type_args)?;
        let owner_arg_ids = self
            .type_info(owner)
            .map(|info| info.args.clone())
            .unwrap_or_default();
        let owner_args = self.types.clr_types(&owner_arg_ids);
        let resolved_signature = signature.substitute(&owner_args, &[]);
        let key = method_key(&name, &resolved_signature);

        // A definition that declares the method: its own body runs.
        if let Some(handle) = self.find_method_on(owner, &key)? {
            return self.resolve_method_def(
                handle.module,
                handle.row,
                Some(owner),
                method_args,
            );
        }
        let site = self.build_site(
            MethodHandle {
                module,
                row: u32::MAX,
            },
            Some(owner),
            method_args,
            name,
            resolved_signature,
        )?;
        Ok(CallTarget::Intrinsic(site))
    }

    /// The method `key` names on `owner` or one of its base types.
    fn find_method_on(&mut self, owner: TypeId, key: &str) -> ClrResult<Option<MethodHandle>> {
        let mut current = Some(owner);
        let mut depth = 0;
        while let Some(id) = current {
            let info = self.type_info(id)?;
            if let Some(handle) = info.methods.get(key) {
                return Ok(Some(*handle));
            }
            if let Some(slot) = info.vtable_slots.get(key).copied()
                && let Some(handle) = info.vtable.get(slot)
            {
                return Ok(Some(*handle));
            }
            current = info.base;
            depth += 1;
            if depth > 64 {
                break;
            }
        }
        Ok(None)
    }

    /// Assemble a call site with its signature instantiated.
    fn build_site(
        &mut self,
        handle: MethodHandle,
        owner: Option<TypeId>,
        method_args: Vec<TypeId>,
        method: String,
        signature: MethodSignature,
    ) -> ClrResult<CallSite> {
        let type_args = match owner {
            Some(owner) => self
                .type_info(owner)
                .map(|info| info.args.clone())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let type_args_clr = self.types.clr_types(&type_args);
        let method_args_clr = self.types.clr_types(&method_args);
        let signature = signature.substitute(&type_args_clr, &method_args_clr);
        let type_name = match owner {
            Some(owner) => self
                .types
                .name_of(owner)
                .map_or_else(String::new, str::to_owned),
            None => String::new(),
        };
        Ok(CallSite {
            handle: (handle.row != u32::MAX).then_some(handle),
            type_name,
            type_id: owner,
            method,
            signature,
            type_args,
            method_args,
        })
    }

    /// The call site of a `MethodDef` reached without a call token (a host
    /// `invoke`, or the entry point).
    pub(crate) fn site_for_handle(&mut self, handle: MethodHandle) -> ClrResult<CallSite> {
        let owner_name = self.method_owner(handle.module, handle.row)?;
        let owner = self.type_id_by_name(&owner_name);
        let (name, signature) = {
            let metadata = self.metadata(handle.module)?;
            let definition = metadata.method_def(handle.row)?;
            (
                definition.name.clone(),
                MethodSignature::parse(definition.signature, &metadata)?,
            )
        };
        self.build_site(handle, Some(owner), Vec::new(), name, signature)
    }

    /// The call site of a virtual override, re-typed to the runtime type.
    ///
    /// `callvirt` resolved the token to a *static* method; the object's type
    /// supplied a different body, whose signature must be substituted with the
    /// runtime type's arguments rather than the token's declaring type's.
    pub(crate) fn site_for_override(
        &mut self,
        handle: MethodHandle,
        owner: TypeId,
        method_args: Vec<TypeId>,
    ) -> ClrResult<CallSite> {
        let (name, signature) = {
            let metadata = self.metadata(handle.module)?;
            let definition = metadata.method_def(handle.row)?;
            (
                definition.name.clone(),
                MethodSignature::parse(definition.signature, &metadata)?,
            )
        };
        self.build_site(handle, Some(owner), method_args, name, signature)
    }

    /// The call site of a method found by name on a type the host asked for.
    pub(crate) fn site_for_named_method(
        &mut self,
        owner: TypeId,
        method: &str,
        argc: usize,
    ) -> ClrResult<CallSite> {
        let info = self.type_info(owner)?;
        let mut candidates: Vec<(String, MethodHandle)> = info
            .methods
            .iter()
            .filter(|(key, _)| key.starts_with(method) && key.as_bytes().get(method.len()) == Some(&b'('))
            .map(|(key, handle)| (key.clone(), *handle))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        let expected = candidates.iter().find(|(key, handle)| {
            let params = self
                .method_signature(*handle)
                .map(|signature| signature.params.len() + usize::from(signature.has_this))
                .unwrap_or(usize::MAX);
            params == argc && key.starts_with(method)
        });
        let _ = argc;
        // Prefer the overload whose arity matches; fall back to any overload so
        // that a wrong arity is reported as a type error naming the count rather
        // than as a missing method.
        let handle = match expected {
            Some((_, handle)) => *handle,
            None => candidates
                .first()
                .map(|(_, handle)| *handle)
                .ok_or_else(|| {
                    ClrError::not_found(format!(
                        "method `{method}` is not defined on {}",
                        self.types.name_of(owner).unwrap_or("<unknown>")
                    ))
                })?,
        };
        self.site_for_handle(handle)
    }
}

/// The simple name of an assembly display name (`mscorlib, Version=…` →
/// `mscorlib`).
fn simple_name(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed.find(',') {
        Some(index) => trimmed[..index].trim().to_owned(),
        None => trimmed.to_owned(),
    }
}

/// Whether a `MemberRef` signature blob describes a field (`FIELD` 0x06).
fn is_field_signature(blob: &[u8]) -> bool {
    blob.first().copied() == Some(0x06)
}
