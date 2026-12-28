//! Minimal DXBC fixtures for the D3D11/D3D10 tests.
//!
//! The GPU shader front end has its own fixtures (`crate::gpu::shader::tests`),
//! but they are private to that module. These are the same three programs — a
//! vertex shader with a constant buffer, a pixel shader that samples and
//! discards, and a compute shader with a structured UAV store — reduced to what
//! the D3D11 layer needs to prove it hands real bytecode to the translator.

use crate::gpu::shader::ir::LANES;

// ── Container ──────────────────────────────────────────────────────────

/// A DXBC container: the header, the chunk table, then each chunk.
pub(super) fn container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header: usize = 32;
    let table = chunks.len().saturating_mul(4);
    let mut out = vec![0u8; header.saturating_add(table)];
    out[..4].copy_from_slice(crate::gpu::shader::dxbc::MAGIC);
    write_u32(&mut out, 20, 1);
    write_u32(&mut out, 28, u32::try_from(chunks.len()).unwrap_or(0));
    for (index, (tag, payload)) in chunks.iter().enumerate() {
        let offset = out.len();
        out.extend_from_slice(*tag);
        out.extend_from_slice(&u32::try_from(payload.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(payload);
        write_u32(&mut out, 32 + index * 4, u32::try_from(offset).unwrap_or(0));
    }
    let total = u32::try_from(out.len()).unwrap_or(0);
    write_u32(&mut out, 24, total);
    out
}

fn write_u32(buffer: &mut [u8], offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    let end = offset.saturating_add(4);
    if let Some(slot) = buffer.get_mut(offset..end) {
        slot.copy_from_slice(&bytes);
    }
}

// ── Tokens ─────────────────────────────────────────────────────────────

fn opcode(op: u32, length: u32, extra: u32) -> u32 {
    op | (length << 24) | extra
}

const KIND_TEMP: u32 = 0;
const KIND_INPUT: u32 = 1;
const KIND_OUTPUT: u32 = 2;
const KIND_IMMEDIATE32: u32 = 4;
const KIND_SAMPLER: u32 = 6;
const KIND_RESOURCE: u32 = 7;
const KIND_CBUFFER: u32 = 8;
const KIND_UAV: u32 = 30;
const KIND_THREAD_ID: u32 = 32;

fn masked(kind: u32, mask: u8, dimensions: u32) -> u32 {
    let mask = u32::from(mask & 0xF) << 4;
    2 | mask | (kind << 12) | (dimensions << 20)
}

fn swizzled(kind: u32, lanes: [u8; LANES], dimensions: u32) -> u32 {
    let mut field = 0u32;
    for (lane, source) in lanes.iter().enumerate() {
        field |= u32::from(*source & 3) << (lane * 2);
    }
    2 | 1 << 2 | (field << 4) | (kind << 12) | (dimensions << 20)
}

fn temp(register: u32) -> Vec<u32> {
    vec![masked(KIND_TEMP, 0xF, 1), register]
}

fn temp_swizzled(register: u32, lanes: [u8; LANES]) -> Vec<u32> {
    vec![swizzled(KIND_TEMP, lanes, 1), register]
}

fn input(register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_INPUT, mask, 1), register]
}

/// A geometry-shader input register: `v[vertex][register]`, two indices.
///
/// The same shape declares one (`dcl_input v[<vertex count>][<register>]`), which
/// is why the first index is named for the vertex rather than for the register.
fn geometry_input(vertex: u32, register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_INPUT, mask, 2), vertex, register]
}

fn output(register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_OUTPUT, mask, 1), register]
}

fn immediate(lanes: [u32; LANES]) -> Vec<u32> {
    let mut out = vec![masked(KIND_IMMEDIATE32, 0xF, 0)];
    out.extend_from_slice(&lanes);
    out
}

fn cbuffer(slot: u32, register: u32) -> Vec<u32> {
    vec![masked(KIND_CBUFFER, 0xF, 2), slot, register]
}

