//! `System.IO`: `Path`, `File`, `Directory`, `MemoryStream`, and the text
//! readers and writers.
//!
//! File access goes through [`HostBridge`], never `std::fs` directly: the guest
//! path is a Windows path, and only the host knows how to reach it. A missing
//! file becomes a managed `FileNotFoundException`, which a guest can catch.

use crate::error::ClrResult;
use crate::heap::{ClrObject, GcId};
use crate::types::ClrValue;
use crate::vm::{CallSite, ClrVm, HostBridge};

use super::{int_at, object_at, string_at};

/// `System.IO.Path`.
pub(crate) fn path<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Combine" => {
            let mut text = String::new();
            for index in 0..args.len() {
                let Some(part) = string_at(vm, args, index) else {
                    continue;
                };
                if part.is_empty() {
                    continue;
                }
                if text.is_empty() {
                    text = part;
                } else {
                    let separator = if text.contains('\\') { '\\' } else { '/' };
                    text = format!(
                        "{}{separator}{}",
                        text.trim_end_matches(['\\', '/']),
                        part.trim_start_matches(['\\', '/'])
                    );
                }
            }
            ClrValue::ObjectRef(vm.allocate_string(text))
        }
        "GetFileName" => ClrValue::ObjectRef(
            vm.allocate_string(
                string_at(vm, args, 0)
                    .as_deref()
                    .map(|path| path.rsplit(['\\', '/']).next().unwrap_or("").to_owned())
                    .unwrap_or_default(),
            ),
        ),
        "GetFileNameWithoutExtension" => ClrValue::ObjectRef(
            vm.allocate_string(
                string_at(vm, args, 0)
                    .as_deref()
                    .map(|path| {
                        let file = path.rsplit(['\\', '/']).next().unwrap_or("");
                        file.split('.').next().unwrap_or("").to_owned()
                    })
                    .unwrap_or_default(),
            ),
        ),
        "GetExtension" => ClrValue::ObjectRef(
            vm.allocate_string(
                string_at(vm, args, 0)
                    .as_deref()
                    .and_then(|path| path.rsplit(['\\', '/']).next())
                    .and_then(|file| file.rfind('.').map(|index| file[index..].to_owned()))
                    .unwrap_or_default(),
            ),
        ),
        "GetDirectoryName" => ClrValue::ObjectRef(
            vm.allocate_string(
                string_at(vm, args, 0)
                    .as_deref()
                    .map(|path| match path.rfind(['\\', '/']) {
                        Some(index) => path[..index].to_owned(),
                        None => String::new(),
                    })
                    .unwrap_or_default(),
            ),
        ),
        "GetPathRoot" => ClrValue::ObjectRef(
            vm.allocate_string(
                string_at(vm, args, 0)
                    .as_deref()
                    .map(|path| match path.find(['\\', '/']) {
                        Some(index) => path[..=index].to_owned(),
                        None => String::new(),
                    })
                    .unwrap_or_default(),
            ),
        ),
        "GetTempPath" => {
            let directory = vm
                .host_mut()
                .current_directory()
                .unwrap_or_else(|| ".".to_owned());
            ClrValue::ObjectRef(vm.allocate_string(directory))
        }
        "GetTempFileName" => ClrValue::ObjectRef(vm.allocate_string("wie.tmp")),
        "GetFullPath" => {
            ClrValue::ObjectRef(vm.allocate_string(string_at(vm, args, 0).unwrap_or_default()))
        }
        "ChangeExtension" => {
            ClrValue::ObjectRef(vm.allocate_string(string_at(vm, args, 0).unwrap_or_default()))
        }
        "get_DirectorySeparatorChar" => ClrValue::Char('\\'),
        "get_AltDirectorySeparatorChar" => ClrValue::Char('/'),
        "get_PathSeparator" => ClrValue::Char(';'),
        "get_VolumeSeparatorChar" => ClrValue::Char(':'),
        "get_InvalidPathChars" | "get_InvalidFileNameChars" => {
            let element = vm.type_id_by_name("System.Char");
            let items = vec![ClrValue::Char('\0')];
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.IO.File`.
pub(crate) fn file<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Exists" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            ClrValue::Bool(vm.host_mut().file_exists(&path))
        }
        "ReadAllText" | "ReadAllLines" | "ReadLines" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let bytes = vm.host_mut().read_file(&path);
            let text = match bytes {
                Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                None => {
                    vm.raise_guest(
                        "System.IO.FileNotFoundException",
                        &format!("could not find file '{path}'"),
                    );
                    String::new()
                }
            };
            if site.method == "ReadAllText" {
                ClrValue::ObjectRef(vm.allocate_string(text))
            } else {
                let element = vm.type_id_by_name("System.String");
                let items: Vec<ClrValue> = text
                    .lines()
                    .map(|line| ClrValue::ObjectRef(vm.allocate_string(line)))
                    .collect();
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
            }
        }
        "ReadAllBytes" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let bytes = vm.host_mut().read_file(&path).unwrap_or_default();
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .into_iter()
                .map(|byte| ClrValue::I4(i32::from(byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "WriteAllText" | "AppendAllText" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let text = string_at(vm, args, 1).unwrap_or_default();
            let mut bytes = if site.method == "AppendAllText" {
                vm.host_mut().read_file(&path).unwrap_or_default()
            } else {
                Vec::new()
            };
            bytes.extend_from_slice(text.as_bytes());
            if !vm.host_mut().write_file(&path, &bytes) {
                vm.raise_guest(
                    "System.IO.IOException",
                    &format!("could not write to '{path}'"),
                );
            }
            ClrValue::Null
        }
        "WriteAllBytes" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let bytes = bytes_of(vm, args.get(1));
            if !vm.host_mut().write_file(&path, &bytes) {
                vm.raise_guest(
                    "System.IO.IOException",
                    &format!("could not write to '{path}'"),
                );
            }
            ClrValue::Null
        }
        "WriteAllLines" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let mut text = String::new();
            if let Some(id) = object_at(args, 1)
                && let Some(items) = vm.heap().try_get(id).and_then(ClrObject::elements)
            {
                let items = items.to_vec();
                for item in items {
                    text.push_str(&super::display(vm, &item));
                    text.push('\n');
                }
            }
            if !vm.host_mut().write_file(&path, text.as_bytes()) {
                vm.raise_guest(
                    "System.IO.IOException",
                    &format!("could not write to '{path}'"),
                );
            }
            ClrValue::Null
        }
        "AppendAllLines" => ClrValue::Null,
        "Delete" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let _ = vm.host_mut().write_file(&path, &[]);
            ClrValue::Null
        }
        "Copy" | "Move" | "Replace" => {
            let source = string_at(vm, args, 0).unwrap_or_default();
            let destination = string_at(vm, args, 1).unwrap_or_default();
            let bytes = vm.host_mut().read_file(&source).unwrap_or_default();
            let _ = vm.host_mut().write_file(&destination, &bytes);
            ClrValue::Null
        }
        "OpenRead" | "Open" | "Create" | "OpenText" | "CreateText" | "AppendText" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            if matches!(site.method.as_str(), "OpenRead" | "Open" | "OpenText") {
                let text = vm
                    .host_mut()
                    .read_file(&path)
                    .map_or_else(String::new, |bytes| {
                        String::from_utf8_lossy(&bytes).into_owned()
                    });
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TextReader {
                    path,
                    text,
                    position: 0,
                }))
            } else {
                ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::TextWriter {
                    path,
                    text: String::new(),
                }))
            }
        }
        "GetLastWriteTime" | "GetCreationTime" => ClrValue::I8(0),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.IO.Directory`.
pub(crate) fn directory<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let value = match site.method.as_str() {
        "Exists" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            ClrValue::Bool(path.is_empty() || vm.host_mut().current_directory().is_some())
        }
        "GetCurrentDirectory" => {
            let directory = vm
                .host_mut()
                .current_directory()
                .unwrap_or_else(|| ".".to_owned());
            ClrValue::ObjectRef(vm.allocate_string(directory))
        }
        "SetCurrentDirectory" => ClrValue::Null,
        "CreateDirectory" => {
            let path = string_at(vm, args, 0).unwrap_or_default();
            let type_id = vm.type_id_by_name("System.IO.DirectoryInfo");
            let path = vm.allocate_string(path);
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Instance {
                type_id,
                fields: vec![ClrValue::ObjectRef(path)],
            }))
        }
        "Delete" | "Move" => ClrValue::Null,
        "GetFiles"
        | "GetDirectories"
        | "GetFileSystemEntries"
        | "EnumerateFiles"
        | "EnumerateDirectories" => {
            let element = vm.type_id_by_name("System.String");
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array {
                element,
                items: Vec::new(),
            }))
        }
        "GetParent" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `System.IO.MemoryStream` and the `Stream` family.
