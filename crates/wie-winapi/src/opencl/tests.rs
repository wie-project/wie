//! Tests for `OPENCL.dll`: the buffer backing store, the OpenCL C → MSL
//! translation, and real kernel compilation plus execution on the host's GPU.
//!
//! The handler tests drive `dispatch_opencl` with the guest registers a Win64
//! call would carry, exactly as `wie-runtime` does, and assert the *exact bytes*
//! `clEnqueueReadBuffer` hands back after a dispatch — the only assertion that
//! proves a kernel really ran, since a dispatch that computed nothing leaves the
//! buffer holding what the test wrote.
//!
//! The execution tests are skipped when the host has no Metal device: on such a
//! host the layer still answers every call and validates every argument, it
//! simply computes nothing (the documented fallback, the same one a `cl_mem`
//! takes when it cannot live in GPU memory).

use wie_cpu::{CpuEngine, IcedCpu};

use super::*;
use crate::WinApiState;
use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};

/// Guest scratch: a region the fixture maps for itself, clear of both the
/// fixture heap (`0x2000..0x10000`) and the stack (`0x100_0000`).
///
/// It is a separate mapping because a program's source is read as a NUL-terminated
/// string in whole 4 KiB page slices, so the bytes after the source have to be
/// mapped too — the shared guest window ends four pages past `0x1_0000`.
const SCRATCH: u64 = 0x20_0000;
/// Size of that mapping: one page per structure below, and then some.
const SCRATCH_SIZE: usize = 0x1_0000;
/// Program source text.
const SOURCE: u64 = SCRATCH;
/// Host bytes handed to `clEnqueueWriteBuffer` / read out of
/// `clEnqueueReadBuffer`.
const HOST_BYTES: u64 = SCRATCH + 0x1000;
/// The `size_t` arrays a dispatch's global/local work size live in.
const GLOBAL_SIZE: u64 = SCRATCH + 0x2000;
const LOCAL_SIZE: u64 = SCRATCH + 0x2100;
/// `errcode_ret` slots, one per kind of object.
const ERRCODE: u64 = SCRATCH + 0x3000;
/// `param_value` / `param_value_size_ret` slots.
const PARAM_VALUE: u64 = SCRATCH + 0x3100;
const PARAM_SIZE: u64 = SCRATCH + 0x3200;
/// One struct-sized scratch region: a device list, a context property, a
/// `cl_buffer_region`.
const STRUCT_SLOT: u64 = SCRATCH + 0x3300;
/// The `const char*` array `clCreateProgramWithSource` reads: `strings` is a
/// pointer to pointers, not the source text itself.
const STRING_POINTERS: u64 = SCRATCH + 0x3400;
/// The handler-entry `RSP` `crate::test_support` seeds.
const STACK_TOP: u64 = 0x100_FF00;
/// Offset of the first stack-passed argument from `RSP` at handler entry.
const FIRST_STACK_ARG: u64 = 0x28;
/// The guest-heap control block's address, whose first qword is the bump cursor.
const HEAP_CTRL: u64 = 0x2000;

/// A test fixture: an engine with a stack, guest pages, a seeded heap cursor and
/// the matching state.
struct Fixture {
    engine: IcedCpu,
    state: WinApiState,
}

impl Fixture {
    fn new() -> Self {
        let mut engine = test_engine();
        engine
            .mem_map(SCRATCH, SCRATCH_SIZE, wie_cpu::RwxPerms::ALL)
            .expect("map the opencl test scratch");
        engine
            .mem_write(HEAP_CTRL, &HEAP_CTRL.to_le_bytes())
            .expect("seed the heap bump cursor");
        Self {
            engine,
            state: test_state_with_bump_heap(),
        }
    }

    /// Whether this host can run a kernel at all.
    fn has_gpu() -> bool {
        crate::gpu::shared_gpu().is_some()
    }

