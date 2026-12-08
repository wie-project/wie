# safe-metal

Safe, higher-level Rust bindings over [`objc2-metal`] for rendering on Apple
Silicon.

`safe-metal` wraps Metal's raw Objective-C surface in checked RAII types: every
call into Metal lives behind an API that validates its arguments on the CPU
first, encoders are always ended, and CPU-visible memory the GPU may still be
reading is guarded by frame pacing. It is a standalone leaf crate: it depends on
no other crate in this workspace, and nothing in the workspace depends on it.

The crate is empty on targets other than macOS.

[`objc2-metal`]: https://docs.rs/objc2-metal

## Modules

| Module | What it owns |
| --- | --- |
| `device` | `Device` and the capability queries draw validation needs |
| `command` | `CommandQueue`, `CommandBuffer`, `FramesInFlight`, `FrameSlot` |
| `sync` | `SharedEvent`, `Event`, `Fence`: signals, waits and barriers |
| `buffer` | `Buffer`, shared or private storage, checked copies |
| `texture` | `Texture`, `PixelFormat`, `TextureDescriptor`, `TextureUsage` |
| `iosurface` | `IoSurface` and `texture_from`, the only path to a presented frame |
| `library` | `Library` and `Function`, compiled from Metal shading-language source |
| `pipeline` | `RenderPipelineState`, its descriptor, vertex layout and blending |
| `depth_stencil` | `DepthStencilState` and its descriptor |
| `sampler` | `SamplerState` and its descriptor |
| `render` | Render passes, `RenderEncoder`, draw validation, MRT and MSAA resolve |
| `query` | Visibility result buffers, GPU timestamps, `CounterSampleBuffer` |
| `argument` | `ResourceUsage`, the residency declarations an encoder records |
| `blit` | The blit encoder: buffer and texture copies, fills, mip generation |
| `ring` | `RingBuffer`, a per-frame allocator over one shared buffer |
| `error` | `Error` and `Result` |

## Example

```rust,no_run
use safe_metal::command::FramesInFlight;
use safe_metal::device::Device;
use safe_metal::error::Result;
use safe_metal::library::{CompileOptions, Library};
use safe_metal::pipeline::{
    ColorAttachment as PipelineColorAttachment, RenderPipelineDescriptor, RenderPipelineState,
};
use safe_metal::render::{
    ColorAttachment, ColorLoad, PrimitiveType, RenderPassDescriptor, begin,
};
use safe_metal::texture::{PixelFormat, StorageMode, Texture, TextureDescriptor, TextureUsage};

const SHADER: &str = r"
    #include <metal_stdlib>
    using namespace metal;

    vertex float4 vertex_main(uint id [[vertex_id]]) {
        float2 corners[3] = { float2(-1.0, -1.0), float2(3.0, -1.0), float2(-1.0, 3.0) };
        return float4(corners[id], 0.0, 1.0);
    }

    fragment float4 fragment_main() {
        return float4(0.0, 1.0, 0.0, 1.0);
    }
";

fn main() -> Result<()> {
    let device = Device::system_default()?;
    let queue = device.new_command_queue()?;

    let library = Library::from_source(&device, SHADER, &CompileOptions::default())?;
    let pipeline = RenderPipelineState::new(
        &device,
        &RenderPipelineDescriptor::new(library.function("vertex_main")?)
            .with_fragment_function(library.function("fragment_main")?)
            .with_color_attachment(0, PipelineColorAttachment::new(PixelFormat::Bgra8Unorm)),
    )?;

    // A GPU-only render target: the CPU never reads it, so it needs no
    // SHADER_READ usage and no shared storage.
    let target = Texture::new(
        &device,
        &TextureDescriptor::new(640, 480, PixelFormat::Bgra8Unorm)
            .with_storage_mode(StorageMode::Private)
            .with_usage(TextureUsage::RENDER_TARGET),
    )?;

    // At most two frames in flight, so the slot for this frame is only handed
    // out once the frame before it has finished on the GPU.
    let mut frames = FramesInFlight::new(2)?;
    let mut slot = frames.acquire();
    let command_buffer = queue.command_buffer()?;

    let mut pass = RenderPassDescriptor::new();
    pass.push_color(ColorAttachment::new(&target).with_load(ColorLoad::Clear {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 1.0,
    }))?;

    {
        // The encoder holds the command buffer's encoder claim; dropping it
        // ends the pass, and the buffer can only be committed afterwards.
        let mut encoder = begin(&command_buffer, &pass)?;
        encoder.set_pipeline(&pipeline)?;
        encoder.draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)?;
        encoder.end();
    }

    // The slot is released when the GPU finishes, not when this function
    // returns.
    slot.signal_on_completion(&command_buffer);
    let committed = command_buffer.commit();
    committed.wait_until_completed();
    committed.error().map_or(Ok(()), Err)
}
```

Per-frame uploads belong in a `ring::RingBuffer` region for the slot above,
because the CPU and the GPU map the same memory on Apple Silicon and nothing
synchronises a CPU write against a GPU read.

## Safety model

### Checked on the CPU, before Metal sees anything

* **Ranges and regions.** Buffer offsets and lengths are checked against the
  buffer's cached length; texture regions against the mip level's dimensions,
  the format's row layout and the slice's length; blit copies against both sides.
