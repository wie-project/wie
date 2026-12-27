//! Tests for the parts of ECMA-335 that the VM has to model beyond a plain
//! instruction interpreter: vtables and interfaces, reified generics, static
//! fields with their `.cctor` and `FieldRVA` data, value types and by-ref
//! arguments, the block and typed-reference opcodes, tail calls, multi-assembly
//! binding, and the exception paths a guest can observe.
//!
//! Every test builds the smallest assembly that exercises one of those, so a
//! failure names the feature rather than a fixture.

#![allow(clippy::expect_used, clippy::indexing_slicing)]

use crate::error::{ClrError, ClrResult};
use crate::opcodes::Opcode;
use crate::testing::{Clause, Code, ImageBuilder, Ref, fat_body, tiny_body};
use crate::types::ClrValue;
use crate::vm::{ClrVm, HostBridge, ModuleHandle, NullHost};

// ── tokens ───────────────────────────────────────────────────────────────────

const fn field_token(row: u32) -> u32 {
    0x0400_0000 | row
}

const fn method_token(row: u32) -> u32 {
    0x0600_0000 | row
}

const fn member_ref_token(row: u32) -> u32 {
    0x0A00_0000 | row
}

// ── signatures ───────────────────────────────────────────────────────────────

/// `static <ret> M()`.
fn sig_static(ret: u8) -> Vec<u8> {
    vec![0x00, 0x00, ret]
}

/// `instance <ret> M()`.
fn sig_instance(ret: u8) -> Vec<u8> {
    vec![0x20, 0x00, ret]
}

/// A compressed `TypeDefOrRef` coded index naming `TypeDef` `row`.
fn coded_type_def(row: u32) -> u8 {
    u8::try_from(row << 2).expect("test rows stay in one byte")
}

// ── harness ──────────────────────────────────────────────────────────────────

/// A host that serves no services and records the console.
#[derive(Debug, Default)]
struct Silent;

impl HostBridge for Silent {
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, _args: &[ClrValue]) -> ClrResult<ClrValue> {
        Err(ClrError::host(format!("{dll}!{func} cannot be resolved")))
    }

    fn write_console(&mut self, _text: &str) {}

    fn load_assembly(&mut self, _name: &str) -> Option<Vec<u8>> {
        None
    }
}

/// A host that hands out one extra assembly by name.
#[derive(Debug)]
struct LibraryHost {
    name: String,
    bytes: Vec<u8>,
}

impl HostBridge for LibraryHost {
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, _args: &[ClrValue]) -> ClrResult<ClrValue> {
        Err(ClrError::host(format!("{dll}!{func} cannot be resolved")))
    }

    fn write_console(&mut self, _text: &str) {}

    fn load_assembly(&mut self, name: &str) -> Option<Vec<u8>> {
        (name == self.name).then(|| self.bytes.clone())
    }
}

/// A loaded image plus its VM.
struct Harness<H: HostBridge> {
    vm: ClrVm<H>,
    module: ModuleHandle,
}

impl<H: HostBridge> Harness<H> {
    fn load(vm: ClrVm<H>, image: Vec<u8>) -> Self {
        let mut vm = vm;
        let module = vm
            .load_module_bytes("test.exe", image)
            .expect("image loads");
        Self { vm, module }
    }

    fn call(&mut self, type_name: &str, method: &str, args: &[ClrValue]) -> ClrValue {
        self.try_call(type_name, method, args).expect("invoke")
    }

    fn try_call(
        &mut self,
        type_name: &str,
        method: &str,
        args: &[ClrValue],
    ) -> ClrResult<ClrValue> {
        self.vm.invoke(self.module, type_name, method, args)
    }

    fn type_id(&mut self, name: &str) -> crate::types::TypeId {
        self.vm.type_id_for(name)
    }
}

fn harness(image: Vec<u8>) -> Harness<Silent> {
    Harness::load(ClrVm::new(Silent), image)
}

// ── static fields, `.cctor`, `FieldRVA` ──────────────────────────────────────

/// `Test.Counter` owns a static field a `.cctor` sets to 100; `Bump` adds one.
/// `Test.Table` owns a static field seeded from `FieldRVA` bytes.
fn build_statics() -> Vec<u8> {
    let mut cctor = Code::new();
    cctor
        .ldc_i4(100)
        .op(Opcode::STFLD_80)
        .token(field_token(1))
        .op(Opcode::RET);
    let cctor = tiny_body(&cctor.finish());

    let mut bump = Code::new();
    bump.op(Opcode::LDSFLD)
        .token(field_token(1))
        .ldc_i4(1)
        .op(Opcode::ADD)
        .op(Opcode::STFLD_80)
        .token(field_token(1))
        .op(Opcode::LDSFLD)
        .token(field_token(1))
        .op(Opcode::RET);
    let bump = tiny_body(&bump.finish());

    let mut seed = Code::new();
    seed.op(Opcode::LDSFLD)
        .token(field_token(2))
        .op(Opcode::RET);
    let seed = tiny_body(&seed.finish());

    let mut builder = ImageBuilder::new();
    let data = builder.add_data(vec![0x2A, 0x00, 0x00, 0x00]);
    let cctor = builder.add_body(cctor);
    let bump = builder.add_body(bump);
    let seed = builder.add_body(seed);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let counter = md.type_def(0x0001_0001, "Test", "Counter", Ref::TypeRef(object), 1, 1);
    let table = md.type_def(0x0001_0001, "Test", "Table", Ref::TypeRef(object), 2, 3);
    assert_eq!((counter, table), (2, 3));

    let value = md.field(0x0016, "Value", &[0x06, 0x08]);
    let seeded = md.field(0x0016, "Seed", &[0x06, 0x08]);
    assert_eq!((value, seeded), (1, 2));
    md.field_rva(seeded, data);

    let set = md.method_def(Some(cctor), 0, 0x0010, ".cctor", &sig_static(0x01), 1);
    let add = md.method_def(Some(bump), 0, 0x0016, "Bump", &sig_static(0x08), 1);
    let read = md.method_def(Some(seed), 0, 0x0016, "Seed", &sig_static(0x08), 1);
    assert_eq!((set, add, read), (1, 2, 3));

    builder.build()
}