fn binding(kind: u32) -> impl Fn(u32) -> Vec<u32> {
    move |register| vec![masked(kind, 0xF, 1), register]
}

fn system_value(kind: u32) -> Vec<u32> {
    vec![masked(kind, 0xF, 0)]
}

fn program(version: u32, tokens: &[Vec<u32>]) -> Vec<u8> {
    let mut body: Vec<u32> = Vec::new();
    for token in tokens {
        body.extend_from_slice(token);
    }
    let header = [version, u32::try_from(body.len() + 2).unwrap_or(0)];
    let mut words = header.to_vec();
    words.extend_from_slice(&body);
    words.push(0);
    let mut out = Vec::with_capacity(words.len() * 4);
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

fn declaration(op: u32, operands: &[Vec<u32>], extra: u32) -> Vec<u32> {
    let mut flat: Vec<u32> = operands.iter().flat_map(Clone::clone).collect();
    let length = 1 + u32::try_from(flat.len()).unwrap_or(0);
    let mut out = vec![opcode(op, length, extra)];
    out.append(&mut flat);
    out
}

fn extended_declaration(op: u32, extended: u32, operands: &[Vec<u32>]) -> Vec<u32> {
    let mut flat: Vec<u32> = vec![extended];
    flat.extend(operands.iter().flat_map(Clone::clone));
    let length = 1 + u32::try_from(flat.len()).unwrap_or(0);
    let mut out = vec![opcode(op, length, 0x8000_0000)];
    out.append(&mut flat);
    out
}

// ── Signatures ─────────────────────────────────────────────────────────

struct Element {
    semantic: &'static str,
    index: u32,
    system_value: u32,
    register: u32,
    mask: u8,
}

fn signature(elements: &[Element]) -> Vec<u8> {
    let header: usize = 8;
    let element_size: usize = 24;
    let names_start = header + elements.len() * element_size;
    let mut payload = vec![0u8; names_start];
    write_u32(&mut payload, 0, u32::try_from(elements.len()).unwrap_or(0));
    let mut names: Vec<u8> = Vec::new();
    for (index, element) in elements.iter().enumerate() {
        let base = header + index * element_size;
        write_u32(
            &mut payload,
            base,
            u32::try_from(names_start + names.len()).unwrap_or(0),
        );
        write_u32(&mut payload, base + 4, element.index);
        write_u32(&mut payload, base + 8, element.system_value);
        // `D3D10_SB_COMPONENT_TYPE_FLOAT32`.
        write_u32(&mut payload, base + 12, 3);
        write_u32(&mut payload, base + 16, element.register);
        if let Some(slot) = payload.get_mut(base + 20) {
            *slot = element.mask;
        }
        if let Some(slot) = payload.get_mut(base + 21) {
            *slot = element.mask;
        }
        names.extend_from_slice(element.semantic.as_bytes());
        names.push(0);
    }
    payload.extend_from_slice(&names);
    payload
}

struct Binding {
    name: &'static str,
    kind: u32,
    dimension: u32,
    register: u32,
}

fn resources(program_type: u32, bindings: &[Binding], cbuffer_size: u32) -> Vec<u8> {
    let header: usize = 28;
    let cbuffer_size_bytes: usize = 24;
    let binding_size: usize = 32;
    let cbuffers_start = header;
    let bindings_start = cbuffers_start + cbuffer_size_bytes;
    let names_start = bindings_start + bindings.len() * binding_size;
    let mut names: Vec<u8> = Vec::new();
    let mut payload = vec![0u8; names_start];
    write_u32(&mut payload, 0, 1);
    write_u32(&mut payload, 4, u32::try_from(cbuffers_start).unwrap_or(0));
    write_u32(&mut payload, 8, u32::try_from(bindings.len()).unwrap_or(0));
    write_u32(&mut payload, 12, u32::try_from(bindings_start).unwrap_or(0));
    write_u32(&mut payload, 16, program_type << 16 | 0x0000_0500);
    write_u32(&mut payload, 24, 0);
    write_u32(
        &mut payload,
        cbuffers_start,
        u32::try_from(names_start).unwrap_or(0),
    );
    write_u32(&mut payload, cbuffers_start + 12, cbuffer_size);
    names.extend_from_slice(b"$Globals");
    names.push(0);
    for (index, binding_value) in bindings.iter().enumerate() {
        let base = bindings_start + index * binding_size;
        write_u32(
            &mut payload,
            base,
            u32::try_from(names_start + names.len()).unwrap_or(0),
        );
        write_u32(&mut payload, base + 4, binding_value.kind);
        write_u32(&mut payload, base + 12, binding_value.dimension);
        write_u32(&mut payload, base + 16, 1);
        write_u32(&mut payload, base + 20, binding_value.register);
        write_u32(&mut payload, base + 24, 1);
        names.extend_from_slice(binding_value.name.as_bytes());
        names.push(0);
    }
    payload.extend_from_slice(&names);
    payload
}

const fn version(program_type: u32, major: u32, minor: u32) -> u32 {
    (program_type << 16) | (major << 4) | minor
}

// ── Fixtures ───────────────────────────────────────────────────────────

/// A vertex shader: `POSITION` in, `SV_Position` out, one constant buffer and
/// one dot product.
pub(super) fn vertex_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 2 << 11)],
        declaration(95, &[input(0, 0x7)], 0),
        declaration(89, &[cbuffer(0, 4)], 0),
        declaration(101, &[output(0, 0xF)], 0),
        declaration(54, &[temp(0), cbuffer(0, 0)], 0),
        declaration(54, &[temp(1), input(0, 0xF)], 0),
        declaration(17, &[temp_swizzled(0, [0, 0, 0, 0]), temp(1), temp(0)], 0),
        declaration(54, &[output(0, 0xF), temp(0)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "POSITION",
        index: 0,
        system_value: 0,
        register: 0,
        mask: 0x7,
    }]);
    let output_signature = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (
            b"RDEF",
            resources(
                1,
                &[Binding {
                    name: "$Globals",
                    kind: 0,
                    dimension: 0,
                    register: 0,
                }],
                64,
            ),
        ),
        (b"SHDR", program(version(1, 4, 0), &tokens)),
    ])
}

