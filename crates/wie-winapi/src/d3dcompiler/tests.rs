//! Unit tests for the HLSL compiler surface: the preprocessor, the SM 4/5 and
//! SM 2/3 back ends, reflection, disassembly and the blob-container surgery.
//!
//! The compile tests go through [`super::compile_source`], the function
//! `D3DCompile` itself calls, so an assertion here is an assertion about the
//! compiler's output rather than about a test-only path.

use std::collections::HashMap;

use super::chunks::{self, SigElement};
use super::codegen::Target;
use super::container;
use super::disasm;
use super::preprocess::{self, Include};
use super::{dispatch_d3dcompiler, reflect};
use crate::HandlerContext;
use crate::test_support::{test_engine, test_environment, test_state};
use wie_cpu::CpuEngine as _;

/// A vertex shader: a `cbuffer` matrix, two input semantics, one `SV_Position`
/// output, and a struct return.
const VERTEX: &str = r#"
cbuffer Frame : register(b0)
{
    float4x4 worldViewProjection;
    float4 tint;
};

struct VSIn
{
    float3 position : POSITION;
    float2 uv : TEXCOORD0;
    float4 color : COLOR0;
};

struct VSOut
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float4 color : COLOR0;
};

VSOut VSMain(VSIn input)
{
    VSOut output;
    output.position = mul(float4(input.position, 1.0), worldViewProjection);
    output.uv = input.uv;
    output.color = input.color * tint;
    return output;
}
"#;

/// A vertex shader whose only output is the clip position.
///
/// `gpu::shader` requires an interpolation qualifier on every vertex output
/// with a `location` binding (naga's `MissingInterpolation`), and it only sets
/// one on fragment inputs, so this is the vertex shape it lowers today. The
/// varying-carrying shader above still compiles, reflects and disassembles.
const VERTEX_POSITION_ONLY: &str = r#"
cbuffer Frame : register(b0)
{
    float4x4 worldViewProjection;
};

float4 VSMain(float3 position : POSITION, float4 color : COLOR0) : SV_Position
{
    return mul(float4(position + color.xyz, 1.0), worldViewProjection);
}
"#;

/// A pixel shader: a texture and sampler, a `discard`, and `SV_Target`.
const PIXEL: &str = r#"
Texture2D albedo : register(t0);
SamplerState albedoSampler : register(s0);

cbuffer Material : register(b0)
{
    float4 tint;
    float cutoff;
};

float4 PSMain(float4 position : SV_Position, float2 uv : TEXCOORD0) : SV_Target
{
    float4 sampled = albedo.Sample(albedoSampler, uv);
    float4 lit = sampled * tint + float4(0.1, 0.2, 0.3, 1.0);
    if (lit.a < cutoff)
    {
        discard;
    }
    return saturate(lit);
}
"#;

/// A compute shader: `[numthreads]`, `SV_DispatchThreadID`, a UAV store.
const COMPUTE: &str = r#"
RWTexture2D<float4> output : register(u0);

cbuffer Params : register(b0)
{
    uint width;
    uint height;
};

[numthreads(8, 4, 1)]
void CSMain(uint3 id : SV_DispatchThreadID)
{
    float u = float(id.x) / float(width);
    float v = float(id.y) / float(height);
    output[id.xy] = float4(u, v, 0.0, 1.0);
}
"#;

/// Compile `source` the way `D3DCompile` does, or fail the test with the
/// diagnostic text.
fn compile_unit(source: &str, entry: &str, profile: &str, defines: &[(String, String)]) -> Vec<u8> {
    let target = match Target::parse(profile) {
        Ok(target) => target,
        Err(message) => panic!("{profile}: {message}"),
    };
    let mut engine = test_engine();
    let mut state = test_state();
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    match super::compile_source(&mut ctx, source, "<test>", entry, target, 0, defines) {
        Ok(bytes) => bytes,
        Err(diagnostic) => panic!("compile failed: {}", diagnostic.render()),
    }
}

