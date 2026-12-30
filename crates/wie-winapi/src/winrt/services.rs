//! The WinRT objects behind the class registry: what `ActivateInstance`
//! builds, what a statics method returns, and how the storage, buffer, `Uri`,
//! `ApplicationData`, `Named` and `IPropertyValue` shapes answer their slots.
//!
//! # Shapes, not classes
//!
//! One function per *interface shape* answers the slots of every class that
//! uses it — `StorageFolder` and `KnownFolders` share one folder builder, every
//! `IPropertyValue` shares one reader. What differs per class is the
//! [`Payload`] the slots read, which is why the class table
//! ([`registry::CLASSES`](super::registry::CLASSES)) can be 70 rows of data over
//! 20 shapes of code. [`objects`](super::objects) holds the system,
//! globalization, input and UI shapes, and [`collections`](super::collections)
//! the two generic collection interfaces.
//!
//! # Files are the bottle
//!
//! `StorageFolder` / `StorageFile` / `ApplicationData` resolve their guest path
//! through [`crate::vfs::guest_path_to_host`], so they see exactly the files the
//! rest of the Win32 surface sees in the same bottle. A path outside the bottle
//! is not an error: the folder enumerates empty, which is what an empty
//! directory looks like to a guest.

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::async_op::{self, AsyncOp};
use super::objects;
use super::registry::{ClassKind, ClassSpec, StaticsOp};
use super::storage::{self, AppFolder};
use super::{
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_APPLICATION_DATA,
    IFACE_APPLICATION_VIEW, IFACE_ASYNC_ACTION, IFACE_ASYNC_OPERATION, IFACE_BUFFER,
    IFACE_CONNECTION_PROFILE, IFACE_CORE_WINDOW, IFACE_DEPENDENCY_OBJECT, IFACE_DISPATCHER_QUEUE,
    IFACE_DISPATCHER_QUEUE_CONTROLLER, IFACE_DISPLAY_INFORMATION, IFACE_GAMEPAD,
    IFACE_GEOGRAPHIC_REGION, IFACE_HOST_NAME, IFACE_INSPECTABLE, IFACE_LANGUAGE,
    IFACE_MEMORY_BUFFER, IFACE_PROPERTY_VALUE, IFACE_STORAGE_FILE, IFACE_STORAGE_FOLDER,
    IFACE_STORAGE_ITEM, IFACE_UI_SETTINGS, IFACE_UI_SETTINGS2, IFACE_UI_SETTINGS3, IFACE_URI,
    Payload, S_OK, Value, alloc_object, inspectable_slot, read_hstring, write_hstring_out,
};

/// `C:\Users\WIE\Documents`.
const DOCUMENTS: &str = r"C:\Users\WIE\Documents";
/// `C:\Users\WIE\Pictures`.
const PICTURES: &str = r"C:\Users\WIE\Pictures";
/// Largest `IBuffer` WIE materialises from a guest size argument (16 MiB).
pub(crate) const MAX_BUFFER: usize = 16 * 1024 * 1024;
/// Largest number of directory entries one folder enumeration returns.
const MAX_ENTRIES: usize = 4096;

// ── Instances ──────────────────────────────────────────────────────────