#[test]
fn runs_the_static_constructor_once_before_the_first_access() {
    let mut fixture = harness(build_statics());
    assert_eq!(
        fixture.call("Test.Counter", "Bump", &[]),
        ClrValue::I4(101),
        "the .cctor seeds 100 and Bump adds one"
    );
    assert_eq!(
        fixture.call("Test.Counter", "Bump", &[]),
        ClrValue::I4(102),
        "a second access must not re-run the .cctor"
    );
    assert_eq!(fixture.vm.frame_depth(), 0, "frames unwind after the call");
}

#[test]
fn seeds_a_static_field_from_field_rva_data() {
    let mut fixture = harness(build_statics());
    assert_eq!(fixture.call("Test.Table", "Seed", &[]), ClrValue::I4(42));
    assert_eq!(
        fixture.call("Test.Table", "Seed", &[]),
        ClrValue::I4(42),
        "the seed data does not drift between reads"
    );
}

// ── vtables ──────────────────────────────────────────────────────────────────

/// `Test.Animal.Speak` is virtual and returns 1; `Test.Dog` overrides it and
/// returns 2; `Test.Program.Call` dispatches on its argument's runtime type.
fn build_vtable() -> Vec<u8> {
    let mut animal_speak = Code::new();
    animal_speak.ldc_i4(1).op(Opcode::RET);
    let animal_speak = tiny_body(&animal_speak.finish());

    let mut dog_speak = Code::new();
    dog_speak.ldc_i4(2).op(Opcode::RET);
    let dog_speak = tiny_body(&dog_speak.finish());

    let mut call = Code::new();
    call.op(Opcode::LDARG_0)
        .op(Opcode::CALLVIRT)
        .token(member_ref_token(1))
        .op(Opcode::RET);
    let call = tiny_body(&call.finish());

    let mut builder = ImageBuilder::new();
    let animal_speak = builder.add_body(animal_speak);
    let dog_speak = builder.add_body(dog_speak);
    let call = builder.add_body(call);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let animal = md.type_def(0x0001_0001, "Test", "Animal", Ref::TypeRef(object), 1, 1);
    let dog = md.type_def(0x0001_0001, "Test", "Dog", Ref::TypeDef(animal), 1, 2);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 3);
    assert_eq!((animal, dog, program), (2, 3, 4));

    // virtual + newslot on the base, virtual (override) on the derived type.
    md.method_def(
        Some(animal_speak),
        0,
        0x0146,
        "Speak",
        &sig_instance(0x08),
        1,
    );
    md.method_def(Some(dog_speak), 0, 0x0046, "Speak", &sig_instance(0x08), 1);
    md.method_def(
        Some(call),
        0,
        0x0016,
        "Call",
        &[0x00, 0x01, 0x08, 0x12, coded_type_def(animal)],
        1,
    );

    let speak = md.member_ref(Ref::TypeDef(animal), "Speak", &sig_instance(0x08));
    assert_eq!(speak, 1);

    builder.build()
}

#[test]
fn callvirt_dispatches_to_the_override() {
    let mut fixture = harness(build_vtable());
    let dog = fixture.type_id("Test.Dog");
    let instance = fixture
        .vm
        .heap_mut()
        .allocate(crate::heap::ClrObject::Instance {
            type_id: dog,
            fields: Vec::new(),
        });
    assert_eq!(
        fixture.call("Test.Program", "Call", &[ClrValue::ObjectRef(instance)]),
        ClrValue::I4(2),
        "Dog.Speak wins over Animal.Speak"
    );
}

#[test]
fn callvirt_falls_back_to_the_base_implementation() {
    let mut fixture = harness(build_vtable());
    let animal = fixture.type_id("Test.Animal");
    let instance = fixture
        .vm
        .heap_mut()
        .allocate(crate::heap::ClrObject::Instance {
            type_id: animal,
            fields: Vec::new(),
        });
    assert_eq!(
        fixture.call("Test.Program", "Call", &[ClrValue::ObjectRef(instance)]),
        ClrValue::I4(1)
    );
}

// ── interfaces ───────────────────────────────────────────────────────────────

