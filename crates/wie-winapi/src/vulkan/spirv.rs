//! Rewrites SPIR-V into the part of it naga reads.
//!
//! Above all it splits a combined image sampler into an image and a sampler.
//! Metal binds the two apart, and naga reads only modules that already do: it
//! takes an `OpTypeSampledImage` variable for a bare image and then finds no
//! sampler. So every variable, parameter and argument that holds a pointer to a
//! sampled image becomes two, and the load of one becomes two loads and an
//! `OpSampledImage`. Everything else is copied through.

use foldhash::HashMap;

/// Added to a binding's number to name its sampler half. Far past what a
/// descriptor set layout uses.
pub(crate) const SAMPLER_HALF: u32 = 0x1000_0000;
/// The same for the half of an image that is compared against a depth.
pub(crate) const DEPTH_HALF: u32 = 0x2000_0000;

const MAGIC: u32 = 0x0723_0203;
pub(super) const HEADER: usize = 5;

/// `StorageClass UniformConstant`.
pub(super) const UNIFORM_CONSTANT: u32 = 0;

pub(super) mod op {
    pub(in super::super) const NAME: u32 = 5;
    pub(in super::super) const ENTRY_POINT: u32 = 15;
    pub(in super::super) const EXT_INST: u32 = 12;
    pub(in super::super) const TYPE_VECTOR: u32 = 23;
    pub(in super::super) const TYPE_MATRIX: u32 = 24;
    pub(in super::super) const TYPE_IMAGE: u32 = 25;
    pub(in super::super) const TYPE_SAMPLER: u32 = 26;
    pub(in super::super) const TYPE_SAMPLED_IMAGE: u32 = 27;
    pub(in super::super) const TYPE_POINTER: u32 = 32;
    pub(in super::super) const TYPE_FUNCTION: u32 = 33;
    pub(in super::super) const SPEC_CONSTANT_OP: u32 = 52;
    pub(in super::super) const FUNCTION: u32 = 54;
    pub(in super::super) const FUNCTION_PARAMETER: u32 = 55;
    pub(in super::super) const FUNCTION_CALL: u32 = 57;
    pub(in super::super) const VARIABLE: u32 = 59;
    pub(in super::super) const LOAD: u32 = 61;
    pub(in super::super) const STORE: u32 = 62;
    pub(in super::super) const ACCESS_CHAIN: u32 = 65;
    pub(in super::super) const DECORATE: u32 = 71;
    pub(in super::super) const MEMBER_DECORATE: u32 = 72;
    pub(in super::super) const COMPOSITE_CONSTRUCT: u32 = 80;
    pub(in super::super) const COMPOSITE_EXTRACT: u32 = 81;
    pub(in super::super) const SAMPLED_IMAGE: u32 = 86;
    pub(in super::super) const IMAGE_WRITE: u32 = 99;
    pub(in super::super) const NEGATE: u32 = 127;
    pub(in super::super) const ADD: u32 = 129;
    pub(in super::super) const MULTIPLY: u32 = 133;
    pub(in super::super) const DIVIDE: u32 = 136;
    pub(in super::super) const LABEL: u32 = 248;
}

pub(super) mod decoration {
    pub(in super::super) const RELAXED_PRECISION: u32 = 0;
    pub(in super::super) const RESTRICT: u32 = 19;
    pub(in super::super) const INDEX: u32 = 32;
    pub(in super::super) const BINDING: u32 = 33;
}

pub(super) struct Instruction<'a> {
    pub(super) opcode: u32,
    pub(super) words: &'a [u32],
}

impl Instruction<'_> {
    pub(super) fn operand(&self, index: usize) -> u32 {
        self.words.get(index).copied().unwrap_or(0)
    }
}

