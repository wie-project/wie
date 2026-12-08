//! Handles `OPENCL.dll` — the OpenCL 1.2 ICD loader surface (98 exports).
//!
//! Host strategy: pure Rust (zero `unsafe`), one fake GPU platform and one fake
//! GPU device, and stateful object tables behind them so a guest that actually
//! uses OpenCL gets coherent handles and **real data round-trips** rather than
//! `CL_INVALID_VALUE` on every call.
//!
//! # Buffers are GPU memory when the host has a GPU
//!
//! `clCreateBuffer` asks [`crate::gpu::shared_gpu`] for a `safe_metal` buffer in
//! `StorageMode::Shared` — the same physical memory the Metal device maps — so
//! `clEnqueueWriteBuffer` → `clEnqueueCopyBuffer` → `clEnqueueFillBuffer` →
//! `clEnqueueReadBuffer` moves the guest's bytes through GPU-visible memory, and
//! `clEnqueueMapBuffer` stages a region the guest can address. `safe-metal` is
//! macOS-only, so a host without it — or without a Metal device, or asking for
//! more than the device's maximum buffer — backs the same buffer with `Vec<u8>`:
//! every API keeps its semantics and only the physical location of the bytes
//! changes.
//!
//! Device queries follow the same split: `CL_DEVICE_NAME`,
//! `CL_DEVICE_MAX_MEM_ALLOC_SIZE`, the image limits and
//! `CL_DEVICE_HOST_UNIFIED_MEMORY` report what the Metal device answers when
//! there is one, and the documented fallback constants when there is not.
//!
//! # What is modelled
//!
//! - Platform / device queries answer with one GPU: 8 compute units, 256-item
//!   work-groups, 4 GiB global memory, `"OpenCL 1.2 WIE"`.
//! - Contexts, command queues, buffers (including sub-buffers), images,
//!   samplers, programs, kernels, and events all have refcounts, so
//!   `clRetain*` / `clRelease*` behave: release to zero destroys, release of an
//!   unknown handle is `CL_INVALID_*`.
//! - Programs keep their source; `clBuildProgram` runs a real (deliberately
//!   shallow) syntax gate — empty source, unbalanced braces or parentheses, and
//!   "no kernel declared" are build **errors** with a build log, everything else
//!   builds. `clGetProgramBuildInfo` reports the log, and `clCreateKernel`
//!   rejects a name the source never declares. Kernel names are found by
//!   scanning the source for `__kernel`/`kernel` declarations, so
//!   `clCreateKernelsInProgram` enumerates what the source actually defines.
//! - `clEnqueueMapBuffer` stages the region into real guest memory (through the
//!   process heap) and `clEnqueueUnmapMemObject` copies it back, so a map/write/
//!   unmap cycle is visible to the next read.
//! - Events carry a command type, a status, and nanosecond-shaped profiling
//!   stamps; a user event's `clSetUserEventStatus` failure surfaces as
//!   `CL_EXEC_STATUS_ERROR_FOR_EVENTS_IN_WAIT_LIST` from `clWaitForEvents`.
//!
//! # What is deliberately not modelled
//!
//! - **No kernel execution.** `clEnqueueNDRangeKernel` validates its arguments
//!   and completes immediately; it does not evaluate the kernel body, so buffer
//!   contents are unchanged by a dispatch. A guest that reads back a computed
//!   buffer sees what it wrote. `clBuildProgram` does translate the program's
//!   kernels to the Metal shading language and hand them to Metal's compiler
//!   when a device exists, so the source is really compiled; the entry points are
//!   then available for a later dispatch rather than being run today.
//! - **No CL/GL sharing.** The `clCreateFromGL*`, `clEnqueue*GLObjects`,
//!   `clGetGLObjectInfo`, and `clGetGLTextureInfo` exports report
//!   `CL_INVALID_GL_OBJECT`: WIE has no CL/GL share group, and returning a
//!   zero-filled buffer in its place would be silently wrong where an error is
//!   loud.
//! - **No partial image maps.** `clEnqueueMapImage` accepts the whole-image
//!   region only (staging is whole-image); a sub-region map is
//!   `CL_INVALID_VALUE`.
//! - **No guest callbacks.** `pfn_notify` build callbacks, event callbacks, and
//!   mem-object destructor callbacks are recorded and never invoked — every
//!   enqueue completes synchronously, so a guest that passes a callback has
//!   already observed the state the callback would report.
//!
//! Object handles are opaque values in `0x5C0x_xxxx` (the platform and device
//! IDs are the documented `0x5C00_0001` / `0x5C00_0002`), never dereferenced by
//! either side: OpenCL handle types are pointers in the Windows headers, so the
//! guest only ever stores, compares, and passes them back.

use ahash::{HashMap, HashMapExt};
use anyhow::Result;

use crate::guest_memory::{
    read_bytes, read_u32, read_u64, write_bytes, write_i32, write_u32, write_u64,
};
use crate::guest_string::read_ansi_lossy;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// ── cl_int error codes ──────────────────────────────────────────────────

const CL_SUCCESS: i32 = 0;
const CL_DEVICE_NOT_FOUND: i32 = -1;
const CL_MEM_OBJECT_ALLOCATION_FAILURE: i32 = -4;
const CL_MEM_COPY_OVERLAP: i32 = -8;
const CL_BUILD_PROGRAM_FAILURE: i32 = -11;
const CL_EXEC_STATUS_ERROR_FOR_EVENTS_IN_WAIT_LIST: i32 = -14;
const CL_INVALID_VALUE: i32 = -30;
const CL_INVALID_DEVICE_TYPE: i32 = -31;
const CL_INVALID_PLATFORM: i32 = -32;
const CL_INVALID_DEVICE: i32 = -33;
const CL_INVALID_CONTEXT: i32 = -34;
const CL_INVALID_QUEUE_PROPERTIES: i32 = -35;
const CL_INVALID_COMMAND_QUEUE: i32 = -36;
const CL_INVALID_HOST_PTR: i32 = -37;
const CL_INVALID_MEM_OBJECT: i32 = -38;
const CL_INVALID_IMAGE_FORMAT_DESCRIPTOR: i32 = -39;
const CL_INVALID_IMAGE_SIZE: i32 = -40;
const CL_INVALID_SAMPLER: i32 = -41;
const CL_INVALID_BINARY: i32 = -42;
const CL_INVALID_PROGRAM: i32 = -44;
const CL_INVALID_PROGRAM_EXECUTABLE: i32 = -45;
const CL_INVALID_KERNEL_NAME: i32 = -46;
const CL_KERNEL_ARG_INFO_NOT_AVAILABLE: i32 = -19;
const CL_INVALID_KERNEL: i32 = -48;
const CL_INVALID_ARG_INDEX: i32 = -49;
const CL_INVALID_ARG_SIZE: i32 = -51;
const CL_INVALID_WORK_DIMENSION: i32 = -53;
const CL_INVALID_WORK_GROUP_SIZE: i32 = -54;
const CL_INVALID_EVENT: i32 = -58;
const CL_INVALID_GL_OBJECT: i32 = -60;
const CL_INVALID_BUFFER_SIZE: i32 = -61;
const CL_INVALID_GLOBAL_WORK_SIZE: i32 = -63;

// ── Platform / device identity ──────────────────────────────────────────

/// The single fake platform (`cl_platform_id`).
const PLATFORM_ID: u64 = 0x5C00_0001;
/// The single fake GPU (`cl_device_id`).
const DEVICE_ID: u64 = 0x5C00_0002;
/// First allocated opaque object handle; `0x5C0n_xxxx` keeps object handles
/// distinguishable from the platform/device IDs above in a trace.
const FIRST_OBJECT_HANDLE: u64 = 0x5C01_0001;
/// Handle stride: 16 keeps every object ID looking like a distinct allocation.
const HANDLE_STRIDE: u64 = 0x10;

/// `CL_DEVICE_TYPE_*` bits.
const DEVICE_TYPE_DEFAULT: u32 = 1;
const DEVICE_TYPE_CPU: u32 = 2;
const DEVICE_TYPE_GPU: u32 = 4;
const DEVICE_TYPE_ACCELERATOR: u32 = 8;
const DEVICE_TYPE_ALL: u32 = 0xFFFF_FFFF;

/// Device limits reported back to the guest.
const DEVICE_MAX_COMPUTE_UNITS: u32 = 8;
const DEVICE_MAX_WORK_GROUP_SIZE: u64 = 256;
const DEVICE_MAX_WORK_ITEM_SIZES: [u64; 3] = [256, 256, 256];
const DEVICE_GLOBAL_MEM_SIZE: u64 = 4 * 1024 * 1024 * 1024;
const DEVICE_LOCAL_MEM_SIZE: u64 = 32 * 1024;
const DEVICE_MAX_MEM_ALLOC_SIZE: u64 = 1024 * 1024 * 1024;
const DEVICE_VENDOR_ID: u32 = 0x106B;
/// Fallback name for a host with no Metal device to ask.
const DEVICE_NAME: &str = "WIE Apple Silicon GPU";
/// Fallback image limits: the Metal 1 baseline and the 3D depth limit every Apple
/// GPU shares.
const DEVICE_IMAGE2D_MAX_EDGE: u64 = 8192;
const DEVICE_IMAGE3D_MAX_EDGE: u64 = 2048;
const DEVICE_VENDOR: &str = "WIE";
const DEVICE_VERSION: &str = "OpenCL 1.2";
const DEVICE_DRIVER_VERSION: &str = "1.2 (WIE)";
const DEVICE_PROFILE: &str = "FULL_PROFILE";
const DEVICE_OPENCL_C_VERSION: &str = "OpenCL C 1.2";
const DEVICE_EXTENSIONS: &str = "";

const PLATFORM_PROFILE: &str = "FULL_PROFILE";
const PLATFORM_VERSION: &str = "OpenCL 1.2 WIE Metal";
const PLATFORM_NAME: &str = "WIE Apple Silicon OpenCL";
const PLATFORM_VENDOR: &str = "WIE";
const PLATFORM_EXTENSIONS: &str = "";

/// Largest buffer WIE will back. This is the allocation we refuse beyond, and
/// `CL_DEVICE_MAX_MEM_ALLOC_SIZE` reports it (or the device's own maximum, when
/// that is lower, which is what [`reported_max_mem_alloc`] resolves). A guest
/// asking for more gets `CL_MEM_OBJECT_ALLOCATION_FAILURE`, the code a driver
/// returns when it cannot back the request.
const MAX_BUFFER_BYTES: usize = 256 * 1024 * 1024;
/// Largest program binary / image we will hold (bindings, not execution).
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;

// ── Info param names ────────────────────────────────────────────────────

const CL_PLATFORM_PROFILE_PARAM: u32 = 0x0900;
const CL_PLATFORM_VERSION_PARAM: u32 = 0x0901;
const CL_PLATFORM_NAME_PARAM: u32 = 0x0902;
const CL_PLATFORM_VENDOR_PARAM: u32 = 0x0903;
const CL_PLATFORM_EXTENSIONS_PARAM: u32 = 0x0904;

const CL_DEVICE_TYPE_PARAM: u32 = 0x1000;
const CL_DEVICE_VENDOR_ID_PARAM: u32 = 0x1001;
const CL_DEVICE_MAX_COMPUTE_UNITS_PARAM: u32 = 0x1002;
const CL_DEVICE_MAX_WORK_ITEM_DIMENSIONS_PARAM: u32 = 0x1003;
const CL_DEVICE_MAX_WORK_GROUP_SIZE_PARAM: u32 = 0x1004;
const CL_DEVICE_MAX_WORK_ITEM_SIZES_PARAM: u32 = 0x1005;
const CL_DEVICE_PREFERRED_VECTOR_WIDTH_CHAR_PARAM: u32 = 0x1006;
const CL_DEVICE_PREFERRED_VECTOR_WIDTH_LONG_PARAM: u32 = 0x1009;
const CL_DEVICE_PREFERRED_VECTOR_WIDTH_DOUBLE_PARAM: u32 = 0x100B;
const CL_DEVICE_MAX_CLOCK_FREQUENCY_PARAM: u32 = 0x100C;
const CL_DEVICE_ADDRESS_BITS_PARAM: u32 = 0x100D;
const CL_DEVICE_MAX_READ_IMAGE_ARGS_PARAM: u32 = 0x100E;
const CL_DEVICE_MAX_WRITE_IMAGE_ARGS_PARAM: u32 = 0x100F;
const CL_DEVICE_MAX_MEM_ALLOC_SIZE_PARAM: u32 = 0x1010;
const CL_DEVICE_IMAGE2D_MAX_WIDTH_PARAM: u32 = 0x1011;
const CL_DEVICE_IMAGE2D_MAX_HEIGHT_PARAM: u32 = 0x1012;
const CL_DEVICE_IMAGE3D_MAX_WIDTH_PARAM: u32 = 0x1013;
const CL_DEVICE_IMAGE3D_MAX_HEIGHT_PARAM: u32 = 0x1014;
const CL_DEVICE_IMAGE3D_MAX_DEPTH_PARAM: u32 = 0x1015;
const CL_DEVICE_IMAGE_SUPPORT_PARAM: u32 = 0x1016;
const CL_DEVICE_MAX_PARAMETER_SIZE_PARAM: u32 = 0x1017;
const CL_DEVICE_MEM_BASE_ADDR_ALIGN_PARAM: u32 = 0x1018;
const CL_DEVICE_MIN_DATA_TYPE_ALIGN_SIZE_PARAM: u32 = 0x1019;
const CL_DEVICE_SINGLE_FP_CONFIG_PARAM: u32 = 0x101B;
const CL_DEVICE_GLOBAL_MEM_CACHE_TYPE_PARAM: u32 = 0x101C;
const CL_DEVICE_GLOBAL_MEM_CACHELINE_SIZE_PARAM: u32 = 0x101D;
const CL_DEVICE_GLOBAL_MEM_CACHE_SIZE_PARAM: u32 = 0x101E;
const CL_DEVICE_GLOBAL_MEM_SIZE_PARAM: u32 = 0x101F;
const CL_DEVICE_MAX_CONSTANT_BUFFER_SIZE_PARAM: u32 = 0x1020;
const CL_DEVICE_MAX_CONSTANT_ARGS_PARAM: u32 = 0x1021;
const CL_DEVICE_LOCAL_MEM_TYPE_PARAM: u32 = 0x1022;
const CL_DEVICE_LOCAL_MEM_SIZE_PARAM: u32 = 0x1023;
const CL_DEVICE_ERROR_CORRECTION_SUPPORT_PARAM: u32 = 0x1024;
const CL_DEVICE_PROFILING_TIMER_RESOLUTION_PARAM: u32 = 0x1025;
const CL_DEVICE_ENDIAN_LITTLE_PARAM: u32 = 0x1026;
const CL_DEVICE_AVAILABLE_PARAM: u32 = 0x1027;
const CL_DEVICE_COMPILER_AVAILABLE_PARAM: u32 = 0x1028;
const CL_DEVICE_EXECUTION_CAPABILITIES_PARAM: u32 = 0x1029;
const CL_DEVICE_QUEUE_PROPERTIES_PARAM: u32 = 0x102A;
const CL_DEVICE_NAME_PARAM: u32 = 0x102B;
const CL_DEVICE_VENDOR_PARAM: u32 = 0x102C;
const CL_DEVICE_DRIVER_VERSION_PARAM: u32 = 0x102D;
const CL_DEVICE_PROFILE_PARAM: u32 = 0x102E;
const CL_DEVICE_VERSION_PARAM: u32 = 0x102F;
const CL_DEVICE_EXTENSIONS_PARAM: u32 = 0x1030;
const CL_DEVICE_PLATFORM_PARAM: u32 = 0x1031;
const CL_DEVICE_DOUBLE_FP_CONFIG_PARAM: u32 = 0x1032;
const CL_DEVICE_HOST_UNIFIED_MEMORY_PARAM: u32 = 0x1035;
const CL_DEVICE_OPENCL_C_VERSION_PARAM: u32 = 0x103D;
const CL_DEVICE_LINKER_AVAILABLE_PARAM: u32 = 0x103E;
const CL_DEVICE_BUILT_IN_KERNELS_PARAM: u32 = 0x103F;
const CL_DEVICE_IMAGE_MAX_BUFFER_SIZE_PARAM: u32 = 0x1040;
const CL_DEVICE_PARENT_DEVICE_PARAM: u32 = 0x1042;
const CL_DEVICE_PARTITION_MAX_SUB_DEVICES_PARAM: u32 = 0x1043;
const CL_DEVICE_REFERENCE_COUNT_PARAM: u32 = 0x1047;
const CL_DEVICE_PREFERRED_INTEROP_USER_SYNC_PARAM: u32 = 0x1048;
const CL_DEVICE_PRINTF_BUFFER_SIZE_PARAM: u32 = 0x1049;

const CL_CONTEXT_REFERENCE_COUNT_PARAM: u32 = 0x1080;
const CL_CONTEXT_DEVICES_PARAM: u32 = 0x1081;
const CL_CONTEXT_NUM_DEVICES_PARAM: u32 = 0x1082;
const CL_CONTEXT_PROPERTIES_PARAM: u32 = 0x1083;
const CL_CONTEXT_PLATFORM_PROPERTY: u64 = 0x1084;

const CL_QUEUE_CONTEXT_PARAM: u32 = 0x1090;
const CL_QUEUE_DEVICE_PARAM: u32 = 0x1091;
const CL_QUEUE_REFERENCE_COUNT_PARAM: u32 = 0x1092;
const CL_QUEUE_PROPERTIES_PARAM: u32 = 0x1093;

const CL_MEM_TYPE_PARAM: u32 = 0x1100;
const CL_MEM_FLAGS_PARAM: u32 = 0x1101;
const CL_MEM_SIZE_PARAM: u32 = 0x1102;
const CL_MEM_HOST_PTR_PARAM: u32 = 0x1103;
const CL_MEM_MAP_COUNT_PARAM: u32 = 0x1104;
const CL_MEM_REFERENCE_COUNT_PARAM: u32 = 0x1105;
const CL_MEM_CONTEXT_PARAM: u32 = 0x1106;
const CL_MEM_ASSOCIATED_MEMOBJECT_PARAM: u32 = 0x1107;
const CL_MEM_OFFSET_PARAM: u32 = 0x1108;

const CL_IMAGE_FORMAT_PARAM: u32 = 0x1110;
const CL_IMAGE_ELEMENT_SIZE_PARAM: u32 = 0x1111;
const CL_IMAGE_ROW_PITCH_PARAM: u32 = 0x1112;
const CL_IMAGE_SLICE_PITCH_PARAM: u32 = 0x1113;
const CL_IMAGE_WIDTH_PARAM: u32 = 0x1114;
const CL_IMAGE_HEIGHT_PARAM: u32 = 0x1115;
const CL_IMAGE_DEPTH_PARAM: u32 = 0x1116;
const CL_IMAGE_ARRAY_SIZE_PARAM: u32 = 0x1117;
const CL_IMAGE_BUFFER_PARAM: u32 = 0x1118;
const CL_IMAGE_NUM_MIP_LEVELS_PARAM: u32 = 0x1119;
const CL_IMAGE_NUM_SAMPLES_PARAM: u32 = 0x111A;

const CL_SAMPLER_REFERENCE_COUNT_PARAM: u32 = 0x1150;
const CL_SAMPLER_CONTEXT_PARAM: u32 = 0x1151;
const CL_SAMPLER_NORMALIZED_COORDS_PARAM: u32 = 0x1152;
const CL_SAMPLER_ADDRESSING_MODE_PARAM: u32 = 0x1153;
const CL_SAMPLER_FILTER_MODE_PARAM: u32 = 0x1154;