/// A Qt-Quick-style vertex shader: `TEXCOORD0` and `TEXCOORD1` in, both
/// `float4` (`SPIRV-Cross` names every vertex input `TEXCOORD<n>`), and
/// `SV_Position` out.
pub(super) fn texcoord_vertex_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        declaration(95, &[input(0, 0xF), input(1, 0xF)], 0),
        declaration(101, &[output(0, 0xF)], 0),
        declaration(54, &[output(0, 0xF), input(0, 0xF)], 0),
        declaration(54, &[temp(0), input(1, 0xF)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[
        Element {
            semantic: "TEXCOORD",
            index: 0,
            system_value: 0,
            register: 0,
            mask: 0xF,
        },
        Element {
            semantic: "TEXCOORD",
            index: 1,
            system_value: 0,
            register: 1,
            mask: 0xF,
        },
    ]);
    let output_signature = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (b"RDEF", resources(1, &[], 0)),
        (b"SHDR", program(version(1, 4, 0), &tokens)),
    ])
}

/// A pixel shader: samples `t0` through `s0`, discards, writes `SV_Target`.
pub(super) fn pixel_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        declaration(98, &[input(0, 0x3)], 0),
        extended_declaration(88, 2 | (3 << 6), &[binding(KIND_RESOURCE)(0)]),
        declaration(90, &[binding(KIND_SAMPLER)(0)], 0),
        declaration(101, &[output(0, 0xF)], 0),
        declaration(
            69,
            &[
                temp(0),
                temp_swizzled(0, [0, 1, 0, 0]),
                binding(KIND_RESOURCE)(0),
                binding(KIND_SAMPLER)(0),
            ],
            0,
        ),
        vec![opcode(13, 1, 0)],
        declaration(54, &[output(0, 0xF), temp(0)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "TEXCOORD",
        index: 0,
        system_value: 0,
        register: 0,
        mask: 0x3,
    }]);
    let output_signature = signature(&[Element {
        semantic: "SV_TARGET",
        index: 0,
        system_value: 64,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (
            b"RDEF",
            resources(
                0,
                &[
                    Binding {
                        name: "Sprite",
                        kind: 2,
                        dimension: 3,
                        register: 0,
                    },
                    Binding {
                        name: "SpriteSampler",
                        kind: 3,
                        dimension: 0,
                        register: 0,
                    },
                ],
                0,
            ),
        ),
        (b"SHEX", program(version(0, 5, 0), &tokens)),
    ])
}

