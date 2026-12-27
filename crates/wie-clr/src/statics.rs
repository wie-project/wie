//! Static fields: storage, lazy type initialization, and `FieldRVA` seed data.
//!
//! A static field's storage is keyed by the *constructed* declaring type, so
//! `List<int>.Count` and `List<string>.Count` are different cells even though
//! one `Field` row declares both — that is what reified generics means for
//! storage, and getting it wrong makes a generic cache share state across
//! instantiations.
//!
//! # Why the `.cctor` runs from inside the instruction loop
//!
//! The CLI requires a static constructor to have completed before the first
//! static access *or instance creation*, and allows it to throw, recurse, and
//! call other types' constructors. So initialization is not something a host can
//! do up front: `ensure_type_initialized` pushes the `.cctor` as a frame and
//! runs a nested execution bounded by the current depth, which is why the
//! interpreter has [`crate::dispatch::ClrVm::run_from`] rather than only `run`.

use crate::error::ClrResult;
use crate::resolve::FieldRef;
use crate::types::{ClrValue, StaticKey};
use crate::typesystem::{InitState, method_flags};
use crate::vm::{ClrVm, Control, HostBridge};

impl<H: HostBridge> ClrVm<H> {
    /// The value of a static field, defaulted when nothing has written it.
    pub(crate) fn static_value(&self, key: StaticKey) -> ClrValue {
        self.statics
            .get(&key)
            .cloned()
            .unwrap_or(ClrValue::Null)
    }

    /// Read a static field, materializing its default on first use.
    pub(crate) fn read_static(&mut self, field: FieldRef) -> Result<ClrValue, Control> {
        self.ensure_type_initialized(Some(field.owner))?;
        let key = StaticKey {
            type_id: field.owner,
            module: u32::try_from(field.module).unwrap_or(u32::MAX),
            field: field.row,
        };
        if let Some(value) = self.statics.get(&key) {
            return Ok(value.clone());
        }
        let default = self.static_default(field)?;
        self.statics.insert(key, default.clone());
        Ok(default)
    }

    /// Write a static field, running the type's initializer first.
    pub(crate) fn write_static(&mut self, field: FieldRef, value: ClrValue) -> Result<(), Control> {
        self.ensure_type_initialized(Some(field.owner))?;
        let key = StaticKey {
            type_id: field.owner,
            module: u32::try_from(field.module).unwrap_or(u32::MAX),
            field: field.row,
        };
        self.statics.insert(key, value);
        Ok(())
    }

    /// The default value of one static field.
    fn static_default(&mut self, field: FieldRef) -> ClrResult<ClrValue> {
        let info = self.type_info(field.owner)?;
        if let Some(slot) = info.static_slots.get(&(field.module, field.row))
            && let Some(entry) = info.statics.get(*slot)
        {
            let ty = entry.ty.clone();
            return self.default_value(&ty);
        }
        Ok(ClrValue::Null)
    }

    /// Run a type's `.cctor` once, before its first static access.
    ///
    /// A re-entrant call (a `.cctor` that touches its own type) is not an error:
    /// the CLI says the initializer is already in progress and the access sees
    /// the fields as they are.
    ///
    /// A `.cctor` that throws is thrown *from the instruction that triggered
    /// it*, so the failure is handed back as [`Control::Guest`] and the frame
    /// that accessed the type gets a chance to catch it. The type stays
    /// half-initialized, which is what `cctor` failure means: the CLI does not
    /// retry it.
    pub(crate) fn ensure_type_initialized(
        &mut self,
        type_id: Option<crate::types::TypeId>,
    ) -> Result<(), Control> {
        let Some(type_id) = type_id else {
            return Ok(());
        };
        match self.initialized.get(&type_id) {
            Some(InitState::Done | InitState::Running) => return Ok(()),
            None => {}
        }
        let info = self.type_info(type_id)?;
        // Mark first: a `.cctor` that reads its own type must not re-enter.
        self.initialized.insert(type_id, InitState::Running);
        self.seed_static_data(type_id, &info)?;
        let Some(cctor) = info.cctor else {
            self.initialized.insert(type_id, InitState::Done);
            return Ok(());
        };
        let site = self.site_for_handle(cctor)?;
        self.push_frame(site, Vec::new(), false)?;
        let base = self.frames.len().saturating_sub(1);
        let outcome = self.run_from(base);
        if let Some(exception) = self.take_pending_exception() {
            self.initialized.insert(type_id, InitState::Done);
            return Err(Control::Guest(exception));
        }
        outcome?;
        self.initialized.insert(type_id, InitState::Done);
        Ok(())
    }