const CL_PROGRAM_REFERENCE_COUNT_PARAM: u32 = 0x1160;
const CL_PROGRAM_CONTEXT_PARAM: u32 = 0x1161;
const CL_PROGRAM_NUM_DEVICES_PARAM: u32 = 0x1162;
const CL_PROGRAM_DEVICES_PARAM: u32 = 0x1163;
const CL_PROGRAM_SOURCE_PARAM: u32 = 0x1164;
const CL_PROGRAM_BINARY_SIZES_PARAM: u32 = 0x1165;
const CL_PROGRAM_BINARIES_PARAM: u32 = 0x1166;
const CL_PROGRAM_NUM_KERNELS_PARAM: u32 = 0x1167;
const CL_PROGRAM_KERNEL_NAMES_PARAM: u32 = 0x1168;

const CL_PROGRAM_BUILD_STATUS_PARAM: u32 = 0x1181;
const CL_PROGRAM_BUILD_OPTIONS_PARAM: u32 = 0x1182;
const CL_PROGRAM_BUILD_LOG_PARAM: u32 = 0x1183;

const CL_KERNEL_FUNCTION_NAME_PARAM: u32 = 0x1190;
const CL_KERNEL_NUM_ARGS_PARAM: u32 = 0x1191;
const CL_KERNEL_CONTEXT_PARAM: u32 = 0x1192;
const CL_KERNEL_PROGRAM_PARAM: u32 = 0x1193;
const CL_KERNEL_ATTRIBUTES_PARAM: u32 = 0x1194;

const CL_KERNEL_WORK_GROUP_SIZE_PARAM: u32 = 0x11B0;
const CL_KERNEL_COMPILE_WORK_GROUP_SIZE_PARAM: u32 = 0x11B1;
const CL_KERNEL_LOCAL_MEM_SIZE_PARAM: u32 = 0x11B2;
const CL_KERNEL_PREFERRED_WORK_GROUP_SIZE_MULTIPLE_PARAM: u32 = 0x11B3;
const CL_KERNEL_PRIVATE_MEM_SIZE_PARAM: u32 = 0x11B4;

const CL_EVENT_COMMAND_QUEUE_PARAM: u32 = 0x11D0;
const CL_EVENT_COMMAND_TYPE_PARAM: u32 = 0x11D1;
const CL_EVENT_REFERENCE_COUNT_PARAM: u32 = 0x11D2;
const CL_EVENT_COMMAND_EXECUTION_STATUS_PARAM: u32 = 0x11D3;
const CL_EVENT_CONTEXT_PARAM: u32 = 0x11D4;

const CL_PROFILING_COMMAND_QUEUED: u32 = 0x1280;
const CL_PROFILING_COMMAND_SUBMIT: u32 = 0x1281;
const CL_PROFILING_COMMAND_START: u32 = 0x1282;
const CL_PROFILING_COMMAND_END: u32 = 0x1283;

// ── Enumerated values ───────────────────────────────────────────────────

/// `cl_command_type` values for the commands WIE reports through
/// `clGetEventInfo`.
const CL_COMMAND_NDRANGE_KERNEL: u32 = 0x11F0;
const CL_COMMAND_TASK: u32 = 0x11F1;
const CL_COMMAND_NATIVE_KERNEL: u32 = 0x11F2;
const CL_COMMAND_READ_BUFFER: u32 = 0x11F3;
const CL_COMMAND_WRITE_BUFFER: u32 = 0x11F4;
const CL_COMMAND_COPY_BUFFER: u32 = 0x11F5;
const CL_COMMAND_READ_IMAGE: u32 = 0x11F6;
const CL_COMMAND_WRITE_IMAGE: u32 = 0x11F7;
const CL_COMMAND_COPY_IMAGE: u32 = 0x11F8;
const CL_COMMAND_COPY_IMAGE_TO_BUFFER: u32 = 0x11F9;
const CL_COMMAND_COPY_BUFFER_TO_IMAGE: u32 = 0x11FA;
const CL_COMMAND_MAP_BUFFER: u32 = 0x11FB;
const CL_COMMAND_MAP_IMAGE: u32 = 0x11FC;
const CL_COMMAND_UNMAP_MEM_OBJECT: u32 = 0x11FD;
const CL_COMMAND_MARKER: u32 = 0x11FE;
const CL_COMMAND_READ_BUFFER_RECT: u32 = 0x1201;
const CL_COMMAND_WRITE_BUFFER_RECT: u32 = 0x1202;
const CL_COMMAND_COPY_BUFFER_RECT: u32 = 0x1203;
const CL_COMMAND_USER: u32 = 0x1204;
const CL_COMMAND_BARRIER: u32 = 0x1205;
const CL_COMMAND_MIGRATE_MEM_OBJECTS: u32 = 0x1206;
const CL_COMMAND_FILL_BUFFER: u32 = 0x1207;
const CL_COMMAND_FILL_IMAGE: u32 = 0x1208;

/// `cl_build_status` values (also what `clGetProgramBuildInfo` reports).
const CL_BUILD_SUCCESS: i32 = 0;
const CL_BUILD_NONE: i32 = -1;
const CL_BUILD_ERROR: i32 = -2;

/// `cl_event` execution status.
const CL_COMPLETE: i32 = 0;
const CL_SUBMITTED: i32 = 1;

/// `cl_mem_flags` bits WIE honours.
const CL_MEM_WRITE_ONLY: u32 = 1 << 1;
const CL_MEM_READ_ONLY: u32 = 1 << 2;
const CL_MEM_USE_HOST_PTR: u32 = 1 << 3;
const CL_MEM_ALLOC_HOST_PTR: u32 = 1 << 4;
const CL_MEM_COPY_HOST_PTR: u32 = 1 << 5;

/// `CL_QUEUE_*` property bits.
const CL_QUEUE_OUT_OF_ORDER_EXEC_MODE_ENABLE: u64 = 1 << 0;
const CL_QUEUE_PROFILING_ENABLE: u64 = 1 << 1;

/// `cl_mem_object_type` values.
const CL_MEM_OBJECT_BUFFER: u32 = 0x10F0;
const CL_MEM_OBJECT_IMAGE2D: u32 = 0x10F1;
const CL_MEM_OBJECT_IMAGE3D: u32 = 0x10F2;

/// `cl_buffer_create_type`.
const CL_BUFFER_CREATE_TYPE_REGION: u32 = 0x1220;

/// The one image format WIE reports: 8-bit RGBA.
const CL_RGBA: u32 = 0x10B5;
const CL_UNORM_INT8: u32 = 0x10D2;

/// Largest kernel-argument payload WIE records (a kernel argument is a scalar or
/// a handle, never a buffer).
const MAX_KERNEL_ARG_BYTES: u64 = 1024;
/// Highest kernel argument index WIE accepts.
const MAX_KERNEL_ARGS: u64 = 16;
/// Bound on a guest-supplied string read (kernel names, build options).
const MAX_STRING_BYTES: usize = 64 * 1024;
/// Bound on a guest-supplied object-list read.
const MAX_LIST_ENTRIES: u64 = 1024;

// ── State records ───────────────────────────────────────────────────────

/// A live `cl_context`.
#[derive(Debug, Clone)]
struct ContextRecord {
    devices: Vec<u64>,
    properties: Vec<u64>,
    refcount: u32,
}

/// A live `cl_command_queue`.
#[derive(Debug, Clone, Copy)]
struct QueueRecord {
    context: u64,
    device: u64,
    properties: u64,
    refcount: u32,
}

/// A buffer's bytes: GPU-mapped memory when the host has a GPU, host memory when
/// it does not.
///
/// The [`Self::Gpu`] variant is a `safe_metal::buffer::Buffer` in
/// `StorageMode::Shared`, which on Apple silicon is the same physical memory the
/// Metal device maps. `Shared` is also what makes the CPU-side
/// `Buffer::write`/`Buffer::read` legal, which is exactly how every enqueue is
/// implemented: the guest's bytes are copied through the memory the GPU sees,
/// not around it.
///
/// The [`Self::Cpu`] variant is not a placeholder for a missing feature — it is
/// the non-macOS and headless-Mac answer, and it keeps every API's semantics
/// identical apart from where the bytes live. Both variants are byte-indexed and
/// range-checked, and a clone shares one GPU allocation rather than copying it.
#[derive(Debug, Clone)]
enum BufferStorage {
    /// Host memory.
    Cpu(Vec<u8>),
    /// GPU-mapped memory, shared between clones of the record that owns it.
    #[cfg(target_os = "macos")]
    Gpu(std::sync::Arc<safe_metal::buffer::Buffer>),
}

/// Bytes written per call while zeroing a fresh GPU buffer, so `clCreateBuffer`
/// needs one chunk-sized scratch instead of an allocation-sized one.
const ZERO_CHUNK_BYTES: u64 = 1 << 20;

impl BufferStorage {
    /// Back `len` bytes with `initial` copied in, when the caller has it.
    ///
    /// A buffer created without `CL_MEM_COPY_HOST_PTR` still reads back zeros:
    /// Metal leaves a new buffer undefined, and a guest is entitled to read a
    /// buffer it allocated before writing it, so the create path pays one
    /// zeroing pass rather than every read paying for the surprise.
    fn allocate(len: usize, initial: Option<&[u8]>) -> Self {
        #[cfg(target_os = "macos")]
        if let Some(storage) = Self::allocate_on_gpu(len, initial) {
            return storage;
        }
        let mut bytes = vec![0_u8; len];
        if let Some(source) = initial {
            let copy = source.len().min(bytes.len());
            if let (Some(target), Some(data)) = (bytes.get_mut(..copy), source.get(..copy)) {
                target.copy_from_slice(data);
            }
        }
        Self::Cpu(bytes)
    }

    /// The GPU variant, or `None` when this host has no Metal device, the request
    /// is larger than the device's maximum buffer, or Metal refused the
    /// allocation — each of which falls back to host memory rather than failing
    /// the guest's `clCreateBuffer`.
    #[cfg(target_os = "macos")]
    fn allocate_on_gpu(len: usize, initial: Option<&[u8]>) -> Option<Self> {
        use safe_metal::buffer::{Buffer, StorageMode};

        let gpu = crate::gpu::shared_gpu()?;
        let device = gpu.device();
        let length = u64::try_from(len).ok()?;
        if length > device.max_buffer_length() {
            return None;
        }
        let buffer = match initial.filter(|bytes| !bytes.is_empty()) {
            // `COPY_HOST_PTR` is the one flag with defined copy-in semantics, and
            // it is the only way Metal populates a buffer at creation.
            Some(bytes) => Buffer::with_data(device, bytes, StorageMode::Shared).ok()?,
            None => {
                let buffer = Buffer::new(device, length, StorageMode::Shared).ok()?;
                zero_gpu(&buffer, length)?;
                buffer
            }
        };
        Some(Self::Gpu(std::sync::Arc::new(buffer)))
    }

    /// Length in bytes.
    fn len(&self) -> usize {
        match self {
            Self::Cpu(bytes) => bytes.len(),
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => usize::try_from(buffer.len()).unwrap_or(usize::MAX),
        }
    }

    /// Bytes `start..end`, or `None` when the range is outside the buffer or the
    /// GPU refused the read.
    fn read_range(&self, start: usize, end: usize) -> Option<Vec<u8>> {
        let len = end.checked_sub(start)?;
        match self {
            Self::Cpu(bytes) => bytes.get(start..end).map(<[u8]>::to_vec),
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => {
                let offset = u64::try_from(start).ok()?;
                let mut out = vec![0_u8; len];
                // Non-zero on a read of storage the CPU cannot map (a `Private`
                // buffer, which this module never allocates) as well as on a range
                // past the end.
                buffer.read(offset, out.as_mut_slice()).ok()?;
                Some(out)
            }
        }
    }

    /// Copy `bytes` in at byte `start`; `false` means the range is outside the
    /// buffer or the GPU refused the write.
    fn write_range(&mut self, start: usize, bytes: &[u8]) -> bool {
        match self {
            Self::Cpu(data) => {
                let Some(end) = start.checked_add(bytes.len()) else {
                    return false;
                };
                let Some(slot) = data.get_mut(start..end) else {
                    return false;
                };
                slot.copy_from_slice(bytes);
                true
            }
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => match u64::try_from(start) {
                Ok(offset) => buffer.write(offset, bytes).is_ok(),
                Err(_) => false,
            },
        }
    }

    /// Repeat `pattern` across the `size` bytes from `start`.
    fn fill_range(&mut self, start: usize, size: usize, pattern: &[u8]) -> bool {
        if pattern.is_empty() {
            return false;
        }
        let block: Vec<u8> = pattern.iter().copied().cycle().take(size).collect();
        self.write_range(start, &block)
    }
}

/// Zero a freshly allocated GPU buffer in chunks.
///
/// Metal documents a new buffer's contents as undefined, so this is the one
/// place that makes `clCreateBuffer` hand back zeros.
#[cfg(target_os = "macos")]
fn zero_gpu(buffer: &safe_metal::buffer::Buffer, length: u64) -> Option<()> {
    let zeros = vec![0_u8; usize::try_from(ZERO_CHUNK_BYTES).ok()?];
    let mut offset = 0_u64;
    while offset < length {
        let remaining = length.saturating_sub(offset);
        let chunk = remaining.min(ZERO_CHUNK_BYTES);
        let slice = zeros.get(..usize::try_from(chunk).ok()?)?;
        buffer.write(offset, slice).ok()?;
        offset = offset.saturating_add(chunk);
    }
    Some(())
}

/// A live `cl_mem` created by `clCreateBuffer` / `clCreateSubBuffer`.
#[derive(Debug, Clone)]
struct BufferRecord {
    context: u64,
    flags: u32,
    /// Backing store: the bytes `clEnqueueRead/Write/Copy/FillBuffer` act on.
    data: BufferStorage,
    host_ptr: u64,
    refcount: u32,
    /// Parent `cl_mem` for a sub-buffer, and the sub-buffer's offset in it.
    parent: u64,
    parent_offset: u64,
    map_count: u32,
    /// Outstanding `clEnqueueMapBuffer` staging, cleared by unmap.
    mapping: Option<Mapping>,
}

/// A live `cl_mem` created by `clCreateImage*`.
#[derive(Debug, Clone)]
struct ImageRecord {
    context: u64,
    flags: u32,
    format: ImageFormat,
    width: u64,
    height: u64,
    depth: u64,
    row_pitch: u64,
    slice_pitch: u64,
    data: Vec<u8>,
    refcount: u32,
    map_count: u32,
    mapping: Option<Mapping>,
}

/// The `cl_image_format` a host-side image was created with.
#[derive(Debug, Clone, Copy)]
struct ImageFormat {
    channel_order: u32,
    channel_type: u32,
}

impl ImageFormat {
    /// Bytes in one pixel, or `None` when WIE does not know the format (the
    /// caller turns that into `CL_INVALID_IMAGE_FORMAT_DESCRIPTOR`).
    fn pixel_bytes(self) -> Option<usize> {
        let channels: usize = match self.channel_order {
            // R, A, INTENSITY, LUMINANCE
            0x10B0 | 0x10B1 | 0x10B8 | 0x10B9 => 1,
            // RG, RA, RGx
            0x10B2 | 0x10B3 | 0x10BB => 2,
            // RGB
            0x10B4 => 3,
            // RGBA, BGRA, ARGB, RGBx
            0x10B5 | 0x10B6 | 0x10B7 | 0x10BC => 4,
            _ => return None,
        };
        let element: usize = match self.channel_type {
            // SNORM_INT8, UNORM_INT8, SIGNED_INT8, UNSIGNED_INT8
            0x10D0 | 0x10D2 | 0x10D7 | 0x10DA => 1,
            // SNORM_INT16, UNORM_INT16, ..._SHORT_565/555, SIGNED/UNSIGNED_INT16,
            // HALF_FLOAT
            0x10D1 | 0x10D3 | 0x10D4 | 0x10D5 | 0x10D8 | 0x10DB | 0x10DD => 2,
            // UNORM_INT_101010, SIGNED_INT32, UNSIGNED_INT32, FLOAT
            0x10D6 | 0x10D9 | 0x10DC | 0x10DE => 4,
            _ => return None,
        };
        channels.checked_mul(element)
    }

    fn to_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.channel_order.to_le_bytes());
        out.extend_from_slice(&self.channel_type.to_le_bytes());
        out
    }
}

/// A guest-addressable staging region handed out by `clEnqueueMap*`.
#[derive(Debug, Clone, Copy)]
struct Mapping {
    guest_ptr: u64,
    offset: u64,
    len: u64,
}

/// A live `cl_sampler`.
#[derive(Debug, Clone, Copy)]
struct SamplerRecord {
    context: u64,
    normalized_coords: u32,
    addressing_mode: u32,
    filter_mode: u32,
    refcount: u32,
}

/// A program's compiled Metal library, when the build reached one.
///
/// The record keeps one shape on every target; only macOS can ever fill the
/// field, because `safe-metal` does not compile elsewhere. Nothing here decides a
/// build result — [`gate_source`] does that — so a missing library is a
/// limitation of the translation, never a failure the guest sees.
#[derive(Debug, Clone, Default)]
struct CompiledLibrary {
    #[cfg(target_os = "macos")]
    msl: Option<std::sync::Arc<safe_metal::library::Library>>,
}

impl CompiledLibrary {
    /// Translate `source` to the Metal shading language and let Metal compile it.
    ///
    /// Best effort by design: no Metal device, a construct the rewrite cannot
    /// map, and Metal's own rejection all leave the program built and merely
    /// un-translated.
    #[cfg(target_os = "macos")]
    fn compile(source: &str) -> Self {
        use safe_metal::library::{CompileOptions, Library};

        let Some(gpu) = crate::gpu::shared_gpu() else {
            return Self::default();
        };
        let msl = translate_to_msl(source);
        match Library::from_source(gpu.device(), &msl, &CompileOptions::default()) {
            Ok(library) => Self {
                msl: Some(std::sync::Arc::new(library)),
            },
            // Metal's diagnostic names the line the rewrite could not map, which
            // is the one thing that makes a failed translation debuggable.
            Err(error) => {
                tracing::debug!(target: "wieopencl", diagnostic = ?error, "OpenCL C to MSL: no library");
                Self::default()
            }
        }
    }

    /// Off macOS no MSL can be compiled at all, so there is nothing to try.
    #[cfg(not(target_os = "macos"))]
    fn compile(_source: &str) -> Self {
        Self::default()
    }

    /// Whether the compiled library defines `name`, or `None` when no library was
    /// produced.
    ///
    /// Only ever widens what `clCreateKernel` accepts: a name Metal kept is a name
    /// the program declares, even when [`scan_kernel_names`] missed it.
    #[cfg(target_os = "macos")]
    fn declares(&self, name: &str) -> Option<bool> {
        self.msl
            .as_deref()
            .map(|library| library.function(name).is_ok())
    }

    /// Off macOS there is no library to ask, so nothing is known about the name.
    #[cfg(not(target_os = "macos"))]
    fn declares(&self, _name: &str) -> Option<bool> {
        None
    }
}

/// Rewrite an OpenCL C program into the Metal shading language.
///
/// The rewrite is deliberately vocabulary-sized: the address-space and function
/// qualifiers OpenCL C spells with a leading `__` are the ones MSL names
/// differently but means the same, so those are the ones translated. Everything
/// past that — `[[buffer(n)]]` bindings, `barrier`, the `get_*_id` builtins,
/// vector literal rules — is beyond a text rewrite, and Metal's own diagnostic
/// (logged when the compile fails) is what says the translation fell short.
fn translate_to_msl(source: &str) -> String {
    let mut msl = String::from("#include <metal_stdlib>\nusing namespace metal;\n");
    for line in source.lines() {
        msl.push_str(&translate_line(line));
        msl.push('\n');
    }
    msl
}

/// Keyword map for [`translate_to_msl`], longest first so `__kernel` is not
/// matched as `kernel` inside a longer token.
const MSL_KEYWORDS: [(&str, &str); 7] = [
    ("__kernel", "kernel"),
    ("__global", "device"),
    ("__local", "threadgroup"),
    ("__constant", "constant"),
    ("__private", "thread"),
    ("__read_only", ""),
    ("__write_only", ""),
];

