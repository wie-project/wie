//! Cross-module tests that run on a real Metal device.
//!
//! Every test skips (returns) when the machine has no Metal device, so the suite
//! stays green in a VM without a GPU while still exercising the GPU path wherever
//! one exists. Each test crosses module boundaries on purpose — IOSurface to
//! texture to render pass to ring buffer to frame slot — because that is where
//! the individual module suites cannot see a mistake.

#![cfg(target_os = "macos")]

use objc2_metal::{MTLOrigin, MTLSize};

use safe_metal::blit;
use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::command::{CommandBuffer, FramesInFlight};
use safe_metal::depth_stencil::{CompareFunction, DepthStencilDescriptor, DepthStencilState};
use safe_metal::device::Device;
use safe_metal::iosurface::{IoSurface, texture_from};
use safe_metal::library::{CompileOptions, Library};
use safe_metal::pipeline::{
    ColorAttachment as PipelineColorAttachment, RenderPipelineDescriptor, RenderPipelineState,
    VertexAttribute, VertexBufferLayout, VertexDescriptor, VertexFormat,
};
use safe_metal::render::{
    ColorAttachment, ColorLoad, DepthAttachment, DepthLoad, PrimitiveType, RenderPassDescriptor,
    StoreAction, begin,
};
use safe_metal::ring::RingBuffer;
use safe_metal::sampler::{SamplerDescriptor, SamplerState};
use safe_metal::texture::{
    PixelFormat, StorageMode as TextureStorage, Texture, TextureDescriptor, TextureUsage,
};

const WIDTH: u32 = 4;
const HEIGHT: u32 = 4;
/// One BGRA8/RGBA8 pixel.
const PIXEL: usize = 4;

/// Position-only triangle fed from a vertex buffer.
const TRIANGLE_SHADER: &str = r"
    #include <metal_stdlib>
    using namespace metal;

    struct VertexIn {
        float2 position [[attribute(0)]];
    };

    struct VertexOut {
        float4 position [[position]];
    };

    vertex VertexOut tri_vertex(VertexIn in [[stage_in]]) {
        VertexOut out;
        out.position = float4(in.position, 0.0, 1.0);
        return out;
    }

    fragment float4 flat_fragment(constant float4 &tint [[buffer(0)]]) {
        return tint;
    }
";

/// Depth-carrying triangle with a per-vertex colour.
const DEPTH_SHADER: &str = r"
    #include <metal_stdlib>
    using namespace metal;

    struct VertexIn {
        float3 position [[attribute(0)]];
        float4 color [[attribute(1)]];
    };

    struct VertexOut {
        float4 position [[position]];
        float4 color;
    };

    vertex VertexOut depth_vertex(VertexIn in [[stage_in]]) {
        VertexOut out;
        out.position = float4(in.position, 1.0);
        out.color = in.color;
        return out;
    }

    fragment float4 depth_fragment(VertexOut in [[stage_in]]) {
        return in.color;
    }
";

/// Fullscreen quad that samples a texture with a bound sampler.
const QUAD_SHADER: &str = r"
    #include <metal_stdlib>
    using namespace metal;

    struct VertexOut {
        float4 position [[position]];
        float2 uv;
    };

    vertex VertexOut quad_vertex(uint vid [[vertex_id]]) {
        float2 positions[4] = {
            float2(-1.0, -1.0), float2(1.0, -1.0),
            float2(-1.0, 1.0), float2(1.0, 1.0)
        };
        float2 uvs[4] = {
            float2(0.0, 0.0), float2(1.0, 0.0),
            float2(0.0, 1.0), float2(1.0, 1.0)
        };
        VertexOut out;
        out.position = float4(positions[vid], 0.0, 1.0);
        out.uv = uvs[vid];
        return out;
    }

    fragment float4 quad_fragment(VertexOut in [[stage_in]],
                                 texture2d<float> tex [[texture(0)]],
                                 sampler samp [[sampler(0)]]) {
        return tex.sample(samp, in.uv);
    }
";

fn device() -> Option<Device> {
    Device::system_default().ok()
}

fn library(device: &Device, source: &str) -> Library {
    Library::from_source(device, source, &CompileOptions::default()).expect("valid MSL compiles")
}

fn command_buffer(device: &Device) -> CommandBuffer {
    device
        .new_command_queue()
        .expect("a command queue")
        .command_buffer()
        .expect("a command buffer")
}