/// Build one instance of `spec`, or `Ok(None)` when the class has none.
pub(crate) fn create_instance(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    spec: &ClassSpec,
) -> Result<Option<u64>> {
    let (iface, payload) = match spec.kind {
        ClassKind::StaticsOnly => return Ok(None),
        ClassKind::Inspectable => (IFACE_INSPECTABLE, Payload::Inspectable),
        ClassKind::Folder(root) => (
            IFACE_STORAGE_FOLDER,
            Payload::StorageItem {
                path: root.to_owned(),
                is_folder: true,
            },
        ),
        ClassKind::File(path) => (
            IFACE_STORAGE_FILE,
            Payload::StorageItem {
                path: path.to_owned(),
                is_folder: false,
            },
        ),
        ClassKind::Buffer => (IFACE_BUFFER, Payload::Buffer(Vec::new())),
        ClassKind::Map => (super::IFACE_MAP_VIEW, Payload::Map(Vec::new())),
        ClassKind::ApplicationData => (IFACE_APPLICATION_DATA, Payload::ApplicationData),
        ClassKind::Uri => (
            IFACE_URI,
            Payload::Uri {
                absolute: String::new(),
            },
        ),
        ClassKind::Gamepad => (IFACE_GAMEPAD, Payload::Gamepad),
        ClassKind::Language(tag) => (IFACE_LANGUAGE, Payload::Language(tag.to_owned())),
        ClassKind::Region(code) => (IFACE_GEOGRAPHIC_REGION, Payload::Region(code.to_owned())),
        ClassKind::UISettings => (IFACE_UI_SETTINGS, Payload::UISettings),
        ClassKind::DispatcherQueue => (IFACE_DISPATCHER_QUEUE, Payload::DispatcherQueue),
        ClassKind::DispatcherQueueController => (
            IFACE_DISPATCHER_QUEUE_CONTROLLER,
            Payload::DispatcherQueueController,
        ),
        ClassKind::CoreWindow => (IFACE_CORE_WINDOW, Payload::CoreWindow),
        ClassKind::DisplayInformation => (IFACE_DISPLAY_INFORMATION, Payload::DisplayInformation),
        ClassKind::ApplicationView => (IFACE_APPLICATION_VIEW, Payload::ApplicationView),
        ClassKind::XamlElement(kind) => {
            let node = state.winrt().xaml.create_element(kind, spec.name);
            return Ok(Some(alloc_object(
                engine,
                state,
                IFACE_DEPENDENCY_OBJECT,
                spec.name,
                Payload::Xaml(node),
            )?));
        }
        ClassKind::XamlApplication | ClassKind::XamlWindow => {
            let iface = if spec.kind == ClassKind::XamlWindow {
                super::IFACE_XAML_WINDOW
            } else {
                super::IFACE_XAML_APPLICATION
            };
            (iface, Payload::XamlHost)
        }
        ClassKind::XmlDocument => {
            let doc_id = state.winrt().notifications.create_document();
            return Ok(Some(super::notifications::alloc_xml_document(
                engine, state, doc_id,
            )?));
        }
    };
    let object = alloc_object(engine, state, iface, spec.name, payload)?;
    Ok(Some(object))
}

/// Allocate a `StorageFolder` / `StorageFile` object for `path`.
pub(crate) fn storage_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    path: &str,
    is_folder: bool,
) -> Result<u64> {
    let (iface, class) = if is_folder {
        (IFACE_STORAGE_FOLDER, "Windows.Storage.StorageFolder")
    } else {
        (IFACE_STORAGE_FILE, "Windows.Storage.StorageFile")
    };
    alloc_object(
        engine,
        state,
        iface,
        class,
        Payload::StorageItem {
            path: path.to_owned(),
            is_folder,
        },
    )
}

/// Allocate an `IVectorView<T>` over `items`.
pub(crate) fn vector_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    items: Vec<Value>,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        super::IFACE_VECTOR_VIEW,
        "Windows.Foundation.Collections.IVectorView`1",
        Payload::Vector(items),
    )
}

/// Allocate an `IPropertyValue` around one scalar.
pub(crate) fn property_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    value: Value,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        IFACE_PROPERTY_VALUE,
        "Windows.Foundation.PropertyValue",
        Payload::Property(value),
    )
}

/// Allocate an `IBuffer` holding `bytes`.
pub(crate) fn buffer_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    bytes: Vec<u8>,
) -> Result<u64> {
    alloc_object(
        engine,
        state,
        IFACE_BUFFER,
        "Windows.Storage.Streams.Buffer",
        Payload::Buffer(bytes),
    )
}

// ── Argument and out-parameter helpers ─────────────────────────────────

/// Read argument `index` of a `this`-based call (`0` is `this` in `rcx`).
pub(crate) fn arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u64> {
    crate::win64_args::arg(&mut *ctx.engine, index)
}

/// Read a `UINT32` argument.
pub(crate) fn arg_u32(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u32> {
    let raw = arg(ctx, index)?;
    Ok(u32::try_from(raw).unwrap_or(u32::MAX))
}

/// Read a by-value `double` argument (`XMM0..=XMM3` for indices `0..4`, stack
/// thereafter).
pub(crate) fn arg_f64(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f64> {
    if index < 4 {
        let raw = ctx
            .engine
            .snapshot_thread_context()
            .xmm
            .get(index)
            .copied()
            .unwrap_or(0);
        return Ok(f64::from_bits(raw as u64));
    }
    Ok(f64::from_bits(arg(ctx, index)?))
}

/// Write a `UINT32` out-parameter and return `S_OK`.
pub(crate) fn write_u32_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    value: u32,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(&mut *ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

/// Write a `UINT64` out-parameter and return `S_OK`.
pub(crate) fn write_u64_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    value: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, value)?;
    ctx.finish(S_OK)
}

/// Write a `BOOLEAN` out-parameter and return `S_OK`.
pub(crate) fn write_bool_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    value: bool,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    crate::guest_memory::write_u8(&mut *ctx.engine, out, u8::from(value))?;
    ctx.finish(S_OK)
}