/// Replace whole OpenCL C keywords with their MSL spelling in one source line.
///
/// Token-aware rather than `str::replace`, so `my__global_index` keeps its name
/// and only a keyword standing on its own becomes an address space.
fn translate_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut previous: Option<char> = None;
    while !rest.is_empty() {
        let at_token_start = previous.is_none_or(|c| !c.is_alphanumeric() && c != '_');
        let keyword = MSL_KEYWORDS.iter().copied().find(|(opencl, _)| {
            at_token_start
                && rest.starts_with(opencl)
                && ends_token(rest.get(opencl.len()..).unwrap_or(""))
        });
        let Some((opencl, msl)) = keyword else {
            let Some(ch) = rest.chars().next() else {
                break;
            };
            out.push(ch);
            previous = Some(ch);
            rest = rest.get(ch.len_utf8()..).unwrap_or("");
            continue;
        };
        let tail = rest.get(opencl.len()..).unwrap_or("");
        out.push_str(msl);
        // A qualifier translated to nothing (`__read_only`) must not leave the
        // space that followed it behind.
        rest = if msl.is_empty() {
            tail.get(tail.len().saturating_sub(tail.trim_start().len())..)
                .unwrap_or("")
        } else {
            tail
        };
        previous = msl.chars().next_back().or(previous);
    }
    out
}

/// Whether `tail` begins at a token boundary, i.e. the keyword ended here.
fn ends_token(tail: &str) -> bool {
    tail.chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
}

/// A live `cl_program`: source text plus the last build result.
#[derive(Debug, Clone)]
struct ProgramRecord {
    context: u64,
    source: String,
    binaries: Vec<Vec<u8>>,
    options: String,
    build_status: i32,
    build_log: String,
    /// Kernel names the program declares (`__kernel` scan, or the built-in list
    /// `clCreateProgramWithBuiltInKernels` was given).
    kernels: Vec<String>,
    /// The kernels as Metal compiled them, when the build reached a library.
    library: CompiledLibrary,
    refcount: u32,
}

/// A live `cl_kernel`: the program it came from plus its recorded arguments.
#[derive(Debug, Clone)]
struct KernelRecord {
    program: u64,
    context: u64,
    name: String,
    /// One slot per argument index, holding the raw bytes `clSetKernelArg` was
    /// given so a scalar or a handle value round-trips unchanged; `None` means
    /// "not yet set".
    args: Vec<Option<Vec<u8>>>,
    refcount: u32,
}

/// A live `cl_event`.
#[derive(Debug, Clone)]
struct EventRecord {
    context: u64,
    queue: u64,
    command_type: u32,
    status: i32,
    refcount: u32,
    /// User events (`clCreateUserEvent`) accept `clSetUserEventStatus`.
    user: bool,
    /// Queued / submit / start / end stamps in nanoseconds.
    profiling: [u64; 4],
    callbacks: Vec<(u64, u64)>,
}

/// Every OpenCL object WIE tracks.
///
/// Reached as `ctx.state.opencl()`. Handles are keys into exactly one of the
/// per-type tables, which is what makes a handle passed to the wrong API a clean
/// `CL_INVALID_*` rather than a wild pointer.
#[derive(Debug)]
pub struct OpenClState {
    next_handle: u64,
    clock: u64,
    contexts: HashMap<u64, ContextRecord>,
    queues: HashMap<u64, QueueRecord>,
    buffers: HashMap<u64, BufferRecord>,
    images: HashMap<u64, ImageRecord>,
    samplers: HashMap<u64, SamplerRecord>,
    programs: HashMap<u64, ProgramRecord>,
    kernels: HashMap<u64, KernelRecord>,
    events: HashMap<u64, EventRecord>,
}

impl Default for OpenClState {
    fn default() -> Self {
        Self {
            next_handle: FIRST_OBJECT_HANDLE,
            // Profiling stamps are nanosecond-shaped and monotonic; the absolute
            // epoch is meaningless because nothing compares it to host time.
            clock: 1_000_000_000,
            contexts: HashMap::new(),
            queues: HashMap::new(),
            buffers: HashMap::new(),
            images: HashMap::new(),
            samplers: HashMap::new(),
            programs: HashMap::new(),
            kernels: HashMap::new(),
            events: HashMap::new(),
        }
    }
}

impl OpenClState {
    fn alloc_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(HANDLE_STRIDE);
        handle
    }

    /// Advance the profiling clock by one millisecond and return the stamp.
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.saturating_add(1_000_000);
        self.clock
    }

    fn has_context(&self, handle: u64) -> bool {
        self.contexts.contains_key(&handle)
    }

    fn has_queue(&self, handle: u64) -> bool {
        self.queues.contains_key(&handle)
    }

    fn has_event(&self, handle: u64) -> bool {
        self.events.contains_key(&handle)
    }

    fn queue_context(&self, handle: u64) -> Option<u64> {
        self.queues.get(&handle).map(|queue| queue.context)
    }

    /// Bytes `start..end` of buffer `handle`, read through the GPU when the buffer
    /// lives in GPU memory.
    ///
    /// `None` covers both "no such buffer" and "range outside it", which the
    /// callers already answer with the same `CL_INVALID_*`.
    fn read_buffer(&self, handle: u64, start: usize, end: usize) -> Option<Vec<u8>> {
        self.buffers
            .get(&handle)
            .and_then(|record| record.data.read_range(start, end))
    }

    /// Copy `bytes` into buffer `handle` at byte `start`.
    fn write_buffer(&mut self, handle: u64, start: usize, bytes: &[u8]) -> bool {
        self.buffers
            .get_mut(&handle)
            .is_some_and(|record| record.data.write_range(start, bytes))
    }

    /// Repeat `pattern` across buffer `handle`'s `size` bytes from `start`.
    fn fill_buffer(&mut self, handle: u64, start: usize, size: usize, pattern: &[u8]) -> bool {
        self.buffers
            .get_mut(&handle)
            .is_some_and(|record| record.data.fill_range(start, size, pattern))
    }
}

crate::soft_dispatch::soft_exports! {
    // Program build / link
    ("clbuildprogram", handle_cl_build_program),
    ("clcompileprogram", handle_cl_compile_program),
    ("cllinkprogram", handle_cl_link_program),
    ("clunloadcompiler", handle_cl_success),
    ("clunloadplatformcompiler", handle_cl_success),
    // Contexts and queues
    ("clcreatecontext", handle_cl_create_context),
    ("clcreatecontextfromtype", handle_cl_create_context_from_type),
    ("clcreatecommandqueue", handle_cl_create_command_queue),
    ("clretaincontext", handle_cl_retain_context),
    ("clreleasecontext", handle_cl_release_context),
    ("clretaincommandqueue", handle_cl_retain_command_queue),
    ("clreleasecommandqueue", handle_cl_release_command_queue),
    ("clgetcontextinfo", handle_cl_get_context_info),
    ("clgetcommandqueueinfo", handle_cl_get_command_queue_info),
    ("clsetcommandqueueproperty", handle_cl_set_command_queue_property),
    // Memory objects
    ("clcreatebuffer", handle_cl_create_buffer),
    ("clcreatesubbuffer", handle_cl_create_sub_buffer),
    ("clretainmemobject", handle_cl_retain_mem_object),
    ("clreleasememobject", handle_cl_release_mem_object),
    ("clgetmemobjectinfo", handle_cl_get_mem_object_info),
    ("clsetmemobjectdestructorcallback", handle_cl_set_mem_object_destructor_callback),
    ("clenqueuewritebuffer", handle_cl_enqueue_write_buffer),
    ("clenqueuereadbuffer", handle_cl_enqueue_read_buffer),
    ("clenqueuecopybuffer", handle_cl_enqueue_copy_buffer),
    ("clenqueuefillbuffer", handle_cl_enqueue_fill_buffer),
    ("clenqueuewritebufferrect", handle_cl_enqueue_write_buffer_rect),
    ("clenqueuereadbufferrect", handle_cl_enqueue_read_buffer_rect),
    ("clenqueuecopybufferrect", handle_cl_enqueue_copy_buffer_rect),
    ("clenqueuemapbuffer", handle_cl_enqueue_map_buffer),
    ("clenqueueunmapmemobject", handle_cl_enqueue_unmap_mem_object),
    // Images
    ("clcreateimage", handle_cl_create_image),
    ("clcreateimage2d", handle_cl_create_image2d),
    ("clcreateimage3d", handle_cl_create_image3d),
    ("clgetimageinfo", handle_cl_get_image_info),
    ("clgetsupportedimageformats", handle_cl_get_supported_image_formats),
    ("clenqueuewriteimage", handle_cl_enqueue_write_image),
    ("clenqueuereadimage", handle_cl_enqueue_read_image),
    ("clenqueuecopyimage", handle_cl_enqueue_copy_image),
    ("clenqueuefillimage", handle_cl_enqueue_fill_image),
    ("clenqueuecopybuffertoimage", handle_cl_enqueue_copy_buffer_to_image),
    ("clenqueuecopyimagetobuffer", handle_cl_enqueue_copy_image_to_buffer),
    ("clenqueuemapimage", handle_cl_enqueue_map_image),
    // Platform and device queries
    ("clgetplatformids", handle_cl_get_platform_ids),
    ("clgetplatforminfo", handle_cl_get_platform_info),
    ("clgetdeviceids", handle_cl_get_device_ids),
    ("clgetdeviceinfo", handle_cl_get_device_info),
    ("clretaindevice", handle_cl_success),
    ("clreleasedevice", handle_cl_success),
    ("clcreatesubdevices", handle_cl_create_sub_devices),
    ("clgetextensionfunctionaddress", handle_cl_get_extension_function_address),
    ("clgetextensionfunctionaddressforplatform", handle_cl_get_extension_function_address_for_platform),
    // Programs
    ("clcreateprogramwithsource", handle_cl_create_program_with_source),
    ("clcreateprogramwithbinary", handle_cl_create_program_with_binary),
    ("clcreateprogramwithbuiltinkernels", handle_cl_create_program_with_builtin_kernels),
    ("clretainprogram", handle_cl_retain_program),
    ("clreleaseprogram", handle_cl_release_program),
    ("clgetprograminfo", handle_cl_get_program_info),
    ("clgetprogrambuildinfo", handle_cl_get_program_build_info),
    // Kernels
    ("clcreatekernel", handle_cl_create_kernel),
    ("clcreatekernelsinprogram", handle_cl_create_kernels_in_program),
    ("clretainkernel", handle_cl_retain_kernel),
    ("clreleasekernel", handle_cl_release_kernel),
    ("clsetkernelarg", handle_cl_set_kernel_arg),
    ("clgetkernelinfo", handle_cl_get_kernel_info),
    ("clgetkernelworkgroupinfo", handle_cl_get_kernel_work_group_info),
    ("clgetkernelarginfo", handle_cl_get_kernel_arg_info),
    ("clenqueuendrangekernel", handle_cl_enqueue_ndrange_kernel),
    ("clenqueuetask", handle_cl_enqueue_task),
    ("clenqueuenativekernel", handle_cl_enqueue_native_kernel),
    // Samplers
    ("clcreatesampler", handle_cl_create_sampler),
    ("clretainsampler", handle_cl_retain_sampler),
    ("clreleasesampler", handle_cl_release_sampler),
    ("clgetsamplerinfo", handle_cl_get_sampler_info),
    // Events, markers, and flushing
    ("clcreateuserevent", handle_cl_create_user_event),
    ("clsetusereventstatus", handle_cl_set_user_event_status),
    ("clseteventcallback", handle_cl_set_event_callback),
    ("clretainevent", handle_cl_retain_event),
    ("clreleaseevent", handle_cl_release_event),
    ("clgeteventinfo", handle_cl_get_event_info),
    ("clgeteventprofilinginfo", handle_cl_get_event_profiling_info),
    ("clwaitforevents", handle_cl_wait_for_events),
    ("clenqueuemarker", handle_cl_enqueue_marker),
    ("clenqueuemarkerwithwaitlist", handle_cl_enqueue_marker_with_wait_list),
    ("clenqueuebarrier", handle_cl_enqueue_barrier),
    ("clenqueuebarrierwithwaitlist", handle_cl_enqueue_barrier_with_wait_list),
    ("clenqueuewaitforevents", handle_cl_enqueue_wait_for_events),
    ("clenqueuemigratememobjects", handle_cl_enqueue_migrate_mem_objects),
    ("clflush", handle_cl_flush),
    ("clfinish", handle_cl_finish),
    // CL/GL sharing
    ("clcreatefromglbuffer", handle_cl_create_from_gl_buffer),
    ("clcreatefromgltexture", handle_cl_create_from_gl_texture),
    ("clcreatefromgltexture2d", handle_cl_create_from_gl_texture),
    ("clcreatefromgltexture3d", handle_cl_create_from_gl_texture),
    ("clcreatefromglrenderbuffer", handle_cl_create_from_gl_render_buffer),
    ("clenqueueacquireglobjects", handle_cl_enqueue_acquire_gl_objects),
    ("clenqueuereleaseglobjects", handle_cl_enqueue_release_gl_objects),
    ("clgetglobjectinfo", handle_cl_get_gl_object_info),
    ("clgetgltextureinfo", handle_cl_get_gl_texture_info),
}

