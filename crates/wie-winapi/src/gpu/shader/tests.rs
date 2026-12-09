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
use super::ir::LANES;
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
        // `R32_FLOAT`.
        write_u32(&mut payload, base + 12, 1);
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
    let binding_size: usize = 36;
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
    write_u32(&mut payload, cbuffers_start, 0);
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

/// A pixel shader: samples `t0` through `s0`, discards, and writes `SV_Target`.
fn pixel_shader() -> Vec<u8> {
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
                binding(KIND_RESOURCE)(0),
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
        // `atomic_umin r1.x, u0, l(4), l(2)`.
        alu(
            177,
            &[
                temp_masked(1, 0x1),
                binding(KIND_UAV)(0),
                immediate([4, 0, 0, 0]),
                immediate([2, 0, 0, 0]),
            ],
            0,
        ),
        // `atomic_imin r2.x, u0, l(8), l(3)`: the signed ordering, which needs
        // the `i32` view of the buffer.
        alu(
            175,
            &[
                temp_masked(2, 0x1),
                binding(KIND_UAV)(0),
                immediate([8, 0, 0, 0]),
                immediate([3, 0, 0, 0]),
            ],
            0,
        ),
        // `atomic_cmp_store r3.x, u0, l(8), l(3), l(4)`.
        alu(
            172,
            &[
                temp_masked(3, 0x1),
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
                temp_masked(0, 0x1),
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