/// `Test.IShape.Area` is abstract; `Test.Square` implements it and returns 9.
fn build_interface() -> Vec<u8> {
    let mut area = Code::new();
    area.ldc_i4(9).op(Opcode::RET);
    let area = tiny_body(&area.finish());

    let mut measure = Code::new();
    measure
        .op(Opcode::LDARG_0)
        .op(Opcode::CALLVIRT)
        .token(member_ref_token(1))
        .op(Opcode::RET);
    let measure = tiny_body(&measure.finish());

    let mut builder = ImageBuilder::new();
    let area = builder.add_body(area);
    let measure = builder.add_body(measure);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    // 0x0000_0021 = public | interface.
    let shape = md.type_def(0x0000_0021, "Test", "IShape", Ref::TypeRef(object), 1, 1);
    let square = md.type_def(0x0001_0001, "Test", "Square", Ref::TypeRef(object), 1, 2);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 3);
    assert_eq!((shape, square, program), (2, 3, 4));

    md.interface_impl(square, Ref::TypeDef(shape));

    // An abstract interface method has no body: rva 0.
    md.method_def(None, 0, 0x0446, "Area", &sig_instance(0x08), 1);
    md.method_def(Some(area), 0, 0x0146, "Area", &sig_instance(0x08), 1);
    md.method_def(
        Some(measure),
        0,
        0x0016,
        "Measure",
        &[0x00, 0x01, 0x08, 0x12, coded_type_def(shape)],
        1,
    );

    md.member_ref(Ref::TypeDef(shape), "Area", &sig_instance(0x08));
    builder.build()
}

#[test]
fn an_interface_call_reaches_the_implementing_method() {
    let mut fixture = harness(build_interface());
    let square = fixture.type_id("Test.Square");
    let instance = fixture
        .vm
        .heap_mut()
        .allocate(crate::heap::ClrObject::Instance {
            type_id: square,
            fields: Vec::new(),
        });
    assert_eq!(
        fixture.call("Test.Program", "Measure", &[ClrValue::ObjectRef(instance)]),
        ClrValue::I4(9)
    );
}

/// `Test.Pair` implements `Test.IPair.Get` explicitly through a `MethodImpl` row
/// while also exposing a public `Get` of its own: an interface call must reach
/// the explicit implementation, and a direct call must reach the public one.
fn build_explicit_override() -> Vec<u8> {
    let mut public_get = Code::new();
    public_get.ldc_i4(1).op(Opcode::RET);
    let public_get = tiny_body(&public_get.finish());

    let mut explicit_get = Code::new();
    explicit_get.ldc_i4(2).op(Opcode::RET);
    let explicit_get = tiny_body(&explicit_get.finish());

    // callvirt IPair.Get
    let mut ask = Code::new();
    ask.op(Opcode::LDARG_0)
        .op(Opcode::CALLVIRT)
        .token(member_ref_token(1))
        .op(Opcode::RET);
    let ask = tiny_body(&ask.finish());

    // call Pair.Get (non-virtual, resolved to its own row)
    let mut direct = Code::new();
    direct
        .op(Opcode::LDARG_0)
        .op(Opcode::CALL)
        .token(method_token(2))
        .op(Opcode::RET);
    let direct = tiny_body(&direct.finish());

    let mut builder = ImageBuilder::new();
    let public_get = builder.add_body(public_get);
    let explicit_get = builder.add_body(explicit_get);
    let ask = builder.add_body(ask);
    let direct = builder.add_body(direct);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let pair_iface = md.type_def(0x0000_0021, "Test", "IPair", Ref::TypeRef(object), 1, 1);
    let pair = md.type_def(0x0001_0001, "Test", "Pair", Ref::TypeRef(object), 1, 2);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 4);
    assert_eq!((pair_iface, pair, program), (2, 3, 4));

    md.interface_impl(pair, Ref::TypeDef(pair_iface));
    md.method_def(None, 0, 0x0446, "Get", &sig_instance(0x08), 1);
    md.method_def(Some(public_get), 0, 0x0006, "Get", &sig_instance(0x08), 1);
    md.method_def(
        Some(explicit_get),
        0,
        0x0006,
        "Test.IPair.Get",
        &sig_instance(0x08),
        1,
    );
    md.method_def(
        Some(ask),
        0,
        0x0016,
        "Ask",
        &[0x00, 0x01, 0x08, 0x12, coded_type_def(pair_iface)],
        1,
    );
    md.method_def(
        Some(direct),
        0,
        0x0016,
        "Direct",
        &[0x00, 0x01, 0x08, 0x12, coded_type_def(pair)],
        1,
    );

    let declaration = md.member_ref(Ref::TypeDef(pair_iface), "Get", &sig_instance(0x08));
    assert_eq!(declaration, 1);
    // MethodImpl(Pair, body = Test.IPair.Get, declaration = IPair.Get)
    md.method_impl(pair, Ref::MethodDef(3), Ref::MemberRef(declaration));

    builder.build()
}

#[test]
fn a_method_impl_routes_the_interface_call_to_the_explicit_body() {
    let mut fixture = harness(build_explicit_override());
    let pair = fixture.type_id("Test.Pair");
    let instance = fixture
        .vm
        .heap_mut()
        .allocate(crate::heap::ClrObject::Instance {
            type_id: pair,
            fields: Vec::new(),
        });
    assert_eq!(
        fixture.call("Test.Program", "Ask", &[ClrValue::ObjectRef(instance)]),
        ClrValue::I4(2),
        "IPair.Get is the explicit implementation"
    );
    assert_eq!(
        fixture.call("Test.Program", "Direct", &[ClrValue::ObjectRef(instance)]),
        ClrValue::I4(1),
        "a direct call still reaches the public method"
    );
}

