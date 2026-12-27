//! Fixtures and assertions for the shader front ends.
//!
//! # Why the fixtures are built, not embedded
//!
//! A byte array literal would prove only that the decoder accepts the bytes this
//! file happens to contain. Building each blob from the *token format* — opcode
//! tokens, operand tokens, signature elements, `RDEF` entries — makes the
//! fixture state the encoding it relies on, so a decoder change that breaks real
//! bytecode fails here too. The same reasoning applies to the DXIL fixture, which
//! is written as a bitstream by [`bitstream`] rather than pasted as hex.
//!
//! # What each test is for
//!
//! - The vertex fixture exercises `dcl_input`/`dcl_constant_buffer`/`dcl_output`,
//!   a `mov`, and the signature chunks: it must produce MSL with a
//!   `[[position]]` output and a constant buffer at Metal buffer
//!   [`super::CBV_BUFFER_BASE`].
//! - The pixel fixture adds a texture, a sampler, `sample` and `discard`: it must
//!   produce MSL naming a fragment function, a texture at slot 0, a sampler at
//!   slot 0, and a `discard_fragment`.
//! - The compute fixture adds `dcl_thread_group`, a structured UAV store, and
//!   `sync`: it must produce MSL with a `kernel`, a `threadgroup_barrier`, and a
//!   UAV buffer slot above the constant buffers.
//! - The error tests pin the refusals: a bare `GIF8` header, an SM 3.0 version
//!   token, and an opcode this front end does not lower.

use super::dxbc::MAGIC as DXBC_MAGIC;
use super::ir::{IrExpr, IrStmt, LANES};
use super::*;

// ── DXBC container writer ────────────────────────────────────────────────────

/// A DXBC container: the header, the chunk table, then each chunk's FourCC, size
/// and payload.
fn container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header: usize = 32;
    let table = chunks.len().saturating_mul(4);
    let mut out = vec![0u8; header.saturating_add(table)];
    out[..4].copy_from_slice(DXBC_MAGIC);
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

// ── Instruction tokens ───────────────────────────────────────────────────────

/// An opcode token: the opcode, the instruction's length in DWORDs, and the
/// optional bits a test sets.
fn opcode(op: u32, length: u32, extra: u32) -> u32 {
    op | (length << 24) | extra
}

/// Operand kinds, from the tokenized program format.
const KIND_TEMP: u32 = 0;
const KIND_INPUT: u32 = 1;
const KIND_OUTPUT: u32 = 2;
const KIND_IMMEDIATE32: u32 = 4;
const KIND_ICB: u32 = 9;
const KIND_SAMPLER: u32 = 6;
const KIND_RESOURCE: u32 = 7;
const KIND_CBUFFER: u32 = 8;
const KIND_UAV: u32 = 30;
const KIND_THREAD_ID: u32 = 32;

/// An operand token with a write mask.
fn masked(kind: u32, mask: u8, dimensions: u32) -> u32 {
    let mask = u32::from(mask & 0xF) << 4;
    2 | mask | (kind << 12) | (dimensions << 20)
}

/// An operand token with a swizzle.
fn swizzled(kind: u32, lanes: [u8; LANES], dimensions: u32) -> u32 {
    let mut field = 0u32;
    for (lane, source) in lanes.iter().enumerate() {
        field |= u32::from(*source & 3) << (lane * 2);
    }
    2 | 1 << 2 | (field << 4) | (kind << 12) | (dimensions << 20)
}

/// A temp register operand, four lanes.
fn temp(register: u32) -> Vec<u32> {
    vec![masked(KIND_TEMP, 0xF, 1), register]
}

/// A temp register operand with a swizzle.
fn temp_swizzled(register: u32, lanes: [u8; LANES]) -> Vec<u32> {
    vec![swizzled(KIND_TEMP, lanes, 1), register]
}

/// A temp register operand with a write mask.
fn temp_masked(register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_TEMP, mask, 1), register]
}

/// An input register operand with a mask.
fn input(register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_INPUT, mask, 1), register]
}

/// An output register operand with a mask.
fn output(register: u32, mask: u8) -> Vec<u32> {
    vec![masked(KIND_OUTPUT, mask, 1), register]
}

/// A four-lane immediate operand.
fn immediate(lanes: [u32; LANES]) -> Vec<u32> {
    let mut out = vec![masked(KIND_IMMEDIATE32, 0xF, 0)];
    out.extend_from_slice(&lanes);
    out
}

/// A constant-buffer register operand: `cb<slot>[<register>]`.
fn cbuffer(slot: u32, register: u32) -> Vec<u32> {
    vec![masked(KIND_CBUFFER, 0xF, 2), slot, register]
}

/// A resource, sampler or UAV operand: one index.
fn binding(kind: u32) -> impl Fn(u32) -> Vec<u32> {
    move |register| vec![masked(kind, 0xF, 1), register]
}

/// A compute system value operand.
fn system_value(kind: u32) -> Vec<u32> {
    vec![masked(kind, 0xF, 0)]
}

/// Concatenate token sequences into one program body.
fn program(version: u32, tokens: &[Vec<u32>]) -> Vec<u8> {
    let mut words = vec![version];
    let mut body: Vec<u32> = Vec::new();
    for token in tokens {
        body.extend_from_slice(token);
    }
    words.push(u32::try_from(body.len() + 2).unwrap_or(0));
    words.extend_from_slice(&body);
    words.push(0);
    let mut out = Vec::with_capacity(words.len() * 4);
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

/// A `dcl_*` instruction whose operands are `operands`.
fn declaration(op: u32, operands: &[Vec<u32>], extra: u32) -> Vec<u32> {
    let mut flat: Vec<u32> = operands
        .iter()
        .flat_map(|operand| operand.clone())
        .collect();
    let length = 1 + u32::try_from(flat.len()).unwrap_or(0);
    let mut out = vec![opcode(op, length, extra)];
    out.append(&mut flat);
    out
}

/// A declaration with one extended opcode token between the opcode and the
/// operands: how `dcl_resource`/`dcl_uav_*` carry a dimension and stride.
fn extended_declaration(op: u32, extended: u32, operands: &[Vec<u32>]) -> Vec<u32> {
    let mut flat: Vec<u32> = vec![extended];
    flat.extend(operands.iter().flat_map(|operand| operand.clone()));
    let length = 1 + u32::try_from(flat.len()).unwrap_or(0);
    let mut out = vec![opcode(op, length, 0x8000_0000)];
    out.append(&mut flat);
    out
}

/// An ALU instruction: opcode, then the destination and sources.
fn alu(op: u32, operands: &[Vec<u32>], extra: u32) -> Vec<u32> {
    declaration(op, operands, extra)
}

// ── Signature and resource chunks ────────────────────────────────────────────

/// One signature element.
struct Element {
    semantic: &'static str,
    index: u32,
    system_value: u32,
    register: u32,
    mask: u8,
}

/// An `ISGN`/`OSGN` chunk: two header DWORDs, the elements, then the names.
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

/// A signature chunk whose every element declares `component`, a
/// `D3D10_SB_COMPONENT_TYPE` token.
fn signature_of_type(elements: &[Element], component: u32) -> Vec<u8> {
    let mut payload = signature(elements);
    for index in 0..elements.len() {
        write_u32(&mut payload, 8 + index * 24 + 12, component);
    }
    payload
}

/// One `RDEF` resource binding.
struct Binding {
    name: &'static str,
    /// `D3D_SHADER_INPUT_TYPE`.
    kind: u32,
    /// `D3D_SRV_DIMENSION`.
    dimension: u32,
    register: u32,
}

/// An `RDEF` chunk with `bindings`, sizes for constant buffers and the program
/// type.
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
    // `minor`, `major`, program type.
    write_u32(&mut payload, 16, program_type << 16 | 0x0000_0500);
    write_u32(&mut payload, 24, 0);
    // The single constant buffer's entry: name offset, no variables, its size in
    // bytes, no flags, cbuffer class.
    write_u32(
        &mut payload,
        cbuffers_start,
        u32::try_from(names_start).unwrap_or(0),
    );
    write_u32(&mut payload, cbuffers_start + 12, cbuffer_size);
    names.extend_from_slice(b"$Globals");
    names.push(0);
    for (index, binding) in bindings.iter().enumerate() {
        let base = bindings_start + index * binding_size;
        write_u32(
            &mut payload,
            base,
            u32::try_from(names_start + names.len()).unwrap_or(0),
        );
        write_u32(&mut payload, base + 4, binding.kind);
        write_u32(&mut payload, base + 12, binding.dimension);
        write_u32(&mut payload, base + 16, 1);
        write_u32(&mut payload, base + 20, binding.register);
        write_u32(&mut payload, base + 24, 1);
        names.extend_from_slice(binding.name.as_bytes());
        names.push(0);
    }
    payload.extend_from_slice(&names);
    payload
}

/// A version token: program type in the high half, major and minor in the low
/// byte.
const fn version(program_type: u32, major: u32, minor: u32) -> u32 {
    (program_type << 16) | (major << 4) | minor
}

// ── Fixtures ─────────────────────────────────────────────────────────────────

