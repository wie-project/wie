//! The runtime type system: identities, base chains, vtables, and layouts.
//!
//! A [`TypeId`] is an interned *constructed* type, so `List<int>` and
//! `List<string>` are different identities with different static storage, and
//! a generic method instantiation carries its own `MethodSpec` arguments. Two
//! names are the same type when their canonical [`ClrType::name`] matches, which
//! is what makes a `TypeRef` in one assembly and a `TypeDef` in another meet.
//!
//! Everything derived from metadata — the base chain, the interface set, the
//! virtual table, the instance layout — is computed once per identity and cached
//! as a [`Rc<TypeInfo>`]. The cache is dropped when a module loads, because a
//! type that looked like an intrinsic may since have acquired a definition.
//!
//! # Why dispatch needs both tables
//!
//! `callvirt` needs a *vtable*: a slot index per virtual method, inherited from
//! the base type and replaced by overrides, because `IL` calls by token and the
//! object's runtime type decides the body. Interface calls need a second table,
//! because an interface method has no slot: the class's `InterfaceImpl` rows,
//! its `MethodImpl` rows, and name-matching all contribute, and an explicitly
//! implemented interface method is not even public.

use std::rc::Rc;

use foldhash::{HashMap, HashSet};

use crate::error::{ClrError, ClrResult};
use crate::heap::ClrObject;
use crate::metadata::CodedToken;
use crate::types::{ClrType, ClrValue, MethodSignature, TypeId};
use crate::vm::{ClrVm, HostBridge, MethodHandle};

/// The `TypeAttributes.Interface` flag.
const TYPE_ATTRIBUTES_INTERFACE: u32 = 0x0000_0020;

/// The `FieldAttributes.Static` flag.
const FIELD_ATTRIBUTES_STATIC: u16 = 0x0010;

/// The `MethodAttributes` flags dispatch cares about.
pub(crate) mod method_flags {
    /// `MethodAttributes.Static`.
    pub(crate) const STATIC: u16 = 0x0010;
    /// `MethodAttributes.Virtual`.
    pub(crate) const VIRTUAL: u16 = 0x0040;
    /// `MethodAttributes.NewSlot`: this method starts a new vtable slot.
    pub(crate) const NEW_SLOT: u16 = 0x0100;
}

/// Where a type is defined: one `TypeDef` row of one loaded module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TypeDefRef {
    /// Index into the VM's module list.
    pub(crate) module: usize,
    /// `TypeDef` row.
    pub(crate) row: u32,
}

/// What kind of thing a type is, which decides boxing, layout and dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypeKind {
    /// A built-in scalar the runtime models inline.
    Primitive,
    /// A reference type with `TypeDef` metadata.
    Class,
    /// A value type with `TypeDef` metadata (or a synthesised BCL one).
    ValueType,
    /// An interface.
    Interface,
    /// An enum: a value type whose layout is its underlying integer.
    Enum,
    /// An array.
    Array,
}

impl TypeKind {
    /// Whether instances live inline on the stack rather than on the heap.
    pub(crate) const fn is_value(self) -> bool {
        matches!(self, Self::ValueType | Self::Enum | Self::Primitive)
    }
}

/// One field of a type, with its declaring metadata and instantiated type.
#[derive(Debug, Clone)]
pub(crate) struct FieldSlot {
    /// The module that declares the field.
    pub(crate) module: usize,
    /// The `Field` row.
    pub(crate) row: u32,
    /// The field's name.
    pub(crate) name: String,
    /// The field's type, with generic arguments substituted.
    pub(crate) ty: ClrType,
}

/// The byte offset and size of one field inside a value type or instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FieldLayout {
    /// Offset from the start of the value.
    pub(crate) offset: usize,
    /// Size in bytes.
    pub(crate) size: usize,
}

/// How far a type's static initializer has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitState {
    /// The `.cctor` is running (a re-entrant access must not run it again).
    Running,
    /// The `.cctor` finished.
    Done,
}

/// Everything the VM knows about one constructed type.
#[derive(Debug, Clone)]
pub(crate) struct TypeInfo {
    /// Canonical name.
    pub(crate) name: String,
    /// What kind of type this is.
    pub(crate) kind: TypeKind,
    /// Where the type is defined, when it comes from an assembly.
    pub(crate) definition: Option<TypeDefRef>,
    /// Reified type arguments (empty for a non-generic type).
    pub(crate) args: Vec<TypeId>,
    /// The base type.
    pub(crate) base: Option<TypeId>,
    /// Interfaces this type implements, including its base type's.
    pub(crate) interfaces: Vec<TypeId>,
    /// Instance fields, base class first.
    pub(crate) instance_fields: Vec<FieldSlot>,
    /// Byte layout of `instance_fields`, index for index.
    pub(crate) field_layouts: Vec<FieldLayout>,
    /// `(module, Field row)` → instance slot index.
    pub(crate) field_slots: HashMap<(usize, u32), usize>,
    /// Static fields this type declares.
    pub(crate) statics: Vec<FieldSlot>,
    /// `(module, Field row)` → index into `statics`.
    pub(crate) static_slots: HashMap<(usize, u32), usize>,
    /// Virtual method slots.
    pub(crate) vtable: Vec<MethodHandle>,
    /// Method key → vtable slot.
    pub(crate) vtable_slots: HashMap<String, usize>,
    /// Every method this type declares, by key (virtual or not).
    pub(crate) methods: HashMap<String, MethodHandle>,
    /// Interface identity → (method key → implementation).
    pub(crate) iface_methods: HashMap<TypeId, HashMap<String, MethodHandle>>,
    /// The static constructor, when the type has one.
    pub(crate) cctor: Option<MethodHandle>,
    /// Number of generic parameters the definition declares.
    pub(crate) generic_arity: u32,
    /// Size and alignment in bytes for a value type.
    pub(crate) size: usize,
    /// Alignment in bytes.
    pub(crate) alignment: usize,
    /// The element type of an array identity.
    element: Option<ClrType>,
}