/// The instructions of a module, `None` when its word counts do not add up.
pub(super) fn instructions(words: &[u32]) -> Option<Vec<Instruction<'_>>> {
    if words.first() != Some(&MAGIC) {
        return None;
    }
    let mut rest = words.get(HEADER..)?;
    let mut found = Vec::new();
    while let Some(first) = rest.first() {
        let count = usize::try_from(first >> 16).ok()?;
        found.push(Instruction {
            opcode: first & 0xFFFF,
            words: rest.get(1..count)?,
        });
        rest = rest.get(count..)?;
    }
    Some(found)
}

pub(super) struct Writer {
    pub(super) words: Vec<u32>,
    pub(super) next: u32,
}

impl Writer {
    pub(super) fn emit(&mut self, opcode: u32, operands: &[u32]) {
        let count = u32::try_from(operands.len()).unwrap_or(0).saturating_add(1);
        self.words.push((count << 16) | opcode);
        self.words.extend_from_slice(operands);
    }

    pub(super) fn id(&mut self) -> u32 {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        id
    }

    /// Emit an instruction that makes a value of type `ty`, and return its id.
    pub(super) fn value(&mut self, opcode: u32, ty: u32, operands: &[u32]) -> u32 {
        let id = self.id();
        self.emit(opcode, &[&[ty, id], operands].concat());
        id
    }
}

/// The module as naga takes it.
pub(crate) fn prepare(words: Vec<u32>) -> Vec<u32> {
    let words = drop_decorations(&words).unwrap_or(words);
    let words = split_samplers(&words).unwrap_or(words);
    super::rewrite::prepare(words)
}

/// The module without the decorations that say nothing here: a precision or a
/// promise not to alias, which Metal has no use for, and the blend index of an output that has no second
/// one beside it, which naga refuses.
fn drop_decorations(words: &[u32]) -> Option<Vec<u32>> {
    let source = instructions(words)?;
    let dual = source.iter().any(|inst| {
        inst.opcode == op::DECORATE && inst.operand(1) == decoration::INDEX && inst.operand(2) == 1
    });
    let mut out = Writer {
        words: words.get(..HEADER)?.to_vec(),
        next: 0,
    };
    for inst in &source {
        let dropped = match inst.opcode {
            op::DECORATE => {
                matches!(
                    inst.operand(1),
                    decoration::RELAXED_PRECISION | decoration::RESTRICT
                ) || (inst.operand(1) == decoration::INDEX && !dual)
            }
            op::MEMBER_DECORATE => inst.operand(2) == decoration::RELAXED_PRECISION,
            _ => false,
        };
        if !dropped {
            out.emit(inst.opcode, inst.words);
        }
    }
    Some(out.words)
}