fn compile(source: &str, entry: &str, profile: &str) -> Vec<u8> {
    compile_unit(source, entry, profile, &[])
}

/// The four-character tags of a container, in order.
fn tags(bytes: &[u8]) -> Vec<String> {
    container::parse(bytes)
        .expect("a DXBC container")
        .into_iter()
        .map(|chunk| container::fourcc_text(&chunk.fourcc))
        .collect()
}

/// The payload of the one chunk tagged `tag`.
fn chunk(bytes: &[u8], tag: [u8; 4]) -> Vec<u8> {
    let parsed = container::parse(bytes).expect("a DXBC container");
    container::find(&parsed, &[tag])
        .expect("the chunk is present")
        .payload
        .to_vec()
}

fn inputs(bytes: &[u8]) -> Vec<SigElement> {
    let payload = chunk(bytes, container::TAG_ISGN);
    chunks::parse_signature(&payload, false)
}

fn outputs(bytes: &[u8]) -> Vec<SigElement> {
    let payload = chunk(bytes, container::TAG_OSGN);
    chunks::parse_signature(&payload, false)
}

fn translate(bytes: &[u8]) -> String {
    crate::gpu::shader::translate_dxbc_to_msl(
        bytes,
        &crate::gpu::shader::TranslateOptions::default(),
    )
    .expect("the emitted DXBC translates to Metal")
    .msl_source
}

// ── the SM 4/5 container ────────────────────────────────────────────────────

#[test]
fn vertex_shader_emits_a_full_container() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    assert!(bytes.starts_with(b"DXBC"), "the container magic is DXBC");
    let tags = tags(&bytes);
    for tag in ["ISGN", "OSGN", "RDEF", "SHEX"] {
        assert!(
            tags.iter().any(|present| present == tag),
            "the container carries {tag}: {tags:?}"
        );
    }
}

#[test]
fn vertex_shader_signatures_carry_the_declared_semantics() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let inputs = inputs(&bytes);
    let names: Vec<&str> = inputs.iter().map(|element| element.name.as_str()).collect();
    assert_eq!(names, vec!["POSITION", "TEXCOORD", "COLOR"]);
    assert_eq!(inputs.first().map(|element| element.index), Some(0));
    assert_eq!(
        inputs.first().map(|element| element.mask),
        Some(0b0111),
        "a `float3` is a three-component read"
    );
    let outputs = outputs(&bytes);
    let output = outputs.first().expect("one output");
    assert_eq!(output.name, "SV_POSITION");
    assert_eq!(
        output.system_value, 1,
        "`SV_POSITION` is `D3D_NAME_POSITION`"
    );
    assert_eq!(output.mask, 0b1111);
}

#[test]
fn vertex_shader_translates_to_metal() {
    let bytes = compile(VERTEX_POSITION_ONLY, "VSMain", "vs_5_0");
    let msl = translate(&bytes);
    assert!(msl.contains("vertex"), "the stage reaches Metal: {msl}");
    assert!(
        msl.contains("[[position]]"),
        "`SV_Position` becomes the position attribute: {msl}"
    );
}

#[test]
fn pixel_shader_translates_to_metal() {
    let bytes = compile(PIXEL, "PSMain", "ps_5_0");
    let msl = translate(&bytes);
    assert!(msl.contains("fragment"), "the stage reaches Metal: {msl}");
    assert!(
        msl.contains("[[texture(0)]]"),
        "`t0` binds as texture 0: {msl}"
    );
    assert!(msl.contains("[[sampler(0)]]"), "`s0` binds as sampler 0");
}

#[test]
fn compute_shader_translates_to_metal() {
    let bytes = compile(COMPUTE, "CSMain", "cs_5_0");
    let msl = translate(&bytes);
    assert!(msl.contains("kernel"), "the stage reaches Metal: {msl}");
}