/// Commit, wait, and fail the test with Metal's own message if the GPU rejected
/// anything the pass recorded.
fn submit(command_buffer: CommandBuffer) {
    let committed = command_buffer.commit();
    committed.wait_until_completed();
    assert!(
        committed.error().is_none(),
        "the command buffer failed: {:?}",
        committed.error()
    );
}

fn render_target(device: &Device, format: PixelFormat) -> Texture {
    Texture::new(
        device,
        &TextureDescriptor::new(WIDTH, HEIGHT, format)
            .with_storage_mode(TextureStorage::Shared)
            .with_usage(TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ),
    )
    .expect("a shared render target")
}

fn clear_pass(texture: &Texture, color: [f32; 4]) -> RenderPassDescriptor<'_> {
    let mut pass = RenderPassDescriptor::new();
    pass.push_color(ColorAttachment::new(texture).with_load(ColorLoad::Clear {
        red: color[0],
        green: color[1],
        blue: color[2],
        alpha: color[3],
    }))
    .expect("one colour attachment");
    pass
}

/// Every pixel of a shared texture, row by row, `PIXEL` bytes each.
fn read_pixels(texture: &Texture) -> Vec<u8> {
    let width = usize::try_from(texture.width()).expect("width fits usize");
    let height = usize::try_from(texture.height()).expect("height fits usize");
    let row = width * PIXEL;
    let mut pixels = vec![0_u8; row * height];
    texture
        .get_bytes(
            0,
            0,
            0,
            texture.width(),
            texture.height(),
            &mut pixels,
            u32::try_from(row).expect("row fits u32"),
        )
        .expect("readback of a shared texture");
    pixels
}

/// The `PIXEL` bytes of one pixel of a `WIDTH`-wide readback.
fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; PIXEL] {
    let offset = (usize::try_from(y).expect("y") * usize::try_from(WIDTH).expect("width")
        + usize::try_from(x).expect("x"))
        * PIXEL;
    [
        pixels[offset],
        pixels[offset + 1],
        pixels[offset + 2],
        pixels[offset + 3],
    ]
}

/// (a) Draw into an IOSurface-backed texture, with the triangle's vertices read
/// from a ring region owned by the frame slot that is signalled on completion.
#[test]
fn iosurface_target_with_ring_vertices_draws_a_triangle() {
    let Some(device) = device() else {
        return;
    };
    let surface = IoSurface::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm).expect("a BGRA8 surface");
    let target = texture_from(&device, &surface, TextureUsage::RENDER_TARGET)
        .expect("a render target on the surface");

    let compiled = library(&device, TRIANGLE_SHADER);
    let pipeline = RenderPipelineState::new(
        &device,
        &RenderPipelineDescriptor::new(
            compiled.function("tri_vertex").expect("vertex entry point"),
        )
        .with_fragment_function(
            compiled
                .function("flat_fragment")
                .expect("fragment entry point"),
        )
        .with_vertex_descriptor(
            VertexDescriptor::new()
                .with_layout(VertexBufferLayout::new(0, 8))
                .with_attribute(VertexAttribute::new(VertexFormat::Float2, 0, 0)),
        )
        .with_color_attachment(0, PipelineColorAttachment::new(PixelFormat::Bgra8Unorm)),
    )
    .expect("a pipeline for the surface format");

    // One frame in flight, so the slot the ring writes into is the slot the
    // command buffer reads from.
    let frames = FramesInFlight::new(1).expect("one frame in flight");
    let mut slot = frames.acquire();
    let mut ring = RingBuffer::new(&device, 256, 1).expect("a one-frame ring");
    ring.begin_frame(&slot).expect("the acquired slot");
    // A triangle whose hypotenuse runs from (1.5, -1) to (-1, 1.5) in NDC: the
    // centre pixel is inside it and the top-right corner is not.
    let vertices: [f32; 6] = [-1.0, -1.0, 1.5, -1.0, -1.0, 1.5];
    let alloc = ring.alloc(&vertices, 4).expect("vertex data fits the ring");

    let command_buffer = command_buffer(&device);
    {
        let pass = clear_pass(&target, [0.0, 0.0, 0.0, 1.0]);
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, ring.buffer(), alloc.offset)
            .expect("the ring region is inside its buffer");
        encoder
            .set_fragment_bytes(0, &[0.0_f32, 0.0, 1.0, 1.0])
            .expect("the tint reaches the fragment stage");
        encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect("draw");
        assert_eq!(encoder.end().draws, 1);
    }
    slot.signal_on_completion(&command_buffer);
    submit(command_buffer);
    drop(slot);

    let guard = surface.lock_read().expect("a read lock");
    let centre = guard.row(HEIGHT / 2).expect("a centre row");
    let centre = &centre[(WIDTH / 2) as usize * PIXEL..][..PIXEL];
    // The fragment colour is (0, 0, 1, 1) in RGBA, so a BGRA8 surface holds it
    // as blue, green, red, alpha.
    assert_eq!(centre, [255, 0, 0, 255], "the centre pixel is the tint");

    let corner = guard.row(0).expect("the first row");
    let corner = &corner[(WIDTH - 1) as usize * PIXEL..][..PIXEL];
    assert_eq!(
        corner,
        [0, 0, 0, 255],
        "the far corner kept the clear colour"
    );
}