/// The module with its combined image samplers split, or `None` when it has none
/// (or is not well formed, which its parser will say better).
///
/// shortcut: an array of combined image samplers stays as it is and is refused
/// later; split those too once a program declares one.
fn split_samplers(words: &[u32]) -> Option<Vec<u32>> {
    let source = instructions(words)?;
    // Each `OpTypeSampledImage` and the image type it wraps.
    let sampled: HashMap<u32, u32> = source
        .iter()
        .filter(|inst| inst.opcode == op::TYPE_SAMPLED_IMAGE)
        .map(|inst| (inst.operand(0), inst.operand(1)))
        .collect();
    // Each pointer to one, and the sampled image type it points to.
    let pointers: HashMap<u32, u32> = source
        .iter()
        .filter(|inst| {
            inst.opcode == op::TYPE_POINTER
                && inst.operand(1) == UNIFORM_CONSTANT
                && sampled.contains_key(&inst.operand(2))
        })
        .map(|inst| (inst.operand(0), inst.operand(2)))
        .collect();
    if pointers.is_empty() {
        return None;
    }

    let mut out = Writer {
        words: words.get(..HEADER)?.to_vec(),
        next: *words.get(3)?,
    };
    // The sampler half of every variable and parameter of such a type.
    let mut halves: HashMap<u32, u32> = HashMap::default();
    for inst in &source {
        if matches!(inst.opcode, op::VARIABLE | op::FUNCTION_PARAMETER)
            && pointers.contains_key(&inst.operand(0))
        {
            let half = out.id();
            halves.insert(inst.operand(1), half);
        }
    }
    let sampler_pointer = out.id();
    let declared = source
        .iter()
        .find(|inst| inst.opcode == op::TYPE_SAMPLER)
        .map(|inst| inst.operand(0));
    let sampler = declared.unwrap_or_else(|| out.id());
    let (mut sampler_ready, mut pointer_ready) = (false, false);

    for inst in &source {
        match inst.opcode {
            // The type may be declared after the first pointer that needs it.
            op::TYPE_SAMPLER if inst.operand(0) == sampler => {
                if !std::mem::replace(&mut sampler_ready, true) {
                    out.emit(inst.opcode, inst.words);
                }
            }
            op::TYPE_POINTER if pointers.contains_key(&inst.operand(0)) => {
                if !std::mem::replace(&mut sampler_ready, true) {
                    out.emit(op::TYPE_SAMPLER, &[sampler]);
                }
                if !std::mem::replace(&mut pointer_ready, true) {
                    out.emit(
                        op::TYPE_POINTER,
                        &[sampler_pointer, UNIFORM_CONSTANT, sampler],
                    );
                }
                let image = sampled.get(&inst.operand(2)).copied()?;
                out.emit(
                    op::TYPE_POINTER,
                    &[inst.operand(0), UNIFORM_CONSTANT, image],
                );
            }
            op::TYPE_FUNCTION => {
                let mut operands = Vec::with_capacity(inst.words.len());
                for (index, ty) in inst.words.iter().enumerate() {
                    operands.push(*ty);
                    if index >= 2 && pointers.contains_key(ty) {
                        operands.push(sampler_pointer);
                    }
                }
                out.emit(inst.opcode, &operands);
            }
            op::VARIABLE | op::FUNCTION_PARAMETER => {
                out.emit(inst.opcode, inst.words);
                if let Some(half) = halves.get(&inst.operand(1)) {
                    let mut operands = inst.words.to_vec();
                    if let Some([ty, id]) = operands
                        .get_mut(..2)
                        .and_then(|two| <&mut [u32; 2]>::try_from(two).ok())
                    {
                        *ty = sampler_pointer;
                        *id = *half;
                    }
                    out.emit(inst.opcode, &operands);
                }
            }
            op::ENTRY_POINT => {
                // SPIR-V 1.4 lists every variable an entry point uses.
                let mut operands = inst.words.to_vec();
                let added = inst.words.iter().filter_map(|id| halves.get(id)).copied();
                // The words of the name can look like ids; a stray extra id in
                // the interface is harmless, a missing one is not.
                operands.extend(added);
                out.emit(inst.opcode, &operands);
            }
            op::DECORATE => {
                out.emit(inst.opcode, inst.words);
                if let Some(half) = halves.get(&inst.operand(0)) {
                    let mut operands = inst.words.to_vec();
                    if let Some(target) = operands.first_mut() {
                        *target = *half;
                    }
                    if inst.operand(1) == decoration::BINDING
                        && let Some(binding) = operands.get_mut(2)
                    {
                        *binding = binding.wrapping_add(SAMPLER_HALF);
                    }
                    out.emit(inst.opcode, &operands);
                }
            }
            op::LOAD if sampled.contains_key(&inst.operand(0)) => {
                let (ty, result, pointer) = (inst.operand(0), inst.operand(1), inst.operand(2));
                let Some(half) = halves.get(&pointer).copied() else {
                    out.emit(inst.opcode, inst.words);
                    continue;
                };
                let (image, state) = (out.id(), out.id());
                out.emit(op::LOAD, &[sampled.get(&ty).copied()?, image, pointer]);
                out.emit(op::LOAD, &[sampler, state, half]);
                out.emit(op::SAMPLED_IMAGE, &[ty, result, image, state]);
            }
            op::FUNCTION_CALL => {
                let mut operands = Vec::with_capacity(inst.words.len());
                for (index, id) in inst.words.iter().enumerate() {
                    operands.push(*id);
                    if index >= 3
                        && let Some(half) = halves.get(id)
                    {
                        operands.push(*half);
                    }
                }
                out.emit(inst.opcode, &operands);
            }
            // Names help nobody here and could clash.
            op::NAME => {}
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    let bound = out.next;
    *out.words.get_mut(3)? = bound;
    Some(out.words)
}

/// Modules to test with, written out by hand.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::Writer;

    /// "main" and "frag" as the words of a SPIR-V string.
    const MAIN: [u32; 2] = [0x6E69_616D, 0];
    const FRAG: [u32; 2] = [0x6761_7266, 0];

    /// The bytes of a SPIR-V 1.4 module of `bound` ids.
    fn module(bound: u32, instructions: &[(u32, &[u32])]) -> Vec<u8> {
        let mut writer = Writer {
            words: vec![super::MAGIC, 0x0001_0400, 0, bound, 0],
            next: 0,
        };
        for (opcode, operands) in instructions {
            writer.emit(*opcode, operands);
        }
        writer.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// Writes what naga cannot compute by itself to a `float[4]`: an element of
    /// `inverse(mat2(2, 0, 0, 4))`, `-7 mod 3`, the bits of a 16-bit 1.5, and
    /// 5.0 through a variable the workgroup shares.
    pub(crate) fn uncommon_kernel() -> Vec<u8> {
        const GLSL: [u32; 4] = [0x4C53_4C47, 0x6474_732E, 0x3035_342E, 0];
        module(
            70,
            &[
                (17, &[1]),  // Capability Shader
                (17, &[9]),  // Capability Float16
                (17, &[22]), // Capability Int16
                (11, &[19, GLSL[0], GLSL[1], GLSL[2], GLSL[3]]),
                (14, &[0, 1]),                           // Logical, GLSL450
                (15, &[5, 4, MAIN[0], MAIN[1], 14, 17]), // GLCompute
                (16, &[4, 17, 1, 1, 1]),                 // LocalSize 1 1 1
                (71, &[14, 34, 0]),                      // DescriptorSet 0
                (71, &[14, 33, 0]),                      // Binding 0
                (71, &[7, 2]),                           // Block
                (72, &[7, 0, 35, 0]),                    // Offset 0
                (71, &[6, 6, 4]),                        // ArrayStride 4
                (19, &[1]),                              // void
                (33, &[2, 1]),                           // void()
                (21, &[3, 32, 0]),                       // uint
                (22, &[5, 32]),                          // float
                (29, &[6, 5]),                           // float[]
                (30, &[7, 6]),                           // struct
                (32, &[8, 12, 7]),                       // its pointer
                (32, &[9, 12, 5]),                       // an element's pointer
                (21, &[10, 32, 1]),                      // int
                (21, &[11, 16, 0]),                      // uint16_t
                (22, &[12, 16]),                         // float16_t
                (23, &[13, 5, 2]),                       // vec2
                (24, &[15, 13, 2]),                      // mat2
                (32, &[16, 4, 5]),                       // a shared float's pointer
                (59, &[8, 14, 12]),                      // the buffer
                (59, &[16, 17, 4]),                      // the shared float
                (43, &[3, 20, 0]),                       // 0
                (43, &[3, 21, 1]),                       // 1
                (43, &[3, 22, 2]),                       // 2, and the workgroup scope
                (43, &[3, 23, 3]),                       // 3
                (43, &[5, 24, 0]),                       // 0.0
                (43, &[5, 25, 0x4000_0000]),             // 2.0
                (43, &[5, 26, 0x4080_0000]),             // 4.0
                (43, &[10, 27, 0xFFFF_FFF9]),            // -7
                (43, &[10, 28, 3]),                      // 3
                (43, &[12, 29, 0x3E00]),                 // 1.5
                (43, &[3, 31, 0x108]),                   // AcquireRelease, Workgroup
                (43, &[5, 32, 0x40A0_0000]),             // 5.0
                (54, &[1, 4, 0, 2]),
                (248, &[40]),
                (80, &[13, 41, 25, 24]),
                (80, &[13, 42, 24, 26]),
                (80, &[15, 43, 41, 42]),
                (12, &[15, 44, 19, 34, 43]), // MatrixInverse
                (81, &[5, 45, 44, 1, 1]),
                (65, &[9, 46, 14, 20, 20]),
                (62, &[46, 45]),
                (139, &[10, 47, 27, 28]), // SMod
                (111, &[5, 48, 47]),
                (65, &[9, 49, 14, 20, 21]),
                (62, &[49, 48]),
                (124, &[11, 50, 29]), // Bitcast
                (112, &[5, 51, 50]),
                (65, &[9, 52, 14, 20, 22]),
                (62, &[52, 51]),
                (62, &[17, 32]),
                (224, &[22, 22, 31]), // ControlBarrier
                (61, &[5, 53, 17]),
                (65, &[9, 54, 14, 20, 23]),
                (62, &[54, 53]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `value[0]` made 10 from 0, 20 from 1 and 30 from the rest, by a switch
    /// whose cases leave the loop around it.
    pub(crate) fn switch_kernel() -> Vec<u8> {
        module(
            60,
            &[
                (17, &[1]),                         // Capability Shader
                (14, &[0, 1]),                      // Logical, GLSL450
                (15, &[5, 4, MAIN[0], MAIN[1], 9]), // GLCompute
                (16, &[4, 17, 1, 1, 1]),            // LocalSize 1 1 1
                (71, &[9, 34, 0]),                  // DescriptorSet 0
                (71, &[9, 33, 0]),                  // Binding 0
                (71, &[6, 2]),                      // Block
                (72, &[6, 0, 35, 0]),               // Offset 0
                (19, &[1]),                         // void
                (33, &[2, 1]),                      // void()
                (21, &[3, 32, 0]),                  // uint
                (30, &[6, 3]),                      // struct
                (32, &[7, 12, 6]),                  // its pointer
                (32, &[8, 12, 3]),                  // the number's pointer
                (59, &[7, 9, 12]),                  // the buffer
                (43, &[3, 10, 0]),
                (43, &[3, 12, 10]),
                (43, &[3, 13, 20]),
                (43, &[3, 14, 30]),
                (54, &[1, 4, 0, 2]),
                (248, &[40]),
                (65, &[8, 50, 9, 10]),
                (61, &[3, 51, 50]),
                (249, &[41]),
                (248, &[41]),
                (246, &[47, 46, 0]), // LoopMerge
                (249, &[42]),
                (248, &[42]),
                (247, &[45, 0]), // SelectionMerge
                (251, &[51, 45, 0, 43, 1, 44]),
                (248, &[43]),
                (249, &[47]),
                (248, &[44]),
                (249, &[47]),
                (248, &[45]),
                (249, &[47]),
                (248, &[46]),
                (249, &[41]),
                (248, &[47]),
                (245, &[3, 52, 12, 43, 13, 44, 14, 45]), // Phi
                (62, &[50, 52]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `colour = subpassLoad(attachment) * subgroupElect()`, as one picture reads
    /// what the last one drew.
    pub(crate) fn subpass_fragment() -> Vec<u8> {
        module(
            40,
            &[
                (17, &[1]),                          // Capability Shader
                (17, &[40]),                         // Capability InputAttachment
                (17, &[61]),                         // Capability GroupNonUniform
                (14, &[0, 1]),                       // Logical, GLSL450
                (15, &[4, 4, MAIN[0], MAIN[1], 11]), // Fragment
                (16, &[4, 7]),                       // OriginUpperLeft
                (71, &[10, 34, 0]),                  // DescriptorSet 0
                (71, &[10, 33, 0]),                  // Binding 0
                (71, &[10, 43, 0]),                  // InputAttachmentIndex 0
                (71, &[11, 30, 0]),                  // Location 0
                (19, &[1]),                          // void
                (33, &[2, 1]),                       // void()
                (20, &[3]),                          // bool
                (22, &[5, 32]),                      // float
                (23, &[6, 5, 4]),                    // vec4
                (21, &[7, 32, 1]),                   // int
                (21, &[17, 32, 0]),                  // uint
                (23, &[8, 7, 2]),                    // ivec2
                (25, &[9, 5, 6, 0, 0, 0, 2, 0]),     // the attachment's type
                (32, &[12, 0, 9]),
                (32, &[13, 3, 6]), // out vec4
                (59, &[12, 10, 0]),
                (59, &[13, 11, 3]),
                (43, &[7, 14, 0]),
                (44, &[8, 15, 14, 14]),
                (43, &[17, 18, 3]), // the subgroup scope
                (43, &[5, 19, 0]),
                (54, &[1, 4, 0, 2]),
                (248, &[20]),
                (61, &[9, 21, 10]),
                (98, &[6, 22, 21, 15]), // ImageRead
                (333, &[3, 23, 18]),    // Elect
                (81, &[5, 24, 22, 0]),
                (169, &[5, 25, 23, 24, 19]), // Select
                (80, &[6, 26, 25, 25, 25, 25]),
                (62, &[11, 26]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `colour = vec4(gl_HelperInvocation ? 1.0 : 0.0)`.
    pub(crate) fn helper_fragment() -> Vec<u8> {
        module(
            30,
            &[
                (17, &[1]),                              // Capability Shader
                (14, &[0, 1]),                           // Logical, GLSL450
                (15, &[4, 4, MAIN[0], MAIN[1], 10, 11]), // Fragment
                (16, &[4, 7]),                           // OriginUpperLeft
                (71, &[10, 11, 23]),                     // HelperInvocation
                (71, &[11, 30, 0]),                      // Location 0
                (19, &[1]),                              // void
                (33, &[2, 1]),                           // void()
                (20, &[3]),                              // bool
                (22, &[5, 32]),                          // float
                (23, &[6, 5, 4]),                        // vec4
                (32, &[7, 1, 3]),                        // in bool
                (32, &[8, 3, 6]),                        // out vec4
                (59, &[7, 10, 1]),
                (59, &[8, 11, 3]),
                (43, &[5, 12, 0]),           // 0.0
                (43, &[5, 13, 0x3F80_0000]), // 1.0
                (54, &[1, 4, 0, 2]),
                (248, &[20]),
                (61, &[3, 21, 10]),
                (169, &[5, 22, 21, 13, 12]), // Select
                (80, &[6, 23, 22, 22, 22, 22]),
                (62, &[11, 23]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `shared uvec2 masks[2]`: element 1 becomes (4, 8), then takes
    /// `atomicOr(masks[1][values[0]], 3)`, and goes to `values`.
    pub(crate) fn masks_kernel() -> Vec<u8> {
        module(
            40,
            &[
                (17, &[1]),                          // Capability Shader
                (14, &[0, 1]),                       // Logical, GLSL450
                (15, &[5, 4, MAIN[0], MAIN[1], 14]), // GLCompute
                (16, &[4, 17, 1, 1, 1]),             // LocalSize 1 1 1
                (71, &[14, 34, 0]),                  // DescriptorSet 0
                (71, &[14, 33, 0]),                  // Binding 0
                (71, &[7, 2]),                       // Block
                (72, &[7, 0, 35, 0]),                // Offset 0
                (71, &[6, 6, 4]),                    // ArrayStride 4
                (19, &[1]),                          // void
                (33, &[2, 1]),                       // void()
                (21, &[3, 32, 0]),                   // uint
                (29, &[6, 3]),                       // uint[]
                (30, &[7, 6]),                       // struct { uint[] }
                (32, &[8, 12, 7]),                   // StorageBuffer struct *
                (32, &[9, 12, 3]),                   // StorageBuffer uint *
                (43, &[3, 10, 0]),
                (43, &[3, 11, 1]),
                (43, &[3, 12, 2]),
                (43, &[3, 13, 3]),
                (43, &[3, 15, 4]),
                (43, &[3, 16, 8]),
                (43, &[3, 17, 264]),     // AcquireRelease, Workgroup
                (23, &[18, 3, 2]),       // uvec2
                (44, &[18, 19, 15, 16]), // uvec2(4, 8)
                (28, &[20, 18, 12]),     // uvec2[2]
                (32, &[21, 4, 20]),      // Workgroup uvec2[2] *
                (32, &[22, 4, 18]),      // Workgroup uvec2 *
                (32, &[23, 4, 3]),       // Workgroup uint *
                (59, &[8, 14, 12]),      // the buffer
                (59, &[21, 24, 4]),      // masks
                (54, &[1, 4, 0, 2]),
                (248, &[25]),
                (65, &[9, 26, 14, 10, 10]),
                (61, &[3, 27, 26]), // values[0]
                (65, &[22, 28, 24, 11]),
                (62, &[28, 19]), // masks[1] = uvec2(4, 8)
                (65, &[23, 29, 24, 11, 27]),
                (241, &[3, 30, 29, 12, 17, 13]), // OpAtomicOr
                (61, &[18, 31, 28]),             // masks[1]
                (81, &[3, 32, 31, 0]),
                (81, &[3, 33, 31, 1]),
                (62, &[26, 32]),
                (65, &[9, 34, 14, 10, 11]),
                (62, &[34, 33]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `values[gl_GlobalInvocationID.x] += amount`, where `amount` is
    /// specialization constant 7, 1.0 by default. Set 0, binding 0.
    pub(crate) fn add_kernel() -> Vec<u8> {
        module(
            22,
            &[
                (17, &[1]),                              // Capability Shader
                (14, &[0, 1]),                           // Logical, GLSL450
                (15, &[5, 4, MAIN[0], MAIN[1], 14, 15]), // GLCompute
                (16, &[4, 17, 64, 1, 1]),                // LocalSize 64 1 1
                (71, &[14, 34, 0]),                      // DescriptorSet 0
                (71, &[14, 33, 0]),                      // Binding 0
                (71, &[7, 2]),                           // Block
                (72, &[7, 0, 35, 0]),                    // Offset 0
                (71, &[6, 6, 4]),                        // ArrayStride 4
                (71, &[15, 11, 28]),                     // GlobalInvocationId
                (71, &[13, 1, 7]),                       // SpecId 7
                (19, &[1]),                              // void
                (33, &[2, 1]),                           // void()
                (21, &[3, 32, 0]),                       // uint
                (22, &[5, 32]),                          // float
                (29, &[6, 5]),                           // float[]
                (30, &[7, 6]),                           // struct { float[] }
                (32, &[8, 12, 7]),                       // StorageBuffer struct *
                (32, &[9, 12, 5]),                       // StorageBuffer float *
                (23, &[10, 3, 3]),                       // uvec3
                (32, &[11, 1, 10]),                      // Input uvec3 *
                (43, &[3, 12, 0]),                       // 0u
                (50, &[5, 13, 0x3F80_0000]),             // SpecConstant 1.0
                (59, &[8, 14, 12]),                      // the buffer
                (59, &[11, 15, 1]),                      // the invocation id
                (54, &[1, 4, 0, 2]),
                (248, &[16]),
                (61, &[10, 17, 15]),
                (81, &[3, 18, 17, 0]),
                (65, &[9, 19, 14, 12, 18]),
                (61, &[5, 20, 19]),
                (129, &[5, 21, 20, 13]),
                (62, &[19, 21]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// "main" puts its vec2 input 0 at (x, y, 0, 1); "frag" writes the vec4 at
    /// the start of the push constants.
    pub(crate) fn triangle() -> Vec<u8> {
        module(
            29,
            &[
                (17, &[1]),
                (14, &[0, 1]),
                (15, &[0, 15, MAIN[0], MAIN[1], 17, 18]), // Vertex
                (15, &[4, 16, FRAG[0], FRAG[1], 19, 20]), // Fragment
                (16, &[16, 7]),                           // OriginUpperLeft
                (71, &[17, 30, 0]),                       // Location 0
                (71, &[19, 30, 0]),                       // Location 0
                (71, &[18, 11, 0]),                       // Position
                (71, &[9, 2]),                            // Block
                (72, &[9, 0, 35, 0]),                     // Offset 0
                (19, &[1]),
                (33, &[2, 1]),
                (22, &[3, 32]),              // float
                (23, &[4, 3, 2]),            // vec2
                (23, &[5, 3, 4]),            // vec4
                (21, &[6, 32, 0]),           // uint
                (32, &[7, 1, 4]),            // Input vec2 *
                (32, &[8, 3, 5]),            // Output vec4 *
                (30, &[9, 5]),               // struct { vec4 }
                (32, &[10, 9, 9]),           // PushConstant struct *
                (32, &[11, 9, 5]),           // PushConstant vec4 *
                (43, &[6, 12, 0]),           // 0u
                (43, &[3, 13, 0]),           // 0.0
                (43, &[3, 14, 0x3F80_0000]), // 1.0
                (59, &[7, 17, 1]),
                (59, &[8, 18, 3]),
                (59, &[8, 19, 3]),
                (59, &[10, 20, 9]),
                (54, &[1, 15, 0, 2]),
                (248, &[21]),
                (61, &[4, 23, 17]),
                (81, &[3, 24, 23, 0]),
                (81, &[3, 25, 23, 1]),
                (80, &[5, 26, 24, 25, 13, 14]),
                (62, &[18, 26]),
                (253, &[]),
                (56, &[]),
                (54, &[1, 16, 0, 2]),
                (248, &[22]),
                (65, &[11, 28, 20, 12]),
                (61, &[5, 27, 28]),
                (62, &[19, 27]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }

    /// `out = texture(combined, uv)`: a combined image sampler at set 0,
    /// binding 3, and a blend index of 0 on an output that has no second one.
    pub(crate) fn sampled() -> Vec<u8> {
        module(
            19,
            &[
                (17, &[1]),
                (14, &[0, 1]),
                (15, &[4, 14, MAIN[0], MAIN[1], 12, 13, 11]), // Fragment
                (16, &[14, 7]),
                (71, &[11, 34, 0]), // DescriptorSet 0
                (71, &[11, 33, 3]), // Binding 3
                (71, &[12, 30, 0]), // Location 0
                (71, &[13, 30, 0]), // Location 0
                (71, &[13, 32, 0]), // Index 0
                (71, &[18, 0]),     // RelaxedPrecision
                (19, &[1]),
                (33, &[2, 1]),
                (22, &[3, 32]),                  // float
                (23, &[4, 3, 2]),                // vec2
                (23, &[5, 3, 4]),                // vec4
                (25, &[6, 3, 1, 0, 0, 0, 1, 0]), // texture2D
                (27, &[7, 6]),                   // sampler2D
                (32, &[8, 0, 7]),                // UniformConstant sampler2D *
                (32, &[9, 1, 4]),                // Input vec2 *
                (32, &[10, 3, 5]),               // Output vec4 *
                (59, &[8, 11, 0]),
                (59, &[9, 12, 1]),
                (59, &[10, 13, 3]),
                (54, &[1, 14, 0, 2]),
                (248, &[15]),
                (61, &[7, 16, 11]),
                (61, &[4, 17, 12]),
                (87, &[5, 18, 16, 17]), // ImageSampleImplicitLod
                (62, &[13, 18]),
                (253, &[]),
                (56, &[]),
            ],
        )
    }
}