impl TypeInfo {
    fn new(name: String) -> Self {
        Self {
            name,
            kind: TypeKind::Class,
            definition: None,
            args: Vec::new(),
            base: None,
            interfaces: Vec::new(),
            instance_fields: Vec::new(),
            field_layouts: Vec::new(),
            field_slots: HashMap::default(),
            statics: Vec::new(),
            static_slots: HashMap::default(),
            vtable: Vec::new(),
            vtable_slots: HashMap::default(),
            methods: HashMap::default(),
            iface_methods: HashMap::default(),
            cctor: None,
            generic_arity: 0,
            size: 1,
            alignment: 1,
            element: None,
        }
    }

    /// The instance slot index of one declared field.
    pub(crate) fn field_slot(&self, module: usize, row: u32) -> Option<usize> {
        self.field_slots.get(&(module, row)).copied()
    }
}

/// One method, as the type's metadata declares it.
#[derive(Debug, Clone)]
struct MethodFacts {
    row: u32,
    name: String,
    flags: u16,
    signature: MethodSignature,
}

/// One field, as the type's metadata declares it.
#[derive(Debug, Clone)]
struct FieldFacts {
    row: u32,
    name: String,
    is_static: bool,
    ty: ClrType,
}

/// Everything one `TypeDef` says, read in one pass.
#[derive(Debug, Clone)]
struct TypeFacts {
    flags: u32,
    extends: CodedToken,
    interfaces: Vec<CodedToken>,
    methods: Vec<MethodFacts>,
    fields: Vec<FieldFacts>,
    method_impls: Vec<(CodedToken, CodedToken)>,
    generic_arity: u32,
    explicit_offsets: HashMap<u32, u32>,
    class_size: Option<u32>,
    packing_size: u16,
}

/// The interned type table.
///
/// Interning is by canonical name, so `ClrType::Class("System.Int32")` from a
/// signature blob and the primitive `ClrType::I4` are one identity: the CLR's
/// type names are the only thing a `TypeRef` and a `TypeDef` agree on.
#[derive(Debug, Default)]
pub(crate) struct TypeRegistry {
    names: Vec<String>,
    types: Vec<ClrType>,
    infos: Vec<Option<Rc<TypeInfo>>>,
    ids: HashMap<String, TypeId>,
    definitions: HashMap<String, Option<TypeDefRef>>,
    building: HashSet<TypeId>,
}

impl TypeRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The identity of one constructed type.
    pub(crate) fn id_for(&mut self, ty: &ClrType) -> TypeId {
        let name = ty.name();
        if let Some(id) = self.ids.get(&name) {
            return *id;
        }
        let ty = builtin_clr_type(&name).unwrap_or_else(|| ty.clone());
        let id = TypeId(u32::try_from(self.names.len()).unwrap_or(u32::MAX));
        self.names.push(name.clone());
        self.types.push(ty);
        self.infos.push(None);
        self.ids.insert(name, id);
        id
    }

    /// The identity of a type named by a string.
    pub(crate) fn id_for_name(&mut self, name: &str) -> TypeId {
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let ty = match builtin_clr_type(name) {
            Some(primitive) => primitive,
            None => match parse_array_name(name) {
                Some(element) => ClrType::SzArray(Box::new(element)),
                None => ClrType::Class(name.to_owned()),
            },
        };
        self.id_for(&ty)
    }

    pub(crate) fn name_of(&self, id: TypeId) -> Option<&str> {
        self.names
            .get(usize::try_from(id.index()).ok()?)
            .map(String::as_str)
    }

    pub(crate) fn clr_type(&self, id: TypeId) -> Option<&ClrType> {
        self.types.get(usize::try_from(id.index()).ok()?)
    }

    /// The `ClrType`s behind a slice of identities.
    pub(crate) fn clr_types(&self, ids: &[TypeId]) -> Vec<ClrType> {
        ids.iter()
            .filter_map(|id| self.clr_type(*id).cloned())
            .collect()
    }

    pub(crate) fn info(&self, id: TypeId) -> Option<Rc<TypeInfo>> {
        self.infos
            .get(usize::try_from(id.index()).ok()?)
            .and_then(Clone::clone)
    }

    fn store_info(&mut self, id: TypeId, info: Rc<TypeInfo>) {
        if let Some(slot) = self
            .infos
            .get_mut(usize::try_from(id.index()).unwrap_or(usize::MAX))
        {
            *slot = Some(info);
        }
    }

    /// Every identity the registry knows, in registration order.
    pub(crate) fn ids(&self) -> impl Iterator<Item = TypeId> + '_ {
        (0..self.names.len()).filter_map(|index| u32::try_from(index).ok().map(TypeId))
    }

    /// Drop the definition cache and every built [`TypeInfo`].
    ///
    /// A newly loaded module can turn a name that resolved to an intrinsic into
    /// a real type, and the layout and vtable built from the old answer are
    /// wrong for the new one.
    pub(crate) fn clear_definitions(&mut self) {
        self.definitions.clear();
        self.infos.fill(None);
    }

    /// Mark a type as being built, returning `false` when it already was.
    fn begin_build(&mut self, id: TypeId) -> bool {
        self.building.insert(id)
    }

    fn end_build(&mut self, id: TypeId) {
        self.building.remove(&id);
    }
}