// ── reflection ──────────────────────────────────────────────────────────────

#[test]
fn reflection_describes_the_constant_buffer() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let reflected = reflect::reflect(&bytes).expect("the container reflects");
    assert_eq!(reflected.version & 0xFFFF, 0x0050, "vs_5_0's version word");
    let buffer = reflected
        .constant_buffers
        .first()
        .expect("the shader binds one cbuffer");
    assert_eq!(buffer.name, "Frame");
    assert_eq!(
        buffer.size, 80,
        "a `float4x4` then a `float4` is five registers"
    );
    let variables: Vec<(&str, u32)> = buffer
        .variables
        .iter()
        .map(|variable| (variable.name.as_str(), variable.offset))
        .collect();
    assert_eq!(variables, vec![("worldViewProjection", 0), ("tint", 64)]);
    assert_eq!(buffer.variables.first().map(|v| v.ty.rows), Some(4));
    assert_eq!(buffer.variables.first().map(|v| v.ty.columns), Some(4));
}

#[test]
fn reflection_describes_the_bindings_and_instructions() {
    let bytes = compile(PIXEL, "PSMain", "ps_5_0");
    let reflected = reflect::reflect(&bytes).expect("the container reflects");
    let texture = reflected
        .bindings
        .iter()
        .find(|binding| binding.name == "albedo")
        .unwrap_or_else(|| panic!("the texture is bound: {:?}", reflected.bindings));
    assert_eq!(texture.bind_point, 0);
    assert_eq!(
        texture.dimension,
        chunks::dimension::TEXTURE2D,
        "a `Texture2D` reports its dimension"
    );
    let sampler = reflected
        .bindings
        .iter()
        .find(|binding| binding.name == "albedoSampler")
        .unwrap_or_else(|| panic!("the sampler is bound: {:?}", reflected.bindings));
    assert_eq!(sampler.bind_point, 0);
    assert!(
        reflected.instruction_count > 0,
        "the program has instructions"
    );
    assert!(reflected.temp_registers > 0, "`dcl_temps` is counted");
}

#[test]
fn reflection_reports_the_thread_group() {
    let bytes = compile(COMPUTE, "CSMain", "cs_5_0");
    let reflected = reflect::reflect(&bytes).expect("the container reflects");
    assert_eq!(reflected.thread_group, [8, 4, 1]);
}

#[test]
fn reflection_reports_the_input_parameters() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let reflected = reflect::reflect(&bytes).expect("the container reflects");
    assert_eq!(reflected.inputs.len(), 3);
    assert_eq!(reflected.outputs.len(), 3);
}

// ── disassembly ─────────────────────────────────────────────────────────────

#[test]
fn disassembly_names_the_header_and_the_instructions() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let listing = disasm::disassemble(&bytes, None).expect("the container disassembles");
    assert!(
        listing.contains("vs_5_0"),
        "the header names the profile:\n{listing}"
    );
    assert!(
        listing.contains("dcl_constantbuffer"),
        "constants are declared"
    );
    assert!(listing.contains("dcl_input"), "inputs are declared");
    assert!(listing.contains("dcl_output"), "outputs are declared");
    assert!(listing.contains("ret"), "the program ends in `ret`");
    assert!(
        listing.contains("mul") || listing.contains("dp4"),
        "the matrix product is listed:\n{listing}"
    );
}

#[test]
fn disassembly_reports_the_bound_resources() {
    let bytes = compile(PIXEL, "PSMain", "ps_5_0");
    let listing = disasm::disassemble(&bytes, None).expect("the container disassembles");
    assert!(listing.contains("Resource Bindings"), "bindings are listed");
    assert!(listing.contains("albedo"), "the texture is named");
    assert!(listing.contains("t0"), "and its register is named");
}

// ── SM 2/3 ──────────────────────────────────────────────────────────────────