/// Write `text` as an `HSTRING` out-parameter.
pub(crate) fn hstring_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    text: &str,
) -> Result<WinApiHandlerResult> {
    let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, text)?;
    ctx.finish(code)
}

// ── Object slots ───────────────────────────────────────────────────────

/// Answer one vtable slot of an object whose interface is not a factory, an
/// async operation, a collection or a XAML element.
pub(crate) fn dispatch_object_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    match iface {
        IFACE_STORAGE_ITEM => dispatch_storage_item(ctx, slot),
        IFACE_STORAGE_FOLDER => dispatch_storage_folder(ctx, slot),
        IFACE_STORAGE_FILE => dispatch_storage_file(ctx, slot),
        IFACE_BUFFER | IFACE_MEMORY_BUFFER => dispatch_buffer(ctx, slot),
        IFACE_APPLICATION_DATA => dispatch_application_data(ctx, slot),
        IFACE_URI => dispatch_uri(ctx, slot),
        IFACE_PROPERTY_VALUE => dispatch_property(ctx, slot),
        IFACE_HOST_NAME
        | IFACE_CONNECTION_PROFILE
        | IFACE_GAMEPAD
        | IFACE_LANGUAGE
        | IFACE_GEOGRAPHIC_REGION
        | IFACE_UI_SETTINGS
        | IFACE_UI_SETTINGS2
        | IFACE_UI_SETTINGS3
        | IFACE_DISPATCHER_QUEUE
        | super::IFACE_DISPATCHER_QUEUE2
        | IFACE_DISPATCHER_QUEUE_CONTROLLER
        | IFACE_CORE_WINDOW
        | IFACE_DISPLAY_INFORMATION
        | IFACE_APPLICATION_VIEW => objects::dispatch_object_slot(ctx, iface, slot),
        IFACE_INSPECTABLE => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOINTERFACE),
    }
}

// ── Storage ────────────────────────────────────────────────────────────

/// The path and folder flag of a storage object.
fn storage_of(ctx: &mut HandlerContext<'_>, this: u64) -> Option<(String, bool)> {
    match ctx.state.winrt().payload(this)? {
        Payload::StorageItem { path, is_folder } => Some((path.clone(), *is_folder)),
        _ => None,
    }
}

/// Split a guest path into `(parent, leaf)`.
pub(crate) fn split_path(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('\\');
    match trimmed.rsplit_once('\\') {
        Some((parent, leaf)) => (parent.to_owned(), leaf.to_owned()),
        None => (trimmed.to_owned(), trimmed.to_owned()),
    }
}

/// The host path behind a guest path, when the bottle has one.
fn host_path(state: &crate::WinApiState, guest_path: &str) -> Option<std::path::PathBuf> {
    crate::vfs::guest_path_to_host(state.volumes(), guest_path).map(|map| map.host)
}

/// Directory entries of a guest folder as `(name, is_folder, size)`, sorted by
/// name.
///
/// Sorted because the guest sees an order and a host directory does not promise
/// one: the same bottle must always enumerate the same way, or a test that walks
/// `GetFilesAsync` would depend on the filesystem's whim.
fn entries_of(state: &crate::WinApiState, guest_path: &str) -> Vec<(String, bool, u64)> {
    let Some(dir) = host_path(state, guest_path) else {
        return Vec::new();
    };
    let Ok(listing) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, bool, u64)> = listing
        .flatten()
        .take(MAX_ENTRIES)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let metadata = entry.metadata().ok()?;
            Some((name, metadata.is_dir(), metadata.len()))
        })
        .collect();
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

/// `(content type, file type)` for a guest file name.
fn file_types(path: &str) -> (String, String) {
    let (_, leaf) = split_path(path);
    let extension = leaf
        .rsplit_once('.')
        .map_or_else(String::new, |(_, tail)| tail.to_ascii_lowercase());
    let content_type = match extension.as_str() {
        "txt" | "log" | "ini" => "text/plain",
        "json" => "application/json",
        "xml" | "xaml" => "text/xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "html" | "htm" => "text/html",
        _ => "application/octet-stream",
    };
    let file_type = if extension.is_empty() {
        String::new()
    } else {
        format!(".{extension}")
    };
    (content_type.to_owned(), file_type)
}