/// (b) Upload an RGBA8 texture through `replace_region`, sample it with a
/// nearest sampler, and check the target corners.
#[test]
fn textured_quad_samples_an_uploaded_texture() {
    let Some(device) = device() else {
        return;
    };
    let source = Texture::new(
        &device,
        &TextureDescriptor::new(2, 2, PixelFormat::Rgba8Unorm)
            .with_usage(TextureUsage::SHADER_READ),
    )
    .expect("a sampleable RGBA8 texture");
    // Row 0: red, green. Row 1: blue, white.
    let texels: [u8; 16] = [
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 255, 255,
    ];
    source
        .replace_region(0, 0, 0, 2, 2, &texels, 8)
        .expect("a 2x2 upload");

    let sampler = SamplerState::new(&device, &SamplerDescriptor::new()).expect("a nearest sampler");
    let target = render_target(&device, PixelFormat::Bgra8Unorm);
    let compiled = library(&device, QUAD_SHADER);
    let pipeline = RenderPipelineState::new(
        &device,
        &RenderPipelineDescriptor::new(
            compiled
                .function("quad_vertex")
                .expect("vertex entry point"),
        )
        .with_fragment_function(
            compiled
                .function("quad_fragment")
                .expect("fragment entry point"),
        )
        .with_color_attachment(0, PipelineColorAttachment::new(PixelFormat::Bgra8Unorm)),
    )
    .expect("a pipeline for the target format");

    let command_buffer = command_buffer(&device);
    {
        let pass = clear_pass(&target, [0.0, 0.0, 0.0, 0.0]);
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_fragment_texture(0, &source)
            .expect("texture slot in range");
        encoder
            .set_fragment_sampler(0, &sampler)
            .expect("sampler slot in range");
        encoder
            .draw_primitives(PrimitiveType::TriangleStrip, 0, 4, 1, 0)
            .expect("draw");
        encoder.end();
    }
    submit(command_buffer);

    let pixels = read_pixels(&target);
    // Texture v=0 is the top row of the image while NDC y=-1 is the bottom of
    // the target, so the source is flipped vertically: the target's top-left
    // pixel samples the source's bottom-left texel.
    assert_eq!(
        pixel(&pixels, 0, 0),
        [255, 0, 0, 255],
        "top-left samples the blue texel"
    );
    assert_eq!(
        pixel(&pixels, 0, HEIGHT - 1),
        [0, 0, 255, 255],
        "bottom-left samples the red texel"
    );
    assert_eq!(
        pixel(&pixels, WIDTH - 1, 0),
        [255, 255, 255, 255],
        "top-right samples the white texel"
    );
    assert_eq!(
        pixel(&pixels, WIDTH - 1, HEIGHT - 1),
        [0, 255, 0, 255],
        "bottom-right samples the green texel"
    );
}