    /// Dispatch one export with `args` in the Win64 argument locations.
    fn call(&mut self, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        self.engine.write_rcx(register(0)).expect("write rcx");
        self.engine.write_rdx(register(1)).expect("write rdx");
        self.engine.write_r8(register(2)).expect("write r8");
        self.engine.write_r9(register(3)).expect("write r9");
        self.engine.write_rsp(STACK_TOP).expect("reset rsp");
        self.engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write the return address");
        for (spilled, value) in args.iter().skip(4).enumerate() {
            let address = STACK_TOP + FIRST_STACK_ARG + (spilled as u64) * 8;
            self.engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write a spilled argument");
        }
        dispatch_opencl(
            &mut HandlerContext::new(&mut self.engine, test_environment(), &mut self.state),
            name,
        )
        .unwrap_or_else(|error| panic!("dispatch {name}: {error}"))
        .unwrap_or_else(|| panic!("handler {name} is missing"))
        .return_value
    }

    /// The `cl_int` one export reports.
    fn code(&mut self, name: &str, args: &[u64]) -> i32 {
        let value = self.call(name, args);
        let bytes = u32::try_from(value).unwrap_or(0).to_le_bytes();
        i32::from_le_bytes(bytes)
    }

    /// The same call, asserted to have returned `CL_SUCCESS`.
    fn ok(&mut self, name: &str, args: &[u64]) -> u64 {
        let value = self.call(name, args);
        let bytes = u32::try_from(value).unwrap_or(0).to_le_bytes();
        let code = i32::from_le_bytes(bytes);
        assert_eq!(code, CL_SUCCESS, "{name} reported {code}");
        value
    }

    /// A create call: the handle is the return value and `CL_SUCCESS` lands in
    /// the `errcode_ret` slot, which is the shape every `clCreate*` has.
    fn take(&mut self, name: &str, args: &[u64]) -> u64 {
        let handle = self.call(name, args);
        assert_eq!(self.error_code(), CL_SUCCESS, "{name} reported an error");
        assert_ne!(handle, 0, "{name} returned no handle");
        handle
    }