/// The canonical key of a method inside its type: name plus parameter types.
///
/// The return type is excluded because the CLI forbids return-type-only
/// overloads, and `this` is excluded because virtual dispatch is already on the
/// instance. A generic parameter renders as `!0`/`!!0`, so a definition and an
/// interface it implements agree before instantiation and after it.
pub(crate) fn method_key(name: &str, signature: &MethodSignature) -> String {
    let mut key = String::with_capacity(name.len() + 2 + signature.params.len() * 12);
    key.push_str(name);
    key.push('(');
    for (index, param) in signature.params.iter().enumerate() {
        if index > 0 {
            key.push(',');
        }
        key.push_str(&param.name());
    }
    key.push(')');
    key
}

/// The primitive `ClrType` a CLR type name denotes, if it is one.
pub(crate) fn builtin_clr_type(name: &str) -> Option<ClrType> {
    Some(match name {
        "System.Void" => ClrType::Void,
        "System.Boolean" => ClrType::Boolean,
        "System.Char" => ClrType::Char,
        "System.SByte" => ClrType::I1,
        "System.Byte" => ClrType::U1,
        "System.Int16" => ClrType::I2,
        "System.UInt16" => ClrType::U2,
        "System.Int32" => ClrType::I4,
        "System.UInt32" => ClrType::U4,
        "System.Int64" => ClrType::I8,
        "System.UInt64" => ClrType::U8,
        "System.Single" => ClrType::R4,
        "System.Double" => ClrType::R8,
        "System.IntPtr" => ClrType::NativeInt,
        "System.UIntPtr" => ClrType::NativeUInt,
        "System.String" => ClrType::String,
        "System.Object" => ClrType::Object,
        _ => return None,
    })
}

/// `System.Int32[]` → `ClrType::SzArray(I4)`, so a by-name lookup of an array
/// keeps its element type.
fn parse_array_name(name: &str) -> Option<ClrType> {
    let element = name.strip_suffix("[]")?;
    if element.is_empty() {
        return None;
    }
    let element = match builtin_clr_type(element) {
        Some(primitive) => primitive,
        None => return Some(ClrType::Class(name.to_owned())),
    };
    Some(ClrType::SzArray(Box::new(element)))
}

/// The synthesised field list of a BCL value type the runtime models itself.
///
/// These are the structs a guest's IL names in signatures and boxes by `TypeRef`
/// without any assembly we can read: `Nullable<T>`, `ValueTuple<...>`,
/// `KeyValuePair<K,V>` and the handle wrappers. Their *fields* have to exist or
/// `ldfld`/`sizeof`/`box` cannot work; their methods are intrinsics.
fn synthetic_fields(name: &str, args: &[ClrType]) -> Option<Vec<ClrType>> {
    match name {
        "System.Nullable`1" => Some(vec![ClrType::Boolean, args.first()?.clone()]),
        "System.ValueTuple`1" | "System.Tuple`1" => Some(vec![args.first()?.clone()]),
        "System.ValueTuple`2" | "System.Tuple`2" => {
            Some(vec![args.first()?.clone(), args.get(1)?.clone()])
        }
        "System.ValueTuple`3" | "System.Tuple`3" => Some(vec![
            args.first()?.clone(),
            args.get(1)?.clone(),
            args.get(2)?.clone(),
        ]),
        "System.ValueTuple`4" | "System.Tuple`4" => Some(vec![
            args.first()?.clone(),
            args.get(1)?.clone(),
            args.get(2)?.clone(),
            args.get(3)?.clone(),
        ]),
        "System.ValueTuple`5" | "System.Tuple`5" => Some(vec![
            args.first()?.clone(),
            args.get(1)?.clone(),
            args.get(2)?.clone(),
            args.get(3)?.clone(),
            args.get(4)?.clone(),
        ]),
        "System.KeyValuePair`2" => Some(vec![args.first()?.clone(), args.get(1)?.clone()]),
        "System.DateTime" | "System.TimeSpan" | "System.DateTimeOffset" => Some(vec![ClrType::I8]),
        "System.Guid" => Some(vec![ClrType::U8, ClrType::U8]),
        "System.RuntimeTypeHandle" | "System.RuntimeMethodHandle" | "System.RuntimeFieldHandle" => {
            Some(vec![ClrType::NativeInt])
        }
        "System.Decimal" => Some(vec![ClrType::I4, ClrType::I4, ClrType::I4, ClrType::I4]),
        _ => None,
    }
}

impl<H: HostBridge> ClrVm<H> {
    // ── identity ─────────────────────────────────────────────────────────────

    /// The identity of one constructed type.
    pub(crate) fn type_id_of(&mut self, ty: &ClrType) -> TypeId {
        self.types.id_for(ty)
    }