/// (c) A memoryless depth attachment with a `DontCare` store keeps the farther
/// triangle out even though it is drawn last.
#[test]
fn depth_test_keeps_the_nearer_triangle() {
    let Some(device) = device() else {
        return;
    };
    let colour = render_target(&device, PixelFormat::Bgra8Unorm);
    let depth = Texture::new(
        &device,
        &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Depth32Float)
            .with_storage_mode(TextureStorage::Memoryless)
            .with_usage(TextureUsage::RENDER_TARGET),
    )
    .expect("a memoryless depth attachment");
    let state = DepthStencilState::new(
        &device,
        &DepthStencilDescriptor::new()
            .with_depth_compare(CompareFunction::Less)
            .with_depth_write(true),
    )
    .expect("a depth-tested state");

    let compiled = library(&device, DEPTH_SHADER);
    let pipeline = RenderPipelineState::new(
        &device,
        &RenderPipelineDescriptor::new(
            compiled
                .function("depth_vertex")
                .expect("vertex entry point"),
        )
        .with_fragment_function(
            compiled
                .function("depth_fragment")
                .expect("fragment entry point"),
        )
        .with_vertex_descriptor(
            VertexDescriptor::new()
                .with_layout(VertexBufferLayout::new(0, 28))
                .with_attribute(VertexAttribute::new(VertexFormat::Float3, 0, 0))
                .with_attribute(VertexAttribute::new(VertexFormat::Float4, 12, 0)),
        )
        .with_color_attachment(0, PipelineColorAttachment::new(PixelFormat::Bgra8Unorm))
        .with_depth_format(PixelFormat::Depth32Float),
    )
    .expect("a depth-tested pipeline");

    // Three near vertices (z = 0.25, red) then three far ones (z = 0.75, green).
    let vertices: [f32; 42] = [
        -1.0, -1.0, 0.25, 1.0, 0.0, 0.0, 1.0, //
        3.0, -1.0, 0.25, 1.0, 0.0, 0.0, 1.0, //
        -1.0, 3.0, 0.25, 1.0, 0.0, 0.0, 1.0, //
        -1.0, -1.0, 0.75, 0.0, 1.0, 0.0, 1.0, //
        3.0, -1.0, 0.75, 0.0, 1.0, 0.0, 1.0, //
        -1.0, 3.0, 0.75, 0.0, 1.0, 0.0, 1.0,
    ];
    let buffer = Buffer::with_data(&device, &vertices, BufferStorage::Shared)
        .expect("a shared vertex buffer");

    let command_buffer = command_buffer(&device);
    {
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&colour))
            .expect("one colour attachment");
        pass.set_depth(
            DepthAttachment::new(&depth)
                .with_load(DepthLoad::Clear(1.0))
                .with_store(StoreAction::DontCare),
        );
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_depth_stencil_state(&state)
            .expect("depth state");
        encoder
            .set_vertex_buffer(0, &buffer, 0)
            .expect("vertex buffer");
        // The near triangle first: the far one would win on draw order alone.
        encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect("near draw");
        encoder
            .draw_primitives(PrimitiveType::Triangle, 3, 3, 1, 0)
            .expect("far draw");
        assert_eq!(encoder.end().draws, 2);
    }
    submit(command_buffer);

    let pixels = read_pixels(&colour);
    assert_eq!(
        pixel(&pixels, WIDTH / 2, HEIGHT / 2),
        [0, 0, 255, 255],
        "the near red triangle survived the farther draw"
    );
}

/// (d) Read a private render target back through a blit into a shared buffer.
#[test]
fn blit_reads_a_private_render_target() {
    let Some(device) = device() else {
        return;
    };
    let private = Texture::new(
        &device,
        &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm)
            .with_storage_mode(TextureStorage::Private)
            .with_usage(TextureUsage::RENDER_TARGET),
    )
    .expect("a private render target");
    let bytes = u64::from(WIDTH) * u64::from(HEIGHT) * PIXEL as u64;
    let readback = Buffer::new(&device, bytes, BufferStorage::Shared).expect("a shared readback");
    let bytes_per_row = u64::from(WIDTH) * PIXEL as u64;

    let clear = [0.0_f32, 1.0, 0.0, 1.0];
    let command_buffer = command_buffer(&device);
    {
        let pass = clear_pass(&private, clear);
        begin(&command_buffer, &pass)
            .expect("a render encoder")
            .end();
    }
    {
        let origin = MTLOrigin { x: 0, y: 0, z: 0 };
        let size = MTLSize {
            width: usize::try_from(WIDTH).expect("width"),
            height: usize::try_from(HEIGHT).expect("height"),
            depth: 1,
        };
        let blit = blit::begin(&command_buffer).expect("a blit encoder");
        blit.copy_texture_to_buffer(&private, 0, origin, size, &readback, 0, bytes_per_row)
            .expect("a texture-to-buffer copy");
        blit.end();
    }
    submit(command_buffer);

    let mut out = vec![0_u8; usize::try_from(bytes).expect("bytes fit usize")];
    readback.read(0, &mut out).expect("the blit landed");
    for (index, chunk) in out.as_chunks::<PIXEL>().0.iter().enumerate() {
        assert_eq!(
            chunk,
            &[0, 255, 0, 255],
            "pixel {index} carries the clear colour"
        );
    }
}

