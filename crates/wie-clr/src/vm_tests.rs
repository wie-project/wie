//! End-to-end VM tests over a synthetic assembly built by `crate::testing`.

#![allow(clippy::expect_used, clippy::indexing_slicing)]

use crate::types::ClrValue;
use crate::vm::{ClrVm, HostBridge, MethodHandle, ModuleHandle, NullHost};

use crate::error::{ClrError, ClrResult};
use crate::heap::ClrObject;
use crate::testing::{
    Clause, ImageBuilder, Ref, fat_body, sig_i4_i4_i4_static, sig_i4_i4_static, sig_i4_static,
    sig_locals_i4, sig_void_static, sig_void_string_static, tiny_body,
};

/// A host that records what the guest asked of it.
#[derive(Debug, Default)]
struct TestHost {
    console: String,
    calls: Vec<(String, String)>,
    assembly: Option<Vec<u8>>,
}

impl HostBridge for TestHost {
    fn invoke_pinvoke(&mut self, dll: &str, func: &str, _args: &[ClrValue]) -> ClrResult<ClrValue> {
        self.calls.push((dll.to_owned(), func.to_owned()));
        Ok(ClrValue::I4(0x1234))
    }

    fn write_console(&mut self, text: &str) {
        self.console.push_str(text);
    }

    fn load_assembly(&mut self, name: &str) -> Option<Vec<u8>> {
        if name == "test.exe" {
            self.assembly.clone()
        } else {
            None
        }
    }
}

struct Fixture {
    vm: ClrVm<TestHost>,
    module: ModuleHandle,
}