/// `IStorageItem`: 6–15.
fn dispatch_storage_item(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some((path, is_folder)) = storage_of(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    match slot {
        // 6: RenameAsync(HSTRING, IAsyncAction **out), 7 with a
        // `NameCollisionOption` before `out`.
        6 | 7 => {
            let name_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let collision = if slot == 7 {
                arg_u32(ctx, 2)?
            } else {
                storage::FAIL_IF_EXISTS
            };
            let out = arg(ctx, if slot == 7 { 3 } else { 2 })?;
            let outcome = match storage::rename(ctx.state, &path, &name, collision) {
                Ok(new_path) => {
                    ctx.state.winrt().storage_renamed(&path, &new_path);
                    Ok(())
                }
                Err(hr) => Err(hr),
            };
            action_result_at(ctx, out, outcome)
        }
        // 8: DeleteAsync(IAsyncAction **out), 9 with a `StorageDeleteOption`.
        8 | 9 => {
            let out = arg(ctx, if slot == 9 { 2 } else { 1 })?;
            let outcome = storage::delete(ctx.state, &path);
            action_result_at(ctx, out, outcome)
        }
        // 11: get_Name(HSTRING *out).
        11 => {
            let (_, name) = split_path(&path);
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &name)
        }
        // 12: get_Path(HSTRING *out).
        12 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &path)
        }
        // 13: get_Attributes(FileAttributes *out).
        13 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, if is_folder { 0x10 } else { 0x20 })
        }
        // 14: get_DateCreated(DateTime *out) — the epoch.
        14 => {
            let out_arg = arg(ctx, 1)?;
            write_u64_out(ctx, out_arg, 0)
        }
        // 15: IsOfType(StorageItemTypes, BOOLEAN *out) — 1 a file, 2 a folder.
        15 => {
            let wanted = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            write_bool_out(ctx, out, wanted == if is_folder { 2 } else { 1 })
        }
        // 10: GetBasicPropertiesAsync — no such object.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IStorageFile`: 6 `get_FileType`, 7 `get_ContentType`. The rest opens, copies