    fn write_u32(&mut self, address: u64, value: u32) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("write u32");
    }

    fn write_u64(&mut self, address: u64, value: u64) {
        self.engine
            .mem_write(address, &value.to_le_bytes())
            .expect("write u64");
    }

    fn read_u64(&mut self, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        self.engine.mem_read(address, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }

    fn read_bytes(&mut self, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        self.engine
            .mem_read(address, &mut bytes)
            .expect("read bytes");
        bytes
    }

    fn write_bytes(&mut self, address: u64, bytes: &[u8]) {
        self.engine.mem_write(address, bytes).expect("write bytes");
    }

    fn error_code(&mut self) -> i32 {
        i32::from_le_bytes(
            u32::try_from(self.read_u64(ERRCODE))
                .unwrap_or(0)
                .to_le_bytes(),
        )
    }

    /// A context on the fake platform.
    fn create_context(&mut self) -> u64 {
        self.write_u64(STRUCT_SLOT, DEVICE_ID);
        self.take("clcreatecontext", &[0, 1, STRUCT_SLOT, 0, 0, ERRCODE])
    }

    fn create_queue(&mut self, context: u64) -> u64 {
        self.take("clcreatecommandqueue", &[context, DEVICE_ID, 0, ERRCODE])
    }

    /// A buffer of `size` zeroed bytes.
    fn create_buffer(&mut self, context: u64, size: u64) -> u64 {
        self.take("clcreatebuffer", &[context, 0, size, 0, ERRCODE])
    }

    /// A buffer whose contents are `bytes` from the start (`CL_MEM_COPY_HOST_PTR`).
    fn create_buffer_with(&mut self, context: u64, bytes: &[u8]) -> u64 {
        self.write_bytes(HOST_BYTES, bytes);
        self.take(
            "clcreatebuffer",
            &[
                context,
                u64::from(CL_MEM_COPY_HOST_PTR),
                bytes.len() as u64,
                HOST_BYTES,
                ERRCODE,
            ],
        )
    }

    /// Read `len` bytes of `buffer` back through the guest, which is what a
    /// kernel's output is verified with.
    fn read_buffer(&mut self, queue: u64, buffer: u64, len: usize) -> Vec<u8> {
        self.ok(
            "clenqueuereadbuffer",
            &[queue, buffer, 0, 0, len as u64, HOST_BYTES, 0, 0, 0],
        );
        self.read_bytes(HOST_BYTES, len)
    }

    /// Create and build a program, asserting the build succeeded.
    fn build(&mut self, context: u64, source: &str) -> u64 {
        self.write_bytes(SOURCE, source.as_bytes());
        self.write_u64(STRING_POINTERS, SOURCE);
        let program = self.take(
            "clcreateprogramwithsource",
            &[context, 1, STRING_POINTERS, 0, ERRCODE],
        );
        self.ok("clbuildprogram", &[program, 0, 0, 0, 0, 0]);
        program
    }

    fn create_kernel(&mut self, program: u64, name: &str) -> u64 {
        self.write_bytes(PARAM_SIZE, name.as_bytes());
        self.write_bytes(PARAM_SIZE + name.len() as u64, &[0]);
        self.take("clcreatekernel", &[program, PARAM_SIZE, ERRCODE])
    }

    /// `clSetKernelArg` with `bytes` as the argument value.
    fn set_arg_bytes(&mut self, kernel: u64, index: u64, bytes: &[u8]) {
        self.write_bytes(STRUCT_SLOT, bytes);
        self.ok(
            "clsetkernelarg",
            &[kernel, index, bytes.len() as u64, STRUCT_SLOT],
        );
    }

    /// `clSetKernelArg` with a `cl_mem` handle.
    fn set_arg_buffer(&mut self, kernel: u64, index: u64, buffer: u64) {
        self.write_u64(STRUCT_SLOT, buffer);
        self.ok("clsetkernelarg", &[kernel, index, 8, STRUCT_SLOT]);
    }

    /// `clSetKernelArg` for a `__local` argument: a size and a null pointer.
    fn set_arg_local(&mut self, kernel: u64, index: u64, bytes: u64) {
        self.ok("clsetkernelarg", &[kernel, index, bytes, 0]);
    }

    /// `clEnqueueNDRangeKernel`, returning the event.
    fn enqueue(&mut self, queue: u64, kernel: u64, global: &[u64], local: &[u64]) -> u64 {
        for (index, value) in global.iter().copied().enumerate() {
            self.write_u64(GLOBAL_SIZE + (index as u64) * 8, value);
        }
        for (index, value) in local.iter().copied().enumerate() {
            self.write_u64(LOCAL_SIZE + (index as u64) * 8, value);
        }
        self.ok(
            "clenqueuendrangekernel",
            &[
                queue,
                kernel,
                global.len() as u64,
                // `global_work_offset`: always null, which OpenCL 1.2 requires.
                0,
                GLOBAL_SIZE,
                if local.is_empty() { 0 } else { LOCAL_SIZE },
                0,
                0,
                PARAM_VALUE,
            ],
        );
        self.read_u64(PARAM_VALUE)
    }

    /// `clGetEventProfilingInfo` as one number.
    fn profiling(&mut self, event: u64, param: u32) -> u64 {
        self.ok(
            "clgeteventprofilinginfo",
            &[event, u64::from(param), PARAM_VALUE, 8, PARAM_SIZE],
        );
        self.read_u64(PARAM_VALUE)
    }

    /// `clGetEventInfo` as one number.
    fn event_status(&mut self, event: u64) -> i32 {
        self.ok(
            "clgeteventinfo",
            &[
                event,
                u64::from(CL_EVENT_COMMAND_EXECUTION_STATUS_PARAM),
                PARAM_VALUE,
                4,
                PARAM_SIZE,
            ],
        );
        i32::from_le_bytes(
            self.read_bytes(PARAM_VALUE, 4)
                .as_slice()
                .try_into()
                .expect("four bytes"),
        )
    }
}