/// Build `test.exe`: one `TypeDef` (`Test.Program`) with a field, an IL
/// constructor, arithmetic, a loop, a P/Invoke, a console call, a
/// try/finally, a try/catch, an allocation and an uncaught throw.
fn build() -> Vec<u8> {
    // The member and signature rows are created before the bodies that
    // reference them only in the token sense, so the row numbers are fixed
    // here and asserted below.
    let add_body = tiny_body(&[0x02, 0x03, 0x58, 0x2A]); // ldarg.0; ldarg.1; add; ret

    // sum = 0; for (i = 1; i <= n; i++) sum += i; return sum;
    //   0 ldc.i4.0        4 br.s  -> 14
    //   1 stloc.0         6 ldloc.0 / ldloc.1 / add / stloc.0
    //   2 ldc.i4.1       10 ldloc.1 / ldc.i4.1 / add / stloc.1
    //   3 stloc.1        14 ldloc.1 / ldarg.0 / ble.s -> 6
    //                    18 ldloc.0 / ret
    let sum_body = fat_body(
        &[
            0x16, 0x0A, 0x17, 0x0B, 0x2B, 0x08, 0x06, 0x07, 0x58, 0x0A, 0x07, 0x17, 0x58, 0x0B,
            0x07, 0x02, 0x31, 0xF4, 0x06, 0x2A,
        ],
        4,
        0x1100_0001,
        &[],
    );

    // System.Console::WriteLine(string)
    let say_body = tiny_body(&[0x02, 0x28, 0x01, 0x00, 0x00, 0x0A, 0x2A]);

    // try { local1 = 5; leave end; } finally { local1 = 9; } return local1;
    let finally_body = fat_body(
        &[
            0x1F, 0x05, 0x0B, 0xDE, 0x04, 0x1F, 0x09, 0x0B, 0xDC, 0x07, 0x2A,
        ],
        4,
        0x1100_0001,
        &[Clause {
            flags: 2,
            try_offset: 0,
            try_length: 5,
            handler_offset: 5,
            handler_length: 4,
            extra: 0,
        }],
    );

    // if (flag == 0) throw new Exception("boom"); return 7; catch -> 42
    //   0 ldarg.0        8 ldstr "boom"      19 ldc.i4.s 42
    //   1 brfalse.s +5  13 newobj Exception  21 stloc.0
    //   3 ldc.i4.s 7    18 throw             22 leave.s -> 24
    //   5 stloc.0       24 ldloc.0
    //   6 leave.s +16   25 ret
    let try_catch_body = fat_body(
        &[
            0x02, 0x2C, 0x05, 0x1F, 0x07, 0x0A, 0xDE, 0x10, 0x72, 0x01, 0x00, 0x00, 0x70, 0x73,
            0x02, 0x00, 0x00, 0x0A, 0x7A, 0x1F, 0x2A, 0x0A, 0xDE, 0x00, 0x06, 0x2A,
        ],
        4,
        0x1100_0002,
        &[Clause {
            flags: 0,
            try_offset: 0,
            try_length: 19,
            handler_offset: 19,
            handler_length: 5,
            extra: (3 << 2) | 1, // TypeRef row 3 = System.Exception
        }],
    );

    // newobj Test.Program::.ctor(); ret
    let new_program_body = tiny_body(&[0x73, 0x03, 0x00, 0x00, 0x0A, 0x2A]);
    let ctor_body = tiny_body(&[0x2A]);
    // throw new Exception("boom") with no handler.
    let boom_body = tiny_body(&[
        0x72, 0x01, 0x00, 0x00, 0x70, 0x73, 0x02, 0x00, 0x00, 0x0A, 0x7A,
    ]);

    let mut builder = ImageBuilder::new();
    let bodies: Vec<usize> = [
        add_body,
        sum_body,
        say_body,
        finally_body,
        try_catch_body,
        new_program_body,
        ctor_body,
        boom_body,
    ]
    .into_iter()
    .map(|body| builder.add_body(body))
    .collect();

    let md = &mut builder.metadata;
    md.module("test.exe");
    md.assembly("test");
    let mscorlib = md.assembly_ref("mscorlib");
    let object = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Object");
    let console = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Console");
    let exception = md.type_ref(Ref::AssemblyRef(mscorlib), "System", "Exception");
    md.type_def(0, "", "<Module>", Ref::Null, 1, 1);
    let program = md.type_def(0x0001_0001, "Test", "Program", Ref::TypeRef(object), 1, 1);
    assert_eq!(program, 2, "Test.Program is TypeDef row 2");

    md.field(0x0001, "counter", &[0x06, 0x08]);

    // Row 1 is two int32 locals (Sum and TryFinally), row 2 is one
    // (TryCatch); the bodies were written against those tokens.
    let locals_two = md.stand_alone_sig(&sig_locals_i4(2));
    let locals_one = md.stand_alone_sig(&sig_locals_i4(1));
    assert_eq!((locals_two, locals_one), (1, 2));

    let add = md.method_def(Some(bodies[0]), 0, 0x0016, "Add", &sig_i4_i4_i4_static(), 1);
    let sum = md.method_def(Some(bodies[1]), 0, 0x0016, "Sum", &sig_i4_i4_static(), 1);
    let get_tick_count = md.method_def(None, 0x2000, 0x0016, "GetTickCount", &sig_i4_static(), 1);
    let say = md.method_def(
        Some(bodies[2]),
        0,
        0x0016,
        "Say",
        &sig_void_string_static(),
        1,
    );
    let try_finally = md.method_def(
        Some(bodies[3]),
        0,
        0x0016,
        "TryFinally",
        &sig_i4_static(),
        1,
    );
    let try_catch = md.method_def(
        Some(bodies[4]),
        0,
        0x0016,
        "TryCatch",
        &sig_i4_i4_static(),
        1,
    );
    let new_program = md.method_def(
        Some(bodies[5]),
        0,
        0x0016,
        "NewProgram",
        &[0x00, 0x00, 0x1C],
        1,
    );
    let ctor = md.method_def(Some(bodies[6]), 0, 0x0006, ".ctor", &[0x20, 0x00, 0x01], 1);
    let boom = md.method_def(Some(bodies[7]), 0, 0x0016, "Boom", &sig_void_static(), 1);
    assert_eq!(
        (
            add,
            sum,
            get_tick_count,
            say,
            try_finally,
            try_catch,
            new_program,
            ctor,
            boom
        ),
        (1, 2, 3, 4, 5, 6, 7, 8, 9),
        "method rows are fixed by the call tokens"
    );

    let dll = md.module_ref("kernel32.dll");
    md.impl_map(0x0200, Ref::MethodDef(get_tick_count), "GetTickCount", dll);

    let console_write_line = md.member_ref(
        Ref::TypeRef(console),
        "WriteLine",
        &sig_void_string_static(),
    );
    let exception_ctor = md.member_ref(Ref::TypeRef(exception), ".ctor", &[0x20, 0x01, 0x01, 0x0E]);
    let program_ctor = md.member_ref(Ref::TypeDef(program), ".ctor", &[0x20, 0x00, 0x01]);
    assert_eq!(
        (console_write_line, exception_ctor, program_ctor),
        (1, 2, 3)
    );

    let text = md.user_string("boom");
    // Offset 0 of `#US` is the empty string, so the first entry is at 1.
    assert_eq!(text, 0x7000_0001, "ldstr token for the first user string");

    builder.build()
}