/// or moves: there is no stream object to open, and nothing is copied.
fn dispatch_storage_file(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some((path, _)) = storage_of(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let (content_type, file_type) = file_types(&path);
    let text = match slot {
        6 => file_type,
        7 => content_type,
        _ => return ctx.finish(E_NOTIMPL),
    };
    let out = arg(ctx, 1)?;
    hstring_out(ctx, out, &text)
}

/// `IStorageFolder`: 6–15.
fn dispatch_storage_folder(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some((path, _)) = storage_of(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let join = |leaf: &str| {
        if path.ends_with('\\') {
            format!("{path}{leaf}")
        } else {
            format!("{path}\\{leaf}")
        }
    };
    match slot {
        // 6/7: CreateFileAsync(HSTRING, IAsyncOperation **out), 7 with a
        // `CreationCollisionOption` before `out`; 8/9: CreateFolderAsync
        // likewise.
        6..=9 => {
            let name_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let folder = slot >= 8;
            let collision = if slot % 2 == 0 {
                storage::FAIL_IF_EXISTS
            } else {
                arg_u32(ctx, 2)?
            };
            let out = arg(ctx, if slot % 2 == 0 { 2 } else { 3 })?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            match storage::create(ctx.state, &path, &name, collision, folder) {
                Ok(created) => {
                    let object = storage_object(&mut *ctx.engine, ctx.state, &created, folder)?;
                    if object == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    operation_result_at(ctx, out, Ok(Value::Object(object)))
                }
                Err(hr) => operation_result_at(ctx, out, Err(hr)),
            }
        }
        // 10: GetFileAsync / 11: GetFolderAsync / 12: GetItemAsync.
        10..=12 => {
            let name_arg = arg(ctx, 1)?;
            let name = read_hstring(&mut *ctx.engine, name_arg)?;
            let child = join(&name);
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let found = match (slot, storage::kind_at(ctx.state, &child)) {
                (10, Some(false)) => Some(false),
                (11, Some(true)) => Some(true),
                (12, Some(is_folder)) => Some(is_folder),
                _ => None,
            };
            match found {
                Some(folder) => {
                    let object = storage_object(&mut *ctx.engine, ctx.state, &child, folder)?;
                    if object == 0 {
                        return ctx.finish(E_OUTOFMEMORY);
                    }
                    operation_result_at(ctx, out, Ok(Value::Object(object)))
                }
                None => operation_result_at(ctx, out, Err(storage::NOT_FOUND)),
            }
        }
        // 13: GetFilesAsync / 14: GetFoldersAsync / 15: GetItemsAsync.
        13..=15 => {
            let want_files = slot == 13;
            let want_folders = slot == 14;
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut items = Vec::new();
            for (name, folder, _) in entries_of(ctx.state, &path) {
                if (want_files && folder) || (want_folders && !folder) {
                    continue;
                }
                let child = join(&name);
                let object = storage_object(&mut *ctx.engine, ctx.state, &child, folder)?;
                if object == 0 {
                    return ctx.finish(E_OUTOFMEMORY);
                }
                items.push(Value::Object(object));
            }
            let vector = vector_object(&mut *ctx.engine, ctx.state, items)?;
            if vector == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            operation_result_at(ctx, out, Ok(Value::Object(vector)))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Store a completed or failed `IAsyncOperation<T>` at `out`.
pub(crate) fn operation_result_at(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    result: Result<Value, u32>,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let op = match result {
        Ok(value) => AsyncOp::completed(0, true, value),
        Err(hr) => AsyncOp::failed(0, hr),
    };
    let object = async_op::alloc_async(&mut *ctx.engine, ctx.state, IFACE_ASYNC_OPERATION, op)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Store a completed or failed `IAsyncAction` at `out`.
pub(crate) fn action_result_at(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    result: Result<(), u32>,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let op = match result {
        Ok(()) => AsyncOp::completed(0, false, Value::Empty),
        Err(hr) => AsyncOp::failed(0, hr),
    };
    let object = async_op::alloc_async(&mut *ctx.engine, ctx.state, IFACE_ASYNC_ACTION, op)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

// ── Buffers ────────────────────────────────────────────────────────────

/// The byte length of the `IBuffer` at `this`, or `None` for any other payload.
fn buffer_length(ctx: &mut HandlerContext<'_>, this: u64) -> Option<usize> {
    match ctx.state.winrt().payload(this)? {
        Payload::Buffer(bytes) => Some(bytes.len()),
        _ => None,
    }
}

/// `IBuffer`: 6 `get_Capacity`, 7 `get_Length`, 8 `put_Length`.
fn dispatch_buffer(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(bytes) = buffer_length(ctx, this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let length = u32::try_from(bytes).unwrap_or(u32::MAX);
    match slot {
        6 | 7 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, length)
        }
        // 8: put_Length — grows with zeroes, truncates silently.
        8 => {
            let wanted = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(0);
            if wanted > MAX_BUFFER {
                return ctx.finish(E_INVALIDARG);
            }
            if let Some(object) = ctx.state.winrt().object_mut(this)
                && let Payload::Buffer(bytes) = &mut object.payload
            {
                bytes.resize(wanted, 0);
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── ApplicationData ────────────────────────────────────────────────────

/// `IApplicationData`: 6–18.
fn dispatch_application_data(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let folder = match slot {
        12 => Some(AppFolder::Local),
        13 => Some(AppFolder::Roaming),
        14 => Some(AppFolder::Temporary),
        _ => None,
    };
    if let Some(folder) = folder {
        let out = arg(ctx, 1)?;
        if out == 0 {
            return ctx.finish(E_POINTER);
        }
        let path = match folder.open(ctx.state) {
            Ok(path) => path,
            Err(hr) => return ctx.finish(u64::from(hr)),
        };
        let object = storage_object(&mut *ctx.engine, ctx.state, &path, true)?;
        if object == 0 {
            return ctx.finish(E_OUTOFMEMORY);
        }
        write_u64(&mut *ctx.engine, out, object)?;
        return ctx.finish(S_OK);
    }
    match slot {
        // 6: get_Version(UINT32 *out) — 0 until a program sets one.
        6 => {
            let out_arg = arg(ctx, 1)?;
            write_u32_out(ctx, out_arg, 0)
        }
        // 8: ClearAllAsync(IAsyncAction **out).
        8 => {
            let out_arg = arg(ctx, 1)?;
            let outcome = AppFolder::ALL
                .into_iter()
                .try_for_each(|folder| folder.clear(ctx.state));
            action_result_at(ctx, out_arg, outcome)
        }
        // 9: ClearAsync(ApplicationDataLocality, IAsyncAction **out).
        9 => {
            let locality = arg_u32(ctx, 1)?;
            let out_arg = arg(ctx, 2)?;
            let outcome = AppFolder::of_locality(locality)
                .ok_or(storage::INVALID_ARGUMENT)
                .and_then(|folder| folder.clear(ctx.state));
            action_result_at(ctx, out_arg, outcome)
        }
        // 15: add_DataChanged(handler, token *out) — the event never fires.
        15 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, 0)
        }
        16 | 17 => ctx.finish(S_OK),
        // 18: get_RoamingStorageQuota(UINT64 *out) — nothing roams.
        18 => {
            let out_arg = arg(ctx, 1)?;
            write_u64_out(ctx, out_arg, 0)
        }
        // 7: SetVersionAsync, 10/11: the settings containers.
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Uri ────────────────────────────────────────────────────────────────

/// Split an absolute URI into `(scheme, authority, path, query, fragment)`.
pub(crate) fn split_uri(uri: &str) -> (String, String, String, String, String) {
    let (without_fragment, fragment) = match uri.split_once('#') {
        Some((head, tail)) => (head, tail.to_owned()),
        None => (uri, String::new()),
    };
    let (without_query, query) = match without_fragment.split_once('?') {
        Some((head, tail)) => (head, tail.to_owned()),
        None => (without_fragment, String::new()),
    };
    let (scheme, rest) = match without_query.split_once("://") {
        Some((scheme, rest)) => (scheme.to_owned(), rest),
        None => (String::new(), without_query),
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority.to_owned(), format!("/{path}")),
        None => (rest.to_owned(), String::new()),
    };
    (scheme, authority, path, query, fragment)
}

/// The host and the port in `authority`; the port is the scheme's own when the
/// URI names none.
fn host_and_port<'a>(scheme: &str, authority: &'a str) -> (&'a str, u32) {
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // The colons of an IPv6 address are inside its brackets.
    if let Some((name, port)) = host.rsplit_once(':')
        && let Ok(port) = port.parse::<u16>()
    {
        return (name, u32::from(port));
    }
    let default = match scheme {
        "http" => 80,
        "https" => 443,
        "ftp" => 21,
        _ => 0,
    };
    (host, default)
}

/// `IUriRuntimeClass` (6–22).
fn dispatch_uri(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(uri) = ctx
        .state
        .winrt()
        .payload(this)
        .and_then(|payload| match payload {
            Payload::Uri { absolute } => Some(absolute.clone()),
            _ => None,
        })
    else {
        return ctx.finish(E_NOINTERFACE);
    };
    let (scheme, authority, path, query, fragment) = split_uri(&uri);
    let (host, port) = host_and_port(&scheme, &authority);
    match slot {
        // 19: get_Port(INT32 *out).
        19 => {
            let out = arg(ctx, 1)?;
            write_u32_out(ctx, out, port)
        }
        // 20: get_Suspicious(BOOLEAN *out).
        20 => {
            let out = arg(ctx, 1)?;
            write_bool_out(ctx, out, false)
        }
        // 21: Equals(IUriRuntimeClass *, BOOLEAN *out).
        21 => {
            let other = arg(ctx, 1)?;
            let out = arg(ctx, 2)?;
            let same = match ctx.state.winrt().payload(other) {
                Some(Payload::Uri { absolute }) => absolute == &uri,
                _ => false,
            };
            write_bool_out(ctx, out, same)
        }
        // 22: CombineUri(HSTRING relative, IUriRuntimeClass **out).
        22 => {
            let out_arg = arg(ctx, 1)?;
            let relative = read_hstring(&mut *ctx.engine, out_arg)?;
            let combined = if relative.contains("://") {
                relative
            } else if let Some(absolute_path) = relative.strip_prefix('/') {
                format!("{scheme}://{authority}/{absolute_path}")
            } else {
                format!("{uri}/{relative}")
            };
            let out = arg(ctx, 2)?;
            uri_out(ctx, out, combined)
        }
        // 15: get_QueryParsed(WwwFormUrlDecoder **out) — no decoder object.
        15 => ctx.finish(E_NOTIMPL),
        6 | 7 | 16 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &uri)
        }
        8 | 11 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, host)
        }
        9 => {
            let extension = path
                .rsplit_once('.')
                .map_or_else(String::new, |(_, tail)| format!(".{tail}"));
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &extension)
        }
        10 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &fragment)
        }
        12 | 18 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, "")
        }
        13 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &path)
        }
        14 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &query)
        }
        17 => {
            let out = arg(ctx, 1)?;
            hstring_out(ctx, out, &scheme)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── PropertyValue ──────────────────────────────────────────────────────

/// `IPropertyValue`: 6 `get_Type` … 25 `GetRect`.
fn dispatch_property(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Property(value)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let value = value.clone();
    let out = arg(ctx, 1)?;
    match slot {
        // 6: get_Type(PropertyType *out).
        6 => write_u32_out(ctx, out, property_type(&value)),
        // 7: get_IsNumericScalar(BOOLEAN *out).
        7 => write_bool_out(ctx, out, is_numeric(&value)),
        // 8: GetUInt8.
        8 => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u8(&mut *ctx.engine, out, numeric_as_u64(&value) as u8)?;
            ctx.finish(S_OK)
        }
        // 9/10: GetInt16 / GetUInt16.
        9 | 10 => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u16(&mut *ctx.engine, out, numeric_as_u64(&value) as u16)?;
            ctx.finish(S_OK)
        }
        // 11/12: GetInt32 / GetUInt32.
        11 | 12 => write_u32_out(ctx, out, numeric_as_u64(&value) as u32),
        // 13/14: GetInt64 / GetUInt64.
        13 | 14 => write_u64_out(ctx, out, numeric_as_u64(&value)),
        // 15: GetSingle.
        15 => {
            let number = match &value {
                Value::F64(number) => *number,
                other => f64::from(u32::try_from(numeric_as_u64(other)).unwrap_or(0)),
            };
            write_u32_out(ctx, out, (number as f32).to_bits())
        }
        // 16: GetDouble.
        16 => {
            let number = match &value {
                Value::F64(number) => *number,
                other => f64::from(u32::try_from(numeric_as_u64(other)).unwrap_or(0)),
            };
            write_u64_out(ctx, out, number.to_bits())
        }
        // 18: GetBoolean(BOOLEAN *out).
        18 => write_bool_out(ctx, out, matches!(value, Value::Bool(true))),
        // 19: GetString(HSTRING *out).
        19 => {
            let text = value_as_text(&value);
            hstring_out(ctx, out, &text)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `PropertyType` for one value, in the documented member order (`Empty` 0,
/// `Int32` 4, `UInt32` 5, `Int64` 6, `UInt64` 7, `Single` 8, `Double` 9,
/// `Boolean` 11, `String` 12).
fn property_type(value: &Value) -> u32 {
    match value {
        Value::Empty => 0,
        Value::I32(_) => 4,
        Value::U32(_) => 5,
        Value::U64(_) => 7,
        Value::F64(_) => 9,
        Value::Bool(_) => 11,
        Value::Str(_) => 12,
        _ => 0,
    }
}

/// Whether a value is one of the numeric scalars.
fn is_numeric(value: &Value) -> bool {
    matches!(
        value,
        Value::I32(_) | Value::U32(_) | Value::U64(_) | Value::F64(_)
    )
}

/// One value as the unsigned integer the scalar readers report.
pub(crate) fn numeric_as_u64(value: &Value) -> u64 {
    match value {
        Value::I32(number) => u64::from(u32::from_le_bytes(number.to_le_bytes())),
        Value::U32(number) => u64::from(*number),
        Value::U64(number) => *number,
        Value::F64(number) => number.to_bits(),
        Value::Bool(flag) => u64::from(*flag),
        _ => 0,
    }
}

/// One value rendered as text (`GetString`).
pub(crate) fn value_as_text(value: &Value) -> String {
    match value {
        Value::Str(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::I32(number) => number.to_string(),
        Value::U32(number) => number.to_string(),
        Value::U64(number) => number.to_string(),
        Value::F64(number) => number.to_string(),
        _ => String::new(),
    }
}

// ── Statics ────────────────────────────────────────────────────────────

/// Run one statics method.
///
/// Every statics call is a COM method on the statics interface, so `arg(ctx, 0)`
/// is `this` and the documented parameters start at `arg(ctx, 1)`.
pub(crate) fn dispatch_statics(
    ctx: &mut HandlerContext<'_>,
    op: StaticsOp,
) -> Result<WinApiHandlerResult> {
    match op {
        StaticsOp::FolderFromPath | StaticsOp::FileFromPath => {
            let path_arg = arg(ctx, 1)?;
            let path = read_hstring(&mut *ctx.engine, path_arg)?;
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let is_folder = op == StaticsOp::FolderFromPath;
            let object = storage_object(&mut *ctx.engine, ctx.state, &path, is_folder)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            operation_result_at(ctx, out, Ok(Value::Object(object)))
        }
        StaticsOp::DocumentsLibrary | StaticsOp::PicturesLibrary => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let path = if op == StaticsOp::DocumentsLibrary {
                DOCUMENTS
            } else {
                PICTURES
            };
            let object = storage_object(&mut *ctx.engine, ctx.state, path, true)?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ApplicationDataCurrent => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_APPLICATION_DATA,
                "Windows.Storage.ApplicationData",
                Payload::ApplicationData,
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        StaticsOp::CreateDispatcherQueue | StaticsOp::DispatcherQueueForCurrentThread => {
            objects::dispatch_dispatcher_statics(ctx, op)
        }
        StaticsOp::CoreWindowCurrent
        | StaticsOp::ApplicationViewCurrent
        | StaticsOp::DisplayInformationCurrent => objects::dispatch_singleton_statics(ctx, op),
        StaticsOp::XamlApplicationCurrent => super::xaml::current_application(ctx),
        StaticsOp::XamlWindowCurrent => super::xaml::current_window(ctx),
        StaticsOp::XamlReaderLoad => super::xaml::reader_load(ctx),
        StaticsOp::CoreApplicationId
        | StaticsOp::CreateLanguage
        | StaticsOp::CreateRegion
        | StaticsOp::PrimaryLanguage
        | StaticsOp::Gamepads
        | StaticsOp::SpeechVoices
        | StaticsOp::DefaultAudioRender
        | StaticsOp::InternetConnectionProfile
        | StaticsOp::DeviceFindAll(_)
        | StaticsOp::BluetoothDefault
        | StaticsOp::AccelerometerDefault
        | StaticsOp::GeolocationAccess
        | StaticsOp::LaunchUri
        | StaticsOp::Unsupported
        | StaticsOp::ColorBlack
        | StaticsOp::ColorFromArgb
        | StaticsOp::EventAdd
        | StaticsOp::EventRemove
        | StaticsOp::PackageCurrent
        | StaticsOp::HostNameFromString => objects::dispatch_service_statics(ctx, op),
        // ── PropertyValue ─────────────────────────────────────────────
        StaticsOp::PropertyFromString => {
            let text_arg = arg(ctx, 1)?;
            let text = read_hstring(&mut *ctx.engine, text_arg)?;
            let out = arg(ctx, 2)?;
            property_out(ctx, out, Value::Str(text))
        }
        StaticsOp::PropertyFromUInt32 => {
            let number = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            property_out(ctx, out, Value::U32(number))
        }
        StaticsOp::PropertyFromInt32 => {
            let raw = arg_u32(ctx, 1)?;
            let out = arg(ctx, 2)?;
            property_out(ctx, out, Value::I32(i32::from_le_bytes(raw.to_le_bytes())))
        }
        StaticsOp::PropertyFromBoolean => {
            let flag = arg_u32(ctx, 1)? != 0;
            let out = arg(ctx, 2)?;
            property_out(ctx, out, Value::Bool(flag))
        }
        StaticsOp::PropertyFromDouble => {
            let number = arg_f64(ctx, 1)?;
            let out = arg(ctx, 2)?;
            property_out(ctx, out, Value::F64(number))
        }
        // ── Uri ───────────────────────────────────────────────────────
        StaticsOp::UriCreate => {
            let text_arg = arg(ctx, 1)?;
            let text = read_hstring(&mut *ctx.engine, text_arg)?;
            let out = arg(ctx, 2)?;
            uri_out(ctx, out, text)
        }
        // ── CryptographicBuffer ───────────────────────────────────────
        StaticsOp::RandomBuffer => {
            let size = usize::try_from(arg_u32(ctx, 1)?)
                .unwrap_or(0)
                .min(MAX_BUFFER);
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let bytes = crate::bcrypt::fill_random(size)?;
            let buffer = buffer_object(&mut *ctx.engine, ctx.state, bytes)?;
            if buffer == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, buffer)?;
            ctx.finish(S_OK)
        }
        StaticsOp::BufferFromBytes => {
            let len = usize::try_from(arg_u32(ctx, 1)?).unwrap_or(0);
            let ptr = arg(ctx, 2)?;
            let out = arg(ctx, 3)?;
            if out == 0 || (len > 0 && ptr == 0) {
                return ctx.finish(E_POINTER);
            }
            if len > MAX_BUFFER {
                return ctx.finish(E_INVALIDARG);
            }
            let mut bytes = vec![0_u8; len];
            if len > 0 {
                read_bytes(&mut *ctx.engine, ptr, &mut bytes)?;
            }
            let buffer = buffer_object(&mut *ctx.engine, ctx.state, bytes)?;
            if buffer == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, buffer)?;
            ctx.finish(S_OK)
        }
        StaticsOp::BufferFromString => {
            let text_arg = arg(ctx, 1)?;
            let text = read_hstring(&mut *ctx.engine, text_arg)?;
            let encoding = arg_u32(ctx, 2)?;
            let out = arg(ctx, 3)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let bytes: Vec<u8> = match encoding {
                0 => text.into_bytes(),
                1 => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                2 => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                _ => return ctx.finish(E_INVALIDARG),
            };
            let buffer = buffer_object(&mut *ctx.engine, ctx.state, bytes)?;
            if buffer == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, buffer)?;
            ctx.finish(S_OK)
        }
        StaticsOp::ToastCreateNotifier
        | StaticsOp::ToastCreateNotifierWithId
        | StaticsOp::ToastGetTemplateContent
        | StaticsOp::ToastHistory
        | StaticsOp::ToastCreateNotification => super::notifications::dispatch_statics(ctx, op),
    }
}

/// Store a `Uri` for `absolute` at `out`.
fn uri_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    absolute: String,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let object = alloc_object(
        &mut *ctx.engine,
        ctx.state,
        IFACE_URI,
        "Windows.Foundation.Uri",
        Payload::Uri { absolute },
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Wrap `value` in an `IPropertyValue` at `out`.
fn property_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    value: Value,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let object = property_object(&mut *ctx.engine, ctx.state, value)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}
