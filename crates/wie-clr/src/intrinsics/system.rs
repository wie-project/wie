//! `System.Console`, `System.Environment`, and `System.Runtime.InteropServices.Marshal`.

use crate::error::ClrResult;
use crate::heap::ClrObject;
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{bool_at, display, object_at, string_at};

/// `System.Console`.
pub(crate) fn console<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let method = site.method.as_str();
    let value = match method {
        "Write" | "WriteLine" => {
            let mut text = String::new();
            match args.first() {
                Some(ClrValue::ObjectRef(id))
                    if args.len() == 1 && vm.string_value(*id).is_none() =>
                {
                    // `WriteLine(object)` or `WriteLine(char[])`.
                    text.push_str(&display(vm, args.first().unwrap_or(&ClrValue::Null)));
                }
                Some(ClrValue::ObjectRef(id))
                    if args.len() == 2
                        && vm.string_value(*id).is_some()
                        && vm
                            .string_value(*id)
                            .is_some_and(|format| format.contains('{')) =>
                {
                    let format = vm.string_value(*id).unwrap_or_default().to_owned();
                    text.push_str(&super::strings::format_arguments(&format, &args[1..], vm));
                }
                _ => {
                    for argument in args {
                        text.push_str(&display(vm, argument));
                    }
                }
            }
            if method == "WriteLine" {
                text.push('\n');
            }
            vm.host_mut().write_console(&text);
            ClrValue::Null
        }
        "ReadLine" => {
            let text = String::new();
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "Read" => ClrValue::I4(-1),
        "get_Out" | "get_Error" | "get_In" => {
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TextWriter {
                path: String::new(),
                text: String::new(),
            }))
        }
        "get_OutputEncoding" => ClrValue::Null,
        "SetOut" | "SetError" | "Flush" | "Clear" | "Beep" | "ResetColor" => ClrValue::Null,
        "get_BackgroundColor" | "get_ForegroundColor" => ClrValue::I4(0),
        "set_BackgroundColor" | "set_ForegroundColor" | "set_Title" | "set_CursorVisible" => {
            ClrValue::Null
        }
        "get_Title" => ClrValue::ObjectRef(vm.allocate_string("wie")),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Environment`.
pub(crate) fn environment<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "get_NewLine" => ClrValue::ObjectRef(vm.allocate_string("\n")),
        "get_TickCount" | "get_TickCount64" => ClrValue::I8(0),
        "get_ExitCode" => ClrValue::I4(0),
        "set_ExitCode" | "Exit" | "FailFast" => ClrValue::Null,
        "get_ProcessorCount" => ClrValue::I4(1),
        "get_Is64BitProcess" | "get_Is64BitOperatingSystem" => ClrValue::Bool(true),
        "get_CurrentManagedThreadId" | "get_ManagedThreadId" => ClrValue::I4(1),
        "get_OSVersion" | "get_Version" => ClrValue::ObjectRef(vm.allocate_string("10.0.0.0")),
        "get_MachineName" | "get_UserName" => ClrValue::ObjectRef(vm.allocate_string("wie")),
        "get_CurrentDirectory" => {
            let directory = vm
                .host_mut()
                .current_directory()
                .unwrap_or_else(|| ".".to_owned());
            ClrValue::ObjectRef(vm.allocate_string(directory))
        }
        "set_CurrentDirectory" => ClrValue::Null,
        "GetEnvironmentVariable" => {
            let name = string_at(vm, args, 0).unwrap_or_default();
            match vm.host_mut().environment_variable(&name) {
                Some(value) => ClrValue::ObjectRef(vm.allocate_string(value)),
                None => ClrValue::Null,
            }
        }
        "GetEnvironmentVariables" => {
            let type_id = vm.type_id_by_name("System.Collections.Hashtable");
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Map {
                type_id,
                entries: Vec::new(),
            }))
        }
        "GetCommandLineArgs" => {
            let element = vm.type_id_by_name("System.String");
            let items = vec![ClrValue::ObjectRef(vm.allocate_string("wie"))];
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "get_StackTrace" => ClrValue::ObjectRef(vm.allocate_string(String::new())),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.Runtime.InteropServices.Marshal`.
pub(crate) fn marshal<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "AllocHGlobal" | "ReAllocHGlobal" => ClrValue::I8(0),
        "FreeHGlobal" | "ZeroFreeGlobalAllocAnsi" | "ZeroFreeGlobalAllocUnicode" => ClrValue::Null,
        "SizeOf" => ClrValue::I4(8),
        "ReadInt32" | "ReadInt16" | "ReadByte" => ClrValue::I4(0),
        "ReadInt64" => ClrValue::I8(0),
        "ReadIntPtr" => ClrValue::I8(0),
        "WriteInt32" | "WriteInt64" | "WriteByte" | "WriteInt16" => ClrValue::Null,
        "GetLastWin32Error" => ClrValue::I4(0),
        "PtrToStringAnsi" | "PtrToStringUni" | "PtrToStringBSTR" => {
            ClrValue::ObjectRef(vm.allocate_string(String::new()))
        }
        "StringToHGlobalAnsi" | "StringToHGlobalUni" | "StringToBSTR" => ClrValue::I8(0),
        "Copy" | "StructureToPtr" | "PtrToStructure" => ClrValue::Null,
        "GetExceptionForHR" => ClrValue::Null,
        "get_SystemMaxDBCSCharSize" => ClrValue::I4(2),
        _ => {
            let _ = (args, bool_at(&[], 0), object_at(&[], 0));
            return Ok(None);
        }
    };
    Ok(Some(value))
}