/// (e) Upload a BC1 block through the compressed path and sample it: the
/// texture-compression code and the shader's texture fetch have to agree on
/// what a block means.
#[test]
fn bc1_texture_samples_a_solid_block() {
    let Some(device) = device() else {
        return;
    };
    if !device.supports_bc_texture_compression() {
        return;
    }
    let source = Texture::new(
        &device,
        &TextureDescriptor::new(8, 8, PixelFormat::Bc1Rgba)
            .with_storage_mode(TextureStorage::Shared)
            .with_usage(TextureUsage::SHADER_READ),
    )
    .expect("a sampleable BC1 texture");
    // One BC1 block: colour 0 and colour 1 are both 0xF800, RGB565 for pure
    // red, and every index selects colour 0 — so all 16 texels of the block
    // decode to opaque red. Four of them tile the 8x8 level; a block row is
    // two blocks, 16 bytes.
    let block: [u8; 8] = [0x00, 0xf8, 0x00, 0xf8, 0x00, 0x00, 0x00, 0x00];
    let blocks = [block; 4].concat();
    source
        .replace_region(0, 0, 0, 8, 8, &blocks, 16)
        .expect("a 2x2 block upload");

    let sampler = SamplerState::new(&device, &SamplerDescriptor::new()).expect("a nearest sampler");
    let target = render_target(&device, PixelFormat::Bgra8Unorm);
    let compiled = library(&device, QUAD_SHADER);
    let pipeline = RenderPipelineState::new(
        &device,
        &RenderPipelineDescriptor::new(
            compiled
                .function("quad_vertex")
                .expect("vertex entry point"),
        )
        .with_fragment_function(
            compiled
                .function("quad_fragment")
                .expect("fragment entry point"),
        )
        .with_color_attachment(0, PipelineColorAttachment::new(PixelFormat::Bgra8Unorm)),
    )
    .expect("a pipeline for the target format");

    let command_buffer = command_buffer(&device);
    {
        let pass = clear_pass(&target, [0.0, 0.0, 0.0, 0.0]);
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_fragment_texture(0, &source)
            .expect("texture slot in range");
        encoder
            .set_fragment_sampler(0, &sampler)
            .expect("sampler slot in range");
        encoder
            .draw_primitives(PrimitiveType::TriangleStrip, 0, 4, 1, 0)
            .expect("draw");
        encoder.end();
    }
    submit(command_buffer);

    let pixels = read_pixels(&target);
    let centre = pixel(&pixels, WIDTH / 2, HEIGHT / 2);
    // The block decodes to 8-bit red, so the target holds BGRA (0, 0, 255, 255);
    // texture filtering and the 565 decode are allowed one unit of slop.
    for (channel, expected) in centre.iter().zip([0u8, 0, 255, 255]) {
        assert!(
            channel.abs_diff(expected) <= 1,
            "the sampled BC1 block is red, got {centre:?}"
        );
    }
}

/// The pipeline, sampler, depth/stencil and library wrappers are `Send` and
/// `Sync`, which is what lets one renderer hold a cache of them behind a
/// `Mutex` that a guest thread and its callbacks share.
///
/// A compile-time assertion, not a runtime one: if one of the `unsafe impl`s is
/// removed, this file stops compiling, which is the point — the `unsafe` claim
/// ("Apple documents these objects as thread-safe") is what the cache leans on.
#[test]
fn the_cached_objects_cross_threads() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<safe_metal::pipeline::RenderPipelineState>();
    assert_send_sync::<safe_metal::sampler::SamplerState>();
    assert_send_sync::<safe_metal::depth_stencil::DepthStencilState>();
    assert_send_sync::<safe_metal::library::Library>();
    assert_send_sync::<safe_metal::library::Function>();
    assert_send_sync::<safe_metal::texture::Texture>();
    assert_send_sync::<safe_metal::buffer::Buffer>();
}