    /// Copy a type's `FieldRVA` seed data into its static storage.
    ///
    /// The common shape is a `__StaticArrayInitTypeSize=NN` field whose bytes
    /// `RuntimeHelpers.InitializeArray` copies into an array, so the bytes are
    /// both kept in `rva_data` (keyed by field) and turned into a struct value
    /// that `ldsfld`/`ldsflda` can see.
    fn seed_static_data(
        &mut self,
        type_id: crate::types::TypeId,
        info: &crate::typesystem::TypeInfo,
    ) -> ClrResult<()> {
        if info.statics.is_empty() {
            return Ok(());
        }
        for slot in &info.statics {
            let entry = {
                let metadata = self.metadata(slot.module)?;
                metadata.field_rva_for(slot.row)?
            };
            let Some(row) = entry else {
                continue;
            };
            let size = self.size_of_type(&slot.ty).unwrap_or(0);
            let bytes = {
                let loaded = self.module(slot.module)?;
                loaded.data_at(row.rva, size)?.to_vec()
            };
            self.rva_data.insert((slot.module, slot.row), bytes.clone());
            let value = struct_from_bytes(self, &slot.ty, &bytes)?;
            let key = StaticKey {
                type_id,
                module: u32::try_from(slot.module).unwrap_or(u32::MAX),
                field: slot.row,
            };
            self.statics.insert(key, value);
        }
        Ok(())
    }

    /// The size of one declared static field.
    pub(crate) fn static_field_size(&mut self, module: usize, field: u32) -> Option<usize> {
        for type_id in self.types.ids().collect::<Vec<_>>() {
            let info = self.type_info(type_id).ok()?;
            if let Some(slot) = info.static_slots.get(&(module, field)) {
                let ty = info.statics.get(*slot)?.ty.clone();
                return self.size_of_type(&ty).ok();
            }
        }
        None
    }

    /// The seed bytes behind a `FieldRVA` field, for
    /// `RuntimeHelpers.InitializeArray`.
    pub(crate) fn field_rva_bytes(&mut self, module: usize, field: u32) -> Option<Vec<u8>> {
        self.rva_data.get(&(module, field)).cloned()
    }
}

/// Turn seed bytes into the value of a struct-typed static.
fn struct_from_bytes<H: HostBridge>(
    vm: &mut ClrVm<H>,
    ty: &crate::types::ClrType,
    bytes: &[u8],
) -> ClrResult<ClrValue> {
    let id = vm.type_id_of(ty);
    let info = vm.type_info(id)?;
    if !info.kind.is_value() || info.instance_fields.is_empty() {
        // A scalar seed: read it at its own width.
        return Ok(match vm.size_of_type(ty).unwrap_or(8) {
            1 => ClrValue::I4(i32::from(bytes.first().copied().unwrap_or(0))),
            2 => ClrValue::I4(i32::from(u16::from_le_bytes([
                bytes.first().copied().unwrap_or(0),
                bytes.get(1).copied().unwrap_or(0),
            ]))),
            4 => ClrValue::I4(i32::from_le_bytes([
                bytes.first().copied().unwrap_or(0),
                bytes.get(1).copied().unwrap_or(0),
                bytes.get(2).copied().unwrap_or(0),
                bytes.get(3).copied().unwrap_or(0),
            ])),
            _ => {
                let mut raw = [0_u8; 8];
                for (index, slot) in raw.iter_mut().enumerate() {
                    *slot = bytes.get(index).copied().unwrap_or(0);
                }
                ClrValue::I8(i64::from_le_bytes(raw))
            }
        });
    }
    let mut fields = Vec::with_capacity(info.instance_fields.len());
    for (index, layout) in info.field_layouts.iter().enumerate() {
        let _ = index;
        let start = layout.offset;
        let end = start.saturating_add(layout.size);
        let chunk: Vec<u8> = (start..end)
            .map(|offset| bytes.get(offset).copied().unwrap_or(0))
            .collect();
        let field_ty = info
            .instance_fields
            .get(index)
            .map(|field| field.ty.clone())
            .unwrap_or(crate::types::ClrType::I8);
        fields.push(struct_from_bytes(vm, &field_ty, &chunk)?);
    }
    Ok(ClrValue::Struct {
        type_id: id,
        fields,
    })
}

/// Copy a `FieldRVA` field's seed bytes into an array, which is what
/// `RuntimeHelpers.InitializeArray` does.
///
/// The bytes are read from `FieldRVA` on demand, so an array initializer works
/// even if the declaring type's `.cctor` has not run yet.
pub(crate) fn seed_from_field<H: HostBridge>(
    vm: &mut ClrVm<H>,
    array: crate::heap::GcId,
    module: usize,
    field: u32,
) -> ClrResult<()> {
    let bytes = match vm.field_rva_bytes(module, field) {
        Some(bytes) => bytes,
        None => {
            let entry = {
                let metadata = vm.metadata(module)?;
                metadata.field_rva_for(field)?
            };
            let Some(entry) = entry else {
                return Err(crate::error::ClrError::not_found(format!(
                    "field {module}:{field} has no initial data"
                )));
            };
            let size = vm.static_field_size(module, field).unwrap_or(0);
            let loaded = vm.module(module)?;
            let bytes = loaded.data_at(entry.rva, size)?.to_vec();
            vm.rva_data.insert((module, field), bytes.clone());
            bytes
        }
    };
    if let Ok(crate::heap::ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(array) {
        for (index, byte) in bytes.iter().enumerate() {
            if let Some(slot) = items.get_mut(index) {
                *slot = ClrValue::I4(i32::from(*byte));
            }
        }
    }
    Ok(())
}

/// Whether a method is a static constructor.
pub(crate) fn is_static_constructor(name: &str, flags: u16) -> bool {
    name == ".cctor" && flags & method_flags::STATIC != 0
}