/// A vertex shader: `POSITION` in, `SV_Position` out, unchanged.
///
/// What the geometry pre-pass needs of a vertex shader is a value it *passes on*,
/// so the fixture copies instead of transforming.
pub(super) fn flat_vertex_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        declaration(95, &[input(0, 0x7)], 0),
        declaration(101, &[output(0, 0xF)], 0),
        declaration(54, &[output(0, 0xF), input(0, 0xF)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "POSITION",
        index: 0,
        system_value: 0,
        register: 0,
        mask: 0x7,
    }]);
    let output_signature = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (b"SHDR", program(version(1, 4, 0), &tokens)),
    ])
}

/// A vertex shader whose `SV_Position.z` a `TEXCOORD0` float input scales.
///
/// The shape Qt Quick's titlebar shaders have: `pos.z = c * texcoord`, with the
/// scale arriving as an `R32_FLOAT` element. A translation that reinterprets
/// the element's bits instead of converting its value turns `z` into ~1e9 and
/// clips every triangle.
pub(super) fn scaled_position_vertex_shader() -> Vec<u8> {
    let one = 1.0_f32.to_bits();
    let tokens = vec![
        declaration(95, &[input(0, 0xF)], 0),
        declaration(95, &[input(1, 0x1)], 0),
        declaration(101, &[output(0, 0xF)], 0),
        // o0.xy = v0.xy
        declaration(
            54,
            &[
                output(0, 0b0011),
                vec![swizzled(KIND_INPUT, [0, 1, 0, 0], 1), 0],
            ],
            0,
        ),
        // o0.z = 1.0 * v1.x
        declaration(
            56,
            &[
                output(0, 0b0100),
                immediate([one, one, one, one]),
                input(1, 0x1),
            ],
            0,
        ),
        // o0.w = 1.0
        declaration(54, &[output(0, 0b1000), immediate([one, one, one, one])], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[
        Element {
            semantic: "POSITION",
            index: 0,
            system_value: 0,
            register: 0,
            mask: 0xF,
        },
        Element {
            semantic: "TEXCOORD",
            index: 0,
            system_value: 0,
            register: 1,
            mask: 0x1,
        },
    ]);
    let output_signature = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (b"SHDR", program(version(1, 4, 0), &tokens)),
    ])
}