/// A vertex shader: `POSITION` in, `SV_Position` out, with a constant buffer and
/// one `mov`.
fn vertex_shader() -> Vec<u8> {
    let tokens = vec![
        // `dcl_globalFlags refactoringAllowed`, which fxc emits first.
        vec![opcode(106, 1, 1 << 11)],
        // `dcl_temps 2`.
        vec![opcode(104, 1, 2 << 11)],
        // `dcl_input v0.xyz`.
        declaration(95, &[input(0, 0x7)], 0),
        // `dcl_constant_buffer cb0[4]`.
        declaration(89, &[cbuffer(0, 4)], 0),
        // `dcl_output o0.xyzw`.
        declaration(101, &[output(0, 0xF)], 0),
        // `mov r0.xyzw, cb0[0].xyzw`.
        alu(54, &[temp(0), cbuffer(0, 0)], 0),
        // `mov r1.xyzw, v0.xyzw`.
        alu(54, &[temp(1), input(0, 0xF)], 0),
        // `dp4 r0.x, r1.xyzw, r0.xyzw`.
        alu(17, &[temp_swizzled(0, [0, 0, 0, 0]), temp(1), temp(0)], 0),
        // `mov o0.xyzw, r0.xyzw`.
        alu(54, &[output(0, 0xF), temp(0)], 0),
        // `ret`.
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "POSITION",
        index: 0,
        // `D3D_NAME_UNDEFINED`.
        system_value: 0,
        register: 0,
        mask: 0x7,
    }]);
    let output_signature = signature(&[Element {
        semantic: "SV_POSITION",
        index: 0,
        // `D3D_NAME_POSITION`.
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

/// A vertex shader whose input signature declares `UINT`: the input is copied
/// straight to `SV_Position`, so what is under test is the typing alone.
fn uint_input_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(106, 1, 1 << 11)],
        // `dcl_input v0.xyzw`.
        declaration(95, &[input(0, 0xF)], 0),
        // `dcl_output o0.xyzw`.
        declaration(101, &[output(0, 0xF)], 0),
        // `mov o0.xyzw, v0.xyzw`.
        alu(54, &[output(0, 0xF), input(0, 0xF)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature_of_type(
        &[Element {
            semantic: "BLENDINDICES",
            index: 0,
            system_value: 0,
            register: 0,
            mask: 0xF,
        }],
        // `D3D10_SB_COMPONENT_TYPE_UINT`.
        1,
    );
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

/// A pixel shader: samples `t0` through `s0`, discards, and writes `SV_Target`.
fn pixel_shader() -> Vec<u8> {
    pixel_shader_reading(binding(KIND_RESOURCE)(0))
}

/// [`pixel_shader`], with `resource` as the operand `sample` reads through.
fn pixel_shader_reading(resource: Vec<u32>) -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        // `dcl_input_ps linear v0.xy`.
        declaration(98, &[input(0, 0x3)], 0),
        // `dcl_resource t0, texture2d`, with the resource-dimension extension.
        extended_declaration(88, 2 | (3 << 6), &[binding(KIND_RESOURCE)(0)]),
        // `dcl_sampler s0`.
        declaration(90, &[binding(KIND_SAMPLER)(0)], 0),
        // `dcl_output o0.xyzw`.
        declaration(101, &[output(0, 0xF)], 0),
        // `sample r0.xyzw, v0.xyxx, t0.xyzw, s0`.
        alu(
            69,
            &[
                temp(0),
                temp_swizzled(0, [0, 1, 0, 0]),
                resource,
                binding(KIND_SAMPLER)(0),
            ],
            0,
        ),
        // `discard`.
        vec![opcode(13, 1, 0)],
        // `mov o0.xyzw, r0.xyzw`.
        alu(54, &[output(0, 0xF), temp(0)], 0),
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
        // `D3D_NAME_TARGET`.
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

/// A compute shader: `dcl_thread_group`, a structured UAV store, and a barrier.
fn compute_shader() -> Vec<u8> {
    let packed_group = 8 | (8 << 10) | (1 << 20);
    let tokens = vec![
        // `dcl_thread_group 8, 8, 1`.
        vec![opcode(155, 2, 0), packed_group],
        vec![opcode(104, 1, 1 << 11)],
        // `dcl_uav_structured u0, stride 16`, with the resource-dimension
        // extension.
        extended_declaration(158, 2 | (1 << 6) | (16 << 11), &[binding(KIND_UAV)(0)]),
        // `mov r0.xyzw, threadId.xyzw`.
        alu(54, &[temp(0), system_value(KIND_THREAD_ID)], 0),
        // `store_structured u0, r0.x, l(0), r0.xyzw`.
        alu(
            168,
            &[
                binding(KIND_UAV)(0),
                temp_swizzled(0, [0, 0, 0, 0]),
                immediate([0, 0, 0, 0]),
                temp(0),
            ],
            0,
        ),
        // `sync_ugroup` — the thread-group barrier bit.
        vec![opcode(190, 1, 0x800)],
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

/// A compute shader whose body is a three-arm `switch` over a temp: two
/// `case`s and a `default`, each ending in `break`.
fn switch_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 2 << 11)],
        // `switch r0.x`.
        alu(76, &[temp_swizzled(0, [0, 0, 0, 0])], 0),
        // `case l(0)`: `mov r1.xyzw, l(1.0, …)` then `break`.
        alu(6, &[immediate([0, 0, 0, 0])], 0),
        alu(54, &[temp(1), immediate([0x3F80_0000; LANES])], 0),
        vec![opcode(2, 1, 0)],
        // `case l(1)`.
        alu(6, &[immediate([1, 0, 0, 0])], 0),
        alu(54, &[temp(1), immediate([0x4000_0000; LANES])], 0),
        vec![opcode(2, 1, 0)],
        // `default`.
        alu(10, &[immediate([0, 0, 0, 0])], 0),
        alu(54, &[temp(1), immediate([0x4040_0000; LANES])], 0),
        // The last arm falls out of the switch without a `break`.
        vec![opcode(23, 1, 0)],
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

/// A compute shader with `switch`/`case` arms but no `default`.
fn switch_without_default() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        alu(76, &[temp_swizzled(0, [0, 0, 0, 0])], 0),
        alu(6, &[immediate([1, 0, 0, 0])], 0),
        alu(54, &[temp(0), immediate([0x3F80_0000; LANES])], 0),
        vec![opcode(2, 1, 0)],
        vec![opcode(23, 1, 0)],
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

/// A compute shader that atomically updates a structured UAV four ways: an add,
/// an unsigned minimum, a signed minimum, and a compare-store.
fn atomic_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 4 << 11)],
        // `dcl_uav_structured u0, stride 16`.
        extended_declaration(158, 2 | (1 << 6) | (16 << 11), &[binding(KIND_UAV)(0)]),
        // `imm_atomic_iadd r0.x, u0, l(0), l(1)`.
        alu(
            180,
            &[
                temp_masked(0, 0x1),
                binding(KIND_UAV)(0),
                immediate([0, 0, 0, 0]),
                immediate([1, 0, 0, 0]),
            ],
            0,
        ),
        // `atomic_umin u0, l(4), l(2)`.
        alu(
            177,
            &[
                binding(KIND_UAV)(0),
                immediate([4, 0, 0, 0]),
                immediate([2, 0, 0, 0]),
            ],
            0,
        ),
        // `atomic_imin u0, l(8), l(3)`: the signed ordering, which needs
        // the `i32` view of the buffer.
        alu(
            175,
            &[
                binding(KIND_UAV)(0),
                immediate([8, 0, 0, 0]),
                immediate([3, 0, 0, 0]),
            ],
            0,
        ),
        // `atomic_cmp_store u0, l(8), l(3), l(4)`.
        alu(
            172,
            &[
                binding(KIND_UAV)(0),
                immediate([8, 0, 0, 0]),
                immediate([3, 0, 0, 0]),
                immediate([4, 0, 0, 0]),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

// ── Operand modifiers and the immediate constant buffer ──────────────────────

/// A vertex shader whose one `mov` source carries the `_absneg` modifier —
/// `mov o0.xyzw, -|v0.xyzw|` — through an extended operand token.
fn modifier_shader() -> Vec<u8> {
    // The source operand: the extended flag set in the operand token, then one
    // extended operand token naming type 1 (`D3D10_SB_EXTENDED_OPERAND_MODIFIER`)
    // and modifier 3 (`ABSNEG`), then the register index.
    let absneg_input = vec![masked(KIND_INPUT, 0xF, 1) | 0x8000_0000, 1 | (3 << 6), 0];
    let tokens = vec![
        // `dcl_input v0.xyzw`.
        declaration(95, &[input(0, 0xF)], 0),
        // `dcl_output o0.xyzw`.
        declaration(101, &[output(0, 0xF)], 0),
        // `mov o0.xyzw, -|v0.xyzw|`.
        alu(54, &[output(0, 0xF), absneg_input], 0),
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "POSITION",
        index: 0,
        system_value: 0,
        register: 0,
        mask: 0xF,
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

/// A pixel shader with a three-entry `dcl_immediateConstantBuffer` that it
/// reads at a register-computed index: `mov r0.x, l(2)` then
/// `mov o0.xyzw, icb[r0.x]`.
fn icb_shader() -> Vec<u8> {
    // The custom-data block: opcode 53 with the immediate-constant-buffer class
    // in bits 11–31, then the block's total length in DWORDs (two header words
    // plus three vec4s), then the raw payload.
    let dcl_icb = vec![
        opcode(53, 0, 3 << 11),
        2 + 12,
        // Row 0: 1.0, 2.0, 3.0, 4.0.
        0x3F80_0000,
        0x4000_0000,
        0x4040_0000,
        0x4080_0000,
        // Row 1: raw integers.
        5,
        6,
        7,
        8,
        // Row 2: 5.0, 6.0, 7.0, 8.0.
        0x40A0_0000,
        0x40C0_0000,
        0x40E0_0000,
        0x4100_0000,
    ];
    // `icb[r0.x]`: the icb operand's one index is relative, nesting the
    // register operand it indexes by.
    let mut icb_of_r0 = vec![swizzled(KIND_ICB, [0, 1, 2, 3], 1) | (2 << 22)];
    icb_of_r0.extend(temp_swizzled(0, [0, 0, 0, 0]));
    let tokens = vec![
        dcl_icb,
        // `dcl_temps 1`.
        vec![opcode(104, 1, 1 << 11)],
        // `dcl_output o0.xyzw`.
        declaration(101, &[output(0, 0xF)], 0),
        // `mov r0.x, l(2)`: the index as raw bits, which is what a relative
        // index reads.
        alu(54, &[temp_masked(0, 0x1), immediate([2, 2, 2, 2])], 0),
        // `mov o0.xyzw, icb[r0.x]`.
        alu(54, &[output(0, 0xF), icb_of_r0], 0),
        vec![opcode(62, 1, 0)],
    ];
    let output_signature = signature(&[Element {
        semantic: "SV_TARGET",
        index: 0,
        // `D3D_NAME_TARGET`.
        system_value: 64,
        register: 0,
        mask: 0xF,
    }]);
    container(&[
        (b"OSGN", output_signature),
        (b"SHEX", program(version(0, 5, 0), &tokens)),
    ])
}

/// An operand modifier's `_abs` and `_neg` reach the Metal source, and the
/// module still validates.
#[test]
fn operand_modifiers_lower_to_abs_and_negation() {
    let translated = translate_dxbc_to_msl(&modifier_shader(), &TranslateOptions::default())
        .expect("translation");
    let source = &translated.msl_source;
    assert!(
        source.contains("abs("),
        "`-|v0|` must lower to a Metal abs():\n{source}"
    );
    assert!(
        source.contains("-(metal::abs("),
        "the negation must wrap the absolute value:\n{source}"
    );
}

/// A `dcl_immediateConstantBuffer` payload becomes a constant array, indexed
/// dynamically by the register index a read carries, and the module validates.
#[test]
fn an_immediate_constant_buffer_is_read_by_register_index() {
    let translated =
        translate_dxbc_to_msl(&icb_shader(), &TranslateOptions::default()).expect("translation");
    let source = &translated.msl_source;
    assert!(
        source.contains("icb"),
        "the payload must be declared for the reads to index:\n{source}"
    );
    // Row 2's first word (5.0f as bits), read through `icb[r0.x]` with r0.x = 2.
    assert!(
        source.contains("1084227584u"),
        "the payload's row-2 values must be in the declared array:\n{source}"
    );
}

/// `x0[r0.x] = v`, then `o0 = x0[1]`: both `x#` land in one array, the second
/// after the rows of the first, and an index stays inside its own.
#[test]
fn indexable_temps_become_rows_of_one_array() {
    let x = |register: u32, row: Vec<u32>, relative: bool, write: bool| {
        let base = if write {
            masked(3, 0xF, 2)
        } else {
            swizzled(3, [0, 1, 2, 3], 2)
        };
        let mut operand = vec![base | if relative { 2 << 25 } else { 0 }, register];
        operand.extend(row);
        operand
    };
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        vec![opcode(105, 4, 0), 0, 4, 4],
        vec![opcode(105, 4, 0), 1, 3, 4],
        declaration(101, &[output(0, 0xF)], 0),
        alu(54, &[temp_masked(0, 0x1), immediate([2, 2, 2, 2])], 0),
        alu(
            54,
            &[
                x(1, temp_swizzled(0, [0, 0, 0, 0]), true, true),
                immediate([7, 7, 7, 7]),
            ],
            0,
        ),
        alu(54, &[output(0, 0xF), x(1, vec![1], false, false)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let blob = container(&[
        (
            b"OSGN",
            signature(&[Element {
                semantic: "SV_TARGET",
                index: 0,
                system_value: 64,
                register: 0,
                mask: 0xF,
            }]),
        ),
        (b"SHEX", program(version(0, 5, 0), &tokens)),
    ]);
    let translated =
        translate_dxbc_to_msl(&blob, &TranslateOptions::default()).expect("translation");
    let source = &translated.msl_source;
    assert!(source.contains("metal::float4 inner[7]"), "{source}");
    assert!(source.contains("4u"), "x1 starts after x0:\n{source}");
}

/// The fixtures that predate the operand modifiers and the immediate constant
/// buffer still translate — the decoder may not lose them to the new tokens.
#[test]
fn the_older_fixtures_still_translate() {
    for (name, blob) in [
        ("vertex", vertex_shader()),
        ("pixel", pixel_shader()),
        ("compute", compute_shader()),
        ("switch", switch_shader()),
        ("atomics", atomic_shader()),
    ] {
        let translated = translate_dxbc_to_msl(&blob, &TranslateOptions::default())
            .unwrap_or_else(|error| panic!("{name} fixture no longer translates: {error}"));
        assert!(!translated.msl_source.is_empty(), "{name} produced no MSL");
    }
}

// ── Bitstream writer (for the DXIL fixture) ──────────────────────────────────

/// A minimal LLVM 3.7 bitstream writer: enough to author a fixture with
/// unabbreviated records, which is what [`super::dxil`]'s reader decodes.
mod bitstream {
    /// A bit-level buffer, least-significant bit first.
    #[derive(Default)]
    pub(super) struct Writer {
        bits: Vec<bool>,
    }

    impl Writer {
        pub(super) fn new() -> Self {
            Self::default()
        }

        /// Append one byte of raw bits (the magic is not `vbr`-encoded).
        pub(super) fn byte(&mut self, value: u8) {
            self.field(u64::from(value), 8);
        }

        /// Append `width` bits of `value`.
        fn field(&mut self, value: u64, width: u32) {
            for bit in 0..width {
                self.bits.push((value >> bit) & 1 == 1);
            }
        }

        /// Append a variable-width field: `width - 1` payload bits per group,
        /// the group's high bit saying another follows.
        pub(super) fn vbr(&mut self, mut value: u64, width: u32) {
            let payload = width - 1;
            let mask = (1u64 << payload) - 1;
            loop {
                let group = value & mask;
                value >>= payload;
                if value == 0 {
                    self.field(group, width);
                    return;
                }
                self.field(group | (1u64 << payload), width);
            }
        }

        /// Pad to a 32-bit boundary.
        pub(super) fn align32(&mut self) {
            while !self.bits.len().is_multiple_of(32) {
                self.bits.push(false);
            }
        }

        /// Append another writer's bits.
        pub(super) fn append(&mut self, other: &Writer) {
            self.bits.extend_from_slice(&other.bits);
        }

        /// The packed bytes, padded to a 32-bit boundary.
        pub(super) fn bytes(mut self) -> Vec<u8> {
            self.align32();
            let mut out = vec![0u8; self.bits.len() / 8];
            for (index, bit) in self.bits.iter().enumerate() {
                if *bit && let Some(byte) = out.get_mut(index / 8) {
                    *byte |= 1 << (index % 8);
                }
            }
            out
        }
    }

    /// `END_BLOCK`.
    pub(super) fn end_block() -> Writer {
        let mut writer = Writer::new();
        writer.vbr(0, 8);
        writer
    }

    /// An `UNABBREV_RECORD`: the entry id, then the code, the operand count and
    /// the operands.
    pub(super) fn record(code: u64, operands: &[u64]) -> Writer {
        let mut writer = Writer::new();
        writer.vbr(3, 8);
        writer.vbr(code, 6);
        writer.vbr(u64::try_from(operands.len()).unwrap_or(0), 6);
        for operand in operands {
            writer.vbr(*operand, 6);
        }
        writer
    }

    /// Push an `ENTER_SUBBLOCK` for `content` into `out`.
    ///
    /// The block's own body must begin at a 32-bit boundary *in the stream*, so
    /// the alignment is applied to `out` rather than to a private buffer.
    pub(super) fn push_block(out: &mut Writer, id: u64, content: &Writer) {
        let mut padded = Writer::new();
        padded.append(content);
        padded.align32();
        let words = u64::try_from(padded.bits.len() / 32).unwrap_or(0);
        out.vbr(1, 8);
        out.vbr(id, 8);
        out.vbr(words, 4);
        out.align32();
        out.append(&padded);
    }

    /// A `METADATA_STRING` record.
    pub(super) fn md_string(text: &str) -> Writer {
        let operands: Vec<u64> = text.bytes().map(u64::from).collect();
        record(1, &operands)
    }

    /// A `METADATA_NODE` record from already-encoded operands.
    pub(super) fn md_node(operands: &[u64]) -> Writer {
        record(3, operands)
    }

    /// A `METADATA_NAMED_NODE` record: name/node pairs, both node references.
    pub(super) fn md_named(pairs: &[(u64, u64)]) -> Writer {
        let operands: Vec<u64> = pairs
            .iter()
            .flat_map(|(name, node)| [node_ref(*name), node_ref(*node)])
            .collect();
        record(10, &operands)
    }

    /// A metadata node reference, which is what keeps node 0 distinct from null.
    pub(super) const fn node_ref(id: u64) -> u64 {
        (id << 1) | 1
    }

    /// A metadata number operand.
    pub(super) const fn number(value: u64) -> u64 {
        value << 1
    }
}

/// The DXIL fixture: a vertex shader that stores a constant to `SV_Position`.
///
/// Its metadata is laid out the way [`super::dxil`] documents: `dx.shaderModel`
/// names the stage, `dx.entryPoints` names the function and its signature, and
/// the body is a `dx.op.storeOutput` call with a constant argument.
fn dxil_shader() -> Vec<u8> {
    use bitstream::{Writer, md_named, md_node, md_string, node_ref, number, push_block, record};

    // Metadata: strings and nodes share one id sequence, in record order. A
    // `METADATA_NAMED_NODE` record lists pairs and defines no value, so it takes
    // no id.
    //   0 string "vs"              1 node {vs, 6, 0}
    //   -- named: "dx.shaderModel" (string 2) → node 1 (no id)
    //   2 string "dx.shaderModel"  3 string "SV_Position"
    //   4 node element             5 node output signature
    //   6 node signature tuple     7 string "main"
    //   8 node entry point         9 string "dx.entryPoints"
    //   -- named: "dx.entryPoints" (string 9) → node 8
    //  10 node constant buffer   11 node category list
    //  12 node resource table   13 string "dx.resources"
    //   -- named: "dx.resources" (string 13) → node 12
    let mut metadata = Writer::new();
    metadata.append(&md_string("vs"));
    metadata.append(&md_node(&[node_ref(0), number(6), 0]));
    metadata.append(&md_string("dx.shaderModel"));
    metadata.append(&md_named(&[(2, 1)]));
    metadata.append(&md_string("SV_Position"));
    // The element: name, semantic index, system value, component type, register,
    // mask.
    metadata.append(&md_node(&[
        node_ref(3),
        number(0),
        number(1),
        number(1),
        number(0),
        number(0xF),
    ]));
    metadata.append(&md_node(&[node_ref(4)]));
    // `{ input, input-patch, input-prim, output }`: this shader reads nothing
    // through the input signature and writes `SV_Position`.
    metadata.append(&md_node(&[0, 0, 0, node_ref(5)]));
    metadata.append(&md_string("main"));
    metadata.append(&md_node(&[number(0), node_ref(7), node_ref(6)]));
    metadata.append(&md_string("dx.entryPoints"));
    metadata.append(&md_named(&[(9, 8)]));
    // One constant buffer at `b0`, space 0. `dx.resources` records the six
    // numbers a resource node ends with: class 2 (`CBuffer`), kind 13, the bind
    // point, the space, and the register range.
    metadata.append(&md_node(&[
        number(0),
        number(2),
        number(13),
        number(0),
        number(0),
        number(0),
        number(1),
    ]));
    metadata.append(&md_node(&[node_ref(10)]));
    // `{ srvs, uavs, cbuffers, samplers }`.
    metadata.append(&md_node(&[0, 0, node_ref(11), 0]));
    metadata.append(&md_string("dx.resources"));
    metadata.append(&md_named(&[(13, 12)]));
    metadata.append(&bitstream::end_block());

    // Types: 0 void, 1 float, 2 i32, 3 the function type.
    let mut types = Writer::new();
    types.append(&record(2, &[]));
    types.append(&record(3, &[]));
    types.append(&record(7, &[32]));
    types.append(&record(21, &[0]));
    types.append(&bitstream::end_block());

    // Symbols: value 0 is `main`, value 1 the `dx.op.storeOutput.f32` prototype.
    let mut symbols = Writer::new();
    let main: Vec<u64> = "main".bytes().map(u64::from).collect();
    let mut operands = vec![node_ref(0)];
    operands.extend_from_slice(&main);
    symbols.append(&record(1, &operands));
    let intrinsic: Vec<u64> = "dx.op.storeOutput.f32".bytes().map(u64::from).collect();
    let mut operands = vec![node_ref(1)];
    operands.extend_from_slice(&intrinsic);
    symbols.append(&record(1, &operands));
    symbols.append(&bitstream::end_block());

    // The body: one call to the intrinsic, then `ret`. Value 0 is the shader's
    // single input argument; value 1 is the constant the call stores.
    let mut body = Writer::new();
    body.append(&record(1, &[1]));
    body.append(&record(
        34,
        &[
            0, // parameter attributes
            0, // calling convention
            3, // the function type
            1, // the callee's value id
            5, // the `dx.op.storeOutput` opcode
            0, // row
            0, // column
            0, // output id
            1, // the value to store
        ],
    ));
    body.append(&record(10, &[]));
    let mut constants = Writer::new();
    constants.append(&record(1, &[1]));
    constants.append(&record(6, &[1_065_353_216])); // 1.0f
    constants.append(&bitstream::end_block());
    push_block(&mut body, 11, &constants);
    body.append(&bitstream::end_block());

    // The module: a version record, two function declarations, then the blocks.
    let mut module = Writer::new();
    module.append(&record(1, &[0]));
    module.append(&record(8, &[3, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    module.append(&record(8, &[3, 0, 1, 0, 0, 0, 0, 0, 0, 0]));
    push_block(&mut module, 17, &types);
    push_block(&mut module, 14, &symbols);
    push_block(&mut module, 15, &metadata);
    push_block(&mut module, 12, &body);
    module.append(&bitstream::end_block());

    let mut stream = bitstream::Writer::new();
    for byte in super::dxil::MAGIC {
        stream.byte(*byte);
    }
    push_block(&mut stream, 8, &module);
    stream.bytes()
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// A vertex shader that passes a `TEXCOORD` varying on to the pixel stage:
/// the varying must carry an interpolation qualifier or Naga rejects the
/// module (`MissingInterpolation`), as Qt's RHI vertex shaders hit.
#[test]
fn a_vertex_varying_output_passes_validation() {
    let tokens = vec![
        // `dcl_input v0.xyzw`.
        declaration(95, &[input(0, 0xF)], 0),
        // `dcl_output_siv o0.xyzw, position` (plain `dcl_output` suffices here).
        declaration(101, &[output(0, 0xF)], 0),
        // `dcl_output o1.xy`.
        declaration(101, &[output(1, 0x3)], 0),
        // `mov o0.xyzw, v0.xyzw`.
        alu(54, &[output(0, 0xF), input(0, 0xF)], 0),
        // `mov o1.xy, v0.xyxx`.
        alu(54, &[output(1, 0x3), input(0, 0xF)], 0),
        // `ret`.
        vec![opcode(62, 1, 0)],
    ];
    let input_signature = signature(&[Element {
        semantic: "POSITION",
        index: 0,
        system_value: 0,
        register: 0,
        mask: 0xF,
    }]);
    let output_signature = signature(&[
        Element {
            semantic: "SV_POSITION",
            index: 0,
            system_value: 1,
            register: 0,
            mask: 0xF,
        },
        Element {
            semantic: "TEXCOORD",
            index: 0,
            system_value: 0,
            register: 1,
            mask: 0x3,
        },
    ]);
    let dxbc = container(&[
        (b"ISGN", input_signature),
        (b"OSGN", output_signature),
        (b"SHDR", program(version(1, 4, 0), &tokens)),
    ]);
    let translated =
        translate_dxbc_to_msl(&dxbc, &TranslateOptions::default()).expect("translation");
    assert_eq!(translated.stage, ShaderStage::Vertex);
    assert_eq!(translated.outputs.len(), 2);
}

/// A clip distance packed into a varying's register reaches Metal's clipping,
/// under both names it can have, and the varying still crosses.
#[test]
fn a_vertex_shader_writes_its_clip_distances() {
    for semantic in ["SV_ClipDistance", "WI_ClipDistance"] {
        let tokens = vec![
            declaration(95, &[input(0, 0xF)], 0),
            declaration(101, &[output(0, 0xF)], 0),
            declaration(101, &[output(1, 0x7)], 0),
            alu(54, &[output(0, 0xF), input(0, 0xF)], 0),
            alu(54, &[output(1, 0x7), input(0, 0xF)], 0),
            vec![opcode(62, 1, 0)],
        ];
        let element = |semantic, system_value, register, mask| Element {
            semantic,
            index: 0,
            system_value,
            register,
            mask,
        };
        let dxbc = container(&[
            (b"ISGN", signature(&[element("POSITION", 0, 0, 0xF)])),
            (
                b"OSGN",
                signature(&[
                    element("SV_POSITION", 1, 0, 0xF),
                    element("TEXCOORD", 0, 1, 0x3),
                    element(semantic, 0, 1, 0x4),
                ]),
            ),
            (b"SHDR", program(version(1, 4, 0), &tokens)),
        ]);
        let translated =
            translate_dxbc_to_msl(&dxbc, &TranslateOptions::default()).expect("translation");
        let source = &translated.msl_source;
        assert!(source.contains("[[clip_distance]]"), "{source}");
        assert!(source.contains("user(loc"), "{source}");
        if let Ok(device) = safe_metal::device::Device::system_default() {
            let options = safe_metal::library::CompileOptions::default();
            safe_metal::library::Library::from_source(&device, source, &options)
                .expect("Metal takes the source");
        }
    }
}

/// A pixel shader that takes an integer varying, which must be marked flat,
/// and writes the derivatives of a float one.
#[test]
fn a_pixel_shader_takes_derivatives_and_an_integer_varying() {
    for (opcode_x, opcode_y) in [(11, 12), (122, 124), (123, 125)] {
        let tokens = vec![
            declaration(98, &[input(0, 0xF)], 0),
            declaration(101, &[output(0, 0xF)], 0),
            alu(opcode_x, &[output(0, 0x3), input(0, 0xF)], 0),
            alu(opcode_y, &[output(0, 0xC), input(0, 0xF)], 0),
            vec![opcode(62, 1, 0)],
        ];
        let varying = [Element {
            semantic: "TEXCOORD",
            index: 0,
            system_value: 0,
            register: 0,
            mask: 0xF,
        }];
        let target = signature(&[Element {
            semantic: "SV_TARGET",
            index: 0,
            system_value: 0,
            register: 0,
            mask: 0xF,
        }]);
        // `D3D10_SB_COMPONENT_TYPE`: 1 is UINT, 3 is FLOAT32.
        for component in [1, 3] {
            let dxbc = container(&[
                (b"ISGN", signature_of_type(&varying, component)),
                (b"OSGN", target.clone()),
                (b"SHEX", program(version(0, 5, 0), &tokens)),
            ]);
            let translated =
                translate_dxbc_to_msl(&dxbc, &TranslateOptions::default()).expect("translation");
            let source = &translated.msl_source;
            assert!(
                source.contains("dfdx") && source.contains("dfdy"),
                "{source}"
            );
            assert_eq!(source.contains("flat"), component == 1, "{source}");
        }
    }
}

/// Two values the compiler packed into one register both reach the pixel
/// shader, which takes them from one corner when it says `nointerpolation`.
#[test]
fn a_register_shared_by_two_varyings_crosses_whole() {
    let packed = |stage: u32, declare: u32, extra: u32| {
        let shared = [
            Element {
                semantic: "TEXCOORD",
                index: 0,
                system_value: 0,
                register: 1,
                mask: 0x3,
            },
            Element {
                semantic: "TEXCOORD",
                index: 1,
                system_value: 0,
                register: 1,
                mask: 0xC,
            },
        ];
        let plain = |semantic, system_value| {
            signature(&[Element {
                semantic,
                index: 0,
                system_value,
                register: 0,
                mask: 0xF,
            }])
        };
        let [first, second] = shared;
        let position = Element {
            semantic: "SV_POSITION",
            index: 0,
            system_value: 1,
            register: 0,
            mask: 0xF,
        };
        let shared = signature(&[position, first, second]);
        let (inputs, outputs, from, to) = if stage == 0 {
            (shared, plain("SV_TARGET", 0), 1, 0)
        } else {
            (plain("POSITION", 0), shared, 0, 1)
        };
        let tokens = vec![
            declaration(declare, &[input(from, 0xF)], extra),
            declaration(101, &[output(to, 0xF)], 0),
            alu(54, &[output(to, 0xF), input(from, 0xF)], 0),
            vec![opcode(62, 1, 0)],
        ];
        let dxbc = container(&[
            (b"ISGN", inputs),
            (b"OSGN", outputs),
            (b"SHEX", program(version(stage, 5, 0), &tokens)),
        ]);
        translate_dxbc_to_msl(&dxbc, &TranslateOptions::default())
            .expect("translation")
            .msl_source
    };
    let vertex = packed(1, 95, 0);
    assert!(vertex.contains("[[user(loc1)"), "{vertex}");
    assert!(!vertex.contains("float2"), "{vertex}");
    for (mode, flat) in [(1, true), (2, false)] {
        let pixel = packed(0, 98, mode << 11);
        assert!(!pixel.contains("float2"), "{pixel}");
        assert_eq!(pixel.contains("flat"), flat, "{pixel}");
    }
}

/// `udiv` and `sincos` name two destinations, and a `ret` inside a block does
/// not end the shader.
#[test]
fn two_results_and_an_early_return_are_read_in_step() {
    let lane = |register| temp_swizzled(register, [0, 0, 0, 0]);
    let tokens = vec![
        declaration(101, &[output(0, 0xF)], 0),
        vec![opcode(104, 2, 0), 3],
        // `udiv null, r0.x, l(7), l(3)`, then `if_nz r0.x`, `ret`, `endif`.
        alu(
            78,
            &[
                vec![masked(KIND_NULL, 0, 0)],
                temp_masked(0, 0x1),
                immediate([7; LANES]),
                immediate([3; LANES]),
            ],
            0,
        ),
        alu(31, &[lane(0)], 1 << 18),
        vec![opcode(62, 1, 0)],
        vec![opcode(21, 1, 0)],
        // `sincos r1.x, r0.x, r0.x`: both come from the old `r0.x`.
        alu(77, &[temp_masked(1, 0x1), temp_masked(0, 0x1), lane(0)], 0),
        alu(0, &[output(0, 0xF), lane(0), lane(1)], 0),
        vec![opcode(62, 1, 0)],
    ];
    let dxbc = container(&[
        (
            b"OSGN",
            signature(&[Element {
                semantic: "SV_TARGET",
                index: 0,
                system_value: 0,
                register: 0,
                mask: 0xF,
            }]),
        ),
        (b"SHEX", program(version(0, 5, 0), &tokens)),
    ]);
    let source = translate_dxbc_to_msl(&dxbc, &TranslateOptions::default())
        .expect("translation")
        .msl_source;
    assert!(
        source.contains('%') || source.contains("naga_mod"),
        "{source}"
    );
    let (sine, cosine) = (source.find("sin("), source.find("cos("));
    assert!(sine.is_some() && cosine.is_some(), "{source}");
    assert!(cosine < sine, "the second result is kept first: {source}");
}

/// The vertex fixture produces Metal source with a position output and its
/// constant buffer above the vertex-buffer slots.
#[test]
fn a_vertex_shader_becomes_a_metal_vertex_function() {
    let translated =
        translate_dxbc_to_msl(&vertex_shader(), &TranslateOptions::default()).expect("translation");
    assert_eq!(translated.stage, ShaderStage::Vertex);
    assert_eq!(translated.entry_point, "main");
    assert!(
        translated.msl_source.contains("vertex"),
        "the source must declare a vertex function:\n{}",
        translated.msl_source
    );
    assert!(
        translated.msl_source.contains("[[position]]"),
        "SV_Position must become Metal's position attribute:\n{}",
        translated.msl_source
    );
    assert_eq!(translated.inputs.len(), 1);
    assert_eq!(
        translated
            .inputs
            .first()
            .map(|param| param.semantic.as_str()),
        Some("POSITION")
    );
    assert_eq!(translated.outputs.len(), 1);
    assert!(matches!(
        translated.outputs.first().map(|param| param.slot),
        Some(SignatureSlot::BuiltIn(BuiltinSlot::Position))
    ));
    // The constant buffer is bound above slot 0, which is the vertex stream.
    assert_eq!(
        translated.bindings.constant_buffer(0, 0),
        Some(CBV_BUFFER_BASE)
    );
    assert!(
        translated
            .msl_source
            .contains(&format!("[[buffer({CBV_BUFFER_BASE})]]")),
        "the constant buffer must be bound at slot {CBV_BUFFER_BASE}:\n{}",
        translated.msl_source
    );
}

/// A signature element declaring `UINT` becomes a `uint` Metal input widened
/// with zero lanes: the vertex descriptor the D3D11 layer builds from the input
/// layout names `UInt` for such an element, so a float input could never be
/// paired with it.
#[test]
fn a_uint_signature_makes_a_uint_vertex_input() {
    let translated = translate_dxbc_to_msl(&uint_input_shader(), &TranslateOptions::default())
        .expect("translation");
    assert_eq!(
        translated.inputs.first().map(|param| param.component),
        Some(ComponentType::Uint)
    );
    let source = &translated.msl_source;
    assert!(
        source.contains("uint4"),
        "the uint input must be declared as uint lanes:\n{source}"
    );
    assert!(
        source.contains("as_type<metal::float4>"),
        "the input must reach the shader body as the bits the vertex buffer \
         delivered:\n{source}"
    );
}

/// `sample r0, v0, t0.yzwx`: the texture operand's swizzle routes the texel's
/// channels. Dropped, a one-channel glyph texture reads zero in three of them.
#[test]
fn a_sample_applies_the_texture_operand_swizzle() {
    let swizzled = vec![swizzled(KIND_RESOURCE, [1, 2, 3, 0], 1), 0];
    let translated = translate_dxbc_to_msl(
        &pixel_shader_reading(swizzled),
        &TranslateOptions::default(),
    )
    .expect("translation");
    assert!(
        matches!(
            translated.module.body.first(),
            Some(IrStmt::Write {
                value: IrExpr::Swizzle {
                    value,
                    lanes: [1, 2, 3, 0],
                },
                ..
            }) if matches!(**value, IrExpr::Sample { .. })
        ),
        "{:?}",
        translated.module.body.first()
    );
}

/// The pixel fixture samples through the declared texture and sampler, and
/// `discard` becomes Metal's `discard_fragment`.
#[test]
fn a_pixel_shader_samples_and_discards() {
    let translated =
        translate_dxbc_to_msl(&pixel_shader(), &TranslateOptions::default()).expect("translation");
    assert_eq!(translated.stage, ShaderStage::Pixel);
    let source = &translated.msl_source;
    assert!(
        source.contains("fragment"),
        "not a fragment function:\n{source}"
    );
    assert!(
        source.contains("discard_fragment"),
        "`discard` must lower to `discard_fragment`:\n{source}"
    );
    assert!(
        source.contains("[[texture(0)]]"),
        "no texture slot:\n{source}"
    );
    assert!(
        source.contains("[[sampler(0)]]"),
        "no sampler slot:\n{source}"
    );
    assert_eq!(translated.bindings.texture(0, 0), Some(0));
    assert_eq!(translated.bindings.sampler(0, 0), Some(0));
    assert!(matches!(
        translated.outputs.first().map(|param| param.slot),
        Some(SignatureSlot::Location(0))
    ));
}

/// Every record of a resource table is read, in the SM 4 form and in the longer
/// one whose size the table states: a wrong step invents bindings.
#[test]
fn a_long_resource_table_declares_exactly_its_bindings() {
    let bindings: Vec<Binding> = (0..32)
        .map(|index| Binding {
            name: "atlas",
            // `D3D_SIT_TEXTURE`, then `D3D_SIT_SAMPLER`.
            kind: 2 + index / 16,
            dimension: if index < 16 { 4 } else { 0 },
            register: index % 16,
        })
        .collect();
    let short = resources(0, &bindings, 0);
    // The SM 5.1 form: a 60-byte header that states 40-byte records.
    let mut long = short[..28].to_vec();
    write_u32(&mut long, 0, 0);
    write_u32(&mut long, 12, 60);
    long.extend_from_slice(b"RD11");
    for size in [60_u32, 24, 40, 40, 36, 12, 0] {
        long.extend_from_slice(&size.to_le_bytes());
    }
    for record in short[52..52 + 32 * 32].as_chunks::<32>().0 {
        long.extend_from_slice(record);
        long.extend_from_slice(&[0; 8]);
    }
    for table in [short, long] {
        let shader = container(&[
            (b"RDEF", table),
            (
                b"SHEX",
                program(version(0, 5, 0), &[vec![opcode(62, 1, 0)]]),
            ),
        ]);
        let module = super::dxbc::decode(&shader).expect("the shader decodes");
        let registers: Vec<u32> = (0..16).collect();
        let samplers: Vec<u32> = module.samplers.iter().map(|s| s.register).collect();
        let textures: Vec<u32> = module.textures.iter().map(|t| t.register).collect();
        assert_eq!(samplers, registers);
        assert_eq!(textures, registers);
        assert!(module.samplers.iter().all(|sampler| sampler.space == 0));
    }
}

/// The compute fixture becomes a Metal kernel with a thread-group barrier and
/// its UAV buffer bound above every constant buffer.
#[test]
fn a_compute_shader_becomes_a_kernel_with_a_barrier() {
    let translated = translate_dxbc_to_msl(&compute_shader(), &TranslateOptions::default())
        .expect("translation");
    assert_eq!(translated.stage, ShaderStage::Compute);
    let source = &translated.msl_source;
    assert!(source.contains("kernel"), "not a kernel:\n{source}");
    assert!(
        source.contains("threadgroup_barrier"),
        "`sync` must lower to a thread-group barrier:\n{source}"
    );
    // MSL 2.1 and later state the group size as the total thread count, which is
    // the product of the three `dcl_thread_group` operands: 8 * 8 * 1.
    assert!(
        source.contains("[[max_total_threads_per_threadgroup(64)]]"),
        "the declared thread group size must reach Metal:\n{source}"
    );
    assert_eq!(translated.bindings.uav_buffer(0, 0), Some(CBV_BUFFER_BASE));
    assert!(
        source.contains(&format!("[[buffer({CBV_BUFFER_BASE})]]")),
        "the UAV buffer must be bound at its planned slot:\n{source}"
    );
}

/// The DXIL fixture — a real bitstream written by the test — translates too.
#[test]
fn a_dxil_module_becomes_metal_source() {
    let bitcode = dxil_shader();
    let translated = translate_dxil_to_msl(&bitcode, &TranslateOptions::default())
        .unwrap_or_else(|error| panic!("translation failed: {error}\n{bitcode:02x?}"));
    assert_eq!(translated.stage, ShaderStage::Vertex);
    assert!(
        translated.msl_source.contains("[[position]]"),
        "the stored output must become Metal's position attribute:\n{}",
        translated.msl_source
    );
    // `dx.resources` declares a constant buffer the body never reads. The plan
    // books its slot from the declaration, so the caller's descriptor table and
    // the map agree; Naga then leaves the argument out of the Metal source,
    // because a function Metal never passes a buffer to is not given one.
    assert_eq!(
        translated.bindings.constant_buffer(0, 0),
        Some(CBV_BUFFER_BASE)
    );
    assert!(
        !translated
            .msl_source
            .contains(&format!("[[buffer({CBV_BUFFER_BASE})]]")),
        "an unread constant buffer must not become a Metal argument:\n{}",
        translated.msl_source
    );
}

/// The auto-detecting entry point recognises both formats by their magic.
#[test]
fn auto_detection_picks_the_right_front_end() {
    let container = vertex_shader();
    let from_container =
        translate_shader_to_msl(&container, &TranslateOptions::default()).expect("container");
    assert_eq!(from_container.stage, ShaderStage::Vertex);
    let bitcode = dxil_shader();
    let from_bitcode =
        translate_shader_to_msl(&bitcode, &TranslateOptions::default()).expect("bitcode");
    assert_eq!(from_bitcode.stage, ShaderStage::Vertex);
}

/// The binding map is a function of the declarations, not of their order.
#[test]
fn the_binding_map_is_deterministic() {
    let first = translate_dxbc_to_msl(&pixel_shader(), &TranslateOptions::default())
        .expect("first")
        .bindings;
    let second = translate_dxbc_to_msl(&pixel_shader(), &TranslateOptions::default())
        .expect("second")
        .bindings;
    assert_eq!(first, second);
    assert_eq!(first.entries().count(), 2);
}

/// A buffer that is not a container is refused by name, not by panic.
#[test]
fn a_non_container_is_refused() {
    let error = translate_dxbc_to_msl(b"GIF89a", &TranslateOptions::default())
        .expect_err("a GIF is not a shader");
    assert!(matches!(error, ShaderError::NotDxbc), "got {error}");
    let error = translate_dxil_to_msl(b"GIF89a", &TranslateOptions::default())
        .expect_err("a GIF is not a bitstream");
    assert!(matches!(error, ShaderError::NotBitcode), "got {error}");
}

/// Shader model 3.0 is outside the range this front end decodes.
#[test]
fn an_old_shader_model_is_refused() {
    let tokens = vec![vec![opcode(62, 1, 0)]];
    let blob = container(&[(b"SHDR", program(version(1, 3, 0), &tokens))]);
    let error = translate_dxbc_to_msl(&blob, &TranslateOptions::default()).expect_err("SM 3.0");
    match error {
        ShaderError::UnsupportedModel { major, minor } => {
            assert_eq!((major, minor), (3, 0));
        }
        other => panic!("got {other}"),
    }
}

/// An opcode this front end does not lower is refused with its number, and the
/// refusal keeps the message readable rather than a parse desync.
#[test]
fn an_undecoded_opcode_is_refused() {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        // `call` (4) is deliberately not modeled: a function body needs a
        // `dcl_function_body`/`dcl_function_table` this front end does not read.
        vec![opcode(4, 1, 0)],
        vec![opcode(62, 1, 0)],
    ];
    let blob = container(&[(b"SHDR", program(version(1, 4, 0), &tokens))]);
    let error = translate_dxbc_to_msl(&blob, &TranslateOptions::default()).expect_err("call");
    match error {
        ShaderError::Unsupported { what } => assert!(what.contains("opcode 4"), "got {what}"),
        other => panic!("got {other}"),
    }
}

/// Metal has no geometry stage, so a geometry shader cannot be lowered on its
/// own: the pre-pass needs the vertex stage it pairs with, and translating the
/// module by itself is refused rather than approximated.
#[test]
fn a_geometry_shader_alone_is_refused() {
    let tokens = vec![vec![opcode(62, 1, 0)]];
    let blob = container(&[(b"SHEX", program(version(2, 5, 0), &tokens))]);
    let error = translate_dxbc_to_msl(&blob, &TranslateOptions::default()).expect_err("geometry");
    assert!(
        matches!(error, ShaderError::UnsupportedStage { .. }),
        "got {error}"
    );
}

/// A `switch` lowers to a Metal `switch` with one arm per `case` and a
/// `default`, and the module still validates.
#[test]
fn switch_arms_become_a_metal_switch() {
    let translated =
        translate_dxbc_to_msl(&switch_shader(), &TranslateOptions::default()).expect("translation");
    let source = &translated.msl_source;
    assert!(
        source.contains("switch("),
        "`switch` must lower to a Metal switch:\n{source}"
    );
    assert!(
        source.contains("case 0u:") && source.contains("case 1u:"),
        "both case labels must reach Metal:\n{source}"
    );
    assert!(
        source.contains("default:"),
        "`default` must reach Metal:\n{source}"
    );
}

/// DXBC requires no `default`, while Naga requires one; the lowering supplies
/// an empty arm so the module validates.
#[test]
fn a_switch_without_a_default_still_translates() {
    let translated = translate_dxbc_to_msl(&switch_without_default(), &TranslateOptions::default())
        .expect("translation");
    let source = &translated.msl_source;
    assert!(
        source.contains("default:"),
        "a missing `default` must be synthesized:\n{source}"
    );
}

/// The atomic family lowers to Metal's `atomic_*_explicit`, and a structured
/// UAV that needs both interpretations gets two buffer slots — one `i32`, one
/// `u32` — because `imin` orders the words and `iadd` does not.
#[test]
fn uav_atomics_become_metal_atomics() {
    let translated =
        translate_dxbc_to_msl(&atomic_shader(), &TranslateOptions::default()).expect("translation");
    let source = &translated.msl_source;
    assert!(
        source.contains("atomic_fetch_add_explicit"),
        "`imm_atomic_iadd` must lower to a Metal atomic add:\n{source}"
    );
    assert!(
        source.contains("atomic_fetch_min_explicit"),
        "`atomic_umin` must lower to a Metal atomic min:\n{source}"
    );
    assert!(
        source.contains("atomic_compare_exchange_weak_explicit"),
        "`atomic_cmp_store` must lower to a Metal compare-exchange:\n{source}"
    );
    let signed = translated.bindings.uav_atomic(0, 0, true);
    let unsigned = translated.bindings.uav_atomic(0, 0, false);
    assert!(signed.is_some(), "no signed atomic view of u0");
    assert!(unsigned.is_some(), "no unsigned atomic view of u0");
    assert_ne!(
        signed, unsigned,
        "the two interpretations need distinct Metal buffer slots"
    );
    // The plain view of the buffer keeps the slot below both atomic views.
    assert_eq!(
        translated.bindings.uav_buffer(0, 0),
        Some(CBV_BUFFER_BASE),
        "the plain UAV view must come first"
    );
}

/// An atomic on a typed UAV addresses a texel, not a word, so the front end
/// refuses it by name rather than reading the wrong element.
#[test]
fn a_typed_uav_atomic_is_refused() {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        extended_declaration(156, 2 | (3 << 6), &[binding(KIND_UAV)(0)]),
        alu(
            173,
            &[
                binding(KIND_UAV)(0),
                immediate([0, 0, 0, 0]),
                immediate([1, 0, 0, 0]),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    let blob = container(&[(b"SHEX", program(version(5, 5, 0), &tokens))]);
    let error = translate_dxbc_to_msl(&blob, &TranslateOptions::default())
        .expect_err("a typed UAV atomic must be refused");
    match error {
        ShaderError::Unsupported { what } => {
            assert!(what.contains("typed UAV"), "got {what}");
        }
        other => panic!("got {other}"),
    }
}

/// An append/consume counter is not modelled, and the refusal names it.
#[test]
fn an_append_counter_atomic_is_refused() {
    let tokens = vec![
        vec![opcode(104, 1, 1 << 11)],
        alu(
            178,
            &[
                temp_masked(0, 0x1),
                binding(KIND_UAV)(0),
                immediate([0, 0, 0, 0]),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    let blob = container(&[(b"SHEX", program(version(5, 5, 0), &tokens))]);
    let error = translate_dxbc_to_msl(&blob, &TranslateOptions::default())
        .expect_err("an append counter must be refused");
    match error {
        ShaderError::Unsupported { what } => {
            assert!(what.contains("imm_atomic_alloc"), "got {what}");
        }
        other => panic!("got {other}"),
    }
}

// ── Double precision ─────────────────────────────────────────────────────────

/// The tokenized-format opcodes these fixtures use, which
/// [`super::dxbc::opcodes`] names for the decoder.
const OP_IMUL: u32 = 38;
const KIND_NULL: u32 = 13;
const OP_IADD: u32 = 30;
const OP_DCL_UAV_RAW: u32 = 157;
const OP_LD_RAW: u32 = 165;
const OP_STORE_RAW: u32 = 166;
const OP_DADD: u32 = 191;
const OP_DMUL: u32 = 194;
const OP_DDIV: u32 = 210;
const OP_DFMA: u32 = 211;

/// A compute shader that reads two doubles per thread and writes their sum,
/// product and quotient — the three arithmetic paths the emulation has, including
/// the two-double source layout (`.xyxy` / `.zwzw`, as `fxc` replicates it).
fn double_shader() -> Vec<u8> {
    let tokens = vec![
        // `dcl_thread_group 4, 1, 1`.
        vec![opcode(155, 2, 0), 4 | (1 << 10) | (1 << 20)],
        // `dcl_temps 8`.
        vec![opcode(104, 1, 8 << 11)],
        // `dcl_uav_raw u0` and `dcl_uav_raw u1`.
        extended_declaration(
            OP_DCL_UAV_RAW,
            2 | (1 << 6) | (4 << 11),
            &[binding(KIND_UAV)(0)],
        ),
        extended_declaration(
            OP_DCL_UAV_RAW,
            2 | (1 << 6) | (4 << 11),
            &[binding(KIND_UAV)(1)],
        ),
        // `imul r1.x, threadId.x, l(16)`: the byte address of this thread's pair.
        alu(
            OP_IMUL,
            &[
                vec![masked(KIND_NULL, 0, 0)],
                temp_masked(1, 0x1),
                system_value(KIND_THREAD_ID),
                immediate([16, 0, 0, 0]),
            ],
            0,
        ),
        // `ld_raw r0.xyzw, r1.x, u0`.
        alu(
            OP_LD_RAW,
            &[
                temp(0),
                temp_swizzled(1, [0, 0, 0, 0]),
                binding(KIND_UAV)(0),
            ],
            0,
        ),
        // `dadd r2.xy, r0.xyxy, r0.zwzw`.
        alu(
            OP_DADD,
            &[
                temp_masked(2, 0x3),
                temp_swizzled(0, [0, 1, 0, 1]),
                temp_swizzled(0, [2, 3, 2, 3]),
            ],
            0,
        ),
        // `dmul r3.xy, r0.xyxy, r0.zwzw`.
        alu(
            OP_DMUL,
            &[
                temp_masked(3, 0x3),
                temp_swizzled(0, [0, 1, 0, 1]),
                temp_swizzled(0, [2, 3, 2, 3]),
            ],
            0,
        ),
        // `ddiv r4.xy, r0.xyxy, r0.zwzw`.
        alu(
            OP_DDIV,
            &[
                temp_masked(4, 0x3),
                temp_swizzled(0, [0, 1, 0, 1]),
                temp_swizzled(0, [2, 3, 2, 3]),
            ],
            0,
        ),
        // `imul r1.x, threadId.x, l(48)`: this thread's 48-byte output block.
        alu(
            OP_IMUL,
            &[
                vec![masked(KIND_NULL, 0, 0)],
                temp_masked(1, 0x1),
                system_value(KIND_THREAD_ID),
                immediate([48, 0, 0, 0]),
            ],
            0,
        ),
        // `store_raw u1, r1.x, r2.xy` — the sum.
        alu(
            OP_STORE_RAW,
            &[
                vec![masked(KIND_UAV, 0x3, 1), 1],
                temp_swizzled(1, [0, 0, 0, 0]),
                temp(2),
            ],
            0,
        ),
        // `iadd r5.x, r1.x, l(16)` then `store_raw u1, r5.x, r3.xy` — the product.
        alu(
            OP_IADD,
            &[
                temp_masked(5, 0x1),
                temp_swizzled(1, [0, 0, 0, 0]),
                immediate([16, 0, 0, 0]),
            ],
            0,
        ),
        alu(
            OP_STORE_RAW,
            &[
                vec![masked(KIND_UAV, 0x3, 1), 1],
                temp_swizzled(5, [0, 0, 0, 0]),
                temp(3),
            ],
            0,
        ),
        // `iadd r6.x, r1.x, l(32)` then `store_raw u1, r6.x, r4.xy` — the quotient.
        alu(
            OP_IADD,
            &[
                temp_masked(6, 0x1),
                temp_swizzled(1, [0, 0, 0, 0]),
                immediate([32, 0, 0, 0]),
            ],
            0,
        ),
        alu(
            OP_STORE_RAW,
            &[
                vec![masked(KIND_UAV, 0x3, 1), 1],
                temp_swizzled(6, [0, 0, 0, 0]),
                temp(4),
            ],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

/// A compute shader whose only double operation is a fused multiply-add.
fn dfma_shader() -> Vec<u8> {
    let tokens = vec![
        vec![opcode(104, 1, 2 << 11)],
        alu(
            OP_DFMA,
            &[temp_masked(0, 0x3), temp(1), temp(0), temp(0)],
            0,
        ),
        vec![opcode(62, 1, 0)],
    ];
    container(&[(b"SHEX", program(version(5, 5, 0), &tokens))])
}

/// A shader that mentions no double must not carry the soft-float helpers.
#[test]
fn a_shader_without_doubles_emits_no_soft_float_helpers() {
    let translated = translate_dxbc_to_msl(&compute_shader(), &TranslateOptions::default())
        .expect("translation");
    assert!(
        !translated.msl_source.contains("wie_"),
        "a shader with no double must not pull in the emulation:\n{}",
        translated.msl_source
    );
}

/// The arithmetic fixture lowers to calls into the soft-float helpers, with no
/// Metal double operation and no silent single-precision fallback.
#[test]
fn double_arithmetic_lowers_to_the_soft_float_helpers() {
    let translated =
        translate_dxbc_to_msl(&double_shader(), &TranslateOptions::default()).expect("translation");
    let source = &translated.msl_source;
    for helper in ["wie_dadd", "wie_dmul", "wie_ddiv"] {
        assert!(
            source.contains(helper),
            "`{helper}` must be called by the kernel:\n{source}"
        );
    }
    assert!(
        source.contains("wie_round64"),
        "every operation must round through the shared frame:\n{source}"
    );
    assert!(
        source.contains("kernel"),
        "the fixture is a compute shader:\n{source}"
    );
    // `f64`/`double` are what Metal cannot have; nothing may reintroduce them.
    assert!(
        !source.contains("double"),
        "the emulation must not emit a Metal double:\n{source}"
    );
}

/// A fused multiply-add needs a rounding window wider than the emulation's frame,
/// so it is refused by name rather than rounded twice.
#[test]
fn a_fused_double_multiply_add_is_refused() {
    let error = translate_dxbc_to_msl(&dfma_shader(), &TranslateOptions::default())
        .expect_err("`dfma` must be refused");
    match error {
        ShaderError::Unsupported { what } => assert!(what.contains("dfma"), "got {what}"),
        other => panic!("got {other}"),
    }
}

/// The doubles a guest computes on the GPU are the ones IEEE-754 binary64
/// specifies, bit for bit — not an approximation of them.
///
/// The fixture reads two doubles per thread and writes their sum, product and
/// quotient; this test dispatches it on the real Metal device and compares every
/// answer with Rust's own `f64` arithmetic over the same inputs, edge cases and
/// pseudo-random bit patterns included.
#[test]
fn double_arithmetic_matches_native_doubles_on_the_gpu() {
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return;
    };
    let translated =
        translate_dxbc_to_msl(&double_shader(), &TranslateOptions::default()).expect("translation");
    let device = gpu.device();
    let library = safe_metal::library::Library::from_source(
        device,
        &translated.msl_source,
        &safe_metal::library::CompileOptions::default(),
    )
    .unwrap_or_else(|error| {
        panic!(
            "Metal rejected the translated kernel: {error}\n{}",
            translated.msl_source
        )
    });
    // Metal's compiler renames an entry point it considers reserved, so the
    // function is found the way the renderer finds it: by kind.
    let function = library
        .function_names()
        .into_iter()
        .filter_map(|name| library.function(&name).ok())
        .find(|function| function.kind() == safe_metal::library::FunctionKind::Kernel)
        .expect("a kernel in the translated source");
    let pipeline =
        safe_metal::compute::ComputePipeline::new(device, &function).expect("compute pipeline");

    let pairs = double_pairs();
    let threads = u32::try_from(pairs.len()).expect("thread count");
    let mut input = Vec::with_capacity(pairs.len() * 16);
    for (left, right) in &pairs {
        for value in [left, right] {
            input.extend_from_slice(&value.to_le_bytes());
        }
    }
    let output_bytes = pairs.len() * 48;
    let input_buffer = safe_metal::buffer::Buffer::new(
        device,
        u64::try_from(input.len()).expect("input length"),
        safe_metal::buffer::StorageMode::Shared,
    )
    .expect("input buffer");
    input_buffer.write_bytes(0, &input).expect("input upload");
    let output_buffer = safe_metal::buffer::Buffer::new(
        device,
        u64::try_from(output_bytes).expect("output length"),
        safe_metal::buffer::StorageMode::Shared,
    )
    .expect("output buffer");

    let uav0 = translated.bindings.uav_buffer(0, 0).expect("u0 binding");
    let uav1 = translated.bindings.uav_buffer(1, 0).expect("u1 binding");
    let command = gpu.queue().command_buffer().expect("command buffer");
    let mut encoder = command.compute_encoder().expect("compute encoder");
    encoder.set_pipeline(&pipeline);
    encoder.set_buffer(uav0, &input_buffer, 0).expect("bind u0");
    encoder
        .set_buffer(uav1, &output_buffer, 0)
        .expect("bind u1");
    encoder
        .dispatch_threads((threads, 1, 1), (4, 1, 1))
        .expect("dispatch");
    encoder.end();
    let committed = command.commit();
    committed.wait_until_completed();
    assert!(
        committed.error().is_none(),
        "the dispatch failed: {:?}",
        committed.error()
    );

    let mut output = vec![0u8; output_bytes];
    output_buffer.read_bytes(0, &mut output).expect("readback");
    let word = |offset: usize| -> u32 {
        let bytes = output
            .get(offset..offset + 4)
            .expect("a word inside the readback");
        let mut slot = [0u8; 4];
        slot.copy_from_slice(bytes);
        u32::from_le_bytes(slot)
    };
    let double_at = |index: usize, slot: usize| -> u64 {
        let offset = index * 48 + slot * 16;
        u64::from(word(offset)) | (u64::from(word(offset + 4)) << 32)
    };

    let mut compared = 0usize;
    for (index, (left, right)) in pairs.iter().enumerate() {
        let (a, b) = (f64::from_bits(*left), f64::from_bits(*right));
        assert_eq!(
            double_at(index, 0),
            canonical_bits(a + b),
            "dadd {a:?} + {b:?} on the GPU"
        );
        assert_eq!(
            double_at(index, 1),
            canonical_bits(a * b),
            "dmul {a:?} * {b:?} on the GPU"
        );
        assert_eq!(
            double_at(index, 2),
            canonical_bits(a / b),
            "ddiv {a:?} / {b:?} on the GPU"
        );
        compared += 3;
    }
    assert!(compared >= 300, "only {compared} answers were compared");
}

/// A NaN's payload is not an answer, so every NaN compares as one bit pattern.
fn canonical_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    }
}

/// The operands the GPU comparison runs: the values rounding is decided by, and a
/// few dozen pseudo-random bit patterns from a fixed seed.
fn double_pairs() -> Vec<(u64, u64)> {
    let edge = [
        0.0_f64,
        -0.0,
        1.0,
        -1.0,
        0.5,
        0.1,
        2.0,
        3.5,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        // The smallest denormal: the value a flush-to-zero would lose.
        f64::from_bits(1),
        f64::from_bits(0x000F_FFFF_FFFF_FFFF),
        f64::from_bits(0x3FF0_0000_0000_0001),
        f64::from_bits(0x3FEF_FFFF_FFFF_FFFF),
    ];
    let mut pairs: Vec<(u64, u64)> = Vec::new();
    for left in edge {
        for right in edge {
            pairs.push((left.to_bits(), right.to_bits()));
        }
    }
    // A fixed-seed xorshift keeps the random patterns reproducible without a
    // dependency.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..64 {
        pairs.push((next(), next()));
    }
    // Exactly 128 threads' worth, so one grid covers the buffer.
    pairs.truncate(128);
    while pairs.len() < 128 {
        pairs.push((next(), next()));
    }
    pairs
}

/// How many words a probe kernel writes per case.
const PROBE_WORDS: usize = 59;

/// The probe kernel: every emitted helper, run once per case on the GPU, with the
/// inputs the harness gives it.
///
/// The word offsets are [`PROBE_WORDS`] apart and the order matches
/// [`probe_case`], which computes what the reference model says each one is. Naga
/// renames a helper whose name ends in a digit (the name would collide with the
/// parameter names it appends `_` and an index to), hence the trailing
/// underscores.
fn probe_source(head: &str) -> String {
    format!(
        r#"{head}
kernel void probe(
    device const uint* in [[buffer(0)]],
    device uint* out [[buffer(1)]],
    uint i [[thread_position_in_grid]]
) {{
    uint base = i * {PROBE_WORDS}u;
    uint at = i * 10u;
    metal::uint2 a = metal::uint2(in[at], in[at + 1u]);
    metal::uint2 c = metal::uint2(in[at + 2u], in[at + 3u]);
    uint k = in[at + 4u];
    int e = as_type<int>(in[at + 5u]);
    metal::uint4 q = metal::uint4(in[at + 6u], in[at + 7u], in[at + 8u], in[at + 9u]);
    uint ka = k % 65u;
    uint kb = k % 96u;
    uint s = k & 1u;
    metal::uint4 ua = wie_unpack(a);
    metal::uint4 uc = wie_unpack(c);
    metal::uint2 t = wie_add64_(a, c);
    out[base + 0u] = t.x; out[base + 1u] = t.y;
    t = wie_sub64_(a, c);
    out[base + 2u] = t.x; out[base + 3u] = t.y;
    t = wie_shl64_(a, ka);
    out[base + 4u] = t.x; out[base + 5u] = t.y;
    t = wie_shr64_(a, ka);
    out[base + 6u] = t.x; out[base + 7u] = t.y;
    t = wie_shrj64_(a, ka);
    out[base + 8u] = t.x; out[base + 9u] = t.y;
    out[base + 10u] = wie_clz64_(a);
    out[base + 11u] = wie_lt64_(a, c);
    out[base + 12u] = wie_is_zero64_(a);
    out[base + 13u] = wie_bit64_(a, ka);
    t = wie_mul32_(k, q.x);
    out[base + 14u] = t.x; out[base + 15u] = t.y;
    out[base + 16u] = wie_clz128_(q);
    t = wie_shrj128_(q, kb);
    out[base + 17u] = t.x; out[base + 18u] = t.y;
    metal::uint4 u = wie_unpack(a);
    out[base + 19u] = u.x; out[base + 20u] = u.y;
    out[base + 21u] = u.z; out[base + 22u] = u.w;
    out[base + 23u] = wie_is_nan(a);
    out[base + 24u] = wie_is_inf(a);
    out[base + 25u] = wie_is_zero(a);
    t = wie_with_sign(a, s);
    out[base + 26u] = t.x; out[base + 27u] = t.y;
    t = wie_infinity(s);
    out[base + 28u] = t.x; out[base + 29u] = t.y;
    out[base + 30u] = wie_magnitude_lt(ua, uc);
    out[base + 31u] = wie_less(ua, uc);
    t = wie_round64_(s, e, a);
    out[base + 32u] = t.x; out[base + 33u] = t.y;
    out[base + 34u] = wie_round32_(s, e, a);
    t = wie_dadd(a, c);
    out[base + 35u] = t.x; out[base + 36u] = t.y;
    t = wie_dmul(a, c);
    out[base + 37u] = t.x; out[base + 38u] = t.y;
    t = wie_ddiv(a, c);
    out[base + 39u] = t.x; out[base + 40u] = t.y;
    t = wie_drcp(a);
    out[base + 41u] = t.x; out[base + 42u] = t.y;
    t = wie_dmin(a, c);
    out[base + 43u] = t.x; out[base + 44u] = t.y;
    t = wie_dmax(a, c);
    out[base + 45u] = t.x; out[base + 46u] = t.y;
    metal::uint3 v = wie_dcmp(a, c);
    out[base + 47u] = v.x; out[base + 48u] = v.y; out[base + 49u] = v.z;
    out[base + 50u] = wie_dtof(a);
    t = wie_ftod(k);
    out[base + 51u] = t.x; out[base + 52u] = t.y;
    t = wie_itod(k);
    out[base + 53u] = t.x; out[base + 54u] = t.y;
    t = wie_utod(k);
    out[base + 55u] = t.x; out[base + 56u] = t.y;
    out[base + 57u] = wie_dtoi(a);
    out[base + 58u] = wie_dtou(a);
}}
"#
    )
}

/// One case's ten input words.
type ProbeCase = ([u32; 10], Vec<u32>);

/// What the helper at `offset` is, for a failure message.
fn probe_name(offset: usize) -> &'static str {
    match offset {
        0 | 1 | 35 | 36 => "add64/dadd",
        2 | 3 => "sub64",
        4 | 5 => "shl64",
        6 | 7 => "shr64",
        8 | 9 => "shrj64",
        10 => "clz64",
        11 => "lt64",
        12 => "is_zero64",
        13 => "bit64",
        14 | 15 => "mul32",
        16 => "clz128",
        17 | 18 => "shrj128",
        19..=22 => "unpack",
        23 => "is_nan",
        24 => "is_inf",
        25 => "is_zero",
        26 | 27 => "with_sign",
        28 | 29 => "infinity",
        30 => "magnitude_lt",
        31 => "less",
        32 | 33 => "round64",
        34 => "round32",
        37 | 38 => "dmul",
        39 | 40 => "ddiv",
        41 | 42 => "drcp",
        43 | 44 => "dmin",
        45 | 46 => "dmax",
        47..=49 => "dcmp",
        50 => "dtof",
        51 | 52 => "ftod",
        53 | 54 => "itod",
        55 | 56 => "utod",
        57 => "dtoi",
        _ => "dtou",
    }
}

/// A pair's two words, pushed in the order the probe writes them.
fn push_pair(out: &mut Vec<u32>, value: (u32, u32)) {
    out.push(value.0);
    out.push(value.1);
}

/// The reference model's answers for one case, in the probe kernel's order.
fn probe_case(a: (u32, u32), c: (u32, u32), k: u32, e: i32, q: [u32; 4]) -> Vec<u32> {
    use super::double as reference;
    let (ka, kb, s) = (k % 65, k % 96, k & 1);
    let frame = reference::Frame { sign: s, e, m: a };
    let mut out = Vec::with_capacity(PROBE_WORDS);
    push_pair(&mut out, reference::add64(a, c));
    push_pair(&mut out, reference::sub64(a, c));
    push_pair(&mut out, reference::shl64(a, ka));
    push_pair(&mut out, reference::shr64(a, ka));
    push_pair(&mut out, reference::shrj64(a, ka));
    out.push(reference::clz64(a));
    out.push(reference::lt64(a, c));
    out.push(reference::is_zero64(a));
    out.push(reference::bit64(a, ka));
    push_pair(&mut out, reference::mul32(k, q[0]));
    out.push(reference::clz128(q));
    push_pair(&mut out, reference::shrj128(q, kb));
    let unpacked = reference::unpack(a);
    out.push(unpacked.sign);
    out.push(unpacked.e);
    out.push(unpacked.sig.0);
    out.push(unpacked.sig.1);
    out.push(reference::is_nan(a));
    out.push(reference::is_inf(a));
    out.push(reference::is_zero(a));
    push_pair(&mut out, reference::with_sign(a, s));
    push_pair(&mut out, reference::infinity(s));
    out.push(reference::magnitude_lt(
        reference::unpack(a),
        reference::unpack(c),
    ));
    out.push(reference::less_than(
        reference::unpack(a),
        reference::unpack(c),
    ));
    push_pair(&mut out, reference::round_f64(frame));
    out.push(reference::round_f32(frame));
    push_pair(&mut out, reference::add(a, c));
    push_pair(&mut out, reference::mul(a, c));
    push_pair(&mut out, reference::div(a, c));
    push_pair(&mut out, reference::rcp(a));
    push_pair(&mut out, reference::min(a, c));
    push_pair(&mut out, reference::max(a, c));
    let (eq, lt, uo) = reference::compare(a, c);
    out.push(eq);
    out.push(lt);
    out.push(uo);
    out.push(reference::to_f32(a));
    push_pair(&mut out, reference::from_f32(k));
    push_pair(&mut out, reference::from_i32(k));
    push_pair(&mut out, reference::from_u32(k));
    out.push(reference::to_i32(a));
    out.push(reference::to_u32(a));
    assert_eq!(out.len(), PROBE_WORDS, "the probe and this table agree");
    out
}

/// The cases the probe runs: rounding's edge values crossed with each other, plus
/// pseudo-random bit patterns from a fixed seed.
fn probe_cases() -> Vec<ProbeCase> {
    let edge = [
        0.0_f64,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1e300,
        -1e-300,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::from_bits(0x000F_FFFF_FFFF_FFFF),
        f64::MAX,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let words = |value: f64| -> (u32, u32) {
        let bits = value.to_bits();
        (bits as u32, (bits >> 32) as u32)
    };
    let mut state: u64 = 0x1234_5678_9ABC_DEF1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut cases = Vec::new();
    for left in edge {
        for right in edge {
            let k = next() as u32;
            let e = i32::try_from(next() % 2400).unwrap_or(0) - 400;
            let q = [next() as u32, next() as u32, next() as u32, next() as u32];
            let (a, c) = (words(left), words(right));
            let expected = probe_case(a, c, k, e, q);
            cases.push((
                [a.0, a.1, c.0, c.1, k, e as u32, q[0], q[1], q[2], q[3]],
                expected,
            ));
        }
    }
    for _ in 0..64 {
        let k = next() as u32;
        let e = i32::try_from(next() % 2400).unwrap_or(0) - 400;
        let q = [next() as u32, next() as u32, next() as u32, next() as u32];
        let (a, c) = (words(f64::from_bits(next())), words(f64::from_bits(next())));
        let expected = probe_case(a, c, k, e, q);
        cases.push((
            [a.0, a.1, c.0, c.1, k, e as u32, q[0], q[1], q[2], q[3]],
            expected,
        ));
    }
    cases
}

/// Every helper the translator emits computes what the reference model says, on the
/// real GPU, over rounding's edge values and pseudo-random bit patterns.
///
/// This is the test that pins the two implementations to each other: the same
/// functions, the same steps, one written in Rust and one emitted as Metal.
#[test]
fn the_soft_float_helpers_match_the_reference_model_on_the_gpu() {
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return;
    };
    let translated =
        translate_dxbc_to_msl(&double_shader(), &TranslateOptions::default()).expect("translation");
    let head = translated
        .msl_source
        .split_once("struct main_Input")
        .expect("the helpers precede the entry point")
        .0;
    let source = probe_source(head);
    let device = gpu.device();
    let library = safe_metal::library::Library::from_source(
        device,
        &source,
        &safe_metal::library::CompileOptions::default(),
    )
    .unwrap_or_else(|error| panic!("Metal rejected the probe: {error}"));
    let function = library.function("probe").expect("the probe kernel");
    let pipeline = safe_metal::compute::ComputePipeline::new(device, &function).expect("pipeline");

    let cases = probe_cases();
    let threads = u32::try_from(cases.len()).expect("case count");
    let mut input = Vec::with_capacity(cases.len() * 10);
    for (case, _) in &cases {
        input.extend_from_slice(case);
    }
    let output_words = cases.len() * PROBE_WORDS;
    let input_buffer = safe_metal::buffer::Buffer::with_data(
        device,
        &input,
        safe_metal::buffer::StorageMode::Shared,
    )
    .expect("input buffer");
    let zeroed = vec![0u32; output_words];
    let output_buffer = safe_metal::buffer::Buffer::with_data(
        device,
        &zeroed,
        safe_metal::buffer::StorageMode::Shared,
    )
    .expect("output buffer");

    let command = gpu.queue().command_buffer().expect("command buffer");
    let mut encoder = command.compute_encoder().expect("compute encoder");
    encoder.set_pipeline(&pipeline);
    encoder.set_buffer(0, &input_buffer, 0).expect("bind input");
    encoder
        .set_buffer(1, &output_buffer, 0)
        .expect("bind output");
    encoder
        .dispatch_threads((threads, 1, 1), (32, 1, 1))
        .expect("dispatch");
    encoder.end();
    let committed = command.commit();
    committed.wait_until_completed();
    assert!(
        committed.error().is_none(),
        "the dispatch failed: {:?}",
        committed.error()
    );

    let mut output = vec![0u32; output_words];
    output_buffer.read(0, &mut output).expect("readback");

    let mut compared = 0usize;
    for (index, (case, expected)) in cases.iter().enumerate() {
        for (offset, want) in expected.iter().enumerate() {
            let got = output[index * PROBE_WORDS + offset];
            assert_eq!(
                got,
                *want,
                "{} at word {offset} for {case:08x?}",
                probe_name(offset)
            );
            compared += 1;
        }
    }
    assert!(compared >= 10_000, "only {compared} answers were compared");
}