    /// The `ClrType` behind an identity.
    pub(crate) fn clr_type_of(&self, id: TypeId) -> ClrResult<ClrType> {
        self.types
            .clr_type(id)
            .cloned()
            .ok_or_else(|| ClrError::type_error(format!("type {} is not registered", id.index())))
    }

    /// Everything the VM knows about one type, building and caching it on first
    /// use.
    pub(crate) fn type_info(&mut self, id: TypeId) -> ClrResult<Rc<TypeInfo>> {
        if let Some(info) = self.types.info(id) {
            return Ok(info);
        }
        // A malformed image can make a base chain cyclic; refusing to recurse
        // twice keeps that a diagnostic instead of a host stack overflow.
        if !self.types.begin_build(id) {
            let name = self.types.name_of(id).unwrap_or("<unknown>").to_owned();
            let mut info = TypeInfo::new(name);
            info.definition = None;
            return Ok(Rc::new(info));
        }
        let built = self.build_type_info(id);
        self.types.end_build(id);
        let info = built?;
        self.types.store_info(id, Rc::clone(&info));
        Ok(info)
    }

    /// The identity of a type the VM looks up by canonical name.
    pub(crate) fn type_id_by_name(&mut self, name: &str) -> TypeId {
        self.types.id_for_name(name)
    }

    /// The definition of one identity, if a loaded module declares it.
    pub(crate) fn definition_of(&mut self, id: TypeId) -> Option<TypeDefRef> {
        self.type_info(id).ok().and_then(|info| info.definition)
    }

    /// Find the `TypeDef` that declares `name`, searching every loaded module.
    pub(crate) fn find_definition(&mut self, name: &str) -> Option<TypeDefRef> {
        if let Some(cached) = self.types.definitions.get(name) {
            return *cached;
        }
        let mut found = None;
        for (index, loaded) in self.modules.iter().enumerate() {
            let Ok(metadata) = loaded.metadata() else {
                continue;
            };
            if let Ok(Some(row)) = metadata.find_type_def(name) {
                found = Some(TypeDefRef { module: index, row });
                break;
            }
        }
        self.types.definitions.insert(name.to_owned(), found);
        found
    }

    // ── construction ─────────────────────────────────────────────────────────

    fn build_type_info(&mut self, id: TypeId) -> ClrResult<Rc<TypeInfo>> {
        let clr = self.clr_type_of(id)?;
        let name = clr.name();
        let mut info = TypeInfo::new(name.clone());
        info.args = match &clr {
            ClrType::GenericInst { args, .. } => {
                args.iter().map(|arg| self.types.id_for(arg)).collect()
            }
            _ => Vec::new(),
        };
        info.element_of(&clr);
        // A constructed type is defined by its *open* type: `List<int>` comes
        // from the `List`1` row with `int` substituted for `!0`, and the
        // metadata only ever names the open form.
        let definition = match &clr {
            ClrType::GenericInst { base, .. } => self.find_definition(&base.name()),
            _ => self.find_definition(&name),
        };
        info.definition = definition;

        match definition {
            Some(def) => self.fill_defined(&mut info, def)?,
            None => self.fill_synthetic(&mut info, &clr)?,
        }
        Ok(Rc::new(info))
    }