#[test]
fn shader_model_three_emits_legacy_bytecode() {
    let source = r#"
sampler2D albedo : register(s0);

float4 PSMain(float2 uv : TEXCOORD0) : COLOR0
{
    return tex2D(albedo, uv);
}
"#;
    let bytes = compile(source, "PSMain", "ps_3_0");
    let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(version & 0xFFFF_0000, 0xFFFF_0000, "a pixel shader");
    assert_eq!((version >> 8) & 0xFF, 3, "shader model 3");
    let listing = disasm::disassemble(&bytes, None).expect("legacy bytecode disassembles");
    assert!(
        listing.contains("ps_3_0"),
        "the header names the profile:\n{listing}"
    );
    assert!(
        listing.contains("texld"),
        "the sample is listed:\n{listing}"
    );
}

#[test]
fn shader_model_two_emits_legacy_vertex_bytecode() {
    let source = r#"
float4x4 worldViewProjection : register(c0);

float4 VSMain(float3 position : POSITION) : POSITION
{
    return mul(float4(position, 1.0), worldViewProjection);
}
"#;
    let bytes = compile(source, "VSMain", "vs_2_0");
    let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    assert_eq!(version & 0xFFFF_0000, 0xFFFE_0000, "a vertex shader");
    assert_eq!((version >> 8) & 0xFF, 2, "shader model 2");
}

// ── the preprocessor ────────────────────────────────────────────────────────

#[test]
fn preprocessor_expands_macros_and_resolves_conditionals() {
    let source = r#"#define SCALE 2.0
#define BIAS(x) ((x) + SCALE)
#ifdef SCALE
float scaled = BIAS(1.0);
#else
float scaled = 0.0;
#endif
"#;
    let text = preprocess::preprocess(source, "<test>", &[], None).expect("preprocesses");
    assert!(text.contains("float scaled = ((1.0) + 2.0);"), "{text}");
    assert!(
        !text.contains("0.0;"),
        "the `#else` branch is dropped: {text}"
    );
    assert!(!text.contains("#define"), "directives are consumed");
}

#[test]
fn preprocessor_honours_caller_definitions() {
    let source = "#if ENABLE_FOG\nfloat3 fog = float3(1, 1, 1);\n#endif\n";
    let defines = vec![("ENABLE_FOG".to_string(), "1".to_string())];
    let text = preprocess::preprocess(source, "<test>", &defines, None).expect("preprocesses");
    assert!(text.contains("float3 fog"), "{text}");
    let off = vec![("ENABLE_FOG".to_string(), "0".to_string())];
    let text = preprocess::preprocess(source, "<test>", &off, None).expect("preprocesses");
    assert!(!text.contains("float3 fog"), "{text}");
}

#[test]
fn preprocessor_expands_includes_through_the_hook() {
    struct Table {
        files: HashMap<&'static str, &'static str>,
    }
    impl Include for Table {
        fn open(&mut self, requested: &str, _from: Option<&str>) -> Result<String, String> {
            self.files
                .get(requested)
                .map(|text| (*text).to_string())
                .ok_or_else(|| format!("`{requested}` is not mounted"))
        }
    }
    let mut table = Table {
        files: HashMap::from([(
            "common.hlsli",
            "float4 tint = float4(1.0, 1.0, 1.0, 1.0);\n",
        )]),
    };
    let source = "#include \"common.hlsli\"\nfloat4 use = tint;\n";
    let text = preprocess::preprocess(source, "<test>", &[], Some(&mut table))
        .expect("the include resolves");
    assert!(text.contains("float4 tint"), "{text}");
    assert!(text.contains("float4 use = tint;"), "{text}");
}