/// `f32` bytes, so a test can state the values a kernel should have produced.
fn f32_bytes(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn bytes_f32(bytes: &[u8]) -> Vec<f32> {
    let (words, _tail) = bytes.as_chunks::<4>();
    words.iter().map(|word| f32::from_le_bytes(*word)).collect()
}

fn i32_bytes(values: &[i32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn bytes_i32(bytes: &[u8]) -> Vec<i32> {
    let (words, _tail) = bytes.as_chunks::<4>();
    words.iter().map(|word| i32::from_le_bytes(*word)).collect()
}

// ── The backing store ───────────────────────────────────────────────────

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

// ── Real kernel execution ───────────────────────────────────────────────

/// One work-item per element: `out = a + b`, over a 1-D grid with an explicit
/// work-group size so `get_local_id`/`get_local_size` are exercised too.
#[test]
fn a_vector_add_kernel_computes_the_sum() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let count = 64_u64;
    let a: Vec<f32> = (0..count).map(|value| value as f32).collect();
    let b: Vec<f32> = (0..count).map(|value| (value * 2) as f32).collect();
    let a_buffer = fixture.create_buffer_with(context, &f32_bytes(&a));
    let b_buffer = fixture.create_buffer_with(context, &f32_bytes(&b));
    let out_buffer = fixture.create_buffer(context, count * 4);
    let program = fixture.build(
        context,
        "__kernel void vecadd(__global const float* a, __global const float* b,
                              __global float* out, const int n) {
             int gid = get_global_id(0);
             if (gid >= n) { return; }
             out[gid] = a[gid] + b[gid] + (float)get_local_size(0) * 0.0f
                        + (float)(get_local_id(0) - get_local_id(0));
         }",
    );
    let kernel = fixture.create_kernel(program, "vecadd");
    fixture.set_arg_buffer(kernel, 0, a_buffer);
    fixture.set_arg_buffer(kernel, 1, b_buffer);
    fixture.set_arg_buffer(kernel, 2, out_buffer);
    fixture.set_arg_bytes(kernel, 3, &(count as i32).to_le_bytes());
    let event = fixture.enqueue(queue, kernel, &[count], &[16]);

    let expected: Vec<f32> = a.iter().zip(&b).map(|(left, right)| left + right).collect();
    let computed = fixture.read_buffer(queue, out_buffer, (count * 4) as usize);
    assert_eq!(bytes_f32(&computed), expected, "the kernel's output");
    assert_eq!(fixture.event_status(event), CL_COMPLETE);
}

/// A 2-D grid: `out[x * height + y] = in[y * width + x]`, so a wrong
/// `get_global_id(1)` writes every row into the same place and the assertion
/// catches it.
#[test]
fn a_two_dimensional_grid_indexes_rows_and_columns() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let (width, height) = (4_u64, 3_u64);
    let matrix: Vec<f32> = (0..width * height).map(|value| value as f32).collect();
    let in_buffer = fixture.create_buffer_with(context, &f32_bytes(&matrix));
    let out_buffer = fixture.create_buffer(context, width * height * 4);
    let program = fixture.build(
        context,
        "__kernel void transpose(__global const float* in, __global float* out,
                                 const int width, const int height) {
             int x = get_global_id(0);
             int y = get_global_id(1);
             if (x < width && y < height) {
                 out[x * height + y] = in[y * width + x];
             }
         }",
    );
    let kernel = fixture.create_kernel(program, "transpose");
    fixture.set_arg_buffer(kernel, 0, in_buffer);
    fixture.set_arg_buffer(kernel, 1, out_buffer);
    fixture.set_arg_bytes(kernel, 2, &(width as i32).to_le_bytes());
    fixture.set_arg_bytes(kernel, 3, &(height as i32).to_le_bytes());
    fixture.enqueue(queue, kernel, &[width, height], &[2, 3]);

    let mut expected = vec![0.0_f32; (width * height) as usize];
    for x in 0..width {
        for y in 0..height {
            expected[(x * height + y) as usize] = matrix[(y * width + x) as usize];
        }
    }
    let computed = fixture.read_buffer(queue, out_buffer, (width * height * 4) as usize);
    assert_eq!(bytes_f32(&computed), expected);
}