/// Dispatch an `OPENCL.dll` export.
///
/// Soft dispatch: the export name the loader resolved *is* the key, so this is
/// the same linear scan every soft DLL uses (cold path — an OpenCL guest reaches
/// the host through `GetProcAddress` once per entry point).
pub fn dispatch_opencl(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Small helpers ───────────────────────────────────────────────────────

/// A `cl_int` return value as the guest sees it: the two's-complement 32-bit
/// pattern, zero-extended so `EAX` carries the code and the sign bit survives.
fn cl_code(code: i32) -> u64 {
    u64::from(u32::from_le_bytes(code.to_le_bytes()))
}

/// Canonical tail for a handler that reports a status code.
fn finish_code(ctx: &mut HandlerContext<'_>, code: i32) -> Result<WinApiHandlerResult> {
    ctx.finish(cl_code(code))
}

/// The `CL_SUCCESS` tail — most mutations have nothing to hand back.
fn handle_cl_success(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_code(ctx, CL_SUCCESS)
}

/// Report a create failure the OpenCL way: write the error to `errcode_ret` and
/// return a null handle.
fn fail_create(
    ctx: &mut HandlerContext<'_>,
    errcode_ret: u64,
    code: i32,
) -> Result<WinApiHandlerResult> {
    if errcode_ret != 0 {
        write_i32(&mut *ctx.engine, errcode_ret, code)?;
    }
    ctx.finish(0)
}

/// Report a create success: `CL_SUCCESS` to `errcode_ret`, the new handle in RAX.
fn succeed_create(
    ctx: &mut HandlerContext<'_>,
    errcode_ret: u64,
    handle: u64,
) -> Result<WinApiHandlerResult> {
    if errcode_ret != 0 {
        write_i32(&mut *ctx.engine, errcode_ret, CL_SUCCESS)?;
    }
    ctx.finish(handle)
}

/// The `clGet*Info` tail: copy `payload` to `param_value` when the guest asked
/// for it, always report the payload size, and reject a short buffer with
/// `CL_INVALID_VALUE` (the spec's answer, not a truncation).
fn deliver(
    ctx: &mut HandlerContext<'_>,
    param_value: u64,
    param_value_size: u64,
    param_value_size_ret: u64,
    payload: &[u8],
) -> Result<WinApiHandlerResult> {
    let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    if param_value != 0 {
        if param_value_size < len {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        write_bytes(&mut *ctx.engine, param_value, payload)?;
    }
    if param_value_size_ret != 0 {
        write_u64(&mut *ctx.engine, param_value_size_ret, len)?;
    }
    finish_code(ctx, CL_SUCCESS)
}

fn bytes_u32(value: u32) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

fn bytes_i32(value: i32) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

fn bytes_u64(value: u64) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

fn bytes_size_t(values: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len().saturating_mul(8));
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

fn bytes_str(text: &str) -> Vec<u8> {
    let mut out = text.as_bytes().to_vec();
    out.push(0);
    out
}

/// Read `count` 8-byte words (pointers, `size_t`s, or handle arrays) from the
/// guest, walking a cursor so no index arithmetic can overflow.
fn read_word_array(ctx: &mut HandlerContext<'_>, address: u64, count: usize) -> Result<Vec<u64>> {
    let mut out = Vec::with_capacity(count);
    let mut cursor = address;
    for _ in 0..count {
        out.push(read_u64(&mut *ctx.engine, cursor)?);
        cursor = cursor.wrapping_add(8);
    }
    Ok(out)
}

/// Read a guest C string, bounded — a kernel name or build-options list never
/// legitimately exceeds a few KiB.
fn read_c_string(ctx: &mut HandlerContext<'_>, address: u64) -> Result<String> {
    read_ansi_lossy(&mut *ctx.engine, address, MAX_STRING_BYTES)
}

/// Clamp a guest-supplied list length so a bogus count cannot allocate.
fn bounded(count: u64) -> usize {
    usize::try_from(count.min(MAX_LIST_ENTRIES)).unwrap_or(0)
}

/// `(start, end)` bounds of `[offset, offset + len)` in a host-backed object, or
/// `None` when the request runs past the end (the caller answers
/// `CL_INVALID_VALUE`).
fn object_range(offset: u64, len: u64) -> Option<(usize, usize)> {
    let end = offset.checked_add(len)?;
    let start = usize::try_from(offset).ok()?;
    let end = usize::try_from(end).ok()?;
    Some((start, end))
}

/// `clRetain*` for any object table.
fn retain_in<T>(
    map: &mut HashMap<u64, T>,
    handle: u64,
    refcount: impl Fn(&mut T) -> &mut u32,
) -> bool {
    let Some(entry) = map.get_mut(&handle) else {
        return false;
    };
    let count = refcount(entry);
    *count = count.saturating_add(1);
    true
}

/// `clRelease*` for any object table: drop the reference, destroy at zero.
fn release_in<T>(
    map: &mut HashMap<u64, T>,
    handle: u64,
    refcount: impl Fn(&mut T) -> &mut u32,
) -> bool {
    let Some(entry) = map.get_mut(&handle) else {
        return false;
    };
    let count = refcount(entry);
    *count = count.saturating_sub(1);
    let left = *count;
    if left == 0 {
        map.remove(&handle);
    }
    true
}

/// Create a completed event for `command_type` on `queue`, then hand its handle
/// to the guest when the call had an `event` out-parameter.
///
/// Every enqueue in WIE is synchronous, so the event is born `CL_COMPLETE` with
/// all four profiling stamps filled — that is exactly the state a guest sees
/// after `clWaitForEvents` on a real driver, and it is why no callback is ever
/// invoked out of band.
fn emit_event(
    ctx: &mut HandlerContext<'_>,
    queue: u64,
    command_type: u32,
    event_out: u64,
) -> Result<()> {
    let handle = ctx.state.opencl().alloc_handle();
    let context = ctx.state.opencl().queue_context(queue).unwrap_or(0);
    let queued = ctx.state.opencl().tick();
    let submit = ctx.state.opencl().tick();
    let start = ctx.state.opencl().tick();
    let end = ctx.state.opencl().tick();
    ctx.state.opencl().events.insert(
        handle,
        EventRecord {
            context,
            queue,
            command_type,
            status: CL_COMPLETE,
            refcount: 1,
            user: false,
            profiling: [queued, submit, start, end],
            callbacks: Vec::new(),
        },
    );
    if event_out == 0 {
        // Nobody holds it: a real driver would have destroyed it unreturned.
        ctx.state.opencl().events.remove(&handle);
        return Ok(());
    }
    write_u64(&mut *ctx.engine, event_out, handle)
}

/// Validate an `event_wait_list` the way the spec does: both null, or a list with
/// a count. WIE's enqueues are synchronous, so the list never blocks anything —
/// it is only ever a validity check.
fn check_wait_list(
    ctx: &mut HandlerContext<'_>,
    num_events: u64,
    wait_list: u64,
) -> Result<Option<i32>> {
    if num_events == 0 && wait_list == 0 {
        return Ok(None);
    }
    if num_events == 0 || wait_list == 0 {
        return Ok(Some(CL_INVALID_EVENT));
    }
    let handles = read_word_array(ctx, wait_list, bounded(num_events))?;
    for handle in handles {
        if !ctx.state.opencl().has_event(handle) {
            return Ok(Some(CL_INVALID_EVENT));
        }
    }
    Ok(None)
}

// ── Platform and device ─────────────────────────────────────────────────

fn handle_cl_get_platform_ids(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let num_entries = ctx.engine.read_rcx()?;
    let platforms = ctx.engine.read_rdx()?;
    let num_platforms = ctx.engine.read_r8()?;
    if platforms == 0 && num_platforms == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if platforms != 0 {
        if num_entries < 1 {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        write_u64(&mut *ctx.engine, platforms, PLATFORM_ID)?;
    }
    if num_platforms != 0 {
        write_u32(&mut *ctx.engine, num_platforms, 1)?;
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_get_platform_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let platform = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetPlatformInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    if platform != PLATFORM_ID {
        return finish_code(ctx, CL_INVALID_PLATFORM);
    }
    let payload = match param_name {
        CL_PLATFORM_PROFILE_PARAM => bytes_str(PLATFORM_PROFILE),
        CL_PLATFORM_VERSION_PARAM => bytes_str(PLATFORM_VERSION),
        CL_PLATFORM_NAME_PARAM => bytes_str(PLATFORM_NAME),
        CL_PLATFORM_VENDOR_PARAM => bytes_str(PLATFORM_VENDOR),
        CL_PLATFORM_EXTENSIONS_PARAM => bytes_str(PLATFORM_EXTENSIONS),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_device_ids(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let platform = ctx.engine.read_rcx()?;
    let device_type = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetDeviceIDs")?;
    let num_entries = ctx.engine.read_r8()?;
    let devices = ctx.engine.read_r9()?;
    let num_devices = arg(&mut *ctx.engine, 4)?;
    if platform != PLATFORM_ID {
        return finish_code(ctx, CL_INVALID_PLATFORM);
    }
    if device_type == 0 {
        return finish_code(ctx, CL_INVALID_DEVICE_TYPE);
    }
    // One GPU: a request that can be satisfied by it succeeds, a request for a
    // device class WIE does not host is CL_DEVICE_NOT_FOUND.
    let wants_gpu = device_type & (DEVICE_TYPE_GPU | DEVICE_TYPE_DEFAULT | DEVICE_TYPE_ACCELERATOR)
        != 0
        || device_type == DEVICE_TYPE_ALL;
    if !wants_gpu || device_type == DEVICE_TYPE_CPU {
        return finish_code(ctx, CL_DEVICE_NOT_FOUND);
    }
    if devices == 0 && num_devices == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if devices != 0 {
        if num_entries < 1 {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        write_u64(&mut *ctx.engine, devices, DEVICE_ID)?;
    }
    if num_devices != 0 {
        write_u32(&mut *ctx.engine, num_devices, 1)?;
    }
    finish_code(ctx, CL_SUCCESS)
}

/// The name the guest should see for its one device.
///
/// `shared_gpu()` is the same lazily-created device the guest renderers draw
/// with, so an OpenCL guest and a D3D9 guest describe one GPU rather than two;
/// only a host without Metal falls back to the constant.
fn reported_device_name() -> String {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let name = gpu.device().name();
        if !name.is_empty() {
            return name;
        }
    }
    DEVICE_NAME.to_string()
}

/// The largest buffer `clCreateBuffer` will back.
///
/// The device's own maximum wins when it is the smaller of the two: reporting an
/// allocation larger than the hardware can make is how a guest ends up with
/// `CL_MEM_OBJECT_ALLOCATION_FAILURE` on a size it was told was legal.
fn reported_max_mem_alloc() -> u64 {
    let ceiling = u64::try_from(MAX_BUFFER_BYTES).unwrap_or(u64::MAX);
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        return gpu.device().max_buffer_length().min(ceiling);
    }
    DEVICE_MAX_MEM_ALLOC_SIZE.min(ceiling)
}

/// The widest 2D image edge the device accepts, in pixels.
fn reported_image_edge() -> u64 {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        return u64::from(gpu.device().max_texture_size_2d());
    }
    DEVICE_IMAGE2D_MAX_EDGE
}

/// The widest 3D image edge: the 2D limit capped at Metal's 3D depth limit.
fn reported_image_depth() -> u64 {
    reported_image_edge().min(DEVICE_IMAGE3D_MAX_EDGE)
}

/// Whether CPU and GPU share one physical memory pool.
fn reported_unified_memory() -> u32 {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        return if gpu.device().has_unified_memory() {
            1
        } else {
            0
        };
    }
    1
}

fn handle_cl_get_device_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetDeviceInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    if device != DEVICE_ID {
        return finish_code(ctx, CL_INVALID_DEVICE);
    }
    let payload = match param_name {
        CL_DEVICE_TYPE_PARAM => bytes_u64(u64::from(DEVICE_TYPE_GPU)),
        CL_DEVICE_VENDOR_ID_PARAM => bytes_u32(DEVICE_VENDOR_ID),
        CL_DEVICE_MAX_COMPUTE_UNITS_PARAM => bytes_u32(DEVICE_MAX_COMPUTE_UNITS),
        CL_DEVICE_MAX_WORK_ITEM_DIMENSIONS_PARAM => bytes_u32(3),
        CL_DEVICE_MAX_WORK_GROUP_SIZE_PARAM => bytes_u64(DEVICE_MAX_WORK_GROUP_SIZE),
        CL_DEVICE_MAX_WORK_ITEM_SIZES_PARAM => bytes_size_t(&DEVICE_MAX_WORK_ITEM_SIZES),
        CL_DEVICE_PREFERRED_VECTOR_WIDTH_CHAR_PARAM
        | CL_DEVICE_PREFERRED_VECTOR_WIDTH_LONG_PARAM
        | CL_DEVICE_PREFERRED_VECTOR_WIDTH_DOUBLE_PARAM => bytes_u32(1),
        CL_DEVICE_MAX_CLOCK_FREQUENCY_PARAM => bytes_u32(1000),
        CL_DEVICE_ADDRESS_BITS_PARAM => bytes_u32(64),
        CL_DEVICE_MAX_READ_IMAGE_ARGS_PARAM => bytes_u32(128),
        CL_DEVICE_MAX_WRITE_IMAGE_ARGS_PARAM => bytes_u32(8),
        CL_DEVICE_MAX_MEM_ALLOC_SIZE_PARAM => bytes_u64(reported_max_mem_alloc()),
        CL_DEVICE_IMAGE2D_MAX_WIDTH_PARAM | CL_DEVICE_IMAGE2D_MAX_HEIGHT_PARAM => {
            bytes_u64(reported_image_edge())
        }
        CL_DEVICE_IMAGE3D_MAX_WIDTH_PARAM
        | CL_DEVICE_IMAGE3D_MAX_HEIGHT_PARAM
        | CL_DEVICE_IMAGE3D_MAX_DEPTH_PARAM => bytes_u64(reported_image_depth()),
        CL_DEVICE_IMAGE_SUPPORT_PARAM => bytes_u32(1),
        CL_DEVICE_MAX_PARAMETER_SIZE_PARAM => bytes_u64(1024),
        CL_DEVICE_MEM_BASE_ADDR_ALIGN_PARAM => bytes_u32(1024),
        CL_DEVICE_MIN_DATA_TYPE_ALIGN_SIZE_PARAM => bytes_u32(128),
        // denorm | inf_nan | round_to_nearest | round_to_zero | round_to_inf
        CL_DEVICE_SINGLE_FP_CONFIG_PARAM => bytes_u64(0x1F),
        CL_DEVICE_GLOBAL_MEM_CACHE_TYPE_PARAM => bytes_u32(2),
        CL_DEVICE_GLOBAL_MEM_CACHELINE_SIZE_PARAM => bytes_u32(64),
        CL_DEVICE_GLOBAL_MEM_CACHE_SIZE_PARAM => bytes_u64(32 * 1024),
        CL_DEVICE_GLOBAL_MEM_SIZE_PARAM => bytes_u64(DEVICE_GLOBAL_MEM_SIZE),
        CL_DEVICE_MAX_CONSTANT_BUFFER_SIZE_PARAM => bytes_u64(64 * 1024),
        CL_DEVICE_MAX_CONSTANT_ARGS_PARAM => bytes_u32(8),
        CL_DEVICE_LOCAL_MEM_TYPE_PARAM => bytes_u32(1),
        CL_DEVICE_LOCAL_MEM_SIZE_PARAM => bytes_u64(DEVICE_LOCAL_MEM_SIZE),
        CL_DEVICE_ERROR_CORRECTION_SUPPORT_PARAM => bytes_u32(0),
        CL_DEVICE_PROFILING_TIMER_RESOLUTION_PARAM => bytes_u64(1000),
        CL_DEVICE_ENDIAN_LITTLE_PARAM => bytes_u32(1),
        CL_DEVICE_AVAILABLE_PARAM => bytes_u32(1),
        CL_DEVICE_COMPILER_AVAILABLE_PARAM => bytes_u32(1),
        CL_DEVICE_EXECUTION_CAPABILITIES_PARAM => bytes_u64(1),
        CL_DEVICE_QUEUE_PROPERTIES_PARAM => bytes_u64(CL_QUEUE_PROFILING_ENABLE),
        CL_DEVICE_NAME_PARAM => bytes_str(&reported_device_name()),
        CL_DEVICE_VENDOR_PARAM => bytes_str(DEVICE_VENDOR),
        CL_DEVICE_DRIVER_VERSION_PARAM => bytes_str(DEVICE_DRIVER_VERSION),
        CL_DEVICE_PROFILE_PARAM => bytes_str(DEVICE_PROFILE),
        CL_DEVICE_VERSION_PARAM => bytes_str(DEVICE_VERSION),
        CL_DEVICE_EXTENSIONS_PARAM => bytes_str(DEVICE_EXTENSIONS),
        CL_DEVICE_PLATFORM_PARAM => bytes_u64(PLATFORM_ID),
        CL_DEVICE_DOUBLE_FP_CONFIG_PARAM => bytes_u64(0),
        CL_DEVICE_HOST_UNIFIED_MEMORY_PARAM => bytes_u32(reported_unified_memory()),
        CL_DEVICE_OPENCL_C_VERSION_PARAM => bytes_str(DEVICE_OPENCL_C_VERSION),
        CL_DEVICE_LINKER_AVAILABLE_PARAM => bytes_u32(1),
        CL_DEVICE_BUILT_IN_KERNELS_PARAM => bytes_str(""),
        CL_DEVICE_IMAGE_MAX_BUFFER_SIZE_PARAM => bytes_u64(65536),
        CL_DEVICE_PARENT_DEVICE_PARAM => bytes_u64(0),
        CL_DEVICE_PARTITION_MAX_SUB_DEVICES_PARAM => bytes_u32(0),
        CL_DEVICE_REFERENCE_COUNT_PARAM => bytes_u32(1),
        CL_DEVICE_PREFERRED_INTEROP_USER_SYNC_PARAM => bytes_u32(1),
        CL_DEVICE_PRINTF_BUFFER_SIZE_PARAM => bytes_u64(1024 * 1024),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_create_sub_devices(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = ctx.engine.read_rcx()?;
    if device != DEVICE_ID {
        return finish_code(ctx, CL_INVALID_DEVICE);
    }
    // CL_DEVICE_PARTITION_MAX_SUB_DEVICES is 0: no partition is expressible, so
    // every property list is invalid.
    finish_code(ctx, CL_INVALID_VALUE)
}

fn handle_cl_get_extension_function_address(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // WIE's OpenCL exports no extension entry point; NULL is the spec's answer
    // for an unresolved name and the only honest one here.
    ctx.finish(0)
}

fn handle_cl_get_extension_function_address_for_platform(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let platform = ctx.engine.read_rcx()?;
    if platform != PLATFORM_ID {
        return finish_code(ctx, CL_INVALID_PLATFORM);
    }
    ctx.finish(0)
}

// ── Contexts ────────────────────────────────────────────────────────────

/// Validate a `cl_context_properties` list, returning the raw name/value pairs
/// so `clGetContextInfo` can hand them back.
fn read_context_properties(
    ctx: &mut HandlerContext<'_>,
    properties: u64,
) -> Result<Result<Vec<u64>, i32>> {
    if properties == 0 {
        return Ok(Ok(Vec::new()));
    }
    let mut pairs = Vec::new();
    let mut cursor = properties;
    for _ in 0..32 {
        let name = read_u64(&mut *ctx.engine, cursor)?;
        if name == 0 {
            return Ok(Ok(pairs));
        }
        let value = read_u64(&mut *ctx.engine, cursor.wrapping_add(8))?;
        cursor = cursor.wrapping_add(16);
        if name != CL_CONTEXT_PLATFORM_PROPERTY {
            return Ok(Err(CL_INVALID_VALUE));
        }
        if value != PLATFORM_ID {
            return Ok(Err(CL_INVALID_PLATFORM));
        }
        pairs.push(name);
        pairs.push(value);
    }
    Ok(Err(CL_INVALID_VALUE))
}

fn handle_cl_create_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let properties = ctx.engine.read_rcx()?;
    let num_devices = ctx.engine.read_rdx()?;
    let devices = ctx.engine.read_r8()?;
    let errcode_ret = arg(&mut *ctx.engine, 5)?;
    if num_devices == 0 || devices == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    if num_devices > MAX_LIST_ENTRIES {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let device_list = read_word_array(ctx, devices, bounded(num_devices))?;
    for device in &device_list {
        if *device != DEVICE_ID {
            return fail_create(ctx, errcode_ret, CL_INVALID_DEVICE);
        }
    }
    let properties = match read_context_properties(ctx, properties)? {
        Ok(pairs) => pairs,
        Err(code) => return fail_create(ctx, errcode_ret, code),
    };
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().contexts.insert(
        handle,
        ContextRecord {
            devices: device_list,
            properties,
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_context_from_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let properties = ctx.engine.read_rcx()?;
    let device_type = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateContextFromType")?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    if device_type == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_DEVICE_TYPE);
    }
    let wants_gpu = device_type & (DEVICE_TYPE_GPU | DEVICE_TYPE_DEFAULT | DEVICE_TYPE_ACCELERATOR)
        != 0
        || device_type == DEVICE_TYPE_ALL;
    if !wants_gpu || device_type == DEVICE_TYPE_CPU {
        return fail_create(ctx, errcode_ret, CL_DEVICE_NOT_FOUND);
    }
    let properties = match read_context_properties(ctx, properties)? {
        Ok(pairs) => pairs,
        Err(code) => return fail_create(ctx, errcode_ret, code),
    };
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().contexts.insert(
        handle,
        ContextRecord {
            devices: vec![DEVICE_ID],
            properties,
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_command_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let device = ctx.engine.read_rdx()?;
    let properties = ctx.engine.read_r8()?;
    let errcode_ret = ctx.engine.read_r9()?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if device != DEVICE_ID {
        return fail_create(ctx, errcode_ret, CL_INVALID_DEVICE);
    }
    if properties & !(CL_QUEUE_OUT_OF_ORDER_EXEC_MODE_ENABLE | CL_QUEUE_PROFILING_ENABLE) != 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_QUEUE_PROPERTIES);
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().queues.insert(
        handle,
        QueueRecord {
            context,
            device,
            properties,
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_get_context_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetContextInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().contexts.get(&context).cloned() else {
        return finish_code(ctx, CL_INVALID_CONTEXT);
    };
    let payload = match param_name {
        CL_CONTEXT_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_CONTEXT_DEVICES_PARAM => bytes_size_t(&record.devices),
        CL_CONTEXT_NUM_DEVICES_PARAM => {
            bytes_u32(u32::try_from(record.devices.len()).unwrap_or(u32::MAX))
        }
        CL_CONTEXT_PROPERTIES_PARAM => bytes_size_t(&record.properties),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_command_queue_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetCommandQueueInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().queues.get(&queue).copied() else {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    };
    let payload = match param_name {
        CL_QUEUE_CONTEXT_PARAM => bytes_u64(record.context),
        CL_QUEUE_DEVICE_PARAM => bytes_u64(record.device),
        CL_QUEUE_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_QUEUE_PROPERTIES_PARAM => bytes_u64(record.properties),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_set_command_queue_property(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    // Removed in OpenCL 1.1: properties are fixed at creation. The spec's code
    // for "this property is not supported" is the honest answer for 1.2 callers
    // still probing the 1.0 entry point.
    finish_code(ctx, CL_INVALID_QUEUE_PROPERTIES)
}

fn handle_cl_retain_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().contexts, context, |c| {
        &mut c.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_CONTEXT)
}

fn handle_cl_release_context(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().contexts, context, |c| {
        &mut c.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_CONTEXT)
}

fn handle_cl_retain_command_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().queues, queue, |q| &mut q.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_COMMAND_QUEUE)
}

fn handle_cl_release_command_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().queues, queue, |q| &mut q.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_COMMAND_QUEUE)
}

// ── Buffers ─────────────────────────────────────────────────────────────

fn handle_cl_create_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateBuffer")?;
    let size = ctx.engine.read_r8()?;
    let host_ptr = ctx.engine.read_r9()?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if flags & CL_MEM_READ_ONLY != 0 && flags & CL_MEM_WRITE_ONLY != 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let host_flags = CL_MEM_USE_HOST_PTR | CL_MEM_ALLOC_HOST_PTR | CL_MEM_COPY_HOST_PTR;
    if flags & host_flags != 0 && host_ptr == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_HOST_PTR);
    }
    let Ok(len) = usize::try_from(size) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_BUFFER_SIZE);
    };
    if len == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_BUFFER_SIZE);
    }
    if len > MAX_BUFFER_BYTES {
        return fail_create(ctx, errcode_ret, CL_MEM_OBJECT_ALLOCATION_FAILURE);
    }
    // COPY_HOST_PTR is the flag with defined copy-in semantics; USE_HOST_PTR is
    // honoured the same way because WIE owns the backing store either way, and a
    // guest that writes through its own pointer expects its own contents. Both
    // become the initial contents of the GPU buffer, so the first read of a
    // buffer the guest filled at creation already comes from GPU memory.
    let mut initial = None;
    if flags & (CL_MEM_COPY_HOST_PTR | CL_MEM_USE_HOST_PTR) != 0 && host_ptr != 0 {
        let mut bytes = vec![0_u8; len];
        read_bytes(&mut *ctx.engine, host_ptr, &mut bytes)?;
        initial = Some(bytes);
    }
    let data = BufferStorage::allocate(len, initial.as_deref());
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().buffers.insert(
        handle,
        BufferRecord {
            context,
            flags,
            data,
            host_ptr,
            refcount: 1,
            parent: 0,
            parent_offset: 0,
            map_count: 0,
            mapping: None,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_sub_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer = ctx.engine.read_rcx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateSubBuffer")?;
    let create_type =
        crate::kernel32::low_u32(ctx.engine.read_r8()?, "clCreateSubBuffer create type")?;
    let create_info = ctx.engine.read_r9()?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    let Some(parent) = ctx.state.opencl().buffers.get(&buffer).cloned() else {
        return fail_create(ctx, errcode_ret, CL_INVALID_MEM_OBJECT);
    };
    if create_type != CL_BUFFER_CREATE_TYPE_REGION {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    if create_info == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let origin = read_u64(&mut *ctx.engine, create_info)?;
    let region = read_u64(&mut *ctx.engine, create_info.wrapping_add(8))?;
    let Some((start, end)) = object_range(origin, region) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    let Some(slice) = parent.data.read_range(start, end) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    // A sub-buffer gets its own backing store holding a copy of the parent's
    // region: the two are separate `cl_mem` objects with separate lifetimes, so
    // sharing the parent's allocation would make a release of one unmap the
    // other.
    let data = BufferStorage::allocate(slice.len(), Some(&slice));
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().buffers.insert(
        handle,
        BufferRecord {
            context: parent.context,
            flags: flags | parent.flags,
            data,
            host_ptr: 0,
            refcount: 1,
            parent: buffer,
            parent_offset: origin,
            map_count: 0,
            mapping: None,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_get_mem_object_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mem = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetMemObjectInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().buffers.get(&mem).cloned() else {
        // An image is a `cl_mem` too: report the buffer-shaped answers WIE can
        // honour for it rather than CL_INVALID_MEM_OBJECT.
        let Some(image) = ctx.state.opencl().images.get(&mem).cloned() else {
            return finish_code(ctx, CL_INVALID_MEM_OBJECT);
        };
        let payload = match param_name {
            CL_MEM_TYPE_PARAM => bytes_u32(if image.depth > 0 {
                CL_MEM_OBJECT_IMAGE3D
            } else {
                CL_MEM_OBJECT_IMAGE2D
            }),
            CL_MEM_FLAGS_PARAM => bytes_u32(image.flags),
            CL_MEM_SIZE_PARAM => bytes_u64(u64::try_from(image.data.len()).unwrap_or(u64::MAX)),
            CL_MEM_HOST_PTR_PARAM => bytes_u64(0),
            CL_MEM_MAP_COUNT_PARAM => bytes_u32(image.map_count),
            CL_MEM_REFERENCE_COUNT_PARAM => bytes_u32(image.refcount),
            CL_MEM_CONTEXT_PARAM => bytes_u64(image.context),
            CL_MEM_ASSOCIATED_MEMOBJECT_PARAM => bytes_u64(0),
            CL_MEM_OFFSET_PARAM => bytes_u64(0),
            _ => return finish_code(ctx, CL_INVALID_VALUE),
        };
        return deliver(
            ctx,
            param_value,
            param_value_size,
            param_value_size_ret,
            &payload,
        );
    };
    let payload = match param_name {
        CL_MEM_TYPE_PARAM => bytes_u32(CL_MEM_OBJECT_BUFFER),
        CL_MEM_FLAGS_PARAM => bytes_u32(record.flags),
        CL_MEM_SIZE_PARAM => bytes_u64(u64::try_from(record.data.len()).unwrap_or(u64::MAX)),
        CL_MEM_HOST_PTR_PARAM => bytes_u64(record.host_ptr),
        CL_MEM_MAP_COUNT_PARAM => bytes_u32(record.map_count),
        CL_MEM_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_MEM_CONTEXT_PARAM => bytes_u64(record.context),
        CL_MEM_ASSOCIATED_MEMOBJECT_PARAM => bytes_u64(record.parent),
        CL_MEM_OFFSET_PARAM => bytes_u64(record.parent_offset),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_set_mem_object_destructor_callback(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let mem = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().buffers.contains_key(&mem) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    // The callback is not stored: it would have to run when the object is
    // destroyed, and WIE has no guest-callback channel that can be entered from a
    // release handler. Registration succeeds so the guest's bookkeeping stays
    // intact; only the invocation is missing (module doc).
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_retain_mem_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mem = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().buffers, mem, |b| &mut b.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    if retain_in(&mut ctx.state.opencl().images, mem, |i| &mut i.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_MEM_OBJECT)
}

fn handle_cl_release_mem_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mem = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().buffers, mem, |b| &mut b.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    if release_in(&mut ctx.state.opencl().images, mem, |i| &mut i.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_MEM_OBJECT)
}

fn handle_cl_enqueue_write_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let offset = ctx.engine.read_r9()?;
    let cb = arg(&mut *ctx.engine, 4)?;
    let host_ptr = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some((start, end)) = object_range(offset, cb) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = ctx.state.opencl().read_buffer(buffer, start, end) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    if region.is_empty() || host_ptr == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let mut staged = vec![0_u8; region.len()];
    read_bytes(&mut *ctx.engine, host_ptr, &mut staged)?;
    // The range was checked against the buffer above, so a refusal here is the
    // GPU rejecting an otherwise valid write, which the guest hears as a value
    // error rather than a silent no-op.
    if !ctx.state.opencl().write_buffer(buffer, start, &staged) {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_WRITE_BUFFER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_read_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let offset = ctx.engine.read_r9()?;
    let cb = arg(&mut *ctx.engine, 4)?;
    let host_ptr = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some((start, end)) = object_range(offset, cb) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = ctx.state.opencl().read_buffer(buffer, start, end) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    if region.is_empty() || host_ptr == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    write_bytes(&mut *ctx.engine, host_ptr, &region)?;
    emit_event(ctx, queue, CL_COMMAND_READ_BUFFER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_copy_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let src = ctx.engine.read_rdx()?;
    let dst = ctx.engine.read_r8()?;
    let src_offset = ctx.engine.read_r9()?;
    let dst_offset = arg(&mut *ctx.engine, 4)?;
    let cb = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some((src_start, src_end)) = object_range(src_offset, cb) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some((dst_start, dst_end)) = object_range(dst_offset, cb) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = ctx.state.opencl().read_buffer(src, src_start, src_end) else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    if !ctx.state.opencl().buffers.contains_key(&dst) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    if src == dst && src_start < dst_end && dst_start < src_end {
        return finish_code(ctx, CL_MEM_COPY_OVERLAP);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    if !ctx.state.opencl().write_buffer(dst, dst_start, &region) {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_COPY_BUFFER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_fill_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let pattern_ptr = ctx.engine.read_r8()?;
    let pattern_size = ctx.engine.read_r9()?;
    let offset = arg(&mut *ctx.engine, 4)?;
    let size = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !matches!(pattern_size, 1 | 2 | 4 | 8 | 16 | 32 | 64 | 128) {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if size == 0 || size % pattern_size != 0 || pattern_ptr == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let Some((start, end)) = object_range(offset, size) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if !ctx.state.opencl().buffers.contains_key(&buffer) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let Ok(pattern_len) = usize::try_from(pattern_size) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let mut pattern = vec![0_u8; pattern_len];
    read_bytes(&mut *ctx.engine, pattern_ptr, &mut pattern)?;
    if !ctx
        .state
        .opencl()
        .fill_buffer(buffer, start, end.saturating_sub(start), &pattern)
    {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_FILL_BUFFER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

/// Geometry of one `clEnqueue*BufferRect` transfer, resolved from the guest's
/// three `size_t` triplets and two pitches.
#[derive(Debug, Clone, Copy)]
struct RectGeometry {
    origin: [u64; 3],
    region: [u64; 3],
    row_pitch: u64,
    slice_pitch: u64,
}

impl RectGeometry {
    /// Pitch the guest left at 0 means "tightly packed".
    fn resolved_row_pitch(self) -> u64 {
        if self.row_pitch == 0 {
            self.region[0]
        } else {
            self.row_pitch
        }
    }

    fn resolved_slice_pitch(self) -> u64 {
        if self.slice_pitch == 0 {
            self.resolved_row_pitch().saturating_mul(self.region[1])
        } else {
            self.slice_pitch
        }
    }

    /// Rows in the region, capped so a bogus triplet cannot spin forever.
    fn rows(self) -> u64 {
        self.region[1].saturating_mul(self.region[2]).min(1 << 20)
    }

    /// Byte offset of row `line` of plane `plane`, relative to the object.
    ///
    /// `clEnqueue*BufferRect` gives the origin as `{bytes, row, slice}`: the first
    /// component shifts every row, the other two shift where the region starts, so
    /// a rect at a non-zero origin lands where the guest asked instead of at the
    /// front of the buffer.
    fn object_offset_of(self, plane: u64, line: u64) -> u64 {
        self.origin[0]
            .saturating_add(
                self.resolved_slice_pitch()
                    .saturating_mul(plane.saturating_add(self.origin[2])),
            )
            .saturating_add(
                self.resolved_row_pitch()
                    .saturating_mul(line.saturating_add(self.origin[1])),
            )
    }
}

fn read_rect_geometry(
    ctx: &mut HandlerContext<'_>,
    origin_ptr: u64,
    region_ptr: u64,
    row_pitch: u64,
    slice_pitch: u64,
) -> Result<Option<RectGeometry>> {
    if origin_ptr == 0 || region_ptr == 0 {
        return Ok(None);
    }
    let origin = read_word_array(ctx, origin_ptr, 3)?;
    let region = read_word_array(ctx, region_ptr, 3)?;
    let (Some(&ox), Some(&oy), Some(&oz)) = (origin.first(), origin.get(1), origin.get(2)) else {
        return Ok(None);
    };
    let (Some(&rx), Some(&ry), Some(&rz)) = (region.first(), region.get(1), region.get(2)) else {
        return Ok(None);
    };
    if rx == 0 || ry == 0 || rz == 0 {
        return Ok(None);
    }
    Ok(Some(RectGeometry {
        origin: [ox, oy, oz],
        region: [rx, ry, rz],
        row_pitch,
        slice_pitch,
    }))
}

fn handle_cl_enqueue_write_buffer_rect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let buffer_origin = arg(&mut *ctx.engine, 3)?;
    let host_origin = arg(&mut *ctx.engine, 4)?;
    let region = arg(&mut *ctx.engine, 5)?;
    let buffer_row_pitch = arg(&mut *ctx.engine, 6)?;
    let buffer_slice_pitch = arg(&mut *ctx.engine, 7)?;
    let host_row_pitch = arg(&mut *ctx.engine, 8)?;
    let host_slice_pitch = arg(&mut *ctx.engine, 9)?;
    let num_events = arg(&mut *ctx.engine, 10)?;
    let wait_list = arg(&mut *ctx.engine, 11)?;
    let event_out = arg(&mut *ctx.engine, 12)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().buffers.contains_key(&buffer) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(geometry) = read_rect_geometry(
        ctx,
        buffer_origin,
        region,
        buffer_row_pitch,
        buffer_slice_pitch,
    )?
    else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let ok = read_buffer_rect_from_guest(
        ctx,
        buffer,
        geometry,
        host_origin,
        host_row_pitch,
        host_slice_pitch,
    )?;
    if !ok {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_WRITE_BUFFER_RECT, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_read_buffer_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let buffer_origin = arg(&mut *ctx.engine, 3)?;
    let host_origin = arg(&mut *ctx.engine, 4)?;
    let region = arg(&mut *ctx.engine, 5)?;
    let buffer_row_pitch = arg(&mut *ctx.engine, 6)?;
    let buffer_slice_pitch = arg(&mut *ctx.engine, 7)?;
    let host_row_pitch = arg(&mut *ctx.engine, 8)?;
    let host_slice_pitch = arg(&mut *ctx.engine, 9)?;
    let num_events = arg(&mut *ctx.engine, 10)?;
    let wait_list = arg(&mut *ctx.engine, 11)?;
    let event_out = arg(&mut *ctx.engine, 12)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().buffers.contains_key(&buffer) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(geometry) = read_rect_geometry(
        ctx,
        buffer_origin,
        region,
        buffer_row_pitch,
        buffer_slice_pitch,
    )?
    else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let ok = write_buffer_rect_to_guest(
        ctx,
        buffer,
        geometry,
        host_origin,
        host_row_pitch,
        host_slice_pitch,
    )?;
    if !ok {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_READ_BUFFER_RECT, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_copy_buffer_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let src = ctx.engine.read_rdx()?;
    let dst = ctx.engine.read_r8()?;
    let src_origin = ctx.engine.read_r9()?;
    let dst_origin = arg(&mut *ctx.engine, 4)?;
    let region = arg(&mut *ctx.engine, 5)?;
    let src_row_pitch = arg(&mut *ctx.engine, 6)?;
    let src_slice_pitch = arg(&mut *ctx.engine, 7)?;
    let dst_row_pitch = arg(&mut *ctx.engine, 8)?;
    let dst_slice_pitch = arg(&mut *ctx.engine, 9)?;
    let num_events = arg(&mut *ctx.engine, 10)?;
    let wait_list = arg(&mut *ctx.engine, 11)?;
    let event_out = arg(&mut *ctx.engine, 12)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().buffers.contains_key(&src)
        || !ctx.state.opencl().buffers.contains_key(&dst)
    {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(src_geometry) =
        read_rect_geometry(ctx, src_origin, region, src_row_pitch, src_slice_pitch)?
    else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(dst_geometry) =
        read_rect_geometry(ctx, dst_origin, region, dst_row_pitch, dst_slice_pitch)?
    else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    if !copy_buffer_rect(ctx, src, src_geometry, dst, dst_geometry)? {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    emit_event(ctx, queue, CL_COMMAND_COPY_BUFFER_RECT, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_map_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let map_flags = crate::kernel32::low_u32(arg(&mut *ctx.engine, 3)?, "clEnqueueMapBuffer")?;
    let offset = arg(&mut *ctx.engine, 4)?;
    let cb = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    let errcode_ret = arg(&mut *ctx.engine, 9)?;
    if !ctx.state.opencl().has_queue(queue) {
        return fail_create(ctx, errcode_ret, CL_INVALID_COMMAND_QUEUE);
    }
    if map_flags & !3 != 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let Some((start, end)) = object_range(offset, cb) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    let Some(region) = ctx.state.opencl().read_buffer(buffer, start, end) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_MEM_OBJECT);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return fail_create(ctx, errcode_ret, code);
    }
    // Stage into real guest memory: a map hands the guest a pointer it writes
    // through, so the only honest implementation is a genuine guest allocation
    // whose contents the matching unmap copies back.
    let alloc_len = u64::try_from(region.len()).unwrap_or(0).max(1);
    let guest_ptr = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .alloc_coherent(&mut *ctx.engine, alloc_len);
    if guest_ptr == 0 {
        return fail_create(ctx, errcode_ret, CL_MEM_OBJECT_ALLOCATION_FAILURE);
    }
    write_bytes(&mut *ctx.engine, guest_ptr, &region)?;
    if let Some(record) = ctx.state.opencl().buffers.get_mut(&buffer) {
        record.map_count = record.map_count.saturating_add(1);
        record.mapping = Some(Mapping {
            guest_ptr,
            offset,
            len: alloc_len,
        });
    }
    emit_event(ctx, queue, CL_COMMAND_MAP_BUFFER, event_out)?;
    succeed_create(ctx, errcode_ret, guest_ptr)
}

fn handle_cl_enqueue_unmap_mem_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let mem = ctx.engine.read_rdx()?;
    let mapped_ptr = ctx.engine.read_r8()?;
    let num_events = ctx.engine.read_r9()?;
    let wait_list = arg(&mut *ctx.engine, 4)?;
    let event_out = arg(&mut *ctx.engine, 5)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let buffer_mapping = ctx
        .state
        .opencl()
        .buffers
        .get(&mem)
        .and_then(|record| record.mapping)
        .filter(|mapping| mapping.guest_ptr == mapped_ptr);
    if let Some(mapping) = buffer_mapping {
        let Ok(len) = usize::try_from(mapping.len) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        let Some((start, _end)) = object_range(mapping.offset, mapping.len) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        let mut staged = vec![0_u8; len];
        read_bytes(&mut *ctx.engine, mapped_ptr, &mut staged)?;
        if !ctx.state.opencl().write_buffer(mem, start, &staged) {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        if let Some(record) = ctx.state.opencl().buffers.get_mut(&mem) {
            record.map_count = record.map_count.saturating_sub(1);
            record.mapping = None;
        }
        emit_event(ctx, queue, CL_COMMAND_UNMAP_MEM_OBJECT, event_out)?;
        return finish_code(ctx, CL_SUCCESS);
    }
    let image_mapping = ctx
        .state
        .opencl()
        .images
        .get(&mem)
        .and_then(|record| record.mapping)
        .filter(|mapping| mapping.guest_ptr == mapped_ptr);
    let Some(mapping) = image_mapping else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Ok(len) = usize::try_from(mapping.len) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let mut staged = vec![0_u8; len];
    read_bytes(&mut *ctx.engine, mapped_ptr, &mut staged)?;
    if let Some(record) = ctx.state.opencl().images.get_mut(&mem) {
        let (Some(start), Some(end)) = (
            usize::try_from(mapping.offset).ok(),
            usize::try_from(mapping.offset.saturating_add(mapping.len)).ok(),
        ) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        if let Some(slot) = record.data.get_mut(start..end) {
            slot.copy_from_slice(&staged);
        }
        record.map_count = record.map_count.saturating_sub(1);
        record.mapping = None;
    }
    emit_event(ctx, queue, CL_COMMAND_UNMAP_MEM_OBJECT, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

// ── Images ──────────────────────────────────────────────────────────────

fn read_image_format(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<ImageFormat>> {
    if address == 0 {
        return Ok(None);
    }
    let channel_order = read_u32(&mut *ctx.engine, address)?;
    let channel_type = read_u32(&mut *ctx.engine, address.wrapping_add(4))?;
    let format = ImageFormat {
        channel_order,
        channel_type,
    };
    if format.pixel_bytes().is_none() {
        return Ok(None);
    }
    Ok(Some(format))
}

struct ImageSpec {
    flags: u32,
    format: ImageFormat,
    width: u64,
    height: u64,
    depth: u64,
}

/// Back the image with a `Vec<u8>` of `width * height * depth * pixel` bytes.
fn alloc_image_data(
    ctx: &mut HandlerContext<'_>,
    context: u64,
    spec: ImageSpec,
    errcode_ret: u64,
) -> Result<WinApiHandlerResult> {
    let ImageSpec {
        flags,
        format,
        width,
        height,
        depth,
    } = spec;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if width == 0 || height == 0 || depth == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_SIZE);
    }
    let Some(pixel) = format.pixel_bytes() else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    let Some(total) = (|| {
        let pixel = u64::try_from(pixel).ok()?;
        width
            .checked_mul(height)?
            .checked_mul(depth)?
            .checked_mul(pixel)
    })() else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_SIZE);
    };
    if total > MAX_BLOB_BYTES {
        return fail_create(ctx, errcode_ret, CL_MEM_OBJECT_ALLOCATION_FAILURE);
    }
    let Ok(len) = usize::try_from(total) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_SIZE);
    };
    let row_pitch = width.saturating_mul(u64::try_from(pixel).unwrap_or(1));
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().images.insert(
        handle,
        ImageRecord {
            context,
            flags,
            format,
            width,
            height,
            depth,
            row_pitch,
            slice_pitch: row_pitch.saturating_mul(height),
            data: vec![0_u8; len],
            refcount: 1,
            map_count: 0,
            mapping: None,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateImage")?;
    let image_format = ctx.engine.read_r8()?;
    let image_desc = ctx.engine.read_r9()?;
    let errcode_ret = arg(&mut *ctx.engine, 5)?;
    let Some(format) = read_image_format(ctx, image_format)? else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    if image_desc == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    // cl_image_desc: image_type, width, height, depth, array_size,
    // row_pitch, slice_pitch, num_mip_levels, num_samples, buffer.
    let image_type = read_u32(&mut *ctx.engine, image_desc)?;
    let width = read_u64(&mut *ctx.engine, image_desc.wrapping_add(8))?;
    let height = read_u64(&mut *ctx.engine, image_desc.wrapping_add(16))?;
    let depth = read_u64(&mut *ctx.engine, image_desc.wrapping_add(24))?;
    // Only 2D and 3D images are backed; an array, 1D, or 1D-buffer image has no
    // host representation here and is rejected rather than silently flattened.
    let stretch_ok = matches!(image_type, CL_MEM_OBJECT_IMAGE2D | CL_MEM_OBJECT_IMAGE3D);
    if !stretch_ok {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_SIZE);
    }
    let static_depth = if image_type == CL_MEM_OBJECT_IMAGE2D {
        1
    } else {
        depth.max(1)
    };
    alloc_image_data(
        ctx,
        context,
        ImageSpec {
            flags,
            format,
            width,
            height,
            depth: static_depth,
        },
        errcode_ret,
    )
}

fn handle_cl_create_image2d(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateImage2D")?;
    let image_format = ctx.engine.read_r8()?;
    let width = ctx.engine.read_r9()?;
    let height = arg(&mut *ctx.engine, 4)?;
    let errcode_ret = arg(&mut *ctx.engine, 7)?;
    let Some(format) = read_image_format(ctx, image_format)? else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    alloc_image_data(
        ctx,
        context,
        ImageSpec {
            flags,
            format,
            width,
            height,
            depth: 1,
        },
        errcode_ret,
    )
}

fn handle_cl_create_image3d(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let flags = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateImage3D")?;
    let image_format = ctx.engine.read_r8()?;
    let width = ctx.engine.read_r9()?;
    let height = arg(&mut *ctx.engine, 4)?;
    let depth = arg(&mut *ctx.engine, 5)?;
    let errcode_ret = arg(&mut *ctx.engine, 9)?;
    let Some(format) = read_image_format(ctx, image_format)? else {
        return fail_create(ctx, errcode_ret, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    alloc_image_data(
        ctx,
        context,
        ImageSpec {
            flags,
            format,
            width,
            height,
            depth,
        },
        errcode_ret,
    )
}

fn handle_cl_get_image_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let image = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetImageInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let element_size = record.format.pixel_bytes().unwrap_or(0);
    let payload = match param_name {
        CL_IMAGE_FORMAT_PARAM => record.format.to_bytes(),
        CL_IMAGE_ELEMENT_SIZE_PARAM => bytes_u32(u32::try_from(element_size).unwrap_or(u32::MAX)),
        CL_IMAGE_ROW_PITCH_PARAM => bytes_u64(record.row_pitch),
        CL_IMAGE_SLICE_PITCH_PARAM => bytes_u64(record.slice_pitch),
        CL_IMAGE_WIDTH_PARAM => bytes_u64(record.width),
        CL_IMAGE_HEIGHT_PARAM => bytes_u64(record.height),
        CL_IMAGE_DEPTH_PARAM => bytes_u64(record.depth),
        CL_IMAGE_ARRAY_SIZE_PARAM => bytes_u64(0),
        CL_IMAGE_BUFFER_PARAM => bytes_u64(0),
        CL_IMAGE_NUM_MIP_LEVELS_PARAM => bytes_u32(0),
        CL_IMAGE_NUM_SAMPLES_PARAM => bytes_u32(0),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_supported_image_formats(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let image_type = crate::kernel32::low_u32(
        ctx.engine.read_r8()?,
        "clGetSupportedImageFormats image type",
    )?;
    let num_entries = ctx.engine.read_r9()?;
    let formats = arg(&mut *ctx.engine, 4)?;
    let num_formats = arg(&mut *ctx.engine, 5)?;
    if !ctx.state.opencl().has_context(context) {
        return finish_code(ctx, CL_INVALID_CONTEXT);
    }
    // One 8-bit RGBA format, and only for the image types WIE backs.
    let supported = u32::from(matches!(
        image_type,
        CL_MEM_OBJECT_IMAGE2D | CL_MEM_OBJECT_IMAGE3D
    ));
    if formats != 0 {
        if num_entries < u64::from(supported) {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        if supported == 1 {
            let format = ImageFormat {
                channel_order: CL_RGBA,
                channel_type: CL_UNORM_INT8,
            };
            write_bytes(&mut *ctx.engine, formats, &format.to_bytes())?;
        }
    }
    if num_formats != 0 {
        write_u32(&mut *ctx.engine, num_formats, supported)?;
    }
    finish_code(ctx, CL_SUCCESS)
}

/// Geometry of one image transfer: the region the guest asked for, resolved
/// against the image's own pitches.
fn image_row_offsets(
    record: &ImageRecord,
    origin: [u64; 3],
    region: [u64; 3],
) -> Vec<(usize, usize)> {
    let Some(pixel) = record.format.pixel_bytes() else {
        return Vec::new();
    };
    let Ok(pixel) = u64::try_from(pixel) else {
        return Vec::new();
    };
    let row_bytes = region[0].saturating_mul(pixel);
    let mut rows = Vec::new();
    for slice in 0..region[2].min(4096) {
        for line in 0..region[1].min(4096) {
            let start = record
                .slice_pitch
                .saturating_mul(origin[2].saturating_add(slice))
                .saturating_add(
                    record
                        .row_pitch
                        .saturating_mul(origin[1].saturating_add(line)),
                )
                .saturating_add(origin[0].saturating_mul(pixel));
            let Some((lo, hi)) = object_range(start, row_bytes) else {
                return Vec::new();
            };
            rows.push((lo, hi));
        }
    }
    rows
}

fn handle_cl_enqueue_write_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let image = ctx.engine.read_rdx()?;
    let origin_ptr = arg(&mut *ctx.engine, 3)?;
    let region_ptr = arg(&mut *ctx.engine, 4)?;
    let input_row_pitch = arg(&mut *ctx.engine, 5)?;
    let input_slice_pitch = arg(&mut *ctx.engine, 6)?;
    let host_ptr = arg(&mut *ctx.engine, 7)?;
    let num_events = arg(&mut *ctx.engine, 8)?;
    let wait_list = arg(&mut *ctx.engine, 9)?;
    let event_out = arg(&mut *ctx.engine, 10)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let Some(origin) = read_triplet(ctx, origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if host_ptr == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let rows = image_row_offsets(&record, origin, region);
    if rows.is_empty() {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let row_pitch = if input_row_pitch == 0 {
        record.row_pitch
    } else {
        input_row_pitch
    };
    let slice_pitch = if input_slice_pitch == 0 {
        row_pitch.saturating_mul(region[1])
    } else {
        input_slice_pitch
    };
    for (index, (lo, hi)) in rows.iter().copied().enumerate() {
        let row_len = hi.saturating_sub(lo);
        let plane = u64::try_from(index).unwrap_or(0) / region[1].max(1);
        let line = u64::try_from(index).unwrap_or(0) % region[1].max(1);
        let host_offset = slice_pitch
            .saturating_mul(plane)
            .saturating_add(row_pitch.saturating_mul(line));
        let mut staged = vec![0_u8; row_len];
        read_bytes(
            &mut *ctx.engine,
            host_ptr.wrapping_add(host_offset),
            &mut staged,
        )?;
        if let Some(image_record) = ctx.state.opencl().images.get_mut(&image)
            && let Some(slot) = image_record.data.get_mut(lo..hi)
        {
            slot.copy_from_slice(&staged);
        }
    }
    emit_event(ctx, queue, CL_COMMAND_WRITE_IMAGE, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_read_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let image = ctx.engine.read_rdx()?;
    let origin_ptr = arg(&mut *ctx.engine, 3)?;
    let region_ptr = arg(&mut *ctx.engine, 4)?;
    let row_pitch = arg(&mut *ctx.engine, 5)?;
    let slice_pitch = arg(&mut *ctx.engine, 6)?;
    let host_ptr = arg(&mut *ctx.engine, 7)?;
    let num_events = arg(&mut *ctx.engine, 8)?;
    let wait_list = arg(&mut *ctx.engine, 9)?;
    let event_out = arg(&mut *ctx.engine, 10)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let Some(origin) = read_triplet(ctx, origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if host_ptr == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let rows = image_row_offsets(&record, origin, region);
    if rows.is_empty() {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let packed_row = record.row_pitch;
    let out_row = if row_pitch == 0 {
        packed_row
    } else {
        row_pitch
    };
    let out_slice = if slice_pitch == 0 {
        out_row.saturating_mul(region[1])
    } else {
        slice_pitch
    };
    for (index, (lo, hi)) in rows.iter().copied().enumerate() {
        let Some(staged) = record.data.get(lo..hi).map(<[u8]>::to_vec) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        let plane = u64::try_from(index).unwrap_or(0) / region[1].max(1);
        let line = u64::try_from(index).unwrap_or(0) % region[1].max(1);
        let host_offset = out_slice
            .saturating_mul(plane)
            .saturating_add(out_row.saturating_mul(line));
        write_bytes(
            &mut *ctx.engine,
            host_ptr.wrapping_add(host_offset),
            &staged,
        )?;
    }
    emit_event(ctx, queue, CL_COMMAND_READ_IMAGE, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_copy_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let src = ctx.engine.read_rdx()?;
    let dst = ctx.engine.read_r8()?;
    let src_origin_ptr = ctx.engine.read_r9()?;
    let dst_origin_ptr = arg(&mut *ctx.engine, 4)?;
    let region_ptr = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(src_record) = ctx.state.opencl().images.get(&src).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let Some(dst_record) = ctx.state.opencl().images.get(&dst).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    if src_record.format.channel_order != dst_record.format.channel_order
        || src_record.format.channel_type != dst_record.format.channel_type
    {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(src_origin) = read_triplet(ctx, src_origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(dst_origin) = read_triplet(ctx, dst_origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let src_rows = image_row_offsets(&src_record, src_origin, region);
    let dst_rows = image_row_offsets(&dst_record, dst_origin, region);
    if src_rows.is_empty() || src_rows.len() != dst_rows.len() {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    for ((src_lo, src_hi), (dst_lo, dst_hi)) in src_rows.iter().zip(dst_rows.iter()) {
        let Some(staged) = src_record.data.get(*src_lo..*src_hi).map(<[u8]>::to_vec) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        if let Some(dst_mut) = ctx.state.opencl().images.get_mut(&dst)
            && let Some(slot) = dst_mut.data.get_mut(*dst_lo..*dst_hi)
            && slot.len() == staged.len()
        {
            slot.copy_from_slice(&staged);
        }
    }
    emit_event(ctx, queue, CL_COMMAND_COPY_IMAGE, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_fill_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let image = ctx.engine.read_rdx()?;
    let fill_color = ctx.engine.read_r8()?;
    let origin_ptr = ctx.engine.read_r9()?;
    let region_ptr = arg(&mut *ctx.engine, 4)?;
    let num_events = arg(&mut *ctx.engine, 5)?;
    let wait_list = arg(&mut *ctx.engine, 6)?;
    let event_out = arg(&mut *ctx.engine, 7)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let Some(pixel) = record.format.pixel_bytes() else {
        return finish_code(ctx, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    if fill_color == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let Some(origin) = read_triplet(ctx, origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let mut fill = vec![0_u8; pixel];
    read_bytes(&mut *ctx.engine, fill_color, &mut fill)?;
    let rows = image_row_offsets(&record, origin, region);
    if rows.is_empty() {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    for (lo, hi) in rows {
        if let Some(image_mut) = ctx.state.opencl().images.get_mut(&image)
            && let Some(slot) = image_mut.data.get_mut(lo..hi)
        {
            for (index, byte) in slot.iter_mut().enumerate() {
                if let Some(value) = fill.get(index % pixel.max(1)) {
                    *byte = *value;
                }
            }
        }
    }
    emit_event(ctx, queue, CL_COMMAND_FILL_IMAGE, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_copy_buffer_to_image(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let image = ctx.engine.read_r8()?;
    let src_offset = ctx.engine.read_r9()?;
    let dst_origin_ptr = arg(&mut *ctx.engine, 4)?;
    let region_ptr = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().buffers.contains_key(&buffer) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(image_record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    let Some(dst_origin) = read_triplet(ctx, dst_origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    // A packed 2D/3D region: `region[0]` pixels per row, `pixel` bytes each.
    let Some(pixel) = image_record.format.pixel_bytes() else {
        return finish_code(ctx, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    let Some(pixel_u64) = u64::try_from(pixel).ok() else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let row_bytes = match region[0].checked_mul(pixel_u64) {
        Some(value) => value,
        None => return finish_code(ctx, CL_INVALID_VALUE),
    };
    let Some(image_rows) = image_rows_of(&image_record, dst_origin, region) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let mut cursor = src_offset;
    for (lo, hi) in image_rows {
        let Some((buf_lo, buf_hi)) = object_range(cursor, row_bytes) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        let Some(staged) = ctx.state.opencl().read_buffer(buffer, buf_lo, buf_hi) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        if let Some(image_mut) = ctx.state.opencl().images.get_mut(&image)
            && let Some(slot) = image_mut.data.get_mut(lo..hi)
        {
            let len = slot.len().min(staged.len());
            if let (Some(target), Some(source)) = (slot.get_mut(..len), staged.get(..len)) {
                target.copy_from_slice(source);
            }
        }
        cursor = cursor.saturating_add(row_bytes);
    }
    emit_event(ctx, queue, CL_COMMAND_COPY_BUFFER_TO_IMAGE, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_copy_image_to_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let image = ctx.engine.read_rdx()?;
    let buffer = ctx.engine.read_r8()?;
    let src_origin_ptr = ctx.engine.read_r9()?;
    let region_ptr = arg(&mut *ctx.engine, 4)?;
    let dst_offset = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(image_record) = ctx.state.opencl().images.get(&image).cloned() else {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    };
    if !ctx.state.opencl().buffers.contains_key(&buffer) {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    let Some(src_origin) = read_triplet(ctx, src_origin_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    let Some(pixel) = image_record.format.pixel_bytes() else {
        return finish_code(ctx, CL_INVALID_IMAGE_FORMAT_DESCRIPTOR);
    };
    let Some(pixel_u64) = u64::try_from(pixel).ok() else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let row_bytes = match region[0].checked_mul(pixel_u64) {
        Some(value) => value,
        None => return finish_code(ctx, CL_INVALID_VALUE),
    };
    let Some(image_rows) = image_rows_of(&image_record, src_origin, region) else {
        return finish_code(ctx, CL_INVALID_VALUE);
    };
    let mut cursor = dst_offset;
    for (lo, hi) in image_rows {
        let Some(staged) = image_record.data.get(lo..hi).map(<[u8]>::to_vec) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        let Some((buf_lo, _buf_hi)) = object_range(cursor, row_bytes) else {
            return finish_code(ctx, CL_INVALID_VALUE);
        };
        if !ctx.state.opencl().write_buffer(buffer, buf_lo, &staged) {
            return finish_code(ctx, CL_INVALID_VALUE);
        }
        cursor = cursor.saturating_add(row_bytes);
    }
    emit_event(ctx, queue, CL_COMMAND_COPY_IMAGE_TO_BUFFER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_map_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let image = ctx.engine.read_rdx()?;
    let origin_ptr = arg(&mut *ctx.engine, 4)?;
    let region_ptr = arg(&mut *ctx.engine, 5)?;
    let row_pitch_out = arg(&mut *ctx.engine, 6)?;
    let slice_pitch_out = arg(&mut *ctx.engine, 7)?;
    let num_events = arg(&mut *ctx.engine, 8)?;
    let wait_list = arg(&mut *ctx.engine, 9)?;
    let event_out = arg(&mut *ctx.engine, 10)?;
    let errcode_ret = arg(&mut *ctx.engine, 11)?;
    if !ctx.state.opencl().has_queue(queue) {
        return fail_create(ctx, errcode_ret, CL_INVALID_COMMAND_QUEUE);
    }
    let Some(record) = ctx.state.opencl().images.get(&image).cloned() else {
        return fail_create(ctx, errcode_ret, CL_INVALID_MEM_OBJECT);
    };
    let Some(origin) = read_triplet(ctx, origin_ptr)? else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    let Some(region) = read_triplet(ctx, region_ptr)? else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    // Staging is whole-image (see the module doc): a sub-region map would have to
    // be scattered back on unmap, so it is refused rather than mis-implemented.
    if origin != [0, 0, 0] || region != [record.width, record.height, record.depth] {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return fail_create(ctx, errcode_ret, code);
    }
    let Ok(len) = u64::try_from(record.data.len()) else {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    };
    let guest_ptr = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .alloc_coherent(&mut *ctx.engine, len.max(1));
    if guest_ptr == 0 {
        return fail_create(ctx, errcode_ret, CL_MEM_OBJECT_ALLOCATION_FAILURE);
    }
    write_bytes(&mut *ctx.engine, guest_ptr, &record.data)?;
    if let Some(image_mut) = ctx.state.opencl().images.get_mut(&image) {
        image_mut.map_count = image_mut.map_count.saturating_add(1);
        image_mut.mapping = Some(Mapping {
            guest_ptr,
            offset: 0,
            len: len.max(1),
        });
    }
    if row_pitch_out != 0 {
        write_u64(&mut *ctx.engine, row_pitch_out, record.row_pitch)?;
    }
    if slice_pitch_out != 0 {
        write_u64(&mut *ctx.engine, slice_pitch_out, record.slice_pitch)?;
    }
    emit_event(ctx, queue, CL_COMMAND_MAP_IMAGE, event_out)?;
    succeed_create(ctx, errcode_ret, guest_ptr)
}

/// A guest `size_t[3]` (origin or region), or `None` when the pointer is null.
fn read_triplet(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<[u64; 3]>> {
    if address == 0 {
        return Ok(None);
    }
    let words = read_word_array(ctx, address, 3)?;
    let (Some(&x), Some(&y), Some(&z)) = (words.first(), words.get(1), words.get(2)) else {
        return Ok(None);
    };
    Ok(Some([x, y, z]))
}

fn image_rows_of(
    record: &ImageRecord,
    origin: [u64; 3],
    region: [u64; 3],
) -> Option<Vec<(usize, usize)>> {
    let rows = image_row_offsets(record, origin, region);
    if rows.is_empty() { None } else { Some(rows) }
}

/// Byte offset and length of every row in a rect transfer, in row order.
///
/// Kept as a small struct rather than four parallel loops so read, write, and
/// copy rect share one walk: a pitch mistake then has one place to be wrong.
struct RectRows {
    object: Vec<(usize, usize)>,
    host_offsets: Vec<u64>,
}

fn rect_rows(geometry: RectGeometry, host_row: u64, host_slice: u64) -> Option<RectRows> {
    let rows = geometry.rows();
    let Ok(capacity) = usize::try_from(rows) else {
        return None;
    };
    let mut object = Vec::with_capacity(capacity);
    let mut host_offsets = Vec::with_capacity(capacity);
    for index in 0..rows {
        let plane = index.checked_div(geometry.region[1]).unwrap_or(0);
        let line = index.checked_rem(geometry.region[1]).unwrap_or(index);
        let object_offset = geometry.object_offset_of(plane, line);
        let (lo, hi) = object_range(object_offset, geometry.region[0])?;
        object.push((lo, hi));
        host_offsets.push(
            host_slice
                .saturating_mul(plane)
                .saturating_add(host_row.saturating_mul(line)),
        );
    }
    Some(RectRows {
        object,
        host_offsets,
    })
}

/// Copy a buffer rect **out of** guest memory into the object.
fn read_buffer_rect_from_guest(
    ctx: &mut HandlerContext<'_>,
    buffer: u64,
    geometry: RectGeometry,
    host_ptr: u64,
    host_row_pitch: u64,
    host_slice_pitch: u64,
) -> Result<bool> {
    if host_ptr == 0 {
        return Ok(false);
    }
    let host_row = if host_row_pitch == 0 {
        geometry.region[0]
    } else {
        host_row_pitch
    };
    let host_slice = if host_slice_pitch == 0 {
        host_row.saturating_mul(geometry.region[1])
    } else {
        host_slice_pitch
    };
    let Some(layout) = rect_rows(geometry, host_row, host_slice) else {
        return Ok(false);
    };
    for (index, (lo, hi)) in layout.object.iter().copied().enumerate() {
        let len = hi.saturating_sub(lo);
        let mut staged = vec![0_u8; len];
        let offset = layout.host_offsets.get(index).copied().unwrap_or(0);
        read_bytes(&mut *ctx.engine, host_ptr.wrapping_add(offset), &mut staged)?;
        if !ctx.state.opencl().write_buffer(buffer, lo, &staged) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copy a buffer rect **into** guest memory from the object.
fn write_buffer_rect_to_guest(
    ctx: &mut HandlerContext<'_>,
    buffer: u64,
    geometry: RectGeometry,
    host_ptr: u64,
    host_row_pitch: u64,
    host_slice_pitch: u64,
) -> Result<bool> {
    if host_ptr == 0 {
        return Ok(false);
    }
    let host_row = if host_row_pitch == 0 {
        geometry.region[0]
    } else {
        host_row_pitch
    };
    let host_slice = if host_slice_pitch == 0 {
        host_row.saturating_mul(geometry.region[1])
    } else {
        host_slice_pitch
    };
    let Some(layout) = rect_rows(geometry, host_row, host_slice) else {
        return Ok(false);
    };
    for (index, (lo, hi)) in layout.object.iter().copied().enumerate() {
        let Some(staged) = ctx.state.opencl().read_buffer(buffer, lo, hi) else {
            return Ok(false);
        };
        let offset = layout.host_offsets.get(index).copied().unwrap_or(0);
        write_bytes(&mut *ctx.engine, host_ptr.wrapping_add(offset), &staged)?;
    }
    Ok(true)
}

/// Copy one buffer rect onto another.
///
/// Rows are read out of the source first and written into the destination second,
/// so the two buffers are never borrowed at once — which the GPU backing store
/// needs, since a read goes through `OpenClState` and a write through it mutably.
fn copy_buffer_rect(
    ctx: &mut HandlerContext<'_>,
    src: u64,
    src_geometry: RectGeometry,
    dst: u64,
    dst_geometry: RectGeometry,
) -> Result<bool> {
    let Some(src_layout) = rect_rows(src_geometry, src_geometry.region[0], 0) else {
        return Ok(false);
    };
    let Some(dst_layout) = rect_rows(dst_geometry, dst_geometry.region[0], 0) else {
        return Ok(false);
    };
    if src_layout.object.len() != dst_layout.object.len() {
        return Ok(false);
    }
    let mut rows = Vec::with_capacity(src_layout.object.len());
    for (src_lo, src_hi) in src_layout.object.iter().copied() {
        let Some(staged) = ctx.state.opencl().read_buffer(src, src_lo, src_hi) else {
            return Ok(false);
        };
        rows.push(staged);
    }
    for ((dst_lo, _), staged) in dst_layout.object.iter().copied().zip(rows.iter()) {
        if !ctx.state.opencl().write_buffer(dst, dst_lo, staged) {
            return Ok(false);
        }
    }
    Ok(true)
}

// ── Programs ────────────────────────────────────────────────────────────

/// Find the kernel names a source string declares.
///
/// A deliberately shallow scan — `__kernel` (or the `kernel` alias) followed by
/// the next identifier — because WIE does not compile OpenCL C. It is enough to
/// make `clCreateKernel` reject a name the program never defines and to let
/// `clCreateKernelsInProgram` enumerate real kernels, which is the behaviour a
/// guest depends on; the alternative (accept any name) turns a typo into a
/// silent no-op kernel.
fn scan_kernel_names(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut tokens = source.split(|c: char| c.is_whitespace() || c == '(' || c == ')' || c == ';');
    while let Some(token) = tokens.next() {
        if token != "__kernel" && token != "kernel" {
            continue;
        }
        for next in tokens.by_ref() {
            let candidate = next.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            // `__kernel void foo(...)` — skip the return type before the name.
            if matches!(
                candidate,
                "" | "void" | "const" | "unsigned" | "signed" | "int" | "float"
            ) {
                continue;
            }
            let starts_like_name = candidate
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
            if starts_like_name && !names.iter().any(|known| known == candidate) {
                names.push(candidate.to_string());
            }
            break;
        }
    }
    names
}

/// The shallow syntax gate `clBuildProgram` runs: a source must be non-empty, keep
/// its braces and parentheses balanced, and declare at least one kernel. Anything
/// past that would be a compiler, and a compiler that guessed would be worse than
/// one that says so.
fn gate_source(source: &str) -> (i32, String, Vec<String>) {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return (
            CL_BUILD_ERROR,
            "WIE: empty program source\n".to_string(),
            Vec::new(),
        );
    }
    let mut braces = 0_i32;
    let mut parens = 0_i32;
    for c in trimmed.chars() {
        match c {
            '{' => braces += 1,
            '}' => braces -= 1,
            '(' => parens += 1,
            ')' => parens -= 1,
            _ => {}
        }
        if braces < 0 || parens < 0 {
            return (
                CL_BUILD_ERROR,
                "WIE: unbalanced delimiter in program source\n".to_string(),
                Vec::new(),
            );
        }
    }
    if braces != 0 || parens != 0 {
        return (
            CL_BUILD_ERROR,
            "WIE: unbalanced delimiter in program source\n".to_string(),
            Vec::new(),
        );
    }
    let kernels = scan_kernel_names(trimmed);
    if kernels.is_empty() {
        return (
            CL_BUILD_ERROR,
            "WIE: program source declares no __kernel function\n".to_string(),
            Vec::new(),
        );
    }
    // An empty log on success is what a driver reports when the build is clean.
    (CL_BUILD_SUCCESS, String::new(), kernels)
}

fn handle_cl_create_program_with_source(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let count = ctx.engine.read_rdx()?;
    let strings = ctx.engine.read_r8()?;
    let lengths = ctx.engine.read_r9()?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if count == 0 || strings == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let pointers = read_word_array(ctx, strings, bounded(count))?;
    let mut source = String::new();
    for (index, pointer) in pointers.iter().copied().enumerate() {
        if pointer == 0 {
            return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
        }
        if lengths == 0 {
            source.push_str(&read_c_string(ctx, pointer)?);
            continue;
        }
        let length_addr =
            lengths.wrapping_add(8_u64.saturating_mul(u64::try_from(index).unwrap_or(u64::MAX)));
        let length = read_u64(&mut *ctx.engine, length_addr)?;
        if length == 0 {
            source.push_str(&read_c_string(ctx, pointer)?);
            continue;
        }
        if length > MAX_BLOB_BYTES {
            return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
        }
        let Ok(len) = usize::try_from(length) else {
            return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
        };
        let mut bytes = vec![0_u8; len];
        read_bytes(&mut *ctx.engine, pointer, &mut bytes)?;
        source.push_str(&String::from_utf8_lossy(&bytes));
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().programs.insert(
        handle,
        ProgramRecord {
            context,
            source,
            binaries: Vec::new(),
            options: String::new(),
            build_status: CL_BUILD_NONE,
            build_log: String::new(),
            kernels: Vec::new(),
            library: CompiledLibrary::default(),
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_program_with_binary(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let num_devices = ctx.engine.read_rdx()?;
    let lengths = ctx.engine.read_r9()?;
    let binaries = arg(&mut *ctx.engine, 4)?;
    let errcode_ret = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if num_devices == 0 || lengths == 0 || binaries == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let sizes = read_word_array(ctx, lengths, bounded(num_devices))?;
    let pointers = read_word_array(ctx, binaries, sizes.len())?;
    let mut blobs = Vec::with_capacity(pointers.len());
    for (index, pointer) in pointers.iter().copied().enumerate() {
        let Some(size) = sizes.get(index).copied() else {
            return fail_create(ctx, errcode_ret, CL_INVALID_BINARY);
        };
        if pointer == 0 || size == 0 || size > MAX_BLOB_BYTES {
            return fail_create(ctx, errcode_ret, CL_INVALID_BINARY);
        }
        let Ok(len) = usize::try_from(size) else {
            return fail_create(ctx, errcode_ret, CL_INVALID_BINARY);
        };
        let mut blob = vec![0_u8; len];
        read_bytes(&mut *ctx.engine, pointer, &mut blob)?;
        blobs.push(blob);
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().programs.insert(
        handle,
        ProgramRecord {
            context,
            source: String::new(),
            binaries: blobs,
            options: String::new(),
            // A binary program arrives already built: there is nothing for WIE's
            // shallow gate to check.
            build_status: CL_BUILD_SUCCESS,
            build_log: String::new(),
            kernels: Vec::new(),
            // A binary program is already compiled: there is nothing to
            // translate, so no library is produced for it here.
            library: CompiledLibrary::default(),
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_program_with_builtin_kernels(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let kernel_names = ctx.engine.read_r9()?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if kernel_names == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let names_text = read_c_string(ctx, kernel_names)?;
    let mut kernels = Vec::new();
    for name in names_text.split(',') {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            kernels.push(trimmed.to_string());
        }
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().programs.insert(
        handle,
        ProgramRecord {
            context,
            source: String::new(),
            binaries: Vec::new(),
            options: String::new(),
            build_status: CL_BUILD_SUCCESS,
            build_log: String::new(),
            kernels,
            library: CompiledLibrary::default(),
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_build_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let options_ptr = ctx.engine.read_r9()?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return finish_code(ctx, CL_INVALID_PROGRAM);
    };
    let options = if options_ptr == 0 {
        String::new()
    } else {
        read_c_string(ctx, options_ptr)?
    };
    let (status, log, kernels) = gate_source(&record.source);
    let library = if status == CL_BUILD_SUCCESS {
        CompiledLibrary::compile(&record.source)
    } else {
        CompiledLibrary::default()
    };
    if let Some(entry) = ctx.state.opencl().programs.get_mut(&program) {
        entry.options = options;
        entry.build_status = status;
        entry.build_log = log;
        entry.kernels = kernels;
        entry.library = library;
    }
    // A failed build is CL_BUILD_PROGRAM_FAILURE from clBuildProgram *and* a
    // recorded status/log, so a guest that reads either sees the failure.
    if status == CL_BUILD_SUCCESS {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_BUILD_PROGRAM_FAILURE)
}

fn handle_cl_compile_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let options_ptr = ctx.engine.read_r9()?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return finish_code(ctx, CL_INVALID_PROGRAM);
    };
    let options = if options_ptr == 0 {
        String::new()
    } else {
        read_c_string(ctx, options_ptr)?
    };
    let (status, log, kernels) = gate_source(&record.source);
    let library = if status == CL_BUILD_SUCCESS {
        CompiledLibrary::compile(&record.source)
    } else {
        CompiledLibrary::default()
    };
    if let Some(entry) = ctx.state.opencl().programs.get_mut(&program) {
        entry.options = options;
        entry.build_status = status;
        entry.build_log = log;
        entry.kernels = kernels;
        entry.library = library;
    }
    if status == CL_BUILD_SUCCESS {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_BUILD_PROGRAM_FAILURE)
}

fn handle_cl_link_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let num_inputs = arg(&mut *ctx.engine, 4)?;
    let inputs = arg(&mut *ctx.engine, 5)?;
    let errcode_ret = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if num_inputs == 0 || inputs == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let handles = read_word_array(ctx, inputs, bounded(num_inputs))?;
    let mut source = String::new();
    for handle in &handles {
        let Some(record) = ctx.state.opencl().programs.get(handle) else {
            return fail_create(ctx, errcode_ret, CL_INVALID_PROGRAM);
        };
        source.push_str(&record.source);
        source.push('\n');
    }
    let (status, log, kernels) = gate_source(&source);
    // The linked program is built by this call, so it is the one place outside
    // `clBuildProgram` where a Metal library can come into existence.
    let library = if status == CL_BUILD_SUCCESS {
        CompiledLibrary::compile(&source)
    } else {
        CompiledLibrary::default()
    };
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().programs.insert(
        handle,
        ProgramRecord {
            context,
            source,
            binaries: Vec::new(),
            options: String::new(),
            build_status: status,
            build_log: log,
            kernels,
            library,
            refcount: 1,
        },
    );
    if status != CL_BUILD_SUCCESS {
        return fail_create(ctx, errcode_ret, CL_BUILD_PROGRAM_FAILURE);
    }
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_get_program_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetProgramInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return finish_code(ctx, CL_INVALID_PROGRAM);
    };
    let payload = match param_name {
        CL_PROGRAM_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_PROGRAM_CONTEXT_PARAM => bytes_u64(record.context),
        CL_PROGRAM_NUM_DEVICES_PARAM => bytes_u32(1),
        CL_PROGRAM_DEVICES_PARAM => bytes_u64(DEVICE_ID),
        CL_PROGRAM_SOURCE_PARAM => bytes_str(&record.source),
        CL_PROGRAM_BINARY_SIZES_PARAM => bytes_size_t(&[record
            .binaries
            .first()
            .map_or(0, |blob| u64::try_from(blob.len()).unwrap_or(u64::MAX))]),
        CL_PROGRAM_NUM_KERNELS_PARAM => {
            bytes_size_t(&[u64::try_from(record.kernels.len()).unwrap_or(0)])
        }
        CL_PROGRAM_KERNEL_NAMES_PARAM => {
            // One NUL-terminated string holding every name, NUL-separated.
            let mut out = Vec::new();
            for name in &record.kernels {
                out.extend_from_slice(name.as_bytes());
                out.push(0);
            }
            if out.is_empty() {
                out.push(0);
            }
            out
        }
        // The binaries live host-side; handing the guest a pointer array would
        // require staging them into guest memory for a query nobody needs.
        CL_PROGRAM_BINARIES_PARAM => return finish_code(ctx, CL_INVALID_VALUE),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_program_build_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetProgramBuildInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 5)?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return finish_code(ctx, CL_INVALID_PROGRAM);
    };
    let payload = match param_name {
        CL_PROGRAM_BUILD_STATUS_PARAM => bytes_i32(record.build_status),
        CL_PROGRAM_BUILD_OPTIONS_PARAM => bytes_str(&record.options),
        CL_PROGRAM_BUILD_LOG_PARAM => bytes_str(&record.build_log),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_retain_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().programs, program, |p| {
        &mut p.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_PROGRAM)
}

fn handle_cl_release_program(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().programs, program, |p| {
        &mut p.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_PROGRAM)
}

// ── Kernels ─────────────────────────────────────────────────────────────

fn handle_cl_create_kernel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let name_ptr = ctx.engine.read_rdx()?;
    let errcode_ret = ctx.engine.read_r8()?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return fail_create(ctx, errcode_ret, CL_INVALID_PROGRAM);
    };
    if record.build_status != CL_BUILD_SUCCESS {
        return fail_create(ctx, errcode_ret, CL_INVALID_PROGRAM_EXECUTABLE);
    }
    if name_ptr == 0 {
        return fail_create(ctx, errcode_ret, CL_INVALID_KERNEL_NAME);
    }
    let name = read_c_string(ctx, name_ptr)?;
    if name.is_empty() {
        return fail_create(ctx, errcode_ret, CL_INVALID_KERNEL_NAME);
    }
    // A name the source does not declare is a typo, not a kernel: report it the
    // way a compiler would rather than creating a kernel that can never run. The
    // compiled library, when there is one, only ever adds names — it is Metal's
    // own list of what the program kept, so it cannot invent a kernel either.
    let declared = !record.kernels.is_empty();
    if declared && !record.kernels.contains(&name) && record.library.declares(&name) != Some(true) {
        return fail_create(ctx, errcode_ret, CL_INVALID_KERNEL_NAME);
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().kernels.insert(
        handle,
        KernelRecord {
            program,
            context: record.context,
            name,
            args: Vec::new(),
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_create_kernels_in_program(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let program = ctx.engine.read_rcx()?;
    let num_kernels = ctx.engine.read_rdx()?;
    let kernels = ctx.engine.read_r8()?;
    let num_kernels_ret = ctx.engine.read_r9()?;
    let Some(record) = ctx.state.opencl().programs.get(&program).cloned() else {
        return finish_code(ctx, CL_INVALID_PROGRAM);
    };
    if record.build_status != CL_BUILD_SUCCESS {
        return finish_code(ctx, CL_INVALID_PROGRAM_EXECUTABLE);
    }
    let count = u64::try_from(record.kernels.len()).unwrap_or(0);
    if kernels != 0 && num_kernels < count {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if kernels != 0 {
        let mut cursor = kernels;
        for name in &record.kernels {
            let handle = ctx.state.opencl().alloc_handle();
            ctx.state.opencl().kernels.insert(
                handle,
                KernelRecord {
                    program,
                    context: record.context,
                    name: name.clone(),
                    args: Vec::new(),
                    refcount: 1,
                },
            );
            write_u64(&mut *ctx.engine, cursor, handle)?;
            cursor = cursor.wrapping_add(8);
        }
    }
    if num_kernels_ret != 0 {
        write_u32(
            &mut *ctx.engine,
            num_kernels_ret,
            u32::try_from(count).unwrap_or(0),
        )?;
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_set_kernel_arg(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    let index = ctx.engine.read_rdx()?;
    let size = ctx.engine.read_r8()?;
    let value = ctx.engine.read_r9()?;
    if !ctx.state.opencl().kernels.contains_key(&kernel) {
        return finish_code(ctx, CL_INVALID_KERNEL);
    }
    if index >= MAX_KERNEL_ARGS {
        return finish_code(ctx, CL_INVALID_ARG_INDEX);
    }
    if size > MAX_KERNEL_ARG_BYTES || (size != 0 && value == 0) {
        return finish_code(ctx, CL_INVALID_ARG_SIZE);
    }
    let Ok(len) = usize::try_from(size) else {
        return finish_code(ctx, CL_INVALID_ARG_SIZE);
    };
    let mut data = vec![0_u8; len];
    if len > 0 {
        read_bytes(&mut *ctx.engine, value, &mut data)?;
    }
    let Ok(slot) = usize::try_from(index) else {
        return finish_code(ctx, CL_INVALID_ARG_INDEX);
    };
    if let Some(record) = ctx.state.opencl().kernels.get_mut(&kernel) {
        while record.args.len() <= slot {
            record.args.push(None);
        }
        if let Some(entry) = record.args.get_mut(slot) {
            *entry = Some(data);
        }
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_get_kernel_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetKernelInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().kernels.get(&kernel).cloned() else {
        return finish_code(ctx, CL_INVALID_KERNEL);
    };
    let payload = match param_name {
        CL_KERNEL_FUNCTION_NAME_PARAM => bytes_str(&record.name),
        // WIE has no argument metadata: report the arguments the guest has set,
        // which is what a guest looping `for (i = 0; i < num_args; i++)` must not
        // exceed when it re-sets them.
        CL_KERNEL_NUM_ARGS_PARAM => bytes_u32(u32::try_from(record.args.len()).unwrap_or(u32::MAX)),
        CL_KERNEL_CONTEXT_PARAM => bytes_u64(record.context),
        CL_KERNEL_PROGRAM_PARAM => bytes_u64(record.program),
        CL_KERNEL_ATTRIBUTES_PARAM => bytes_str(""),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_kernel_work_group_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_r8()?, "clGetKernelWorkGroupInfo")?;
    let param_value = ctx.engine.read_r9()?;
    let param_value_size = arg(&mut *ctx.engine, 4)?;
    let param_value_size_ret = arg(&mut *ctx.engine, 5)?;
    if !ctx.state.opencl().kernels.contains_key(&kernel) {
        return finish_code(ctx, CL_INVALID_KERNEL);
    }
    let payload = match param_name {
        CL_KERNEL_WORK_GROUP_SIZE_PARAM | CL_KERNEL_COMPILE_WORK_GROUP_SIZE_PARAM => {
            bytes_u64(DEVICE_MAX_WORK_GROUP_SIZE)
        }
        CL_KERNEL_PREFERRED_WORK_GROUP_SIZE_MULTIPLE_PARAM => bytes_u64(1),
        CL_KERNEL_LOCAL_MEM_SIZE_PARAM | CL_KERNEL_PRIVATE_MEM_SIZE_PARAM => bytes_u64(0),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_kernel_arg_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().kernels.contains_key(&kernel) {
        return finish_code(ctx, CL_INVALID_KERNEL);
    }
    // Argument metadata needs a front end: `CL_KERNEL_ARG_INFO_NOT_AVAILABLE` is
    // the spec's answer when a program was built without `-cl-kernel-arg-info`.
    finish_code(ctx, CL_KERNEL_ARG_INFO_NOT_AVAILABLE)
}

fn handle_cl_retain_kernel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().kernels, kernel, |k| &mut k.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_KERNEL)
}

fn handle_cl_release_kernel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let kernel = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().kernels, kernel, |k| &mut k.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_KERNEL)
}

/// Validate the launch geometry of a dispatch or a task.
fn check_work_geometry(
    ctx: &mut HandlerContext<'_>,
    work_dim: u64,
    global_work_size: u64,
    local_work_size: u64,
) -> Result<Option<i32>> {
    if work_dim == 0 || work_dim > 3 {
        return Ok(Some(CL_INVALID_WORK_DIMENSION));
    }
    if global_work_size == 0 {
        return Ok(Some(CL_INVALID_GLOBAL_WORK_SIZE));
    }
    let dim = bounded(work_dim);
    if dim == 0 {
        return Ok(Some(CL_INVALID_WORK_DIMENSION));
    }
    let global = read_word_array(ctx, global_work_size, dim)?;
    for value in &global {
        if *value == 0 || *value > u64::from(u32::MAX) {
            return Ok(Some(CL_INVALID_GLOBAL_WORK_SIZE));
        }
    }
    if local_work_size == 0 {
        return Ok(None);
    }
    let local = read_word_array(ctx, local_work_size, dim)?;
    let mut total: u64 = 1;
    for value in &local {
        if *value == 0 || *value > DEVICE_MAX_WORK_GROUP_SIZE {
            return Ok(Some(CL_INVALID_WORK_GROUP_SIZE));
        }
        total = total.saturating_mul(*value);
    }
    if total > DEVICE_MAX_WORK_GROUP_SIZE {
        return Ok(Some(CL_INVALID_WORK_GROUP_SIZE));
    }
    // Each local dimension must divide the matching global dimension.
    for (global_dim, local_dim) in global.iter().zip(local.iter()) {
        if *local_dim != 0 && *global_dim % *local_dim != 0 {
            return Ok(Some(CL_INVALID_WORK_GROUP_SIZE));
        }
    }
    Ok(None)
}

#[cfg(target_os = "macos")]
fn dispatch_kernel_on_metal(
    state: &OpenClState,
    kernel_handle: u64,
    global_dims: [u32; 3],
    local_dims: Option<[u32; 3]>,
) {
    use safe_metal::compute::ComputePipeline;

    let Some(gpu) = crate::gpu::shared_gpu() else {
        return;
    };
    let Some(kernel) = state.kernels.get(&kernel_handle) else {
        return;
    };
    let Some(program) = state.programs.get(&kernel.program) else {
        return;
    };
    let Some(lib) = &program.library.msl else {
        return;
    };
    let Ok(func) = lib.function(&kernel.name) else {
        return;
    };
    let Ok(pipeline) = ComputePipeline::new(gpu.device(), &func) else {
        return;
    };
    let Ok(cmd) = gpu.queue().command_buffer() else {
        return;
    };
    let Ok(mut enc) = cmd.compute_encoder() else {
        return;
    };
    enc.set_pipeline(&pipeline);
    for (idx, maybe_arg) in kernel.args.iter().enumerate() {
        let Some(raw) = maybe_arg else {
            continue;
        };
        let slot = idx as u32;
        if raw.len() == 8 {
            let mut b = [0u8; 8];
            b.copy_from_slice(raw);
            let h = u64::from_le_bytes(b);
            if let Some(buf_rec) = state.buffers.get(&h)
                && let BufferStorage::Gpu(mtl_buf) = &buf_rec.data
            {
                drop(enc.set_buffer(slot, mtl_buf.as_ref(), buf_rec.parent_offset));
                continue;
            }
        }
        drop(enc.set_bytes(slot, raw));
    }
    let max_tpg = pipeline.max_total_threads_per_threadgroup().max(1);
    let group = local_dims.unwrap_or_else(|| {
        let gx = global_dims[0].min(max_tpg).max(1);
        [gx, 1, 1]
    });
    if enc
        .dispatch_threads(
            (global_dims[0], global_dims[1], global_dims[2]),
            (group[0], group[1], group[2]),
        )
        .is_ok()
    {
        enc.end();
        let committed = cmd.commit();
        committed.wait_until_completed();
    }
}

fn handle_cl_enqueue_ndrange_kernel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let kernel = ctx.engine.read_rdx()?;
    let work_dim = ctx.engine.read_r8()?;
    let global_work_size = arg(&mut *ctx.engine, 4)?;
    let local_work_size = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 6)?;
    let wait_list = arg(&mut *ctx.engine, 7)?;
    let event_out = arg(&mut *ctx.engine, 8)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().kernels.contains_key(&kernel) {
        return finish_code(ctx, CL_INVALID_KERNEL);
    }
    if let Some(code) = check_work_geometry(ctx, work_dim, global_work_size, local_work_size)? {
        return finish_code(ctx, code);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    #[cfg(target_os = "macos")]
    {
        let dims = (work_dim as usize).min(3);
        let mut g = [1u32; 3];
        for (i, slot) in g.iter_mut().take(dims).enumerate() {
            let v = read_u64(
                &mut *ctx.engine,
                global_work_size.saturating_add((i * 8) as u64),
            )?;
            *slot = u32::try_from(v).unwrap_or(1).max(1);
        }
        let local = if local_work_size != 0 {
            let mut l = [1u32; 3];
            for (i, slot) in l.iter_mut().take(dims).enumerate() {
                let v = read_u64(
                    &mut *ctx.engine,
                    local_work_size.saturating_add((i * 8) as u64),
                )?;
                *slot = u32::try_from(v).unwrap_or(1).max(1);
            }
            Some(l)
        } else {
            None
        };
        dispatch_kernel_on_metal(ctx.state.opencl(), kernel, g, local);
    }
    emit_event(ctx, queue, CL_COMMAND_NDRANGE_KERNEL, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_task(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let kernel = ctx.engine.read_rdx()?;
    let num_events = ctx.engine.read_r8()?;
    let wait_list = ctx.engine.read_r9()?;
    let event_out = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if !ctx.state.opencl().kernels.contains_key(&kernel) {
        return finish_code(ctx, CL_INVALID_KERNEL);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    emit_event(ctx, queue, CL_COMMAND_TASK, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_native_kernel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let num_mem_objects = arg(&mut *ctx.engine, 4)?;
    let mem_list = arg(&mut *ctx.engine, 5)?;
    let num_events = arg(&mut *ctx.engine, 7)?;
    let wait_list = arg(&mut *ctx.engine, 8)?;
    let event_out = arg(&mut *ctx.engine, 9)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if num_mem_objects != 0 && mem_list == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if num_mem_objects > 0 {
        let objects = read_word_array(ctx, mem_list, bounded(num_mem_objects))?;
        for object in objects {
            if !ctx.state.opencl().buffers.contains_key(&object)
                && !ctx.state.opencl().images.contains_key(&object)
            {
                return finish_code(ctx, CL_INVALID_MEM_OBJECT);
            }
        }
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    // The host callback is never invoked (see the module doc); the enqueue itself
    // is accepted so a guest that batches native kernels still makes progress.
    emit_event(ctx, queue, CL_COMMAND_NATIVE_KERNEL, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

// ── Samplers ────────────────────────────────────────────────────────────

fn handle_cl_create_sampler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let normalized_coords = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clCreateSampler")?;
    let addressing_mode =
        crate::kernel32::low_u32(ctx.engine.read_r8()?, "clCreateSampler addressing")?;
    let filter_mode = crate::kernel32::low_u32(ctx.engine.read_r9()?, "clCreateSampler filter")?;
    let errcode_ret = arg(&mut *ctx.engine, 4)?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if normalized_coords > 1 || addressing_mode > 2 || filter_mode > 1 {
        return fail_create(ctx, errcode_ret, CL_INVALID_VALUE);
    }
    let handle = ctx.state.opencl().alloc_handle();
    ctx.state.opencl().samplers.insert(
        handle,
        SamplerRecord {
            context,
            normalized_coords,
            addressing_mode,
            filter_mode,
            refcount: 1,
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_get_sampler_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let sampler = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetSamplerInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().samplers.get(&sampler).copied() else {
        return finish_code(ctx, CL_INVALID_SAMPLER);
    };
    let payload = match param_name {
        CL_SAMPLER_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_SAMPLER_CONTEXT_PARAM => bytes_u64(record.context),
        CL_SAMPLER_NORMALIZED_COORDS_PARAM => bytes_u32(record.normalized_coords),
        CL_SAMPLER_ADDRESSING_MODE_PARAM => bytes_u32(record.addressing_mode),
        CL_SAMPLER_FILTER_MODE_PARAM => bytes_u32(record.filter_mode),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_retain_sampler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let sampler = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().samplers, sampler, |s| {
        &mut s.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_SAMPLER)
}

fn handle_cl_release_sampler(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let sampler = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().samplers, sampler, |s| {
        &mut s.refcount
    }) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_SAMPLER)
}

// ── Events ──────────────────────────────────────────────────────────────

fn handle_cl_create_user_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let errcode_ret = ctx.engine.read_rdx()?;
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    let handle = ctx.state.opencl().alloc_handle();
    let stamp = ctx.state.opencl().tick();
    ctx.state.opencl().events.insert(
        handle,
        EventRecord {
            context,
            queue: 0,
            command_type: CL_COMMAND_USER,
            status: CL_SUBMITTED,
            refcount: 1,
            user: true,
            profiling: [stamp, stamp, stamp, stamp],
            callbacks: Vec::new(),
        },
    );
    succeed_create(ctx, errcode_ret, handle)
}

fn handle_cl_set_user_event_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    let status_code = crate::kernel32::low_u32(arg(&mut *ctx.engine, 1)?, "clSetUserEventStatus")?;
    let status = i32::from_le_bytes(status_code.to_le_bytes());
    let Some(record) = ctx.state.opencl().events.get(&event).cloned() else {
        return finish_code(ctx, CL_INVALID_EVENT);
    };
    if !record.user {
        return finish_code(ctx, CL_INVALID_EVENT);
    }
    // Only CL_COMPLETE (0) or a negative error is legal; a positive status is a
    // programming error in the guest.
    if status > CL_COMPLETE {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if let Some(entry) = ctx.state.opencl().events.get_mut(&event) {
        entry.status = status;
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_set_event_callback(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    let callback_type = ctx.engine.read_rdx()?;
    let callback = ctx.engine.read_r8()?;
    let user_data = ctx.engine.read_r9()?;
    if !ctx.state.opencl().has_event(event) {
        return finish_code(ctx, CL_INVALID_EVENT);
    }
    if callback_type != 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if callback == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    if let Some(record) = ctx.state.opencl().events.get_mut(&event) {
        record.callbacks.push((callback, user_data));
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_retain_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    if retain_in(&mut ctx.state.opencl().events, event, |e| &mut e.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_EVENT)
}

fn handle_cl_release_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    if release_in(&mut ctx.state.opencl().events, event, |e| &mut e.refcount) {
        return finish_code(ctx, CL_SUCCESS);
    }
    finish_code(ctx, CL_INVALID_EVENT)
}

fn handle_cl_get_event_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetEventInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().events.get(&event).cloned() else {
        return finish_code(ctx, CL_INVALID_EVENT);
    };
    let payload = match param_name {
        CL_EVENT_COMMAND_QUEUE_PARAM => bytes_u64(record.queue),
        CL_EVENT_COMMAND_TYPE_PARAM => bytes_u32(record.command_type),
        CL_EVENT_REFERENCE_COUNT_PARAM => bytes_u32(record.refcount),
        CL_EVENT_COMMAND_EXECUTION_STATUS_PARAM => bytes_i32(record.status),
        CL_EVENT_CONTEXT_PARAM => bytes_u64(record.context),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_get_event_profiling_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let event = ctx.engine.read_rcx()?;
    let param_name = crate::kernel32::low_u32(ctx.engine.read_rdx()?, "clGetEventProfilingInfo")?;
    let param_value = ctx.engine.read_r8()?;
    let param_value_size = ctx.engine.read_r9()?;
    let param_value_size_ret = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.opencl().events.get(&event).cloned() else {
        return finish_code(ctx, CL_INVALID_EVENT);
    };
    let payload = match param_name {
        CL_PROFILING_COMMAND_QUEUED => bytes_u64(record.profiling[0]),
        CL_PROFILING_COMMAND_SUBMIT => bytes_u64(record.profiling[1]),
        CL_PROFILING_COMMAND_START => bytes_u64(record.profiling[2]),
        CL_PROFILING_COMMAND_END => bytes_u64(record.profiling[3]),
        _ => return finish_code(ctx, CL_INVALID_VALUE),
    };
    deliver(
        ctx,
        param_value,
        param_value_size,
        param_value_size_ret,
        &payload,
    )
}

fn handle_cl_wait_for_events(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let num_events = ctx.engine.read_rcx()?;
    let wait_list = ctx.engine.read_rdx()?;
    if num_events == 0 || wait_list == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let events = read_word_array(ctx, wait_list, bounded(num_events))?;
    let mut failed = false;
    for handle in events {
        let Some(record) = ctx.state.opencl().events.get(&handle) else {
            return finish_code(ctx, CL_INVALID_EVENT);
        };
        if record.status < CL_COMPLETE {
            failed = true;
        }
    }
    // Every event WIE hands out is already complete; the only wait that can
    // report a failure is one on a user event the guest itself marked failed.
    if failed {
        return finish_code(ctx, CL_EXEC_STATUS_ERROR_FOR_EVENTS_IN_WAIT_LIST);
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_marker(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let event_out = ctx.engine.read_rdx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    emit_event(ctx, queue, CL_COMMAND_MARKER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_marker_with_wait_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let num_events = ctx.engine.read_rdx()?;
    let wait_list = ctx.engine.read_r8()?;
    let event_out = ctx.engine.read_r9()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    emit_event(ctx, queue, CL_COMMAND_MARKER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_barrier(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    // Commands complete in submission order here, so a barrier is a no-op.
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_barrier_with_wait_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let num_events = ctx.engine.read_rdx()?;
    let wait_list = ctx.engine.read_r8()?;
    let event_out = ctx.engine.read_r9()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    emit_event(ctx, queue, CL_COMMAND_BARRIER, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_wait_for_events(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let num_events = ctx.engine.read_rdx()?;
    let wait_list = ctx.engine.read_r8()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_enqueue_migrate_mem_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let num_objects = ctx.engine.read_rdx()?;
    let objects = ctx.engine.read_r8()?;
    let num_events = arg(&mut *ctx.engine, 4)?;
    let wait_list = arg(&mut *ctx.engine, 5)?;
    let event_out = arg(&mut *ctx.engine, 6)?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    if num_objects == 0 || objects == 0 {
        return finish_code(ctx, CL_INVALID_VALUE);
    }
    let handles = read_word_array(ctx, objects, bounded(num_objects))?;
    for handle in handles {
        if !ctx.state.opencl().buffers.contains_key(&handle)
            && !ctx.state.opencl().images.contains_key(&handle)
        {
            return finish_code(ctx, CL_INVALID_MEM_OBJECT);
        }
    }
    if let Some(code) = check_wait_list(ctx, num_events, wait_list)? {
        return finish_code(ctx, code);
    }
    // One host device: there is nowhere to migrate to.
    emit_event(ctx, queue, CL_COMMAND_MIGRATE_MEM_OBJECTS, event_out)?;
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_flush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    finish_code(ctx, CL_SUCCESS)
}

fn handle_cl_finish(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    // Every enqueue already ran to completion on the host, so there is never
    // queued work left to drain.
    finish_code(ctx, CL_SUCCESS)
}

// ── CL/GL sharing ───────────────────────────────────────────────────────

/// A GL-sharing export: validate what the guest passed, then report that no share
/// group exists.
fn reject_gl_object(
    ctx: &mut HandlerContext<'_>,
    context: u64,
    errcode_ret: u64,
) -> Result<WinApiHandlerResult> {
    if !ctx.state.opencl().has_context(context) {
        return fail_create(ctx, errcode_ret, CL_INVALID_CONTEXT);
    }
    if errcode_ret != 0 {
        write_i32(&mut *ctx.engine, errcode_ret, CL_INVALID_GL_OBJECT)?;
    }
    ctx.finish(0)
}

fn handle_cl_create_from_gl_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let errcode_ret = arg(&mut *ctx.engine, 3)?;
    reject_gl_object(ctx, context, errcode_ret)
}

fn handle_cl_create_from_gl_texture(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let errcode_ret = arg(&mut *ctx.engine, 5)?;
    reject_gl_object(ctx, context, errcode_ret)
}

fn handle_cl_create_from_gl_render_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let errcode_ret = arg(&mut *ctx.engine, 3)?;
    reject_gl_object(ctx, context, errcode_ret)
}

fn handle_cl_enqueue_acquire_gl_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    finish_code(ctx, CL_INVALID_GL_OBJECT)
}

fn handle_cl_enqueue_release_gl_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().has_queue(queue) {
        return finish_code(ctx, CL_INVALID_COMMAND_QUEUE);
    }
    finish_code(ctx, CL_INVALID_GL_OBJECT)
}

fn handle_cl_get_gl_object_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mem = ctx.engine.read_rcx()?;
    if !ctx.state.opencl().buffers.contains_key(&mem)
        && !ctx.state.opencl().images.contains_key(&mem)
    {
        return finish_code(ctx, CL_INVALID_MEM_OBJECT);
    }
    finish_code(ctx, CL_INVALID_GL_OBJECT)
}

fn handle_cl_get_gl_texture_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_cl_get_gl_object_info(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These exercise whichever backing store this host has: on macOS with Metal
    /// that is real GPU memory, everywhere else the `Vec<u8>` fallback, and the
    /// assertions are the ones both must satisfy.

    #[test]
    fn a_new_buffer_reads_back_zeros() {
        let storage = BufferStorage::allocate(64, None);
        assert_eq!(storage.len(), 64);
        assert_eq!(storage.read_range(0, 64), Some(vec![0_u8; 64]));
    }

    /// The backing store is the GPU wherever the host has one. Skipped rather than
    /// faked on a host without Metal, which is exactly the fallback the tests
    /// above already cover.
    #[test]
    fn buffers_live_in_gpu_memory_when_there_is_a_device() {
        if crate::gpu::shared_gpu().is_none() {
            return;
        }
        let storage = BufferStorage::allocate(256, None);
        #[cfg(target_os = "macos")]
        assert!(
            matches!(storage, BufferStorage::Gpu(_)),
            "a host with a Metal device must back buffers with GPU memory"
        );
    }

    #[test]
    fn a_buffer_round_trips_a_range() {
        let mut storage = BufferStorage::allocate(64, None);
        assert!(storage.write_range(8, &[1, 2, 3, 4]));
        assert_eq!(storage.read_range(8, 12), Some(vec![1, 2, 3, 4]));
        // Ranges past the end are refused, never clamped into the store.
        assert!(!storage.write_range(62, &[1, 2, 3, 4]));
        assert_eq!(storage.read_range(60, 72), None);
    }

    #[test]
    fn host_bytes_become_the_initial_contents() {
        let initial = [9_u8, 8, 7, 6];
        let storage = BufferStorage::allocate(4, Some(&initial));
        assert_eq!(storage.read_range(0, 4), Some(initial.to_vec()));
    }

    #[test]
    fn fill_repeats_the_pattern_over_the_range() {
        let mut storage = BufferStorage::allocate(16, None);
        assert!(storage.fill_range(4, 8, &[0xAA, 0xBB]));
        assert_eq!(
            storage.read_range(0, 16),
            Some(vec![
                0, 0, 0, 0, 0xAA, 0xBB, 0xAA, 0xBB, 0xAA, 0xBB, 0xAA, 0xBB, 0, 0, 0, 0
            ])
        );
        // An empty pattern is not a fill.
        assert!(!storage.fill_range(0, 4, &[]));
    }

    #[test]
    fn translate_maps_keywords_and_keeps_identifiers() {
        assert_eq!(
            translate_line("__kernel void add(__global float* out) {"),
            "kernel void add(device float* out) {"
        );
        assert_eq!(
            translate_line("__local int tile[4];"),
            "threadgroup int tile[4];"
        );
        // A keyword inside an identifier belongs to the identifier.
        assert_eq!(
            translate_line("int my__global_count;"),
            "int my__global_count;"
        );
        // A qualifier with no MSL spelling leaves no gap behind it.
        assert_eq!(translate_line("__read_only int x;"), "int x;");
    }

    #[test]
    fn translate_prefixes_the_metal_headers() {
        let msl = translate_to_msl("__kernel void k(__global int* p) {}");
        assert!(msl.starts_with("#include <metal_stdlib>"));
        assert!(msl.contains("kernel void k(device int* p)"));
    }
}