    /// Fill in a type that a loaded module defines.
    fn fill_defined(&mut self, info: &mut TypeInfo, def: TypeDefRef) -> ClrResult<()> {
        let facts = self.collect_type_facts(def)?;
        let args = self.types.clr_types(&info.args);
        info.generic_arity = facts.generic_arity;

        // Kind, from the flags and the base name.
        let base_name = if facts.extends.is_null() {
            None
        } else {
            self.metadata(def.module)?.type_name_of(facts.extends).ok()
        };
        info.kind = if facts.flags & TYPE_ATTRIBUTES_INTERFACE != 0 {
            TypeKind::Interface
        } else {
            match base_name.as_deref() {
                Some("System.Enum") => TypeKind::Enum,
                Some("System.ValueType") => TypeKind::ValueType,
                _ => TypeKind::Class,
            }
        };

        // Base type and inherited layout.
        if !facts.extends.is_null()
            && let Ok(base_id) = self.resolve_type_in(def.module, facts.extends, &args)
        {
            info.base = Some(base_id);
            let base = self.type_info(base_id)?;
            info.instance_fields = base.instance_fields.clone();
            info.field_layouts = base.field_layouts.clone();
            info.field_slots = base.field_slots.clone();
            info.interfaces = base.interfaces.clone();
            info.vtable = base.vtable.clone();
            info.vtable_slots = base.vtable_slots.clone();
            info.size = base.size;
            info.alignment = base.alignment;
        }

        // Interfaces, own plus inherited.
        for coded in &facts.interfaces {
            if let Ok(interface) = self.resolve_type_in(def.module, *coded, &args)
                && !info.interfaces.contains(&interface)
            {
                info.interfaces.push(interface);
            }
        }

        // Fields.
        let mut cursor = info.size;
        let mut max_alignment = info.alignment;
        for field in &facts.fields {
            let ty = field.ty.substitute(&args, &[]);
            if field.is_static {
                info.static_slots
                    .insert((def.module, field.row), info.statics.len());
                info.statics.push(FieldSlot {
                    module: def.module,
                    row: field.row,
                    name: field.name.clone(),
                    ty,
                });
                continue;
            }
            let slot = FieldSlot {
                module: def.module,
                row: field.row,
                name: field.name.clone(),
                ty: ty.clone(),
            };
            let (size, align) = self.size_and_align(&ty)?;
            let align = align.min(usize::from(facts.packing_size.max(1))).max(1);
            let offset = match facts.explicit_offsets.get(&field.row) {
                Some(offset) => usize::try_from(*offset).unwrap_or(cursor),
                None => align_up(cursor, align),
            };
            info.field_slots
                .insert((def.module, field.row), info.instance_fields.len());
            info.instance_fields.push(slot);
            info.field_layouts.push(FieldLayout { offset, size });
            cursor = offset.saturating_add(size);
            max_alignment = max_alignment.max(align);
        }
        if info.kind.is_value() {
            let requested = facts
                .class_size
                .and_then(|size| usize::try_from(size).ok())
                .unwrap_or(0);
            info.size = align_up(cursor.max(requested), max_alignment).max(1);
            info.alignment = max_alignment.max(1);
        } else {
            // A reference type's size is the pointer; the fields are laid out
            // for `sizeof` and `FieldLayout`, not for allocation.
            info.size = std::mem::size_of::<usize>();
            info.alignment = std::mem::align_of::<usize>();
        }

        // Methods, then the vtable built on top of the base's.
        for method in &facts.methods {
            let signature = method.signature.substitute(&args, &[]);
            let key = method_key(&method.name, &signature);
            let handle = MethodHandle {
                module: def.module,
                row: method.row,
            };
            info.methods.insert(key, handle);
            if crate::statics::is_static_constructor(&method.name, method.flags) {
                info.cctor = Some(handle);
            }
        }
        for method in &facts.methods {
            if method.flags & method_flags::VIRTUAL == 0 || method.flags & method_flags::STATIC != 0
            {
                continue;
            }
            let signature = method.signature.substitute(&args, &[]);
            let key = method_key(&method.name, &signature);
            let handle = MethodHandle {
                module: def.module,
                row: method.row,
            };
            let new_slot = method.flags & method_flags::NEW_SLOT != 0;
            match info.vtable_slots.get(&key).copied() {
                Some(slot) if !new_slot => {
                    if let Some(entry) = info.vtable.get_mut(slot) {
                        *entry = handle;
                    }
                }
                _ => {
                    info.vtable_slots.insert(key, info.vtable.len());
                    info.vtable.push(handle);
                }
            }
        }

        // `MethodImpl` rows: explicit overrides and explicitly implemented
        // interface methods, both of which change a table entry.
        let mut overrides: Vec<(String, MethodHandle)> = Vec::new();
        for (declaration, body) in &facts.method_impls {
            let Ok(Some(declared)) = self.resolve_method_ref(def.module, *declaration, &args)
            else {
                continue;
            };
            let Ok(Some(implemented)) = self.resolve_method_ref(def.module, *body, &args) else {
                continue;
            };
            let key = self.method_key_of(declared)?;
            overrides.push((key, implemented));
        }
        for (key, handle) in overrides {
            match info.vtable_slots.get(&key).copied() {
                Some(slot) => {
                    if let Some(entry) = info.vtable.get_mut(slot) {
                        *entry = handle;
                    }
                }
                None => {
                    info.vtable_slots.insert(key, info.vtable.len());
                    info.vtable.push(handle);
                }
            }
        }

        // Interface dispatch tables.
        let interfaces = info.interfaces.clone();
        for interface in interfaces {
            let mut table: HashMap<String, MethodHandle> = HashMap::default();
            let interface_def = self.definition_of(interface);
            if let Some(interface_def) = interface_def {
                let interface_info = self.type_info(interface)?;
                let interface_args = self.types.clr_types(&interface_info.args);
                let interface_facts = self.collect_type_facts(interface_def)?;
                for method in &interface_facts.methods {
                    if method.flags & method_flags::STATIC != 0 {
                        continue;
                    }
                    let signature = method.signature.substitute(&interface_args, &[]);
                    let key = method_key(&method.name, &signature);
                    if let Some(implementation) = self.find_implementation(def, info, &key)? {
                        table.insert(key, implementation);
                    }
                }
            }
            info.iface_methods.insert(interface, table);
        }
        Ok(())
    }

    /// The method that implements an interface method, by `MethodImpl` or by
    /// name and signature.
    fn find_implementation(
        &mut self,
        def: TypeDefRef,
        info: &TypeInfo,
        key: &str,
    ) -> ClrResult<Option<MethodHandle>> {
        // An explicit override already replaced (or added) a vtable slot.
        if let Some(slot) = info.vtable_slots.get(key).copied()
            && let Some(handle) = info.vtable.get(slot)
        {
            return Ok(Some(*handle));
        }
        if let Some(handle) = info.methods.get(key) {
            return Ok(Some(*handle));
        }
        // A base class can implement it.
        let mut current = info.base;
        let mut depth = 0;
        while let Some(base) = current {
            let base_info = self.type_info(base)?;
            if let Some(handle) = base_info.methods.get(key) {
                return Ok(Some(*handle));
            }
            current = base_info.base;
            depth += 1;
            if depth > 64 {
                break;
            }
        }
        let _ = def;
        Ok(None)
    }