fn fixture() -> Fixture {
    let mut vm = ClrVm::new(TestHost::default());
    let module = vm
        .load_module_bytes("test.exe", build())
        .expect("image loads");
    Fixture { vm, module }
}

#[test]
fn loads_a_managed_assembly() {
    let mut fixture = fixture();
    assert_eq!(fixture.vm.module_count(), 1);
    assert_eq!(fixture.vm.module_name(fixture.module), Some("test.exe"));
    // The fixture's CLR header points at MethodDef row 1.
    assert_eq!(
        fixture.vm.entry_point(fixture.module).expect("entry point"),
        Some(MethodHandle {
            module: fixture.module.0,
            row: 1
        })
    );
}

#[test]
fn executes_arithmetic() {
    let mut fixture = fixture();
    let value = fixture
        .vm
        .invoke(
            fixture.module,
            "Test.Program",
            "Add",
            &[ClrValue::I4(2), ClrValue::I4(40)],
        )
        .expect("invoke");
    assert_eq!(value, ClrValue::I4(42));
    assert_eq!(fixture.vm.frame_depth(), 0, "frames unwind after the call");
}

#[test]
fn executes_a_loop() {
    let mut fixture = fixture();
    let sum = |fixture: &mut Fixture, n: i32| {
        fixture
            .vm
            .invoke(fixture.module, "Test.Program", "Sum", &[ClrValue::I4(n)])
            .expect("invoke")
    };
    assert_eq!(sum(&mut fixture, 0), ClrValue::I4(0));
    assert_eq!(sum(&mut fixture, 1), ClrValue::I4(1));
    assert_eq!(sum(&mut fixture, 10), ClrValue::I4(55));
    assert_eq!(sum(&mut fixture, 100), ClrValue::I4(5050));
}

#[test]
fn dispatches_pinvoke_through_the_host_bridge() {
    let mut fixture = fixture();
    let value = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "GetTickCount", &[])
        .expect("invoke");
    assert_eq!(value, ClrValue::I4(0x1234));
    assert_eq!(
        fixture.vm.host().calls,
        [("kernel32.dll".to_owned(), "GetTickCount".to_owned())]
    );
}

#[test]
fn writes_console_output_through_the_host_bridge() {
    let mut fixture = fixture();
    let text = fixture.vm.allocate_string("hi");
    fixture
        .vm
        .invoke(
            fixture.module,
            "Test.Program",
            "Say",
            &[ClrValue::ObjectRef(text)],
        )
        .expect("invoke");
    assert_eq!(fixture.vm.host().console, "hi\n");
}

#[test]
fn runs_a_finally_on_leave() {
    let mut fixture = fixture();
    let value = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "TryFinally", &[])
        .expect("invoke");
    // The `finally` overwrote local 1 with 9 before the `leave` completed.
    assert_eq!(value, ClrValue::I4(9));
}

#[test]
fn catches_a_thrown_exception() {
    let mut fixture = fixture();
    let no_throw = fixture
        .vm
        .invoke(
            fixture.module,
            "Test.Program",
            "TryCatch",
            &[ClrValue::I4(1)],
        )
        .expect("invoke");
    assert_eq!(no_throw, ClrValue::I4(7), "the try block ran to completion");

    let caught = fixture
        .vm
        .invoke(
            fixture.module,
            "Test.Program",
            "TryCatch",
            &[ClrValue::I4(0)],
        )
        .expect("invoke");
    assert_eq!(caught, ClrValue::I4(42), "the catch handler ran");
}