#[test]
fn a_plain_object_is_not_assignable_to_an_interface() {
    let mut fixture = harness(build_interface());
    let object = fixture.type_id("System.Object");
    let instance = fixture
        .vm
        .heap_mut()
        .allocate(crate::heap::ClrObject::Instance {
            type_id: object,
            fields: Vec::new(),
        });
    let error = fixture
        .try_call("Test.Program", "Measure", &[ClrValue::ObjectRef(instance)])
        .expect_err("a plain object does not implement IShape");
    assert!(
        matches!(error, ClrError::Host(_) | ClrError::NotFound(_)),
        "unexpected error: {error:?}"
    );
}

// ── reified generics ─────────────────────────────────────────────────────────

/// `Test.Slot<T>` holds one static cell of `!0`, so `Slot<int>` and `Slot<string>`
/// must not share storage. `Test.Program` fills and reads both.
fn build_generic_statics() -> Vec<u8> {
    let mut put = Code::new();
    put.op(Opcode::LDARG_0)
        .op(Opcode::STFLD_80)
        .token(field_token(1))
        .op(Opcode::RET);
    let put = tiny_body(&put.finish());

    let mut take = Code::new();
    take.op(Opcode::LDSFLD)
        .token(field_token(1))
        .op(Opcode::RET);
    let take = tiny_body(&take.finish());

    // ldc.i4.s 42; call Put<int>; call Take<int>; ret
    let mut put_int = Code::new();
    put_int
        .ldc_i4(42)
        .op(Opcode::CALL)
        .token(0x2B00_0001)
        .op(Opcode::CALL)
        .token(0x2B00_0002)
        .op(Opcode::RET);
    let put_int = tiny_body(&put_int.finish());

    // ldstr "hi"; call Put<string>; call Take<string>; ret
    let mut put_string = Code::new();
    put_string
        .op(Opcode::LDSTR)
        .token(0x7000_0001)
        .op(Opcode::CALL)
        .token(0x2B00_0003)
        .op(Opcode::CALL)
        .token(0x2B00_0004)
        .op(Opcode::RET);
    let put_string = tiny_body(&put_string.finish());

    let mut builder = ImageBuilder::new();
    let put = builder.add_body(put);
    let take = builder.add_body(take);
    let put_int = builder.add_body(put_int);
    let put_string = builder.add_body(put_string);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let slot = md.type_def(0x0001_0001, "Test", "Slot`1", Ref::TypeRef(object), 1, 1);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 2, 3);
    assert_eq!((slot, program), (2, 3));

    md.generic_param(Ref::TypeDef(slot), 0, 0, "T");
    // A static field of type `!0`.
    md.field(0x0016, "Cell", &[0x06, 0x13, 0x00]);

    // static void Put(!0) / static !0 Take()
    md.method_def(
        Some(put),
        0,
        0x0016,
        "Put",
        &[0x00, 0x01, 0x01, 0x13, 0x00],
        1,
    );
    md.method_def(Some(take), 0, 0x0016, "Take", &[0x00, 0x00, 0x13, 0x00], 1);
    md.method_def(Some(put_int), 0, 0x0016, "PutInt", &sig_static(0x08), 1);
    md.method_def(
        Some(put_string),
        0,
        0x0016,
        "PutString",
        &sig_static(0x0E),
        1,
    );

    // Slot<!0> is a value type, so the generic instantiation names it with
    // ELEMENT_TYPE_VALUETYPE.
    let int_instance = md.type_spec(&[0x15, 0x11, coded_type_def(slot), 0x01, 0x08]);
    let string_instance = md.type_spec(&[0x15, 0x11, coded_type_def(slot), 0x01, 0x0E]);
    assert_eq!((int_instance, string_instance), (1, 2));

    let put_int_method = md.member_ref(
        Ref::TypeSpec(int_instance),
        "Put",
        &[0x00, 0x01, 0x01, 0x13, 0x00],
    );
    let take_int_method = md.member_ref(
        Ref::TypeSpec(int_instance),
        "Take",
        &[0x00, 0x00, 0x13, 0x00],
    );
    let put_string_method = md.member_ref(
        Ref::TypeSpec(string_instance),
        "Put",
        &[0x00, 0x01, 0x01, 0x13, 0x00],
    );
    let take_string_method = md.member_ref(
        Ref::TypeSpec(string_instance),
        "Take",
        &[0x00, 0x00, 0x13, 0x00],
    );
    assert_eq!(
        (
            put_int_method,
            take_int_method,
            put_string_method,
            take_string_method
        ),
        (1, 2, 3, 4)
    );

    let hi = md.user_string("hi");
    assert_eq!(hi, 0x7000_0001, "the first #US entry sits at offset 1");
    md.method_spec(Ref::MemberRef(put_int_method), &[0x15, 0x01, 0x08]);
    md.method_spec(Ref::MemberRef(take_int_method), &[0x15, 0x01, 0x08]);
    md.method_spec(Ref::MemberRef(put_string_method), &[0x15, 0x01, 0x0E]);
    md.method_spec(Ref::MemberRef(take_string_method), &[0x15, 0x01, 0x0E]);

    builder.build()
}