    /// Fill in a type the runtime models without metadata.
    fn fill_synthetic(&mut self, info: &mut TypeInfo, clr: &ClrType) -> ClrResult<()> {
        let args = self.types.clr_types(&info.args);
        match clr {
            ClrType::SzArray(_) | ClrType::Array { .. } => {
                info.kind = TypeKind::Array;
                info.size = std::mem::size_of::<usize>();
                info.alignment = info.size;
                // Every array is a `System.Array` and an `ICloneable`.
                info.base = Some(
                    self.types
                        .id_for(&ClrType::Class("System.Array".to_owned())),
                );
                info.interfaces = vec![
                    self.types
                        .id_for(&ClrType::Class("System.ICloneable".to_owned())),
                ];
                return Ok(());
            }
            ClrType::String => {
                info.kind = TypeKind::Class;
                info.base = Some(self.types.id_for(&ClrType::Object));
                info.size = std::mem::size_of::<usize>();
                info.alignment = info.size;
                return Ok(());
            }
            ClrType::Object => {
                info.kind = TypeKind::Class;
                info.size = std::mem::size_of::<usize>();
                info.alignment = info.size;
                return Ok(());
            }
            _ => {}
        }
        if let Some(primitive) = builtin_clr_type(&info.name) {
            info.kind = TypeKind::Primitive;
            let (size, alignment) = self.size_and_align(&primitive)?;
            info.size = size;
            info.alignment = alignment;
            return Ok(());
        }
        // A BCL value type the runtime synthesises: give it real fields so that
        // `ldfld`, `box` and `sizeof` work.
        if let Some(fields) = synthetic_fields(&info.name, &args) {
            info.kind = TypeKind::ValueType;
            let mut cursor = 0;
            let mut max_alignment = 1;
            for (index, ty) in fields.into_iter().enumerate() {
                let (size, align) = self.size_and_align(&ty)?;
                let offset = align_up(cursor, align);
                cursor = offset.saturating_add(size);
                max_alignment = max_alignment.max(align);
                info.field_layouts.push(FieldLayout { offset, size });
                info.instance_fields.push(FieldSlot {
                    module: usize::MAX,
                    row: u32::try_from(index).unwrap_or(0),
                    name: format!("Item{index}"),
                    ty,
                });
            }
            info.size = align_up(cursor, max_alignment).max(1);
            info.alignment = max_alignment;
            return Ok(());
        }
        info.kind = TypeKind::Class;
        info.size = std::mem::size_of::<usize>();
        info.alignment = info.size;
        Ok(())
    }

    /// Read everything one `TypeDef` row says.
    fn collect_type_facts(&self, def: TypeDefRef) -> ClrResult<TypeFacts> {
        let metadata = self.metadata(def.module)?;
        let row = metadata.type_def(def.row)?;
        let mut methods = Vec::new();
        for method_row in metadata.methods_of(def.row)? {
            let method = metadata.method_def(method_row)?;
            let Ok(signature) = MethodSignature::parse(method.signature, &metadata) else {
                continue;
            };
            methods.push(MethodFacts {
                row: method_row,
                name: method.name.clone(),
                flags: method.flags,
                signature,
            });
        }
        let mut fields = Vec::new();
        for field_row in metadata.fields_of(def.row)? {
            let field = metadata.field(field_row)?;
            let Ok(signature) = crate::types::FieldSignature::parse(field.signature, &metadata)
            else {
                continue;
            };
            fields.push(FieldFacts {
                row: field_row,
                name: field.name.clone(),
                is_static: field.flags & FIELD_ATTRIBUTES_STATIC != 0,
                ty: signature.field_type,
            });
        }
        let interfaces = metadata.interfaces_of(def.row)?;
        let mut method_impls = Vec::new();
        for mapping in metadata.method_impls_for(def.row)? {
            method_impls.push((mapping.declaration, mapping.body));
        }
        let mut explicit_offsets = HashMap::default();
        for field in &fields {
            if let Some(offset) = metadata.field_layout_for(field.row)? {
                explicit_offsets.insert(field.row, offset);
            }
        }
        let layout = metadata.class_layout_for(def.row)?;
        let generic_arity = metadata.generic_arity_of_type(def.row)?;
        Ok(TypeFacts {
            flags: row.flags,
            extends: row.extends,
            interfaces,
            methods,
            fields,
            method_impls,
            generic_arity,
            explicit_offsets,
            class_size: layout.map(|layout| layout.class_size),
            packing_size: layout.map_or(0, |layout| layout.packing_size),
        })
    }

    // ── sizes ────────────────────────────────────────────────────────────────

