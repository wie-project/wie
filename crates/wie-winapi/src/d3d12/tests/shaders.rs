//! DXBC fixtures for the pipeline tests: a container writer and three stages.
//!
//! Hand-written token streams rather than checked-in bytecode: they are the only
//! way to have a shader whose every field a test can point at, and they exercise the
//! front end the way `fxc` output does — container, chunk table, version token,
//! instructions, `ret`.

/// A DXBC container: header, chunk table, then each chunk's FourCC, size, payload.
pub(super) fn dxbc_container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0_u8; 32 + chunks.len() * 4];
    out[0..4].copy_from_slice(b"DXBC");
    out[20..24].copy_from_slice(&1_u32.to_le_bytes());
    out[28..32].copy_from_slice(&u32::try_from(chunks.len()).unwrap_or(0).to_le_bytes());
    for (index, (tag, payload)) in chunks.iter().enumerate() {
        let offset = out.len();
        out.extend_from_slice(*tag);
        out.extend_from_slice(&u32::try_from(payload.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(payload);
        out[32 + index * 4..36 + index * 4]
            .copy_from_slice(&u32::try_from(offset).unwrap_or(0).to_le_bytes());
    }
    let total = u32::try_from(out.len()).unwrap_or(0);
    out[24..28].copy_from_slice(&total.to_le_bytes());
    out
}

/// A tokenized program: version, total length, the instruction DWORDs, then the
/// end-of-program marker.
pub(super) fn dxbc_program(version: u32, tokens: &[Vec<u32>]) -> Vec<u8> {
    let mut body: Vec<u32> = Vec::new();
    for token in tokens {
        body.extend_from_slice(token);
    }
    let mut words = vec![version, u32::try_from(body.len() + 2).unwrap_or(0)];
    words.extend_from_slice(&body);
    words.push(0);
    let mut out = Vec::with_capacity(words.len() * 4);
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

/// A version token: the program type in the high half, major and minor in the low
/// byte. Type 0 is a pixel shader, 1 a vertex shader, 5 a compute shader.
const fn dxbc_version(program_type: u32, major: u32, minor: u32) -> u32 {
    (program_type << 16) | (major << 4) | minor
}

/// An opcode token: opcode, length in DWORDs, and optional bits.
const fn dxbc_opcode(op: u32, length: u32, extra: u32) -> u32 {
    op | (length << 24) | extra
}

/// Operand kinds, from the tokenized program format's `D3D11_SB_OPERAND_TYPE`.
const KIND_OUTPUT: u32 = 2;
const KIND_IMMEDIATE32: u32 = 4;

/// An operand token carrying a write mask.
const fn dxbc_operand(kind: u32, mask: u32, dimensions: u32) -> u32 {
    2 | ((mask & 0xF) << 4) | (kind << 12) | (dimensions << 20)
}

/// An output register operand, four lanes.
pub(super) fn dxbc_output(register: u32) -> Vec<u32> {
    vec![dxbc_operand(KIND_OUTPUT, 0xF, 1), register]
}

/// A four-lane immediate operand; the literal words follow the token.
pub(super) fn dxbc_immediate(lanes: [u32; 4]) -> Vec<u32> {
    let mut out = vec![dxbc_operand(KIND_IMMEDIATE32, 0xF, 0)];
    out.extend_from_slice(&lanes);
    out
}

/// An instruction: the opcode token, then the flattened operands.
pub(super) fn dxbc_instruction(op: u32, operands: &[Vec<u32>], extra: u32) -> Vec<u32> {
    let mut flat: Vec<u32> = operands
        .iter()
        .flat_map(|operand| operand.clone())
        .collect();
    let length = 1 + u32::try_from(flat.len()).unwrap_or(0);
    let mut out = vec![dxbc_opcode(op, length, extra)];
    out.append(&mut flat);
    out
}

/// One element of an `ISGN`/`OSGN` signature chunk.
pub(super) struct Element {
    semantic: &'static str,
    /// `D3D_NAME`; 1 is `SV_Position`, 64 is `SV_Target`.
    system_value: u32,
    mask: u8,
}

/// A signature chunk: two header DWORDs, one 24-byte element each, then the names.
pub(super) fn dxbc_signature(elements: &[Element]) -> Vec<u8> {
    const ELEMENT_SIZE: usize = 24;
    let names_start = 8 + elements.len() * ELEMENT_SIZE;
    let mut payload = vec![0_u8; names_start];
    payload[0..4].copy_from_slice(&u32::try_from(elements.len()).unwrap_or(0).to_le_bytes());
    let mut names: Vec<u8> = Vec::new();
    for (index, element) in elements.iter().enumerate() {
        let base = 8 + index * ELEMENT_SIZE;
        let offset = u32::try_from(names_start + names.len()).unwrap_or(0);
        // Semantic name offset, semantic index, system value, component type.
        payload[base..base + 4].copy_from_slice(&offset.to_le_bytes());
        payload[base + 8..base + 12].copy_from_slice(&element.system_value.to_le_bytes());
        // `D3D_REGISTER_COMPONENT_FLOAT32` for every component.
        payload[base + 12..base + 16].copy_from_slice(&3_u32.to_le_bytes());
        // Register 0, then the read and write masks.
        payload[base + 20] = element.mask;
        payload[base + 21] = element.mask;
        names.extend_from_slice(element.semantic.as_bytes());
        names.push(0);
    }
    payload.extend_from_slice(&names);
    payload
}

/// A minimal vertex shader: `SV_Position` out, `mov o0.xyzw, l(0,0,0,1)`, `ret`.
pub(super) fn vertex_shader() -> Vec<u8> {
    let tokens = vec![
        // `dcl_temps 1`.
        vec![dxbc_opcode(104, 1, 1 << 11)],
        // `dcl_output o0.xyzw`.
        dxbc_instruction(101, &[dxbc_output(0)], 0),
        // `mov o0.xyzw, l(0, 0, 0, 1)`.
        dxbc_instruction(54, &[dxbc_output(0), dxbc_immediate([0, 0, 0, 1])], 0),
        // `ret`.
        vec![dxbc_opcode(62, 1, 0)],
    ];
    dxbc_container(&[
        (
            b"OSGN",
            dxbc_signature(&[Element {
                semantic: "SV_POSITION",
                system_value: 1,
                mask: 0xF,
            }]),
        ),
        (b"SHDR", dxbc_program(dxbc_version(1, 4, 0), &tokens)),
    ])
}

/// A minimal pixel shader: `SV_Target` out, `mov o0.xyzw, l(1,0,0,1)`, `ret`.
pub(super) fn pixel_shader() -> Vec<u8> {
    let tokens = vec![
        // `dcl_output o0.xyzw`.
        dxbc_instruction(101, &[dxbc_output(0)], 0),
        // `mov o0.xyzw, l(1, 0, 0, 1)`.
        dxbc_instruction(54, &[dxbc_output(0), dxbc_immediate([1, 0, 0, 1])], 0),
        // `ret`.
        vec![dxbc_opcode(62, 1, 0)],
    ];
    dxbc_container(&[
        (
            b"OSGN",
            dxbc_signature(&[Element {
                semantic: "SV_TARGET",
                system_value: 64,
                mask: 0xF,
            }]),
        ),
        (b"SHEX", dxbc_program(dxbc_version(0, 5, 0), &tokens)),
    ])
}

/// A minimal compute shader: `dcl_thread_group 8, 8, 1`, then `ret`.
pub(super) fn compute_shader() -> Vec<u8> {
    let packed_group = 8 | (8 << 10) | (1 << 20);
    let tokens = vec![
        vec![dxbc_opcode(155, 2, 0), packed_group],
        vec![dxbc_opcode(62, 1, 0)],
    ];
    dxbc_container(&[(b"SHEX", dxbc_program(dxbc_version(5, 5, 0), &tokens))])
}