#[test]
fn generic_statics_are_reified_per_instantiation() {
    let mut fixture = harness(build_generic_statics());
    assert_eq!(
        fixture.call("Test.Program", "PutInt", &[]),
        ClrValue::I4(42)
    );
    let text = fixture.call("Test.Program", "PutString", &[]);
    let ClrValue::ObjectRef(id) = text else {
        panic!("PutString must return a string reference, got {text:?}");
    };
    assert_eq!(fixture.vm.string_value(id), Some("hi"));
    assert_eq!(
        fixture.call("Test.Program", "PutInt", &[]),
        ClrValue::I4(42),
        "writing Slot<string> must not touch Slot<int>"
    );
}

/// `Test.Program.Identity<T>(T)` returns its argument; `Use` calls it through a
/// `MethodSpec` with `int32`, which reifies the `!!0` in its signature.
fn build_generic_method() -> Vec<u8> {
    let mut identity = Code::new();
    identity.op(Opcode::LDARG_0).op(Opcode::RET);
    let identity = tiny_body(&identity.finish());

    let mut use_it = Code::new();
    use_it
        .ldc_i4(5)
        .op(Opcode::CALL)
        .token(0x2B00_0001)
        .op(Opcode::RET);
    let use_it = tiny_body(&use_it.finish());

    let mut builder = ImageBuilder::new();
    let identity = builder.add_body(identity);
    let use_it = builder.add_body(use_it);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);

    // static !!0 Identity<!!0>(!!0)
    md.method_def(
        Some(identity),
        0,
        0x0016,
        "Identity",
        &[0x00, 0x01, 0x1E, 0x00, 0x1E, 0x00],
        1,
    );
    md.generic_param(Ref::MethodDef(1), 0, 0, "T");
    md.method_def(Some(use_it), 0, 0x0016, "Use", &sig_static(0x08), 1);
    md.method_spec(Ref::MethodDef(1), &[0x15, 0x01, 0x08]);

    builder.build()
}

#[test]
fn a_method_spec_reifies_its_type_argument() {
    let mut fixture = harness(build_generic_method());
    assert_eq!(fixture.call("Test.Program", "Use", &[]), ClrValue::I4(5));
}

// ── value types, by-ref ──────────────────────────────────────────────────────

/// `Test.Point` is a two-field struct with an instance `Sum`; `Test.Program`
/// builds one through its address, the way the CLI expects structs to be
/// initialised. `Set` takes an `int32&` and writes through it.
fn build_value_types() -> Vec<u8> {
    let mut sum = Code::new();
    sum.op(Opcode::LDARG_0)
        .op(Opcode::LDFLD)
        .token(field_token(1))
        .op(Opcode::LDARG_0)
        .op(Opcode::LDFLD)
        .token(field_token(2))
        .op(Opcode::ADD)
        .op(Opcode::RET);
    let sum = tiny_body(&sum.finish());

    // Point p; initobj; p.X = 3; p.Y = 4; return p.Sum();
    let mut make = Code::new();
    make.op(Opcode::LDLOCA_S)
        .i1(0)
        .op(Opcode::INITOBJ)
        .token(0x0200_0002)
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .ldc_i4(3)
        .op(Opcode::STFLD)
        .token(field_token(1))
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .ldc_i4(4)
        .op(Opcode::STFLD)
        .token(field_token(2))
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .op(Opcode::CALL)
        .token(method_token(1))
        .op(Opcode::RET);
    let make = fat_body(&make.finish(), 4, 0x1100_0001, &[]);

    let mut set = Code::new();
    set.op(Opcode::LDARG_0)
        .ldc_i4(9)
        .op(Opcode::STIND_I4)
        .op(Opcode::RET);
    let set = tiny_body(&set.finish());

    let mut setter = Code::new();
    setter
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .op(Opcode::CALL)
        .token(method_token(3))
        .op(Opcode::LDLOC_0)
        .op(Opcode::RET);
    let setter = fat_body(&setter.finish(), 2, 0x1100_0002, &[]);

    let mut builder = ImageBuilder::new();
    let sum = builder.add_body(sum);
    let make = builder.add_body(make);
    let set = builder.add_body(set);
    let setter = builder.add_body(setter);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    let value_type = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "ValueType");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let point = md.type_def(0x0001_0001, "Test", "Point", Ref::TypeRef(value_type), 1, 1);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 3, 2);
    assert_eq!((point, program), (2, 3));

    md.field(0x0006, "X", &[0x06, 0x08]);
    md.field(0x0006, "Y", &[0x06, 0x08]);

    // Locals row 1: one Test.Point. Locals row 2: one int32.
    md.stand_alone_sig(&[0x07, 0x01, 0x11, coded_type_def(point)]);
    md.stand_alone_sig(&[0x07, 0x01, 0x08]);

    md.method_def(Some(sum), 0, 0x0006, "Sum", &sig_instance(0x08), 1);
    md.method_def(Some(make), 0, 0x0016, "Make", &sig_static(0x08), 1);
    // static void Set(int32&)
    md.method_def(
        Some(set),
        0,
        0x0016,
        "Set",
        &[0x00, 0x01, 0x01, 0x10, 0x08],
        1,
    );
    md.method_def(Some(setter), 0, 0x0016, "Setter", &sig_static(0x08), 1);

    builder.build()
}

#[test]
fn a_struct_round_trips_through_its_address() {
    let mut fixture = harness(build_value_types());
    assert_eq!(fixture.call("Test.Program", "Make", &[]), ClrValue::I4(7));
}

#[test]
fn a_by_ref_argument_aliases_the_callers_local() {
    let mut fixture = harness(build_value_types());
    assert_eq!(fixture.call("Test.Program", "Setter", &[]), ClrValue::I4(9));
}