/// A `__local` reduction: every work-group sums its 16 values through
/// threadgroup memory, with a `barrier` between the load and each step, and
/// writes one partial sum per group.
#[test]
fn local_memory_reduction_with_a_barrier() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let (count, group) = (64_u64, 16_u64);
    let values: Vec<f32> = (1..=count).map(|value| value as f32).collect();
    let values_buffer = fixture.create_buffer_with(context, &f32_bytes(&values));
    let sums_buffer = fixture.create_buffer(context, (count / group) * 4);
    let program = fixture.build(
        context,
        "__kernel void reduce(__global const float* values, __global float* sums,
                              __local float* tile) {
             int lid = get_local_id(0);
             int gid = get_global_id(0);
             tile[lid] = values[gid];
             barrier(CLK_LOCAL_MEM_FENCE);
             for (int stride = (int)get_local_size(0) / 2; stride > 0; stride >>= 1) {
                 if (lid < stride) {
                     tile[lid] += tile[lid + stride];
                 }
                 barrier(CLK_LOCAL_MEM_FENCE);
             }
             if (lid == 0) {
                 sums[get_group_id(0)] = tile[0];
             }
         }",
    );
    let kernel = fixture.create_kernel(program, "reduce");
    fixture.set_arg_buffer(kernel, 0, values_buffer);
    fixture.set_arg_buffer(kernel, 1, sums_buffer);
    // A `__local` argument is its size with a null pointer.
    fixture.set_arg_local(kernel, 2, group * 4);
    fixture.enqueue(queue, kernel, &[count], &[group]);

    let expected: Vec<f32> = (0..count / group)
        .map(|index| {
            let start = index * group;
            values[start as usize..(start + group) as usize]
                .iter()
                .sum()
        })
        .collect();
    let computed = fixture.read_buffer(queue, sums_buffer, (count / group * 4) as usize);
    assert_eq!(bytes_f32(&computed), expected, "one sum per work-group");
}

/// A scalar and a vector argument both reach the kernel, and the vector type
/// survives the translation.
#[test]
fn scalar_and_vector_arguments_reach_the_kernel() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let out_buffer = fixture.create_buffer(context, 2 * 16);
    let program = fixture.build(
        context,
        "__kernel void scale4(__global float4* out, const float4 factor) {
             float4 base = (float4)(1.0f, 2.0f, 3.0f, 4.0f);
             out[get_global_id(0)] = base * factor;
         }",
    );
    let kernel = fixture.create_kernel(program, "scale4");
    fixture.set_arg_buffer(kernel, 0, out_buffer);
    fixture.set_arg_bytes(kernel, 1, &f32_bytes(&[2.0, 2.0, 2.0, 2.0]));
    fixture.enqueue(queue, kernel, &[2], &[1]);

    let computed = bytes_f32(&fixture.read_buffer(queue, out_buffer, 32));
    assert_eq!(computed, vec![2.0, 4.0, 6.0, 8.0, 2.0, 4.0, 6.0, 8.0]);
}

/// `atomic_add` from every work-item of a grid, several times each: the counter
/// is only right if the atomic really is one.
#[test]
fn atomic_add_accumulates_across_work_items() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let counter = fixture.create_buffer(context, 4);
    let program = fixture.build(
        context,
        "__kernel void bump(__global int* counter, const int rounds) {
             for (int i = 0; i < rounds; ++i) {
                 atomic_add(counter, 1);
             }
         }",
    );
    let kernel = fixture.create_kernel(program, "bump");
    fixture.set_arg_buffer(kernel, 0, counter);
    fixture.set_arg_bytes(kernel, 1, &4_i32.to_le_bytes());
    fixture.enqueue(queue, kernel, &[8], &[8]);

    assert_eq!(bytes_i32(&fixture.read_buffer(queue, counter, 4)), vec![32]);
}

/// Math builtins: `sqrt`, `fabs`, `fma`, `min`/`max`/`clamp` all survive the
/// translation and compute what OpenCL says they compute.
#[test]
fn math_builtins_compute_their_opencl_values() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let out_buffer = fixture.create_buffer(context, 4 * 4);
    let program = fixture.build(
        context,
        "__kernel void maths(__global float* out, const float x) {
             out[0] = sqrt(x) + fabs(-x);
             out[1] = fma(x, 3.0f, 1.0f);
             out[2] = clamp(x, 2.0f, 8.0f);
             out[3] = min(max(x, 5.0f), 20.0f);
         }",
    );
    let kernel = fixture.create_kernel(program, "maths");
    fixture.set_arg_buffer(kernel, 0, out_buffer);
    fixture.set_arg_bytes(kernel, 1, &16.0_f32.to_le_bytes());
    fixture.enqueue(queue, kernel, &[1], &[1]);

    let computed = bytes_f32(&fixture.read_buffer(queue, out_buffer, 16));
    assert_eq!(computed, vec![20.0, 49.0, 8.0, 16.0]);
}