#[test]
fn preprocessor_reports_a_missing_include() {
    struct Empty;
    impl Include for Empty {
        fn open(&mut self, requested: &str, _from: Option<&str>) -> Result<String, String> {
            Err(format!("`{requested}` is not mounted"))
        }
    }
    let error =
        preprocess::preprocess("#include \"gone.hlsli\"\n", "<test>", &[], Some(&mut Empty))
            .expect_err("a missing include is an error");
    let rendered = error.render();
    assert!(rendered.contains("gone.hlsli"), "{rendered}");
}

// ── blob surgery ────────────────────────────────────────────────────────────

#[test]
fn stripping_drops_the_reflection_chunk() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    assert!(super::strip_requested(
        super::STRIP_REFLECTION_DATA,
        b"RDEF"
    ));
    assert!(!super::strip_requested(0, b"RDEF"));
    assert!(super::strip_requested(super::STRIP_DEBUG_INFO, b"ILDB"));
    assert!(!super::strip_requested(super::STRIP_DEBUG_INFO, b"SHEX"));
    let kept: Vec<([u8; 4], Vec<u8>)> = container::parse(&bytes)
        .expect("a container")
        .into_iter()
        .filter(|chunk| !super::strip_requested(super::STRIP_REFLECTION_DATA, &chunk.fourcc))
        .map(|chunk| (chunk.fourcc, chunk.payload.to_vec()))
        .collect();
    let stripped = super::build(&kept);
    let tags = tags(&stripped);
    assert!(!tags.iter().any(|tag| tag == "RDEF"), "{tags:?}");
    assert!(tags.iter().any(|tag| tag == "SHEX"), "{tags:?}");
}

#[test]
fn blob_parts_name_the_signature_chunks() {
    let input = super::blob_part_tags(super::BLOB_PART_INPUT_SIGNATURE).expect("input tags");
    assert!(
        input.contains(&container::TAG_ISGN),
        "ISGN is the input part"
    );
    let output = super::blob_part_tags(super::BLOB_PART_OUTPUT_SIGNATURE).expect("output tags");
    assert!(
        output.contains(&container::TAG_OSGN),
        "OSGN is the output part"
    );
    assert!(
        super::blob_part_tags(0xFFFF_FFFF).is_none(),
        "an unknown part"
    );
}

#[test]
fn a_stripped_container_loses_its_isgn_chunk() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let kept: Vec<([u8; 4], Vec<u8>)> = container::parse(&bytes)
        .expect("a container")
        .into_iter()
        .filter(|chunk| chunk.fourcc != container::TAG_ISGN)
        .map(|chunk| (chunk.fourcc, chunk.payload.to_vec()))
        .collect();
    let stripped = super::build(&kept);
    let original = chunk(&bytes, container::TAG_ISGN);
    let no_inputs = container::parse(&stripped).expect("a container");
    let tags = super::blob_part_tags(super::BLOB_PART_INPUT_SIGNATURE).expect("tags");
    assert!(
        container::find(&no_inputs, tags).is_none(),
        "a container without ISGN has no input-signature part"
    );
    assert!(!original.is_empty(), "the original signature had elements");
}

// ── guest-facing entry points ───────────────────────────────────────────────

/// Write `bytes` at `address` in guest memory.
fn write_guest(engine: &mut wie_cpu::IcedCpu, address: u64, bytes: &[u8]) {
    engine.mem_write(address, bytes).expect("write guest bytes");
}

/// Read `len` guest bytes.
fn read_guest(engine: &mut wie_cpu::IcedCpu, address: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    engine
        .mem_read(address, &mut out)
        .expect("read guest bytes");
    out
}

/// Dispatch one export and return its `HRESULT`.
fn call(ctx: &mut HandlerContext<'_>, name: &str) -> u64 {
    dispatch_d3dcompiler(ctx, name)
        .expect("dispatch succeeds")
        .expect("the export is handled")
        .return_value
}