* **Descriptors.** Texture dimensions against the Apple GPU limit, mip counts
  against the base size, sample counts against the Apple set, storage mode
  against usage, and the render-target usage every attachment needs.
* **Pipeline against pass.** Colour, depth and stencil formats and the sample
  count must match the attachments Metal will bind them to, because a mismatch
  aborts the process instead of returning an error.
* **Pipeline against shader reflection.** Every active `[[stage_in]]` attribute
  the vertex function declares is reflected out of Metal and checked before the
  pipeline is created: the vertex descriptor must carry an attribute at that
  index, and its format's component kind must be one the shader type can read —
  float, half and normalized-integer formats feed `float`/`half` inputs,
  unnormalized integer formats feed an integer input of the same signedness.
  A mismatch is [`Error::VertexFormatMismatch`] (or
  [`Error::MissingVertexAttribute`]) naming the attribute, instead of an opaque
  Metal pipeline error or a silently mis-decoded fetch.
* **Draws against bindings.** Every vertex fetch a pipeline reads must land in a
  buffer bound at that slot; vertex, index, texture and sampler indices must be
  in Metal's argument ranges; index offsets must be aligned to the index size.
* **Index ranges that match the index list.** `render::IndexRange` has no
  checked constructor from two arbitrary numbers. It comes from
  `IndexRange::of_u16`/`of_u32` over the CPU-side list the caller is about to
  upload, from `draw_indexed_primitives_scan` over a `Shared` index buffer, or
  from `RingBuffer::alloc_indices_u16`/`alloc_indices_u32`, which upload the
  indices and return the range for exactly those bytes. `IndexRange::from_raw`
  is `unsafe`, and its `# Safety` section is the promise the bounds check
  relies on.
* **Block-compressed regions.** A BC region must start on a block boundary and
  cover whole blocks; row pitches and buffer sizes are counted in block rows,
  not pixel rows, for both CPU copies and blits.
* **Encoder exclusivity.** One encoder per command buffer at a time, and no
  `commit` while one is open: both follow from ownership, not from a runtime
  flag alone.
* **Frame pacing.** A ring region can only be rewritten through a `FrameSlot`
  that `FramesInFlight` vouches for, which is what keeps a CPU write out of a
  region the GPU may still read.

### Left to the caller

* **Shader-side out-of-bounds access.** The crate cannot read Metal shading
  language. A shader that indexes past a buffer, samples outside a texture array
  or writes outside its attachment is a GPU-side fault the CPU never sees.
* **A stale `IndexRange`.** `draw_indexed_primitives` bounds every vertex fetch
  by the range it is given instead of scanning the index list, which is what
  makes bounds-checking an indexed draw O(1). The range is only as good as the
  bytes behind it: writing different indices into the index buffer *after* the
  range was computed leaves a range that understates the list, and that is not
  detected. `RingBuffer::alloc_indices_u16`/`alloc_indices_u32` produce the
  range and the uploaded bytes together, so they cannot diverge; recompute the
  range whenever the buffer's contents change, or use
  `draw_indexed_primitives_scan`.
* **Slot lifetime across a submission.** Keep the `FrameSlot` alive until
  `signal_on_completion` has been called on the command buffer that reads that
  region. Dropping it early releases the region to a later frame while the GPU is
  still reading it.
* **CPU writes versus in-flight GPU reads.** `Buffer::write` and
  `Texture::replace_region` are plain copies into unified memory. Writing a
  resource a committed command buffer still reads is a data race; only wait on
  `CommittedCommandBuffer::wait_until_completed` (or pace frames) first.
* **Event values nothing reaches.** A `CommandBuffer::encode_wait_for_event` on a
  value no submission signals holds the GPU at that point until the command
  buffer is cancelled, and `CommandBuffer::encode_signal_event` orders work
  without by itself making earlier writes visible to another queue. Choosing the
  values and pairing them is the caller's job.
* **Multisampled resolve and memoryless contents.** A memoryless attachment is
  undefined outside its pass, and an MSAA attachment keeps whatever the pass left
  in it: this crate has no resolve encoder.

### `unsafe`

Exactly one public item is `unsafe`: `render::IndexRange::from_raw`, which states
a vertex range for index data the CPU cannot read, and carries the `# Safety`
section that says what the caller promises. Everything else is safe, and every
`unsafe` block is internal with an `#[expect(unsafe_code, reason = …)]` plus a
`// SAFETY:` note naming the invariant the checks above establish. `Buffer`, `Texture`
and `IoSurface` carry `unsafe impl Send`/`Sync` because `objc2-metal` does not
provide them for `MTLResource`, and `SharedEvent` for the same reason on
`MTLSharedEvent`; each impl cites Apple's thread-safety documentation and states
which synchronisation is *not* part of the guarantee.

## Tests

The crate's tests run against a real Metal device and skip when the machine has
none: `cargo nextest run -p safe-metal` covers the modules,
`crates/safe-metal/tests/integration.rs` covers the paths that cross modules —
an IOSurface render target fed from a ring buffer, a textured quad, a memoryless
depth attachment, a blit readback of a private render target, and a BC1 texture
uploaded through `replace_region` and sampled by a shader. Tests that need GPU
features skip when the device lacks them; the block-compressed ones are guarded
by `Device::supports_bc_texture_compression`.