/// A pixel shader that writes opaque red.
pub(super) fn solid_pixel_shader() -> Vec<u8> {
    let tokens = vec![
        declaration(101, &[output(0, 0xF)], 0),
        declaration(
            54,
            &[
                output(0, 0xF),
                immediate([
                    1.0_f32.to_bits(),
                    0.0_f32.to_bits(),
                    0.0_f32.to_bits(),
                    1.0_f32.to_bits(),
                ]),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    let output_signature = signature(&[Element {
        semantic: "SV_TARGET",
        index: 0,
        system_value: 64,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"OSGN", output_signature),
        (b"SHDR", program(version(0, 4, 0), &tokens)),
    ])
}

/// A geometry shader: one point in, a quad of two triangles out.
///
/// `dcl_inputprimitive point`, `dcl_outputtopology trianglestrip`, `dcl_maxout 4`,
/// and four `emit`s around the input position — every construct the pre-pass
/// lowers, in one program.
pub(super) fn geometry_shader() -> Vec<u8> {
    geometry_program(true)
}

/// A Shader Model 5 geometry shader that hands a triangle over, but gives all
/// its corners the integer of one: the last, by OpenGL's count. This is what
/// ANGLE makes of a `flat` varying.
///
/// With `scaled` the position is twice what came in, which only the pre-pass
/// can do.
pub(super) fn flat_corner_geometry_shader(scaled: bool) -> Vec<u8> {
    const KIND_PRIMITIVE_ID: u32 = 11;
    const KIND_STREAM: u32 = 16;
    let stream = || vec![(KIND_STREAM << 12) | (1 << 20), 0];
    let one = |bits: u32| vec![0x4001, bits];
    let selected = |lane: u32| vec![2 | (2 << 2) | (lane << 4) | (1 << 20), 0];
    let mut tokens = vec![
        declaration(97, &[geometry_input(3, 0, 0xF), vec![1]], 0),
        declaration(95, &[geometry_input(3, 1, 0x1)], 0),
        declaration(95, &[vec![KIND_PRIMITIVE_ID << 12]], 0),
        vec![opcode(104, 2, 0), 1],
        // `dcl_inputprimitive triangle`, `dcl_outputtopology trianglestrip`.
        vec![opcode(93, 1, 3 << 11)],
        declaration(143, &[stream()], 0),
        vec![opcode(92, 1, 5 << 11)],
        declaration(103, &[output(0, 0xF), vec![1]], 0),
        declaration(101, &[output(1, 0x1)], 0),
        vec![opcode(94, 2, 0), 3],
        // `and r0.x, vPrim, 1`, `movc r0.x, r0.x, 1, 2`.
        declaration(
            1,
            &[
                vec![masked(KIND_TEMP, 0x1, 1), 0],
                vec![(KIND_PRIMITIVE_ID << 12) | 1],
                one(1),
            ],
            0,
        ),
        declaration(
            55,
            &[
                vec![masked(KIND_TEMP, 0x1, 1), 0],
                selected(0),
                one(1),
                one(2),
            ],
            0,
        ),
    ];
    for corner in 0..3 {
        let position = vec![swizzled(KIND_INPUT, [0, 1, 2, 3], 2), corner, 0];
        tokens.push(if scaled {
            declaration(0, &[output(0, 0xF), position.clone(), position], 0)
        } else {
            declaration(54, &[output(0, 0xF), position], 0)
        });
        // `mov o1.x, v[r0.x][1].x`: the first index is relative.
        let mut chosen = vec![2 | (2 << 2) | (KIND_INPUT << 12) | (2 << 20) | (2 << 22)];
        chosen.extend(selected(0));
        chosen.push(1);
        tokens.push(declaration(54, &[output(1, 0x1), chosen], 0));
        tokens.push(declaration(117, &[stream()], 0));
    }
    tokens.push(declaration(118, &[stream()], 0));
    tokens.push(vec![opcode(62, 1, 0)]);
    let element = |semantic, system_value, register, mask| Element {
        semantic,
        index: 0,
        system_value,
        register,
        mask,
    };
    let outputs = [
        element("SV_POSITION", 1, 0, 0xF),
        element("TEXCOORD", 0, 1, 0x1),
    ];
    let inputs = [
        element("SV_POSITION", 1, 0, 0xF),
        element("TEXCOORD", 0, 1, 0x1),
        element("SV_PRIMITIVEID", 7, u32::MAX, 0x1),
    ];
    // `D3D10_SB_COMPONENT_TYPE` of `TEXCOORD`: a signed integer.
    let integer = |mut signature: Vec<u8>| {
        write_u32(&mut signature, 8 + 24 + 12, 2);
        signature
    };
    container(&[
        (b"ISGN", integer(signature(&inputs))),
        (b"OSG5", with_streams(&integer(signature(&outputs)))),
        (b"SHEX", program(version(2, 5, 0), &tokens)),
    ])
}

/// The `OSG5` form of an `OSGN` payload: each element starts with its stream.
fn with_streams(signature: &[u8]) -> Vec<u8> {
    let count = usize::from(signature[0]);
    let (header, rest) = signature.split_at(8);
    let (elements, names) = rest.split_at(count * 24);
    let mut out = header.to_vec();
    for element in elements.as_chunks::<24>().0 {
        out.extend_from_slice(&[0; 4]);
        let name = u32::from_le_bytes([element[0], element[1], element[2], element[3]]);
        out.extend_from_slice(&(name + u32::try_from(count * 4).unwrap_or(0)).to_le_bytes());
        out.extend_from_slice(&element[4..]);
    }
    out.extend_from_slice(names);
    out
}

/// The same geometry shader without `dcl_inputprimitive`/`dcl_outputtopology`:
/// a module that cannot describe the primitive it consumes, so the pre-pass has
/// no layout to lower it with.
pub(super) fn geometry_shader_without_primitive() -> Vec<u8> {
    geometry_program(false)
}

fn geometry_program(with_primitive: bool) -> Vec<u8> {
    let corner = |x: f32, y: f32| {
        [
            x.to_bits(),
            y.to_bits(),
            0.0_f32.to_bits(),
            0.0_f32.to_bits(),
        ]
    };
    let mut tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        declaration(95, &[geometry_input(1, 0, 0xF)], 0),
    ];
    if with_primitive {
        // `dcl_inputprimitive point`, `dcl_outputtopology trianglestrip`.
        tokens.push(vec![opcode(93, 1, 1 << 11)]);
        tokens.push(vec![opcode(92, 1, 5 << 11)]);
    }
    tokens.extend(vec![
        vec![opcode(94, 2, 0), 4],
        declaration(101, &[output(0, 0xF)], 0),
        declaration(54, &[temp(0), geometry_input(0, 0, 0xF)], 0),
    ]);
    // A strip order whose first triangle is clockwise on screen, which is what
    // D3D's default rasterizer state calls front-facing: the kernel's index flip
    // keeps the second one the same way round.
    for (x, y) in [(-0.5, -0.5), (-0.5, 0.5), (0.5, -0.5), (0.5, 0.5)] {
        tokens.push(declaration(
            0,
            &[output(0, 0xF), temp(0), immediate(corner(x, y))],
            0,
        ));
        tokens.push(vec![opcode(19, 1, 0)]);
    }
    tokens.push(vec![opcode(62, 1, 0)]);
    let signature_of = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", signature_of.clone()),
        (b"OSGN", signature_of),
        (b"SHDR", program(version(2, 4, 0), &tokens)),
    ])
}