/// `clEnqueueTask` really runs the kernel: one work-item, one work-group.
#[test]
fn cl_enqueue_task_runs_a_single_work_item() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let out_buffer = fixture.create_buffer(context, 4);
    let program = fixture.build(
        context,
        "__kernel void single(__global int* out, const int value) {
             out[0] = value * 3;
         }",
    );
    let kernel = fixture.create_kernel(program, "single");
    fixture.set_arg_buffer(kernel, 0, out_buffer);
    fixture.set_arg_bytes(kernel, 1, &7_i32.to_le_bytes());
    fixture.ok("clenqueuetask", &[queue, kernel, 0, 0, PARAM_VALUE]);
    let event = fixture.read_u64(PARAM_VALUE);

    assert_eq!(
        bytes_i32(&fixture.read_buffer(queue, out_buffer, 4)),
        vec![21]
    );
    assert_eq!(fixture.event_status(event), CL_COMPLETE);
}

/// A dispatch's event carries profiling stamps that span the work, so
/// `clGetEventProfilingInfo` answers `END >= START > 0`.
#[test]
fn a_dispatch_records_profiling_stamps() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let out_buffer = fixture.create_buffer(context, 4);
    let program = fixture.build(
        context,
        "__kernel void store(__global int* out, const int value) {
             out[get_global_id(0)] = value;
         }",
    );
    let kernel = fixture.create_kernel(program, "store");
    fixture.set_arg_buffer(kernel, 0, out_buffer);
    fixture.set_arg_bytes(kernel, 1, &5_i32.to_le_bytes());
    let event = fixture.enqueue(queue, kernel, &[1], &[1]);

    let queued = fixture.profiling(event, CL_PROFILING_COMMAND_QUEUED);
    let start = fixture.profiling(event, CL_PROFILING_COMMAND_START);
    let end = fixture.profiling(event, CL_PROFILING_COMMAND_END);
    assert!(queued > 0, "a stamp is a nanosecond count");
    assert!(start >= queued, "start {start} after queued {queued}");
    assert!(end > start, "end {end} after start {start}");
    assert_eq!(
        bytes_i32(&fixture.read_buffer(queue, out_buffer, 4)),
        vec![5]
    );
}

/// A map after a dispatch hands the guest the bytes the kernel computed, so a
/// guest that maps instead of reading sees the same results.
#[test]
fn a_mapped_buffer_shows_the_kernel_output() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let values = f32_bytes(&[1.0, 2.0, 3.0, 4.0]);
    let in_buffer = fixture.create_buffer_with(context, &values);
    let out_buffer = fixture.create_buffer(context, 16);
    let program = fixture.build(
        context,
        "__kernel void twice(__global const float* in, __global float* out) {
             int gid = get_global_id(0);
             out[gid] = in[gid] * 2.0f;
         }",
    );
    let kernel = fixture.create_kernel(program, "twice");
    fixture.set_arg_buffer(kernel, 0, in_buffer);
    fixture.set_arg_buffer(kernel, 1, out_buffer);
    fixture.enqueue(queue, kernel, &[4], &[4]);

    let mapped = fixture.take(
        "clenqueuemapbuffer",
        &[queue, out_buffer, 0, 1, 0, 16, 0, 0, PARAM_VALUE, ERRCODE],
    );
    assert_ne!(mapped, 0, "a map hands back a guest pointer");
    assert_eq!(
        bytes_f32(&fixture.read_bytes(mapped, 16)),
        vec![2.0, 4.0, 6.0, 8.0]
    );
    fixture.ok(
        "clenqueueunmapmemobject",
        &[queue, out_buffer, mapped, 0, 0, 0],
    );
}

/// `clEnqueueFillBuffer` and `clEnqueueCopyBuffer` move the pattern the kernel
/// then reads, which is the round trip a guest's staging code relies on.
#[test]
fn fill_and_copy_reach_the_kernel() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let staged = fixture.create_buffer(context, 16);
    let out_buffer = fixture.create_buffer(context, 16);
    // The fill pattern is a one-element pattern: `3.0f`.
    fixture.write_u32(STRUCT_SLOT, 3.0_f32.to_bits());
    fixture.ok(
        "clenqueuefillbuffer",
        &[queue, staged, STRUCT_SLOT, 4, 0, 16, 0, 0, 0],
    );
    fixture.ok(
        "clenqueuecopybuffer",
        &[queue, staged, out_buffer, 0, 0, 16, 0, 0, 0],
    );

    let program = fixture.build(
        context,
        "__kernel void add_one(__global float* out) {
             int gid = get_global_id(0);
             out[gid] = out[gid] + 1.0f;
         }",
    );
    let kernel = fixture.create_kernel(program, "add_one");
    fixture.set_arg_buffer(kernel, 0, out_buffer);
    fixture.enqueue(queue, kernel, &[4], &[4]);

    assert_eq!(
        bytes_f32(&fixture.read_buffer(queue, out_buffer, 16)),
        vec![4.0, 4.0, 4.0, 4.0]
    );
}