    /// The size and alignment of a type, in bytes.
    pub(crate) fn size_and_align(&mut self, ty: &ClrType) -> ClrResult<(usize, usize)> {
        Ok(match ty {
            ClrType::Void => (0, 1),
            ClrType::Boolean | ClrType::I1 | ClrType::U1 => (1, 1),
            ClrType::Char | ClrType::I2 | ClrType::U2 => (2, 2),
            ClrType::I4 | ClrType::U4 | ClrType::R4 => (4, 4),
            ClrType::I8 | ClrType::U8 | ClrType::R8 => (8, 8),
            ClrType::TypedRef => (16, 8),
            ClrType::String
            | ClrType::Object
            | ClrType::Class(_)
            | ClrType::SzArray(_)
            | ClrType::Array { .. }
            | ClrType::Ptr(_)
            | ClrType::ByRef(_)
            | ClrType::FnPtr(_)
            | ClrType::NativeInt
            | ClrType::NativeUInt
            | ClrType::Var(_)
            | ClrType::MVar(_) => (std::mem::size_of::<usize>(), std::mem::size_of::<usize>()),
            ClrType::ValueType(_) | ClrType::GenericInst { .. } => {
                let id = self.types.id_for(ty);
                let info = self.type_info(id)?;
                if info.kind == TypeKind::Enum {
                    // An enum is its underlying integer.
                    let underlying = info
                        .instance_fields
                        .first()
                        .map(|field| field.ty.clone())
                        .unwrap_or(ClrType::I4);
                    return self.size_and_align(&underlying);
                }
                (info.size.max(1), info.alignment.max(1))
            }
        })
    }

    /// `sizeof(Type)` for the `sizeof` opcode.
    pub(crate) fn size_of_type(&mut self, ty: &ClrType) -> ClrResult<usize> {
        self.size_and_align(ty).map(|(size, _)| size)
    }

    // ── default values ───────────────────────────────────────────────────────

    /// The default value of a type: zeroed scalars, null references, and a
    /// struct whose every field is defaulted in turn.
    pub(crate) fn default_value(&mut self, ty: &ClrType) -> ClrResult<ClrValue> {
        if let ClrType::ValueType(_) | ClrType::GenericInst { .. } = ty {
            let id = self.types.id_for(ty);
            let info = self.type_info(id)?;
            if info.kind == TypeKind::Enum {
                let underlying = info
                    .instance_fields
                    .first()
                    .map(|field| field.ty.clone())
                    .unwrap_or(ClrType::I4);
                return self.default_value(&underlying);
            }
            if info.kind == TypeKind::ValueType {
                let mut fields = Vec::with_capacity(info.instance_fields.len());
                for field in &info.instance_fields {
                    fields.push(self.default_value(&field.ty)?);
                }
                return Ok(ClrValue::Struct {
                    type_id: id,
                    fields,
                });
            }
        }
        Ok(ClrValue::default_of(ty))
    }

    /// The default value of a type identity.
    pub(crate) fn default_value_of_id(&mut self, id: TypeId) -> ClrResult<ClrValue> {
        let ty = self.clr_type_of(id)?;
        self.default_value(&ty)
    }

    // ── assignability ────────────────────────────────────────────────────────

    /// Whether a value of type `actual` is assignable to `target`.
    pub(crate) fn is_assignable(&mut self, actual: TypeId, target: TypeId) -> ClrResult<bool> {
        if actual == target {
            return Ok(true);
        }
        let target_name = self.types.name_of(target).unwrap_or("").to_owned();
        if target_name == "System.Object" {
            return Ok(true);
        }
        // Arrays: covariance for reference elements, plus the collection
        // interfaces every array implements.
        let actual_info = self.type_info(actual)?;
        if actual_info.kind == TypeKind::Array {
            let element = actual_info.element_type();
            if target_name == "System.Array" || target_name == "System.Cloneable" {
                return Ok(true);
            }
            if let Some(element) = &element
                && let Some(target_element) = array_element_of_name(&target_name)
            {
                let element_id = self.types.id_for(element);
                let target_element_id = self.types.id_for(&target_element);
                if self.is_assignable(element_id, target_element_id)? {
                    return Ok(true);
                }
            }
            if let Some(element) = &element {
                let element_id = self.types.id_for(element);
                for interface in [
                    "System.Collections.IEnumerable",
                    "System.Collections.ICollection",
                    "System.Collections.IList",
                ] {
                    if target_name == interface {
                        return Ok(true);
                    }
                }
                for interface in [
                    "System.Collections.Generic.IEnumerable`1",
                    "System.Collections.Generic.ICollection`1",
                    "System.Collections.Generic.IList`1",
                    "System.Collections.Generic.IReadOnlyList`1",
                    "System.Collections.Generic.IReadOnlyCollection`1",
                ] {
                    let candidate = ClrType::GenericInst {
                        base: Box::new(ClrType::Class(interface.to_owned())),
                        args: vec![
                            self.types
                                .clr_type(element_id)
                                .cloned()
                                .unwrap_or(element.clone()),
                        ],
                    };
                    if candidate.name() == target_name {
                        return Ok(true);
                    }
                }
            }
        }

        // An interface target is satisfied by the interface set.
        if self.type_info(target)?.kind == TypeKind::Interface
            && actual_info.interfaces.contains(&target)
        {
            return Ok(true);
        }

        // Walk the base chain.
        let mut current = actual_info.base;
        let mut depth = 0;
        while let Some(base) = current {
            if base == target {
                return Ok(true);
            }
            let base_info = self.type_info(base)?;
            if base_info.interfaces.contains(&target) {
                return Ok(true);
            }
            current = base_info.base;
            depth += 1;
            if depth > 128 {
                break;
            }
        }
        // An enum is assignable to its underlying scalar and to `System.Enum`.
        if actual_info.kind == TypeKind::Enum
            && matches!(
                target_name.as_str(),
                "System.Enum" | "System.ValueType" | "System.IComparable" | "System.IFormattable"
            )
        {
            return Ok(true);
        }
        Ok(false)
    }