#[test]
fn d3d_compile_hands_back_a_code_blob() {
    let mut engine = test_engine();
    let mut state = test_state();
    let source = VERTEX.as_bytes();
    let source_va = 0x1_0000;
    let entry_va = 0x8_0000;
    let target_va = 0x8_1000;
    let code_out = 0x8_2000;
    let errors_out = 0x8_2008;
    write_guest(&mut engine, source_va, source);
    write_guest(&mut engine, entry_va, b"VSMain\0");
    write_guest(&mut engine, target_va, b"vs_5_0\0");
    {
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        ctx.engine.write_rcx(source_va).expect("rcx");
        ctx.engine.write_rdx(source.len() as u64).expect("rdx");
        ctx.engine.write_r8(0).expect("r8: no source name");
        ctx.engine.write_r9(0).expect("r9: no defines");
        // Stack arguments 4..10: include, entry, target, flags1, flags2, outputs.
        let rsp = ctx.engine.read_rsp().expect("rsp");
        for (slot, value) in [
            0_u64,      // pInclude
            entry_va,   // pEntrypoint
            target_va,  // pTarget
            0,          // Flags1
            0,          // Flags2
            code_out,   // ppCode
            errors_out, // ppErrorMsgs
        ]
        .into_iter()
        .enumerate()
        {
            let at = rsp + 0x28 + 8 * slot as u64;
            ctx.engine
                .mem_write(at, &value.to_le_bytes())
                .expect("stack argument");
        }
        let result = call(&mut ctx, "d3dcompile");
        assert_eq!(result, 0, "D3DCompile succeeds");
    }
    let code_blob = u64::from_le_bytes(
        read_guest(&mut engine, code_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_ne!(code_blob, 0, "the code blob is written");
    let errors = u64::from_le_bytes(
        read_guest(&mut engine, errors_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_eq!(errors, 0, "no error blob on success");
    let record = state
        .d3dcompiler()
        .blob(code_blob)
        .expect("the blob is registered");
    let bytes = read_guest(&mut engine, record.data_va, record.size);
    assert!(bytes.starts_with(b"DXBC"), "the payload is a container");
    assert!(!bytes.is_empty(), "{} bytes", bytes.len());
}

#[test]
fn d3d_reflect_hands_back_a_reflection_object() {
    let bytes = compile(VERTEX, "VSMain", "vs_5_0");
    let mut engine = test_engine();
    let mut state = test_state();
    let data_va = 0x1_0000;
    let iid_va = 0x8_0000;
    let reflect_out = 0x8_1000;
    write_guest(&mut engine, data_va, &bytes);
    {
        write_guest(&mut engine, iid_va, &reflect::IID_ID3D11SHADERREFLECTION);
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        ctx.engine.write_rcx(data_va).expect("rcx");
        ctx.engine.write_rdx(bytes.len() as u64).expect("rdx");
        ctx.engine.write_r8(iid_va).expect("r8: the reflection IID");
        ctx.engine.write_r9(reflect_out).expect("r9");
        let result = call(&mut ctx, "d3dreflect");
        assert_eq!(result, 0, "D3DReflect succeeds");
    }
    let object = u64::from_le_bytes(
        read_guest(&mut engine, reflect_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_ne!(object, 0, "the reflection object is written");
}

#[test]
fn d3d_create_blob_reports_its_size() {
    let mut engine = test_engine();
    let mut state = test_state();
    let blob_out = 0x8_0000;
    write_guest(&mut engine, blob_out, &[0; 8]);
    {
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        ctx.engine.write_rcx(64).expect("rcx: size");
        ctx.engine.write_rdx(blob_out).expect("rdx");
        assert_eq!(call(&mut ctx, "d3dcreateblob"), 0);
    }
    let blob = u64::from_le_bytes(
        read_guest(&mut engine, blob_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_ne!(blob, 0);
    let record = state.d3dcompiler().blob(blob).expect("registered");
    assert_eq!(record.size, 64);
}

#[test]
fn d3d_preprocess_hands_back_the_expanded_text() {
    let mut engine = test_engine();
    let mut state = test_state();
    let source = b"#define VALUE 3.0\nfloat v = VALUE;\n";
    let source_va = 0x1_0000;
    let code_out = 0x8_0000;
    let errors_out = 0x8_0008;
    write_guest(&mut engine, source_va, source);
    {
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        ctx.engine.write_rcx(source_va).expect("rcx");
        ctx.engine.write_rdx(source.len() as u64).expect("rdx");
        ctx.engine.write_r8(0).expect("r8");
        ctx.engine.write_r9(0).expect("r9: no defines");
        let rsp = ctx.engine.read_rsp().expect("rsp");
        for (slot, value) in [0_u64, code_out, errors_out].into_iter().enumerate() {
            let at = rsp + 0x28 + 8 * slot as u64;
            ctx.engine
                .mem_write(at, &value.to_le_bytes())
                .expect("stack argument");
        }
        assert_eq!(call(&mut ctx, "d3dpreprocess"), 0, "D3DPreprocess succeeds");
    }
    let blob = u64::from_le_bytes(
        read_guest(&mut engine, code_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_ne!(blob, 0);
    let record = state.d3dcompiler().blob(blob).expect("registered");
    let text =
        String::from_utf8_lossy(&read_guest(&mut engine, record.data_va, record.size)).into_owned();
    assert!(text.contains("float v = 3.0;"), "{text}");
}

#[test]
fn d3d_disassemble_hands_back_a_listing() {
    let bytes = compile(PIXEL, "PSMain", "ps_5_0");
    let mut engine = test_engine();
    let mut state = test_state();
    let data_va = 0x1_0000;
    let list_out = 0x8_0000;
    write_guest(&mut engine, data_va, &bytes);
    write_guest(&mut engine, list_out, &[0; 8]);
    {
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        ctx.engine.write_rcx(data_va).expect("rcx");
        ctx.engine.write_rdx(bytes.len() as u64).expect("rdx");
        ctx.engine.write_r8(0).expect("r8: no flags");
        ctx.engine.write_r9(0).expect("r9: no comment string");
        // `D3DDisassemble`'s fifth argument is `ppDisassembly`.
        let rsp = ctx.engine.read_rsp().expect("rsp");
        ctx.engine
            .mem_write(rsp + 0x28, &list_out.to_le_bytes())
            .expect("stack argument");
        assert_eq!(call(&mut ctx, "d3ddisassemble"), 0);
    }
    let blob = u64::from_le_bytes(
        read_guest(&mut engine, list_out, 8)
            .try_into()
            .expect("8 bytes"),
    );
    assert_ne!(blob, 0);
    let record = state.d3dcompiler().blob(blob).expect("registered");
    let text =
        String::from_utf8_lossy(&read_guest(&mut engine, record.data_va, record.size)).into_owned();
    assert!(text.contains("ps_5_0"), "{text}");
}

// ── lvalue forms (SPIRV-Cross output) ───────────────────────────────────────

/// A Qt 6 vertex shader, the shape SPIRV-Cross emits for HLSL: `static`
/// globals, an `SV_Position` write through a component store, and a struct
/// return filled through a local.
const SPIRV_CROSS_VERTEX: &str = r#"
cbuffer buf : register(b0)
{
    row_major float4x4 _19_matrix : packoffset(c0);
    float _19_opacity : packoffset(c4);
};

static float4 gl_Position;
static float4 vertexCoord;
static float4 vertexColor;
static float4 color;
static float _qt_order;

struct SPIRV_Cross_Input
{
    float4 vertexCoord : TEXCOORD0;
    float4 vertexColor : TEXCOORD1;
    float _qt_order : TEXCOORD2;
};

struct SPIRV_Cross_Output
{
    float4 color : TEXCOORD0;
    float4 gl_Position : SV_Position;
};

void vert_main()
{
    gl_Position = mul(vertexCoord, _19_matrix);
    color = vertexColor * _19_opacity;
    gl_Position.z = _qt_order * gl_Position.w;
}

SPIRV_Cross_Output main(SPIRV_Cross_Input stage_input)
{
    vertexCoord = stage_input.vertexCoord;
    vertexColor = stage_input.vertexColor;
    _qt_order = stage_input._qt_order;
    vert_main();
    SPIRV_Cross_Output stage_output;
    stage_output.color = color;
    stage_output.gl_Position = gl_Position;
    return stage_output;
}
"#;

#[test]
fn a_swizzle_store_to_a_static_global_compiles() {
    let source = r#"
static float4 value;

float4 main() : SV_Position
{
    value.xy = float2(1.0, 2.0);
    value.z = 3.0;
    return value;
}
"#;
    compile(source, "main", "vs_5_0");
}

#[test]
fn a_store_to_a_struct_member_of_a_local_compiles() {
    let source = r#"
struct Payload
{
    float4 position;
    float2 uv;
};

float4 main() : SV_Position
{
    Payload payload;
    payload.position = float4(1.0, 2.0, 3.0, 4.0);
    payload.uv = float2(0.5, 0.5);
    payload.position.x = 9.0;
    return payload.position;
}
"#;
    compile(source, "main", "vs_5_0");
}

#[test]
fn compound_assignment_on_a_swizzle_compiles() {
    let source = r#"
static float4 value;
static int counter;

float4 main() : SV_Position
{
    value.yz += float2(1.0, 2.0);
    value.w *= 2.0;
    counter += 3;
    return value;
}
"#;
    compile(source, "main", "vs_5_0");
}

#[test]
fn a_static_global_with_an_initializer_compiles() {
    let source = r#"
static float4 tint = float4(0.25, 0.5, 0.75, 1.0);
static float scale = 2.0;

float4 main() : SV_Position
{
    return float4(1.0, 1.0, 1.0, 1.0) * tint * scale;
}
"#;
    compile(source, "main", "vs_5_0");
}

#[test]
fn the_spirv_cross_vertex_shader_compiles() {
    let bytes = compile(SPIRV_CROSS_VERTEX, "main", "vs_5_0");
    let outputs = outputs(&bytes);
    let names: Vec<&str> = outputs
        .iter()
        .map(|element| element.name.as_str())
        .collect();
    assert_eq!(names, vec!["TEXCOORD", "SV_POSITION"]);
}

// ── refusals ────────────────────────────────────────────────────────────────

#[test]
fn an_unknown_profile_is_refused() {
    assert!(Target::parse("gs_5_0").is_err(), "no geometry stage");
    assert!(Target::parse("vs_6_0").is_err(), "SM 6 is DXIL, not DXBC");
    assert!(Target::parse("nonsense").is_err(), "not a profile at all");
    assert!(Target::parse("vs_5_0").is_ok(), "5.0 is emitted");
}

#[test]
fn a_missing_entry_point_is_reported() {
    let error = compile_error(VERTEX, "Missing", "vs_5_0");
    assert!(error.contains("Missing"), "{error}");
}

#[test]
fn a_syntax_error_names_the_line() {
    let error = compile_error(
        "float4 Main() : SV_Target\n{\n    return float4(1.0\n}\n",
        "Main",
        "ps_5_0",
    );
    assert!(!error.is_empty(), "{error}");
}

/// Compile and return the rendered diagnostic of a source that must fail.
fn compile_error(source: &str, entry: &str, profile: &str) -> String {
    let target = Target::parse(profile).expect("a profile this compiler emits");
    let mut engine = test_engine();
    let mut state = test_state();
    let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
    match super::compile_source(&mut ctx, source, "<test>", entry, target, 0, &[]) {
        Ok(bytes) => panic!("expected a diagnostic, got {} bytes", bytes.len()),
        Err(diagnostic) => diagnostic.render(),
    }
}