/// A compute shader: `dcl_thread_group 8, 8, 1`, a structured UAV store, a
/// thread-group barrier.
pub(super) fn compute_shader() -> Vec<u8> {
    let packed_group = 8 | (8 << 10) | (1 << 20);
    let tokens = vec![
        vec![opcode(155, 2, 0), packed_group],
        vec![opcode(104, 1, 1 << 11)],
        extended_declaration(158, 2 | (1 << 6) | (16 << 11), &[binding(KIND_UAV)(0)]),
        declaration(54, &[temp(0), system_value(KIND_THREAD_ID)], 0),
        declaration(
            168,
            &[
                binding(KIND_UAV)(0),
                temp_swizzled(0, [0, 0, 0, 0]),
                immediate([0, 0, 0, 0]),
                temp(0),
            ],
            0,
        ),
        vec![opcode(190, 1, 0x800)],
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

const KIND_OUTPUT_CONTROL_POINT_ID: u32 = 22;
const KIND_INPUT_CONTROL_POINT: u32 = 25;
const KIND_DOMAIN_POINT: u32 = 28;

/// A compute shader that copies the second half of element 1 of a structured
/// buffer of 32-byte elements at `t0` to element 0 of `u0`.
pub(super) fn structured_copy_shader() -> Vec<u8> {
    let element = |index| immediate([index, 0, 0, 0]);
    let tokens = vec![
        vec![opcode(155, 4, 0), 1, 1, 1],
        vec![opcode(104, 1, 1 << 11)],
        // The compiler puts the stride in the word after the register.
        declaration(162, &[binding(KIND_RESOURCE)(0), vec![32]], 0),
        declaration(158, &[binding(KIND_UAV)(0), vec![16]], 0),
        // `ld_structured r0.xyzw, l(1), l(16), t0.xyzw`.
        declaration(
            167,
            &[
                temp(0),
                element(1),
                element(16),
                vec![swizzled(KIND_RESOURCE, [0, 1, 2, 3], 1), 0],
            ],
            0,
        ),
        // `store_structured u0.xyzw, l(0), l(0), r0.xyzw`.
        declaration(
            168,
            &[
                binding(KIND_UAV)(0),
                element(0),
                element(0),
                temp_swizzled(0, [0, 1, 2, 3]),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

fn control_point_input(point: u32, register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_INPUT_CONTROL_POINT, mask, 2), point, register]
}

fn control_point_input_relative(register: u32, mask: u8) -> Vec<u32> {
    // `vicp[r0.x][register]`: dim0 = relative (repr 2), dim1 = immediate (repr 0).
    let mask_field = u32::from(mask & 0xF) << 4;
    let token = 2 | mask_field | (KIND_INPUT_CONTROL_POINT << 12) | (2 << 20) | (2 << 22);
    let mut out = vec![token];
    out.extend(temp_swizzled(0, [0, 0, 0, 0]));
    out.push(register);
    out
}

fn domain_point_swizzled(lanes: [u8; LANES]) -> Vec<u32> {
    vec![swizzled(KIND_DOMAIN_POINT, lanes, 0)]
}

fn dcl_output_siv(register: u32, mask: u8, sb_name: u32) -> Vec<u32> {
    let mut op = output(register, mask);
    op.push(sb_name);
    let length = 1 + u32::try_from(op.len()).unwrap_or(0);
    let mut out = vec![opcode(103, length, 0)];
    out.append(&mut op);
    out
}

/// A SM5 triangle hull shader using real `D3D10_SB_NAME` encodings in
/// `dcl_output_siv` (17..=20 for `finalTri*EdgeTessFactor` and
/// `finalTriInsideTessFactor`).
///
/// When `with_control_point_phase` is true, includes an explicit
/// `hs_control_point_phase` and splits the edge/inside factors across two
/// `hs_fork_phase` blocks to verify multi-phase non-clobbering writes.
pub(super) fn tri_hull_shader(
    edge_factor: f32,
    inside_factor: f32,
    with_control_point_phase: bool,
) -> Vec<u8> {
    let f_edge = [edge_factor.to_bits(); 4];
    let f_inside = [inside_factor.to_bits(); 4];
    let mut tokens: Vec<Vec<u32>> = vec![
        // `hs_decls`
        vec![opcode(113, 1, 0)],
        // `dcl_input_control_point_count 3`
        vec![opcode(147, 1, 3 << 11)],
        // `dcl_output_control_point_count 3`
        vec![opcode(148, 1, 3 << 11)],
        // `dcl_tessellator_domain domain_tri` (2)
        vec![opcode(149, 1, 2 << 11)],
        // `dcl_tessellator_partitioning partitioning_integer` (1)
        vec![opcode(150, 1, 1 << 11)],
        // `dcl_tessellator_output_primitive output_triangle_cw` (3)
        vec![opcode(151, 1, 3 << 11)],
        // `dcl_hs_max_tessfactor 64.0`
        vec![opcode(152, 2, 0), 64.0_f32.to_bits()],
    ];
    if with_control_point_phase {
        tokens.extend(vec![
            // `hs_control_point_phase`
            vec![opcode(114, 1, 0)],
            vec![opcode(104, 1, 1 << 11)],
            declaration(95, &[system_value(KIND_OUTPUT_CONTROL_POINT_ID)], 0),
            declaration(95, &[control_point_input(3, 0, 0xF)], 0),
            declaration(101, &[output(0, 0xF)], 0),
            // `mov r0.x, vOutputControlPointID`
            declaration(
                54,
                &[
                    vec![masked(KIND_TEMP, 0x1, 1), 0],
                    system_value(KIND_OUTPUT_CONTROL_POINT_ID),
                ],
                0,
            ),
            // `mov o0.xyzw, vicp[r0.x][0].xyzw`
            declaration(
                54,
                &[output(0, 0xF), control_point_input_relative(0, 0xF)],
                0,
            ),
            vec![opcode(62, 1, 0)],
        ]);
    }
    // `hs_fork_phase` 0: edge factors o0.x, o1.x, o2.x
    tokens.extend(vec![
        vec![opcode(115, 1, 0)],
        dcl_output_siv(0, 0x1, 17),
        dcl_output_siv(1, 0x1, 18),
        dcl_output_siv(2, 0x1, 19),
        declaration(54, &[output(0, 0x1), immediate(f_edge)], 0),
        declaration(54, &[output(1, 0x1), immediate(f_edge)], 0),
        declaration(54, &[output(2, 0x1), immediate(f_edge)], 0),
    ]);
    if with_control_point_phase {
        // Close fork phase 0 and write inside factor in a second fork phase.
        tokens.push(vec![opcode(62, 1, 0)]);
        tokens.push(vec![opcode(115, 1, 0)]);
    }
    tokens.extend(vec![
        dcl_output_siv(3, 0x1, 20),
        declaration(54, &[output(3, 0x1), immediate(f_inside)], 0),
        vec![opcode(62, 1, 0)],
    ]);
    let position_sig = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", position_sig.clone()),
        (b"OSGN", position_sig),
        (b"SHEX", program(version(3, 5, 0), &tokens)),
    ])
}

/// A SM5 triangle domain shader: barycentric interpolation of `vicp[0..3][0]`
/// weighted by `vDomain.xyz`.
pub(super) fn tri_domain_shader() -> Vec<u8> {
    let tokens = vec![
        // `dcl_input_control_point_count 3`
        vec![opcode(147, 1, 3 << 11)],
        // `dcl_tessellator_domain domain_tri` (2)
        vec![opcode(149, 1, 2 << 11)],
        // `dcl_temps 1`
        vec![opcode(104, 1, 1 << 11)],
        // `dcl_input vDomain.xyz`
        declaration(95, &[vec![masked(KIND_DOMAIN_POINT, 0x7, 0)]], 0),
        // `dcl_input vicp[3][0].xyzw`
        declaration(95, &[control_point_input(3, 0, 0xF)], 0),
        // `dcl_output_siv o0.xyzw, position` (1)
        dcl_output_siv(0, 0xF, 1),
        // `mul r0.xyzw, vicp[0][0].xyzw, vDomain.xxxx`
        declaration(
            56,
            &[
                temp(0),
                control_point_input(0, 0, 0xF),
                domain_point_swizzled([0, 0, 0, 0]),
            ],
            0,
        ),
        // `mad r0.xyzw, vicp[1][0].xyzw, vDomain.yyyy, r0.xyzw`
        declaration(
            50,
            &[
                temp(0),
                control_point_input(1, 0, 0xF),
                domain_point_swizzled([1, 1, 1, 1]),
                temp(0),
            ],
            0,
        ),
        // `mad o0.xyzw, vicp[2][0].xyzw, vDomain.zzzz, r0.xyzw`
        declaration(
            50,
            &[
                output(0, 0xF),
                control_point_input(2, 0, 0xF),
                domain_point_swizzled([2, 2, 2, 2]),
                temp(0),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    let position_sig = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        system_value: 1,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"ISGN", position_sig.clone()),
        (b"OSGN", position_sig),
        (b"SHEX", program(version(4, 5, 0), &tokens)),
    ])
}