    /// Whether a named type is assignable to a named type.
    pub(crate) fn type_is_assignable(&mut self, actual: &str, target: &str) -> bool {
        if actual == target {
            return true;
        }
        let actual_id = self.types.id_for_name(actual);
        let target_id = self.types.id_for_name(target);
        self.is_assignable(actual_id, target_id).unwrap_or(false)
    }

    // ── dispatch ─────────────────────────────────────────────────────────────

    /// The canonical key of a `MethodDef` under a given instantiation.
    pub(crate) fn method_key_of(&mut self, handle: MethodHandle) -> ClrResult<String> {
        let (name, signature) = {
            let metadata = self.metadata(handle.module)?;
            let definition = metadata.method_def(handle.row)?;
            let signature = MethodSignature::parse(definition.signature, &metadata)?;
            (definition.name.clone(), signature)
        };
        Ok(method_key(&name, &signature))
    }

    /// The virtual-table entry a `callvirt` should reach, starting from the
    /// object's runtime type.
    pub(crate) fn virtual_target(
        &mut self,
        runtime: TypeId,
        key: &str,
    ) -> ClrResult<Option<MethodHandle>> {
        let info = self.type_info(runtime)?;
        if let Some(slot) = info.vtable_slots.get(key).copied()
            && let Some(handle) = info.vtable.get(slot)
        {
            return Ok(Some(*handle));
        }
        Ok(None)
    }

    /// The implementation of an interface method on a concrete type.
    pub(crate) fn interface_target(
        &mut self,
        runtime: TypeId,
        interface: TypeId,
        key: &str,
    ) -> ClrResult<Option<MethodHandle>> {
        let info = self.type_info(runtime)?;
        if let Some(table) = info.iface_methods.get(&interface)
            && let Some(handle) = table.get(key)
        {
            return Ok(Some(*handle));
        }
        // An interface inheriting another: search the type's whole interface set.
        for candidate in &info.interfaces {
            if let Some(table) = info.iface_methods.get(candidate)
                && let Some(handle) = table.get(key)
            {
                return Ok(Some(*handle));
            }
        }
        // Last resort: a public virtual method with the same shape.
        if let Some(slot) = info.vtable_slots.get(key).copied()
            && let Some(handle) = info.vtable.get(slot)
        {
            return Ok(Some(*handle));
        }
        Ok(None)
    }

    /// The runtime type of a heap object.
    pub(crate) fn object_type_id(&mut self, id: crate::heap::GcId) -> ClrResult<TypeId> {
        let object = self.heap.get(id)?;
        Ok(match object {
            ClrObject::String(_) => self.types.id_for(&ClrType::String),
            ClrObject::Array { element, .. } => {
                let element = self.clr_type_of(*element)?;
                self.types.id_for(&ClrType::SzArray(Box::new(element)))
            }
            ClrObject::Instance { type_id, .. }
            | ClrObject::Sequence { type_id, .. }
            | ClrObject::Set { type_id, .. }
            | ClrObject::Map { type_id, .. } => *type_id,
            ClrObject::Boxed { type_id, .. } => *type_id,
            ClrObject::Delegate(delegate) => delegate.type_id,
            ClrObject::StringBuilder(_) => self.types.id_for_name("System.Text.StringBuilder"),
            ClrObject::Buffer { .. } => self.types.id_for_name("System.IO.MemoryStream"),
            ClrObject::TypeObject(_) => self.types.id_for_name("System.Type"),
            ClrObject::TextWriter { .. } => self.types.id_for_name("System.IO.StreamWriter"),
            ClrObject::TextReader { .. } => self.types.id_for_name("System.IO.StreamReader"),
        })
    }

    /// The type an object reports for `GetType`/`isinst`, as a name.
    pub(crate) fn object_type_name(&mut self, id: crate::heap::GcId) -> ClrResult<String> {
        let type_id = self.object_type_id(id)?;
        Ok(self
            .types
            .name_of(type_id)
            .map_or_else(|| "System.Object".to_owned(), str::to_owned))
    }
}

impl TypeInfo {
    /// Record the element type of an array identity.
    fn element_of(&mut self, clr: &ClrType) {
        if let ClrType::SzArray(element) | ClrType::Array { element, .. } = clr {
            // Stored as the raw `ClrType`; `element_type` re-interns it.
            self.element = Some((**element).clone());
        }
    }

    /// The element type of an array identity, as a `ClrType`.
    pub(crate) fn element_type(&self) -> Option<ClrType> {
        if self.kind != TypeKind::Array {
            return None;
        }
        self.element.clone()
    }
}

/// Round `value` up to a multiple of `alignment`.
fn align_up(value: usize, alignment: usize) -> usize {
    if alignment <= 1 {
        return value;
    }
    let remainder = value % alignment;
    if remainder == 0 {
        value
    } else {
        value.saturating_add(alignment - remainder)
    }
}

/// `System.Int32[]` → `ClrType::SzArray(I4)` for an assignability check.
fn array_element_of_name(name: &str) -> Option<ClrType> {
    let element = name.strip_suffix("[]")?;
    if element.is_empty() {
        return None;
    }
    Some(builtin_clr_type(element).unwrap_or_else(|| ClrType::Class(element.to_owned())))
}