pub(crate) fn stream<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };
    let (mut bytes, mut position) = match vm.heap().get(id)? {
        ClrObject::Buffer { bytes, position } => (bytes.clone(), *position),
        _ => (Vec::new(), 0),
    };
    let value = match site.method.as_str() {
        "get_Length" => ClrValue::I8(bytes.len() as i64),
        "get_Position" => ClrValue::I8(position as i64),
        "set_Position" => {
            position = usize::try_from(int_at(args, 1)).unwrap_or(0);
            set_buffer(vm, id, &bytes, position);
            ClrValue::Null
        }
        "WriteByte" => {
            let byte = u8::try_from(int_at(args, 1)).unwrap_or(0);
            if position < bytes.len() {
                bytes[position] = byte;
            } else {
                bytes.push(byte);
            }
            set_buffer(vm, id, &bytes, position.saturating_add(1));
            ClrValue::Null
        }
        "ReadByte" => {
            let byte = bytes.get(position).copied();
            if byte.is_some() {
                position = position.saturating_add(1);
                set_buffer(vm, id, &bytes, position);
            }
            ClrValue::I4(byte.map_or(-1, i32::from))
        }
        "Write" => {
            let chunk = bytes_of(vm, args.get(1));
            let offset = usize::try_from(int_at(args, 2)).unwrap_or(0);
            let count = usize::try_from(int_at(args, 3)).unwrap_or(chunk.len());
            for (index, byte) in chunk.iter().skip(offset).take(count).enumerate() {
                let target = position.saturating_add(index);
                if target < bytes.len() {
                    bytes[target] = *byte;
                } else {
                    bytes.push(*byte);
                }
            }
            position = position.saturating_add(count);
            set_buffer(vm, id, &bytes, position);
            ClrValue::Null
        }
        "Read" => {
            let element = vm.type_id_by_name("System.Byte");
            let offset = usize::try_from(int_at(args, 2)).unwrap_or(0);
            let count = usize::try_from(int_at(args, 3)).unwrap_or(0);
            let chunk: Vec<u8> = bytes.iter().skip(position).take(count).copied().collect();
            position = position.saturating_add(chunk.len());
            if let Some(destination) = object_at(args, 1)
                && let Ok(ClrObject::Array { items, .. }) = vm.heap_mut().get_mut(destination)
            {
                for (index, byte) in chunk.iter().enumerate() {
                    if let Some(slot) = items.get_mut(offset.saturating_add(index)) {
                        *slot = ClrValue::I4(i32::from(*byte));
                    }
                }
            }
            let _ = element;
            set_buffer(vm, id, &bytes, position);
            ClrValue::I4(i32::try_from(chunk.len()).unwrap_or(0))
        }
        "ToArray" => {
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .iter()
                .map(|byte| ClrValue::I4(i32::from(*byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "GetBuffer" => {
            let element = vm.type_id_by_name("System.Byte");
            let items = bytes
                .iter()
                .map(|byte| ClrValue::I4(i32::from(*byte)))
                .collect();
            ClrValue::ObjectRef(vm.heap_mut().allocate(ClrObject::Array { element, items }))
        }
        "SetLength" => {
            let length = usize::try_from(int_at(args, 1)).unwrap_or(0);
            bytes.resize(length, 0);
            set_buffer(vm, id, &bytes, position);
            ClrValue::Null
        }
        "Flush" | "Close" | "Dispose" | "Seek" | "CopyTo" => ClrValue::Null,
        "get_CanRead" | "get_CanWrite" | "get_CanSeek" => ClrValue::Bool(true),
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn set_buffer<H: HostBridge>(vm: &mut ClrVm<H>, id: GcId, bytes: &[u8], position: usize) {
    if let Ok(ClrObject::Buffer {
        bytes: slot,
        position: cursor,
    }) = vm.heap_mut().get_mut(id)
    {
        *slot = bytes.to_vec();
        *cursor = position;
    }
}

/// `System.IO.StreamReader` and the other text readers.
pub(crate) fn reader<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };
    let (path, text, mut position) = match vm.heap().get(id)? {
        ClrObject::TextReader {
            path,
            text,
            position,
        } => (path.clone(), text.clone(), *position),
        _ => (String::new(), String::new(), 0),
    };
    let value = match site.method.as_str() {
        "ReadLine" => {
            let rest = text.get(position..).unwrap_or("");
            match rest.find('\n') {
                Some(end) => {
                    let line = rest[..end].trim_end_matches('\r').to_owned();
                    position = position.saturating_add(end + 1);
                    set_reader(vm, id, &path, &text, position);
                    ClrValue::ObjectRef(vm.allocate_string(line))
                }
                None if rest.is_empty() => ClrValue::Null,
                None => {
                    let line = rest.trim_end_matches('\r').to_owned();
                    position = text.len();
                    set_reader(vm, id, &path, &text, position);
                    ClrValue::ObjectRef(vm.allocate_string(line))
                }
            }
        }
        "ReadToEnd" => {
            let rest = text.get(position..).unwrap_or("").to_owned();
            position = text.len();
            set_reader(vm, id, &path, &text, position);
            ClrValue::ObjectRef(vm.allocate_string(rest))
        }
        "Read" => {
            let next = text.as_bytes().get(position).copied();
            if next.is_some() {
                position = position.saturating_add(1);
                set_reader(vm, id, &path, &text, position);
            }
            ClrValue::I4(next.map_or(-1, i32::from))
        }
        "get_EndOfStream" => ClrValue::Bool(position >= text.len()),
        "ReadLineAsync" => ClrValue::ObjectRef(
            match text.get(position..).and_then(|rest| rest.lines().next()) {
                Some(line) => vm.allocate_string(line),
                None => vm.allocate_string(String::new()),
            },
        ),
        "Close" | "Dispose" => ClrValue::Null,
        "get_BaseStream" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn set_reader<H: HostBridge>(vm: &mut ClrVm<H>, id: GcId, path: &str, text: &str, position: usize) {
    if let Ok(ClrObject::TextReader {
        path: slot,
        text: contents,
        position: cursor,
    }) = vm.heap_mut().get_mut(id)
    {
        *slot = path.to_owned();
        *contents = text.to_owned();
        *cursor = position;
    }
}

/// `System.IO.StreamWriter` and the other text writers.
pub(crate) fn writer<H: HostBridge>(
    vm: &mut ClrVm<H>,
    site: &CallSite,
    args: &[ClrValue],
) -> ClrResult<Option<ClrValue>> {
    let Some(id) = object_at(args, 0) else {
        return Ok(Some(ClrValue::Null));
    };
    let (path, text) = match vm.heap().get(id)? {
        ClrObject::TextWriter { path, text } => (path.clone(), text.clone()),
        _ => (String::new(), String::new()),
    };
    let value = match site.method.as_str() {
        "Write" | "WriteLine" => {
            let mut text = text;
            // `args[0]` is the writer itself; `args[1]` is what to append.
            if let Some(argument) = args.get(1) {
                text.push_str(&super::display(vm, argument));
            }
            if site.method == "WriteLine" {
                text.push('\n');
            }
            set_writer(vm, id, &path, &text);
            ClrValue::Null
        }
        "Flush" => {
            if !path.is_empty() {
                let _ = vm.host_mut().write_file(&path, text.as_bytes());
            }
            ClrValue::Null
        }
        "Close" | "Dispose" => {
            if !path.is_empty() {
                let _ = vm.host_mut().write_file(&path, text.as_bytes());
            }
            ClrValue::Null
        }
        "ToString" => ClrValue::ObjectRef(vm.allocate_string(text)),
        "get_NewLine" => ClrValue::ObjectRef(vm.allocate_string("\n")),
        "get_AutoFlush" => ClrValue::Bool(false),
        "set_AutoFlush" => ClrValue::Null,
        _ => return Ok(None),
    };
    Ok(Some(value))
}

fn set_writer<H: HostBridge>(vm: &mut ClrVm<H>, id: GcId, path: &str, text: &str) {
    if let Ok(ClrObject::TextWriter {
        path: slot,
        text: contents,
    }) = vm.heap_mut().get_mut(id)
    {
        *slot = path.to_owned();
        *contents = text.to_owned();
    }
}

/// The bytes of an array-typed argument.
fn bytes_of<H: HostBridge>(vm: &ClrVm<H>, value: Option<&ClrValue>) -> Vec<u8> {
    value
        .and_then(ClrValue::as_object)
        .and_then(|id| vm.heap().try_get(id))
        .and_then(ClrObject::elements)
        .map(|items| {
            items
                .iter()
                .map(|item| u8::try_from(item.as_i8().unwrap_or(0)).unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}