// ── tail calls ───────────────────────────────────────────────────────────────

/// `Count(n)` recurses through `tail.` so 5000 levels use one frame.
fn build_tail_call() -> Vec<u8> {
    let mut count = Code::new();
    count
        .op(Opcode::LDARG_0)
        .op(Opcode::BRTRUE_S)
        .i1(2)
        .ldc_i4(0)
        .op(Opcode::RET)
        .op(Opcode::LDARG_0)
        .ldc_i4(1)
        .op(Opcode::SUB)
        .op(Opcode::TAIL)
        .op(Opcode::CALL)
        .token(method_token(1))
        .op(Opcode::RET);
    let count = tiny_body(&count.finish());

    let mut builder = ImageBuilder::new();
    let count = builder.add_body(count);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);
    md.method_def(
        Some(count),
        0,
        0x0016,
        "Count",
        &[0x00, 0x01, 0x08, 0x08],
        1,
    );
    builder.build()
}

#[test]
fn a_tail_call_reuses_the_frame() {
    let mut fixture = harness(build_tail_call());
    assert_eq!(
        fixture.call("Test.Program", "Count", &[ClrValue::I4(5000)]),
        ClrValue::I4(0),
        "a non-tail recursion of this depth would exceed the frame limit"
    );
    assert_eq!(fixture.vm.frame_depth(), 0);
}

// ── jmp ──────────────────────────────────────────────────────────────────────

/// `Source(n)` adds one and `jmp`s to `Target`, which multiplies by ten.
fn build_jmp() -> Vec<u8> {
    let mut target = Code::new();
    target
        .op(Opcode::LDARG_0)
        .ldc_i4(10)
        .op(Opcode::MUL)
        .op(Opcode::RET);
    let target = tiny_body(&target.finish());

    let mut source = Code::new();
    source
        .op(Opcode::LDARG_0)
        .ldc_i4(1)
        .op(Opcode::ADD)
        .op(Opcode::JMP)
        .token(method_token(1));
    let source = tiny_body(&source.finish());

    let mut builder = ImageBuilder::new();
    let target = builder.add_body(target);
    let source = builder.add_body(source);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);
    md.method_def(
        Some(target),
        0,
        0x0016,
        "Target",
        &[0x00, 0x01, 0x08, 0x08],
        1,
    );
    md.method_def(
        Some(source),
        0,
        0x0016,
        "Source",
        &[0x00, 0x01, 0x08, 0x08],
        1,
    );
    builder.build()
}

#[test]
fn jmp_transfers_to_the_target_method() {
    let mut fixture = harness(build_jmp());
    assert_eq!(
        fixture.call("Test.Program", "Source", &[ClrValue::I4(5)]),
        ClrValue::I4(60),
        "(5 + 1) * 10 through the jmp"
    );
    assert_eq!(fixture.vm.frame_depth(), 0);
}

// ── block operations and typed references ────────────────────────────────────

/// `Copy` moves a scalar through `cpblk`, `Clear` zeroes it with `initblk`,
/// `Alloc` reads a `localloc` buffer, and `Alias` round-trips a typed reference.
fn build_blocks() -> Vec<u8> {
    // { int32 v = 7; cpblk(Slot, &v, 4); return Slot; }
    let mut copy = Code::new();
    copy.op(Opcode::LDLOCA_S)
        .i1(0)
        .ldc_i4(7)
        .op(Opcode::STIND_I4)
        .op(Opcode::LDSFLDA)
        .token(field_token(1))
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .ldc_i4(4)
        .op(Opcode::CPBLK)
        .op(Opcode::LDSFLD)
        .token(field_token(1))
        .op(Opcode::RET);
    let copy = fat_body(&copy.finish(), 4, 0x1100_0001, &[]);

    // { initblk(Slot, 0, 4); return Slot; }
    let mut clear = Code::new();
    clear
        .op(Opcode::LDSFLDA)
        .token(field_token(1))
        .ldc_i4(0)
        .ldc_i4(4)
        .op(Opcode::INITBLK)
        .op(Opcode::LDSFLD)
        .token(field_token(1))
        .op(Opcode::RET);
    let clear = tiny_body(&clear.finish());

    // { return *localloc(8); } — a fresh buffer is zeroed.
    let mut alloc = Code::new();
    alloc
        .ldc_i4(8)
        .op(Opcode::LOCALLOC)
        .op(Opcode::LDIND_I4)
        .op(Opcode::RET);
    let alloc = tiny_body(&alloc.finish());

    // { int32 v = 0; int32& p = refanyval(mkrefany int32 &v); *p = 7; return v; }
    let mut alias = Code::new();
    alias
        .op(Opcode::LDLOCA_S)
        .i1(0)
        .op(Opcode::MKREFANY)
        .token(0x0100_0001)
        .op(Opcode::REFANYVAL)
        .token(0x0100_0001)
        .ldc_i4(7)
        .op(Opcode::STIND_I4)
        .op(Opcode::LDLOC_0)
        .op(Opcode::RET);
    let alias = fat_body(&alias.finish(), 4, 0x1100_0001, &[]);

    let mut builder = ImageBuilder::new();
    let copy = builder.add_body(copy);
    let clear = builder.add_body(clear);
    let alloc = builder.add_body(alloc);
    let alias = builder.add_body(alias);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let int32 = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Int32");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);
    assert_eq!(int32, 1);

    md.field(0x0016, "Slot", &[0x06, 0x08]);
    md.stand_alone_sig(&[0x07, 0x01, 0x08]);

    md.method_def(Some(copy), 0, 0x0016, "Copy", &sig_static(0x08), 1);
    md.method_def(Some(clear), 0, 0x0016, "Clear", &sig_static(0x08), 1);
    md.method_def(Some(alloc), 0, 0x0016, "Alloc", &sig_static(0x08), 1);
    md.method_def(Some(alias), 0, 0x0016, "Alias", &sig_static(0x08), 1);
    builder.build()
}