#[test]
fn reports_an_unhandled_exception() {
    let mut fixture = fixture();
    let error = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "Boom", &[])
        .expect_err("no handler");
    assert!(
        matches!(error, ClrError::UnhandledException(_)),
        "unexpected error: {error}"
    );
    assert!(
        error.to_string().contains("System.Exception: boom"),
        "unexpected message: {error}"
    );
}

#[test]
fn allocates_on_the_managed_heap() {
    let mut fixture = fixture();
    let value = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "NewProgram", &[])
        .expect("invoke");
    let id = value.as_object().expect("an object reference");
    assert_eq!(fixture.vm.heap().live_count(), 1);

    let object = fixture.vm.heap().get(id).expect("instance");
    assert_eq!(object.kind_name(), "Instance");
    let fields = object.fields().expect("fields");
    assert_eq!(fields.len(), 1, "Test.Program declares one field");
    assert_eq!(fields[0], ClrValue::I4(0), "fields start defaulted");
    assert_eq!(
        object
            .type_id()
            .and_then(|type_id| fixture.vm.type_name(type_id)),
        Some("Test.Program")
    );
}

#[test]
fn collects_unreachable_objects() {
    let mut fixture = fixture();
    let value = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "NewProgram", &[])
        .expect("invoke");
    let id = value.as_object().expect("an object reference");
    assert_eq!(fixture.vm.heap().live_count(), 1);

    // Nothing roots the returned object any more: the call returned and its
    // frame is gone.
    let stats = fixture.vm.collect_garbage();
    assert_eq!(stats.freed, 1);
    assert_eq!(stats.live, 0);
    assert!(fixture.vm.heap().get(id).is_err(), "the handle is stale");
}

#[test]
fn keeps_referenced_objects_alive() {
    let mut fixture = fixture();
    let text = fixture.vm.allocate_string("kept");
    let string_type = fixture.vm.type_id_for("System.String");
    let array = fixture.vm.heap_mut().allocate(ClrObject::Array {
        element: string_type,
        items: vec![ClrValue::ObjectRef(text)],
    });
    let stats = fixture.vm.heap_mut().collect(&[ClrValue::ObjectRef(array)]);
    assert_eq!(stats.freed, 0);
    assert_eq!(stats.live, 2);
    assert_eq!(fixture.vm.string_value(text), Some("kept"));
}

#[test]
fn reports_host_failures_from_the_default_bridge() {
    let image = build();
    let mut vm = ClrVm::new(NullHost);
    let module = vm.load_module_bytes("test.exe", image).expect("loads");
    let error = vm
        .invoke(module, "Test.Program", "GetTickCount", &[])
        .expect_err("NullHost refuses P/Invoke");
    assert!(matches!(error, ClrError::Host(_)), "unexpected: {error}");
}

#[test]
fn loads_a_dependent_assembly_through_the_host() {
    let image = build();
    let mut vm = ClrVm::new(TestHost {
        assembly: Some(image),
        ..TestHost::default()
    });

    assert!(
        vm.load_assembly("missing.dll").expect("lookup").is_none(),
        "a host that has no bytes yields no module"
    );
    let module = vm
        .load_assembly("test.exe")
        .expect("load")
        .expect("the host supplied the image");
    assert_eq!(vm.module_count(), 1);
    assert_eq!(vm.module_name(module), Some("test.exe"));
}

#[test]
fn rejects_bad_invocations() {
    let mut fixture = fixture();
    // Wrong arity.
    let error = fixture
        .vm
        .invoke(fixture.module, "Test.Program", "Add", &[ClrValue::I4(1)])
        .expect_err("arity mismatch");
    assert!(matches!(error, ClrError::Type(_)), "unexpected: {error}");

    // Unknown type and method.
    assert!(
        fixture
            .vm
            .invoke(fixture.module, "Test.Nope", "Add", &[])
            .is_err()
    );
    assert!(
        fixture
            .vm
            .invoke(fixture.module, "Test.Program", "Nope", &[])
            .is_err()
    );

    // An image without a CLR header is not an assembly.
    let mut vm = ClrVm::new(NullHost);
    assert!(vm.load_module_bytes("native.dll", vec![0; 64]).is_err());
}