/// A dispatch whose pointer argument was never set is `CL_INVALID_KERNEL_ARGS`,
/// not a kernel reading guest memory.
#[test]
fn a_missing_buffer_argument_is_refused() {
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let program = fixture.build(
        context,
        "__kernel void needs_buffer(__global float* out) {
             out[get_global_id(0)] = 1.0f;
         }",
    );
    let kernel = fixture.create_kernel(program, "needs_buffer");
    for (index, value) in [1_u64].iter().copied().enumerate() {
        fixture.write_u64(GLOBAL_SIZE + (index as u64) * 8, value);
    }
    let code = fixture.code(
        "clenqueuendrangekernel",
        &[queue, kernel, 1, 0, GLOBAL_SIZE, 0, 0, 0, PARAM_VALUE],
    );
    assert_eq!(code, CL_INVALID_KERNEL_ARGS);
}

/// A kernel name the source never declares is refused at `clCreateKernel`, so a
/// typo cannot become a kernel that never runs.
#[test]
fn an_unknown_kernel_name_is_refused() {
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let program = fixture.build(
        context,
        "__kernel void present(__global float* out) { out[0] = 1.0f; }",
    );
    fixture.write_bytes(PARAM_SIZE, b"absent\0");
    let value = fixture.call("clcreatekernel", &[program, PARAM_SIZE, ERRCODE]);
    assert_eq!(value, 0);
    assert_eq!(fixture.error_code(), CL_INVALID_KERNEL_NAME);
}

/// Two dispatching kernels in one program share a translation, and each keeps
/// its own signature: the buffer-only kernel needs no second argument.
#[test]
fn two_kernels_in_one_program_both_run() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let first = fixture.create_buffer(context, 4);
    let second = fixture.create_buffer(context, 4);
    let program = fixture.build(
        context,
        "__kernel void write_one(__global int* out) { out[0] = 11; }
         __kernel void write_two(__global int* out) { out[0] = 22; }",
    );
    let one = fixture.create_kernel(program, "write_one");
    let two = fixture.create_kernel(program, "write_two");
    fixture.set_arg_buffer(one, 0, first);
    fixture.set_arg_buffer(two, 0, second);
    fixture.enqueue(queue, one, &[1], &[1]);
    fixture.enqueue(queue, two, &[1], &[1]);

    assert_eq!(bytes_i32(&fixture.read_buffer(queue, first, 4)), vec![11]);
    assert_eq!(bytes_i32(&fixture.read_buffer(queue, second, 4)), vec![22]);
}

/// A device function keeps working after the translation gives it the
/// work-item struct, and the kernel that calls it sees the result.
#[test]
fn a_device_function_shares_the_work_item_context() {
    if !Fixture::has_gpu() {
        return;
    }
    let mut fixture = Fixture::new();
    let context = fixture.create_context();
    let queue = fixture.create_queue(context);
    let out_buffer = fixture.create_buffer(context, 16);
    let program = fixture.build(
        context,
        "inline int offset_value(__global const int* values, int index) {
             return values[index] + (int)get_global_id(0);
         }
         __kernel void use_helper(__global const int* values, __global int* out) {
             int gid = get_global_id(0);
             out[gid] = offset_value(values, gid);
         }",
    );
    let values_buffer = fixture.create_buffer_with(context, &i32_bytes(&[10, 20, 30, 40]));
    let kernel = fixture.create_kernel(program, "use_helper");
    fixture.set_arg_buffer(kernel, 0, values_buffer);
    fixture.set_arg_buffer(kernel, 1, out_buffer);
    fixture.enqueue(queue, kernel, &[4], &[2]);

    assert_eq!(
        bytes_i32(&fixture.read_buffer(queue, out_buffer, 16)),
        vec![10, 21, 32, 43]
    );
}