#[test]
fn cpblk_copies_a_scalar_between_cells() {
    let mut fixture = harness(build_blocks());
    assert_eq!(fixture.call("Test.Program", "Copy", &[]), ClrValue::I4(7));
}

#[test]
fn initblk_zeroes_a_cell() {
    let mut fixture = harness(build_blocks());
    // Copy first, so the zero really is the initblk's doing.
    assert_eq!(fixture.call("Test.Program", "Copy", &[]), ClrValue::I4(7));
    assert_eq!(fixture.call("Test.Program", "Clear", &[]), ClrValue::I4(0));
}

#[test]
fn localloc_returns_a_zeroed_buffer() {
    let mut fixture = harness(build_blocks());
    assert_eq!(fixture.call("Test.Program", "Alloc", &[]), ClrValue::I4(0));
}

#[test]
fn a_typed_reference_round_trips_its_address() {
    let mut fixture = harness(build_blocks());
    assert_eq!(fixture.call("Test.Program", "Alias", &[]), ClrValue::I4(7));
}

// ── exceptions a guest can observe ───────────────────────────────────────────

/// `String.get_Chars` past the end of the string makes the intrinsic raise an
/// `IndexOutOfRangeException`; the guest's catch clause must see it.
fn build_intrinsic_exception() -> Vec<u8> {
    // try { "ab".get_Chars(9); return 0; } catch (IndexOutOfRangeException) { return 1; }
    let mut body = Code::new();
    body.op(Opcode::LDSTR)
        .token(0x7000_0001)
        .ldc_i4(9)
        .op(Opcode::CALLVIRT)
        .token(member_ref_token(1))
        .op(Opcode::POP)
        .ldc_i4(0)
        .op(Opcode::RET);
    let try_length = u16::try_from(body.bytes.len()).expect("try block fits");
    body.ldc_i4(1).op(Opcode::RET);
    let handler_offset = try_length;
    let code = fat_body(
        &body.finish(),
        2,
        0,
        &[Clause {
            flags: 0,
            try_offset: 0,
            try_length: u32::from(try_length),
            handler_offset: u32::from(handler_offset),
            handler_length: 3,
            extra: 0x0100_0002,
        }],
    );

    let mut builder = ImageBuilder::new();
    let body = builder.add_body(code);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let string = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "String");
    let range = md.type_ref(
        Ref::AssemblyRef(mscorlib),
        "System",
        "IndexOutOfRangeException",
    );
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);
    assert_eq!((string, range), (1, 2));

    let ab = md.user_string("ab");
    assert_eq!(ab, 0x7000_0001, "the first #US entry sits at offset 1");
    md.method_def(Some(body), 0, 0x0016, "Read", &sig_static(0x08), 1);
    // instance char String.get_Chars(int32)
    md.member_ref(Ref::TypeRef(string), "get_Chars", &[0x20, 0x01, 0x03, 0x08]);
    builder.build()
}

#[test]
fn an_intrinsic_exception_reaches_the_guest_handler() {
    let mut fixture = harness(build_intrinsic_exception());
    assert_eq!(
        fixture.call("Test.Program", "Read", &[]),
        ClrValue::I4(1),
        "the catch clause ran"
    );
}

/// A `.cctor` that throws must be thrown from the `ldsfld` that triggered it.
fn build_throwing_cctor() -> Vec<u8> {
    let mut cctor = Code::new();
    cctor
        .op(Opcode::LDSTR)
        .token(0x7000_0001)
        .op(Opcode::NEWOBJ)
        .token(member_ref_token(1))
        .op(Opcode::THROW);
    let cctor = tiny_body(&cctor.finish());

    // try { return Boom.Value; } catch (Exception) { return 1; }
    let mut body = Code::new();
    body.op(Opcode::LDSFLD)
        .token(field_token(1))
        .op(Opcode::RET);
    let try_length = u16::try_from(body.bytes.len()).expect("try block fits");
    body.ldc_i4(1).op(Opcode::RET);
    let handler_offset = try_length;
    let code = fat_body(
        &body.finish(),
        2,
        0,
        &[Clause {
            flags: 0,
            try_offset: 0,
            try_length: u32::from(try_length),
            handler_offset: u32::from(handler_offset),
            handler_length: 3,
            extra: 0x0100_0002,
        }],
    );

    let mut builder = ImageBuilder::new();
    let cctor = builder.add_body(cctor);
    let body = builder.add_body(code);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    let exception = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Exception");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let boom = md.type_def(0x0001_0001, "Test", "Boom", Ref::TypeRef(object), 1, 1);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 2, 2);
    assert_eq!((boom, program), (2, 3));

    md.field(0x0016, "Value", &[0x06, 0x08]);
    let bad = md.user_string("bad");
    assert_eq!(bad, 0x7000_0001, "the first #US entry sits at offset 1");
    md.method_def(Some(cctor), 0, 0x0010, ".cctor", &sig_static(0x01), 1);
    md.method_def(Some(body), 0, 0x0016, "Read", &sig_static(0x08), 1);
    // instance void Exception(string)
    md.member_ref(Ref::TypeRef(exception), ".ctor", &[0x20, 0x01, 0x01, 0x0E]);
    builder.build()
}

#[test]
fn a_throwing_static_constructor_is_catchable() {
    let mut fixture = harness(build_throwing_cctor());
    assert_eq!(
        fixture.call("Test.Program", "Read", &[]),
        ClrValue::I4(1),
        "the try/catch around ldsfld caught the .cctor's exception"
    );
    // A failed `.cctor` is not retried: a retry would throw again and return 1,
    // while the recorded default reads back as 0.
    assert_eq!(
        fixture.call("Test.Program", "Read", &[]),
        ClrValue::I4(0),
        "the initializer does not run a second time"
    );
}

// ── multi-assembly loading ───────────────────────────────────────────────────

/// The library assembly: `Lib.Helper.Value` returns 11.
fn build_library() -> Vec<u8> {
    let mut value = Code::new();
    value.ldc_i4(11).op(Opcode::RET);
    let value = tiny_body(&value.finish());

    let mut builder = ImageBuilder::new();
    let value = builder.add_body(value);

    let md = &mut builder.metadata;
    md.module("lib.dll");
    md.assembly("lib");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Lib", "Helper", Ref::Null, 1, 1);
    md.method_def(Some(value), 0, 0x0016, "Value", &sig_static(0x08), 1);
    builder.build()
}

/// The executable calls `Lib.Helper.Value` through an `AssemblyRef`.
fn build_consumer() -> Vec<u8> {
    let mut body = Code::new();
    body.op(Opcode::CALL)
        .token(member_ref_token(1))
        .op(Opcode::RET);
    let body = tiny_body(&body.finish());

    let mut builder = ImageBuilder::new();
    let body = builder.add_body(body);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let lib = md.assembly_ref("lib");
    let helper = md.type_ref(Ref::AssemblyRef(lib), "Lib", "Helper");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    md.type_def(0x0001_0001, "Test", "Program", Ref::Null, 1, 1);
    md.method_def(Some(body), 0, 0x0016, "Call", &sig_static(0x08), 1);
    md.member_ref(Ref::TypeRef(helper), "Value", &sig_static(0x08));
    builder.build()
}

#[test]
fn a_call_crosses_into_another_assembly() {
    let host = LibraryHost {
        name: "lib".to_owned(),
        bytes: build_library(),
    };
    let mut fixture = Harness::load(ClrVm::new(host), build_consumer());
    assert_eq!(fixture.call("Test.Program", "Call", &[]), ClrValue::I4(11));
    assert_eq!(fixture.vm.module_count(), 2, "the host supplied lib.dll");
}

#[test]
fn a_missing_assembly_is_reported_when_the_call_resolves() {
    let mut fixture = Harness::load(ClrVm::new(NullHost), build_consumer());
    let error = fixture
        .try_call("Test.Program", "Call", &[])
        .expect_err("lib is not available");
    assert!(
        matches!(error, ClrError::NotFound(_) | ClrError::Type(_)),
        "unexpected error: {error:?}"
    );
}

// ── delegates ────────────────────────────────────────────────────────────────

/// A delegate type over `static int32 Five()`, created with `ldftn` and run
/// through `callvirt Invoke`.
fn build_delegate() -> Vec<u8> {
    let mut five = Code::new();
    five.ldc_i4(5).op(Opcode::RET);
    let five = tiny_body(&five.finish());

    // { var d = new Fn(Five); return d.Invoke(); }
    let mut run = Code::new();
    run.op(Opcode::LDNULL)
        .op(Opcode::LDFTN)
        .token(method_token(2))
        .op(Opcode::NEWOBJ)
        .token(member_ref_token(1))
        .op(Opcode::CALLVIRT)
        .token(member_ref_token(2))
        .op(Opcode::RET);
    let run = tiny_body(&run.finish());

    let mut builder = ImageBuilder::new();
    let five = builder.add_body(five);
    let run = builder.add_body(run);

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    let multicast = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "MulticastDelegate");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let delegate = md.type_def(0x0001_0001, "Test", "Fn", Ref::TypeRef(multicast), 1, 1);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 2);
    assert_eq!((delegate, program), (2, 3));

    // .ctor has no body: the runtime builds the delegate object itself.
    md.method_def(None, 0, 0x0006, ".ctor", &[0x20, 0x02, 0x01, 0x1C, 0x18], 1);
    md.method_def(Some(five), 0, 0x0016, "Five", &sig_static(0x08), 1);
    md.method_def(Some(run), 0, 0x0016, "Run", &sig_static(0x08), 1);

    md.member_ref(
        Ref::TypeDef(delegate),
        ".ctor",
        &[0x20, 0x02, 0x01, 0x1C, 0x18],
    );
    md.member_ref(Ref::TypeDef(delegate), "Invoke", &sig_instance(0x08));
    builder.build()
}

#[test]
fn a_delegate_created_with_ldftn_invokes_its_target() {
    let mut fixture = harness(build_delegate());
    assert_eq!(fixture.call("Test.Program", "Run", &[]), ClrValue::I4(5));
}
