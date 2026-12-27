//! What naga refuses in a SPIR-V module, written in a way it takes.
//!
//! Each pass answers `None` when the module has nothing for it to do, or is not
//! well formed, which naga then says better.

use foldhash::{HashMap, HashSet};

use super::spirv::{
    DEPTH_HALF, HEADER, Instruction, UNIFORM_CONSTANT, Writer, decoration, instructions, op,
};

/// Every pass over a module whose combined image samplers are split.
pub(super) fn prepare(mut words: Vec<u32>) -> Vec<u32> {
    for pass in [
        widen_halves,
        fetch_attachments,
        part_fragments,
        leave_switches,
        expand_inverses,
        simplify_images,
        replace_instructions,
        count_ballots,
        mark_atomics,
        split_atomic_vectors,
        inline_constant_operations,
        pass_indices,
        split_comparisons,
        lend_elements,
    ] {
        if let Some(changed) = pass(&words) {
            words = changed;
        }
    }
    words
}

/// A writer that starts as the header of `words`.
fn writer(words: &[u32]) -> Option<Writer> {
    Some(Writer {
        words: words.get(..HEADER)?.to_vec(),
        next: *words.get(3)?,
    })
}

/// The finished module, which says how many ids it has.
fn finished(mut out: Writer) -> Option<Vec<u32>> {
    *out.words.get_mut(3)? = out.next;
    Some(out.words)
}

/// The bits of a 16-bit float, as those of a 32-bit one.
fn widen_float(bits: u32) -> u32 {
    let (sign, exponent, fraction) = (bits >> 15 & 1, bits >> 10 & 0x1F, bits & 0x3FF);
    let size = match exponent {
        // Below the smallest normal number: a count of 2^-24.
        0 => (f32::from(u16::try_from(fraction).unwrap_or(0)) / 16_777_216.0).to_bits(),
        0x1F => 0x7F80_0000 | fraction << 13,
        _ => (exponent + 112) << 23 | fraction << 13,
    };
    sign << 31 | size
}

/// A module that computes with 16-bit integers, which naga lacks, made to use 32
/// bits for them and for the floats they are the bits of.
/// shortcut: an integer that overflows does not wrap, mask it once a shader
/// counts on that.
fn widen_halves(words: &[u32]) -> Option<Vec<u32>> {
    const CAPABILITY: u32 = 17;
    const INT_16: u32 = 22;
    const STORAGE_16: std::ops::RangeInclusive<u32> = 4433..=4436;
    const EXT_INST_IMPORT: u32 = 11;
    const TYPE_INT: u32 = 21;
    const TYPE_FLOAT: u32 = 22;
    const CONSTANT: u32 = 43;
    const COPY_OBJECT: u32 = 83;
    const CONVERT_UNSIGNED: u32 = 113;
    const CONVERT_FLOAT: u32 = 115;
    const BITCAST: u32 = 124;
    const PACK_HALVES: u32 = 58;
    const UNPACK_HALVES: u32 = 62;
    let source = instructions(words)?;
    let has = |wanted: &dyn Fn(u32) -> bool| {
        let mut all = source.iter();
        all.any(|inst| inst.opcode == CAPABILITY && wanted(inst.operand(0)))
    };
    // Memory keeps its layout, so nothing in it can change.
    if !has(&|given| given == INT_16) || has(&|given| STORAGE_16.contains(&given)) {
        return None;
    }
    let glsl = source.iter().find(|inst| inst.opcode == EXT_INST_IMPORT)?;
    let glsl = glsl.operand(0);
    // What each type is made of (a scalar opcode, its width) and of how many.
    let mut shapes: HashMap<u32, (u32, u32, u32)> = HashMap::default();
    for inst in &source {
        let shape = match inst.opcode {
            TYPE_INT | TYPE_FLOAT => (inst.opcode, inst.operand(1), 1),
            op::TYPE_VECTOR => match shapes.get(&inst.operand(1)) {
                Some((scalar, width, _)) => (*scalar, *width, inst.operand(2)),
                None => continue,
            },
            _ => continue,
        };
        shapes.insert(inst.operand(0), shape);
    }
    let of_shape = |kind: u32, count: u32| {
        let small = |shape: &(u32, u32, u32)| shape.0 == kind && shape.1 <= 32 && shape.2 == count;
        let mut found = shapes.iter().filter(|(_, shape)| small(shape));
        found.next().map(|(id, _)| *id)
    };
    let (float, pair) = (of_shape(TYPE_FLOAT, 1)?, of_shape(TYPE_FLOAT, 2)?);
    let made = value_types(&source);
    let mut out = writer(words)?;
    let zero = out.id();
    let mut in_functions = false;
    for inst in &source {
        let (ty, result, value) = (inst.operand(0), inst.operand(1), inst.operand(2));
        let shape = shapes.get(&ty).copied();
        let from = made.get(&value).and_then(|ty| shapes.get(ty)).copied();
        match inst.opcode {
            TYPE_INT if result == 16 => out.emit(TYPE_INT, &[ty, 32, value]),
            TYPE_FLOAT if result == 16 => out.emit(TYPE_FLOAT, &[ty, 32]),
            CONSTANT if shape == Some((TYPE_FLOAT, 16, 1)) => {
                out.emit(CONSTANT, &[ty, result, widen_float(value)]);
            }
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                out.emit(CONSTANT, &[float, zero, 0]);
                out.emit(inst.opcode, inst.words);
            }
            // Between two sizes that are now one.
            CONVERT_UNSIGNED..=CONVERT_FLOAT if from?.1.max(shape?.1) <= 32 => {
                out.emit(COPY_OBJECT, inst.words);
            }
            BITCAST => match (from?, shape?) {
                ((TYPE_FLOAT, 16, 1), (TYPE_INT, 16, 1)) => {
                    let both = out.value(op::COMPOSITE_CONSTRUCT, pair, &[value, zero]);
                    out.emit(op::EXT_INST, &[ty, result, glsl, PACK_HALVES, both]);
                }
                ((TYPE_INT, 16, 1), (TYPE_FLOAT, 16, 1)) => {
                    let both = out.value(op::EXT_INST, pair, &[glsl, UNPACK_HALVES, value]);
                    out.emit(op::COMPOSITE_EXTRACT, &[ty, result, both, 0]);
                }
                ((TYPE_FLOAT, 16, 2), (TYPE_INT, 32, 1)) => {
                    out.emit(op::EXT_INST, &[ty, result, glsl, PACK_HALVES, value]);
                }
                ((TYPE_INT, 32, 1), (TYPE_FLOAT, 16, 2)) => {
                    out.emit(op::EXT_INST, &[ty, result, glsl, UNPACK_HALVES, value]);
                }
                ((from, 16, count), (to, 16, same)) if from == to && count == same => {
                    out.emit(BITCAST, inst.words);
                }
                ((_, 16, _), _) | (_, (_, 16, _)) => return None,
                _ => out.emit(BITCAST, inst.words),
            },
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The determinants of the square parts of a matrix, each worked out once.
struct Minors {
    scalar: u32,
    size: u32,
    /// The elements, column by column.
    elements: Vec<u32>,
    /// By the columns and the rows of the part, one bit each.
    known: HashMap<(u32, u32), u32>,
}

impl Minors {
    /// The determinant of the part made of `columns` and `rows`, as many of one
    /// as of the other and at least one, along its first column.
    fn determinant(&mut self, out: &mut Writer, columns: u32, rows: u32) -> Option<u32> {
        if let Some(known) = self.known.get(&(columns, rows)) {
            return Some(*known);
        }
        let column = columns.trailing_zeros();
        let left = columns & !(1 << column);
        let mut sum = None;
        let mut negative = false;
        for row in (0..self.size).filter(|row| rows & (1 << row) != 0) {
            let element = usize::try_from(column * self.size + row).ok()?;
            let mut term = *self.elements.get(element)?;
            if left != 0 {
                let minor = self.determinant(out, left, rows & !(1 << row))?;
                term = out.value(op::MULTIPLY, self.scalar, &[term, minor]);
            }
            if negative {
                term = out.value(op::NEGATE, self.scalar, &[term]);
            }
            negative = !negative;
            sum = Some(match sum {
                Some(sum) => out.value(op::ADD, self.scalar, &[sum, term]),
                None => term,
            });
        }
        self.known.insert((columns, rows), sum?);
        sum
    }
}

/// The module with every `inverse(m)` of GLSL written out as the adjugate over
/// the determinant, for Metal has no such function. `None` when it has none.
fn expand_inverses(words: &[u32]) -> Option<Vec<u32>> {
    const MATRIX_INVERSE: u32 = 34;
    let source = instructions(words)?;
    let is_inverse =
        |inst: &Instruction<'_>| inst.opcode == op::EXT_INST && inst.operand(3) == MATRIX_INVERSE;
    if !source.iter().any(is_inverse) {
        return None;
    }
    // The element type and the count of each vector and matrix type.
    let shapes: HashMap<u32, (u32, u32)> = source
        .iter()
        .filter(|inst| matches!(inst.opcode, op::TYPE_VECTOR | op::TYPE_MATRIX))
        .map(|inst| (inst.operand(0), (inst.operand(1), inst.operand(2))))
        .collect();
    let mut out = writer(words)?;
    for inst in &source {
        if !is_inverse(inst) {
            out.emit(inst.opcode, inst.words);
            continue;
        }
        let (matrix, result, value) = (inst.operand(0), inst.operand(1), inst.operand(4));
        let (vector, size) = *shapes.get(&matrix)?;
        let (scalar, _) = *shapes.get(&vector)?;
        let mut elements = Vec::new();
        for column in 0..size {
            for row in 0..size {
                elements.push(out.value(op::COMPOSITE_EXTRACT, scalar, &[value, column, row]));
            }
        }
        let mut minors = Minors {
            scalar,
            size,
            elements,
            known: HashMap::default(),
        };
        let all = (1 << size) - 1;
        let determinant = minors.determinant(&mut out, all, all)?;
        let mut columns = vec![matrix, result];
        for column in 0..size {
            let mut rows = Vec::new();
            for row in 0..size {
                // Transposed: the part leaves out column `row` and row `column`.
                let (left, below) = (all & !(1 << row), all & !(1 << column));
                let mut cofactor = minors.determinant(&mut out, left, below)?;
                if (column + row) % 2 == 1 {
                    cofactor = out.value(op::NEGATE, scalar, &[cofactor]);
                }
                rows.push(out.value(op::DIVIDE, scalar, &[cofactor, determinant]));
            }
            columns.push(out.value(op::COMPOSITE_CONSTRUCT, vector, &rows));
        }
        out.emit(op::COMPOSITE_CONSTRUCT, &columns);
    }
    finished(out)
}

/// The module with image types naga takes. None says it is for shadows: naga works
/// out from the instructions what is compared, and panics at a variable that
/// already is. And each that is written has a format, which naga asks for and
/// Metal's shaders do not name.
fn simplify_images(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_INT: u32 = 21;
    const STORAGE: u32 = 2;
    const RGBA32_FLOAT: u32 = 1;
    const RGBA32_INT: u32 = 21;
    const RGBA32_UINT: u32 = 30;
    let mut out = writer(words)?;
    let mut integers = HashMap::default();
    for inst in &instructions(words)? {
        let mut operands = inst.words.to_vec();
        if inst.opcode == TYPE_INT {
            integers.insert(inst.operand(0), inst.operand(2) != 0);
        }
        if inst.opcode == op::TYPE_IMAGE {
            *operands.get_mut(3)? = 0;
            let format = operands.get_mut(7)?;
            if inst.operand(6) == STORAGE && *format == 0 {
                *format = match integers.get(&inst.operand(1)) {
                    None => RGBA32_FLOAT,
                    Some(true) => RGBA32_INT,
                    Some(false) => RGBA32_UINT,
                };
            }
        }
        out.emit(inst.opcode, &operands);
    }
    finished(out)
}

/// The module with its input attachments as textures, read where the pixel is.
/// Each subpass is a Metal pass of its own, so what the one before drew is there
/// to read.
/// shortcut: a subpass that reads what it draws itself gets what was there when
/// it began, use Metal's framebuffer fetch once a program does that.
fn fetch_attachments(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_FLOAT: u32 = 22;
    const CONSTANT: u32 = 43;
    const IMAGE_FETCH: u32 = 95;
    const IMAGE_READ: u32 = 98;
    const FLOAT_TO_INT: u32 = 110;
    const ADD_INT: u32 = 128;
    const SUBPASS_DATA: u32 = 6;
    const FLAT_IMAGE: u32 = 1;
    const SAMPLED: u32 = 1;
    const LOD: u32 = 2;
    const INPUT: u32 = 1;
    const BUILT_IN: u32 = 11;
    const FRAG_COORD: u32 = 15;
    const INPUT_ATTACHMENT_INDEX: u32 = 43;
    let source = instructions(words)?;
    let attachments: HashSet<u32> = source
        .iter()
        .filter(|inst| inst.opcode == op::TYPE_IMAGE && inst.operand(2) == SUBPASS_DATA)
        .map(|inst| inst.operand(0))
        .collect();
    if attachments.is_empty() {
        return None;
    }
    let vectors: HashMap<u32, (u32, u32)> = source
        .iter()
        .filter(|inst| inst.opcode == op::TYPE_VECTOR)
        .map(|inst| (inst.operand(0), (inst.operand(1), inst.operand(2))))
        .collect();
    let float = source.iter().find(|inst| inst.opcode == TYPE_FLOAT)?;
    let float = float.operand(0);
    let four = vectors.iter().find(|(_, shape)| **shape == (float, 4));
    let four = *four?.0;
    let made = value_types(&source);
    let reads = |inst: &Instruction<'_>| {
        let image = made.get(&inst.operand(2));
        inst.opcode == IMAGE_READ && image.is_some_and(|image| attachments.contains(image))
    };
    let first = source.iter().find(|inst| reads(inst))?;
    let (integer, _) = *vectors.get(made.get(&first.operand(3))?)?;
    let declared = source.iter().find(|inst| {
        inst.opcode == op::DECORATE && inst.operand(1) == BUILT_IN && inst.operand(2) == FRAG_COORD
    });

    let mut out = writer(words)?;
    let position = declared.map_or_else(|| out.id(), |inst| inst.operand(0));
    let (pointer, zero) = (out.id(), out.id());
    let (mut decorated, mut in_functions) = (declared.is_some(), false);
    for inst in &source {
        match inst.opcode {
            op::ENTRY_POINT if declared.is_none() => {
                out.emit(inst.opcode, &[inst.words, &[position]].concat());
            }
            op::DECORATE => {
                if !std::mem::replace(&mut decorated, true) {
                    out.emit(op::DECORATE, &[position, BUILT_IN, FRAG_COORD]);
                }
                if inst.operand(1) != INPUT_ATTACHMENT_INDEX {
                    out.emit(inst.opcode, inst.words);
                }
            }
            op::TYPE_IMAGE if attachments.contains(&inst.operand(0)) => {
                let mut operands = inst.words.to_vec();
                *operands.get_mut(2)? = FLAT_IMAGE;
                *operands.get_mut(6)? = SAMPLED;
                out.emit(inst.opcode, &operands);
            }
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                out.emit(CONSTANT, &[integer, zero, 0]);
                if declared.is_none() {
                    out.emit(op::TYPE_POINTER, &[pointer, INPUT, four]);
                    out.emit(op::VARIABLE, &[pointer, position, INPUT]);
                }
                out.emit(inst.opcode, inst.words);
            }
            IMAGE_READ if reads(inst) => {
                let place = *made.get(&inst.operand(3))?;
                let here = out.value(op::LOAD, four, &[position]);
                let mut corner = [0; 2];
                for (index, side) in (0..).zip(&mut corner) {
                    let side_float = out.value(op::COMPOSITE_EXTRACT, float, &[here, index]);
                    *side = out.value(FLOAT_TO_INT, integer, &[side_float]);
                }
                let corner = out.value(op::COMPOSITE_CONSTRUCT, place, &corner);
                let mut operands = inst.words.to_vec();
                *operands.get_mut(3)? = out.value(ADD_INT, place, &[corner, inst.operand(3)]);
                // A multisampled one names its sample here, and has no levels.
                if operands.len() == 4 {
                    operands.extend([LOD, zero]);
                }
                out.emit(IMAGE_FETCH, &operands);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// A fragment shader with each invocation a subgroup of its own. Apple's GPUs
/// put fragments of several triangles, instances and draws in one, and a shader
/// that picks one of them to write for all loses what the others had to say.
fn part_fragments(words: &[u32]) -> Option<Vec<u32>> {
    const FRAGMENT: u32 = 4;
    const TYPE_BOOL: u32 = 20;
    const CONSTANT_TRUE: u32 = 41;
    const CONSTANT: u32 = 43;
    const COPY_OBJECT: u32 = 83;
    const SELECT: u32 = 169;
    const BUILT_IN: u32 = 11;
    const SUBGROUP_SIZE: u32 = 36;
    const SUBGROUP_LOCAL_INVOCATION: u32 = 41;
    const ELECT: u32 = 333;
    const ALL_EQUAL: u32 = 336;
    const BALLOT: u32 = 339;
    const BALLOT_BIT_COUNT: u32 = 342;
    const EXCLUSIVE: u32 = 2;
    let source = instructions(words)?;
    let mut entries = source.iter().filter(|inst| inst.opcode == op::ENTRY_POINT);
    if !entries.all(|inst| inst.operand(0) == FRAGMENT)
        || !source.iter().any(|inst| (333..=364).contains(&inst.opcode))
        // One that counts by itself has to find the numbers the GPU gives.
        || source.iter().any(|inst| {
            inst.opcode == op::DECORATE
                && inst.operand(1) == BUILT_IN
                && matches!(inst.operand(2), SUBGROUP_SIZE | SUBGROUP_LOCAL_INVOCATION)
        })
    {
        return None;
    }
    let boolean = source.iter().find(|inst| inst.opcode == TYPE_BOOL)?;
    let boolean = boolean.operand(0);
    let ballot = source.iter().find(|inst| inst.opcode == BALLOT);
    let word = ballot.and_then(|ballot| {
        let is_type = |inst: &&Instruction<'_>| {
            inst.opcode == op::TYPE_VECTOR && inst.operand(0) == ballot.operand(0)
        };
        Some(source.iter().find(is_type)?.operand(1))
    });
    let mut out = writer(words)?;
    let (yes, zero, one) = (out.id(), out.id(), out.id());
    let mut in_functions = false;
    for inst in &source {
        let (ty, result, value) = (inst.operand(0), inst.operand(1), inst.operand(3));
        match inst.opcode {
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                out.emit(CONSTANT_TRUE, &[boolean, yes]);
                if let Some(word) = word {
                    out.emit(CONSTANT, &[word, zero, 0]);
                    out.emit(CONSTANT, &[word, one, 1]);
                }
                out.emit(inst.opcode, inst.words);
            }
            ELECT | ALL_EQUAL => out.emit(COPY_OBJECT, &[ty, result, yes]),
            BALLOT => {
                let bit = out.value(SELECT, word?, &[value, one, zero]);
                out.emit(
                    op::COMPOSITE_CONSTRUCT,
                    &[ty, result, bit, zero, zero, zero],
                );
            }
            BALLOT_BIT_COUNT if value == EXCLUSIVE => {
                out.emit(COPY_OBJECT, &[ty, result, zero]);
            }
            BALLOT_BIT_COUNT => {
                out.emit(op::COMPOSITE_EXTRACT, &[ty, result, inst.operand(4), 0]);
            }
            // All, any, broadcasts and shuffles: of one value.
            334 | 335 | 337 | 338 | 345..=348 => {
                out.emit(COPY_OBJECT, &[ty, result, value]);
            }
            // Arithmetic, with the invocation itself or without.
            349..=364 if value != EXCLUSIVE => {
                out.emit(COPY_OBJECT, &[ty, result, inst.operand(4)]);
            }
            340..=364 => return None,
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

const SELECTION_MERGE: u32 = 247;
const BRANCH: u32 = 249;
const BRANCH_CONDITIONAL: u32 = 250;
const SWITCH: u32 = 251;

/// The blocks that can follow one, with where each is in the instruction that
/// ends it.
fn targets(inst: &Instruction<'_>) -> Vec<(usize, u32)> {
    let places = match inst.opcode {
        BRANCH => vec![0],
        BRANCH_CONDITIONAL => vec![1, 2],
        // The default, then a label behind each literal.
        SWITCH => (1..inst.words.len()).step_by(2).collect(),
        _ => Vec::new(),
    };
    let target = |place| (place, inst.operand(place));
    places.into_iter().map(target).collect()
}

/// Every switch that a loop's end is reached from, left before the loop is.
/// naga writes both ways out as a `break`, which only leaves the switch.
fn leave_switches(words: &[u32]) -> Option<Vec<u32>> {
    let mut changed = leave_switch(words)?;
    while let Some(next) = leave_switch(&changed) {
        changed = next;
    }
    Some(changed)
}

/// One of them: a variable says that the loop ends too, and a test behind the
/// switch looks at it.
fn leave_switch(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_BOOL: u32 = 20;
    const CONSTANT_TRUE: u32 = 41;
    const CONSTANT_FALSE: u32 = 42;
    const LOOP_MERGE: u32 = 246;
    const FUNCTION_STORAGE: u32 = 7;
    let source = instructions(words)?;
    let mut next: HashMap<u32, Vec<u32>> = HashMap::default();
    // What follows a loop or a switch, or continues a loop: its first block.
    let mut ends: HashMap<u32, u32> = HashMap::default();
    // The first block of the function, the switch's own, and what follows it.
    let mut switches = Vec::new();
    let (mut first, mut here, mut merge) = (None, 0, 0);
    for inst in &source {
        match inst.opcode {
            op::FUNCTION => first = None,
            op::LABEL => {
                here = inst.operand(0);
                let _entry = first.get_or_insert(here);
            }
            SELECTION_MERGE => merge = inst.operand(0),
            LOOP_MERGE => {
                let _old = ends.insert(inst.operand(0), here);
                let _old = ends.insert(inst.operand(1), here);
            }
            BRANCH | BRANCH_CONDITIONAL | SWITCH => {
                if inst.opcode == SWITCH {
                    let _old = ends.insert(merge, here);
                    switches.push((first?, here, merge));
                }
                let after = targets(inst).into_iter().map(|(_, block)| block);
                let _old = next.insert(here, after.collect());
            }
            _ => {}
        }
    }
    let loops: HashSet<u32> = source
        .iter()
        .filter(|inst| inst.opcode == LOOP_MERGE)
        .map(|inst| inst.operand(0))
        .collect();
    // The innermost ones come last, and give theirs to the one around them.
    let found = switches.iter().rev().find_map(|&(first, header, merge)| {
        let (mut inside, mut left) = (HashSet::default(), vec![header]);
        let _new = inside.insert(header);
        let mut end = None;
        while let Some(block) = left.pop() {
            for &target in next.get(&block).into_iter().flatten() {
                let outside = ends.get(&target).is_some_and(|by| !inside.contains(by));
                if outside && loops.contains(&target) {
                    end = Some(target);
                } else if target != merge && !outside && inside.insert(target) {
                    left.push(target);
                }
            }
        }
        Some((first, header, merge, end?, inside))
    });
    let (first, header, merge, end, inside) = found?;

    let mut out = writer(words)?;
    let boolean = source.iter().find(|inst| inst.opcode == TYPE_BOOL);
    let boolean = boolean.map_or_else(|| out.id(), |inst| inst.operand(0));
    let (yes, no, pointer, ended) = (out.id(), out.id(), out.id(), out.id());
    let (test, leave) = (out.id(), out.id());
    let mut in_functions = false;
    here = 0;
    for inst in &source {
        match inst.opcode {
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                if !source.iter().any(|inst| inst.opcode == TYPE_BOOL) {
                    out.emit(TYPE_BOOL, &[boolean]);
                }
                out.emit(CONSTANT_TRUE, &[boolean, yes]);
                out.emit(CONSTANT_FALSE, &[boolean, no]);
                out.emit(op::TYPE_POINTER, &[pointer, FUNCTION_STORAGE, boolean]);
                out.emit(inst.opcode, inst.words);
            }
            op::LABEL => {
                here = inst.operand(0);
                if here == merge {
                    out.emit(op::LABEL, &[test]);
                    let ends = out.value(op::LOAD, boolean, &[ended]);
                    out.emit(SELECTION_MERGE, &[merge, 0]);
                    out.emit(BRANCH_CONDITIONAL, &[ends, leave, merge]);
                    out.emit(op::LABEL, &[leave]);
                    out.emit(BRANCH, &[end]);
                }
                out.emit(inst.opcode, inst.words);
                if here == first {
                    out.emit(op::VARIABLE, &[pointer, ended, FUNCTION_STORAGE]);
                }
            }
            SELECTION_MERGE if here == header => {
                out.emit(op::STORE, &[ended, no]);
                out.emit(inst.opcode, &[test, inst.operand(1)]);
            }
            BRANCH | BRANCH_CONDITIONAL | SWITCH if inside.contains(&here) => {
                let mut operands = inst.words.to_vec();
                let mut ending = None;
                for (place, target) in targets(inst) {
                    // The values the end takes from this block stay with it:
                    // naga stores them there, whichever way they go.
                    if target == end {
                        *operands.get_mut(place)? = *ending.get_or_insert_with(|| out.id());
                    } else if target == merge {
                        *operands.get_mut(place)? = test;
                    }
                }
                out.emit(inst.opcode, &operands);
                if let Some(ending) = ending {
                    out.emit(op::LABEL, &[ending]);
                    out.emit(op::STORE, &[ended, yes]);
                    out.emit(BRANCH, &[test]);
                }
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The type of each value. A value is made before it is used, so the first
/// instruction that has it in this place is the one that makes it.
fn value_types(source: &[Instruction<'_>]) -> HashMap<u32, u32> {
    let mut made = HashMap::default();
    for inst in source {
        if !matches!(inst.opcode, op::NAME | op::DECORATE | op::MEMBER_DECORATE) {
            made.entry(inst.operand(1)).or_insert(inst.operand(0));
        }
    }
    made
}

/// The parts of the types that have some.
enum Parts {
    Members(Vec<u32>),
    /// The type of the elements, and the constant that counts them.
    Elements(u32, u32),
}

/// Copy the logical value `from` as type `to`, whose parts have the same shape
/// but may have another layout, and return its id.
fn copy_logical(
    out: &mut Writer,
    types: &HashMap<u32, Parts>,
    counts: &HashMap<u32, u32>,
    (from, from_type): (u32, u32),
    to: u32,
) -> Option<u32> {
    if from_type == to {
        return Some(from);
    }
    let pairs: Vec<(u32, u32)> = match (types.get(&from_type)?, types.get(&to)?) {
        (Parts::Members(from), Parts::Members(to)) => {
            from.iter().copied().zip(to.iter().copied()).collect()
        }
        (Parts::Elements(from, count), Parts::Elements(to, _)) => {
            let count = usize::try_from(*counts.get(count)?).ok()?;
            vec![(*from, *to); count]
        }
        _ => return None,
    };
    let mut parts = Vec::with_capacity(pairs.len());
    for (index, (from_type, to)) in (0_u32..).zip(pairs) {
        let part = out.value(op::COMPOSITE_EXTRACT, from_type, &[from, index]);
        parts.push(copy_logical(out, types, counts, (part, from_type), to)?);
    }
    Some(out.value(op::COMPOSITE_CONSTRUCT, to, &parts))
}

/// What tells whether an invocation is a helper. naga has no word for that: the
/// function says no until [`with_helpers`] gives it its Metal body.
const HELPER_FUNCTION: &str = "wie_is_helper";

/// naga's Metal source, with the body of [`HELPER_FUNCTION`].
pub(super) fn with_helpers(source: String) -> String {
    let says = |what: &str| format!("bool {HELPER_FUNCTION}(\n) {{\n    return {what};\n}}");
    let empty = says("false");
    if source.contains(&empty) {
        source.replacen(&empty, &says("metal::simd_is_helper_thread()"), 1)
    } else {
        source
    }
}

/// A string as SPIR-V has it: bytes in words, and at least one zero.
fn words_of(text: &str) -> Vec<u32> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.resize((bytes.len() / 4 + 1) * 4, 0);
    let word = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap_or_default());
    bytes.chunks_exact(4).map(word).collect()
}

/// The module with the instructions naga lacks, or gets wrong, made of others.
fn replace_instructions(words: &[u32]) -> Option<Vec<u32>> {
    const UNDEFINED: u32 = 1;
    const TYPE_BOOL: u32 = 20;
    const TYPE_ARRAY: u32 = 28;
    const TYPE_STRUCT: u32 = 30;
    const CONSTANT: u32 = 43;
    const CONSTANT_TRUE: u32 = 41;
    const CONSTANT_FALSE: u32 = 42;
    const CONSTANT_NULL: u32 = 46;
    const COPY_OBJECT: u32 = 83;
    const BITCAST: u32 = 124;
    const ADD: u32 = 128;
    const REMAINDER: u32 = 138;
    const MODULO: u32 = 139;
    const COPY_LOGICAL: u32 = 400;
    const BUILT_IN: u32 = 11;
    const HELPER_INVOCATION: u32 = 23;
    const FUNCTION_END: u32 = 56;
    const RETURN_VALUE: u32 = 254;
    let source = instructions(words)?;
    let mut types = HashMap::default();
    let mut counts = HashMap::default();
    // What `gl_HelperInvocation` reads.
    let mut helper = None;
    let made = value_types(&source);
    for inst in &source {
        match inst.opcode {
            TYPE_ARRAY => {
                let parts = Parts::Elements(inst.operand(1), inst.operand(2));
                types.insert(inst.operand(0), parts);
            }
            TYPE_STRUCT => {
                let parts = Parts::Members(inst.words.get(1..)?.to_vec());
                types.insert(inst.operand(0), parts);
            }
            op::DECORATE => {
                if inst.operand(1) == BUILT_IN && inst.operand(2) == HELPER_INVOCATION {
                    helper = Some(inst.operand(0));
                }
            }
            CONSTANT => {
                counts.insert(inst.operand(1), inst.operand(2));
            }
            _ => {}
        }
    }

    let mut out = writer(words)?;
    let is_helper_invocation = out.id();
    let (mut named, mut in_functions) = (helper.is_none(), false);
    let is_helper = |id: u32| Some(id) == helper;
    for inst in &source {
        let (ty, result) = (inst.operand(0), inst.operand(1));
        match inst.opcode {
            op::DECORATE if !std::mem::replace(&mut named, true) => {
                let name = words_of(HELPER_FUNCTION);
                out.emit(op::NAME, &[&[is_helper_invocation], &*name].concat());
                if !is_helper(ty) {
                    out.emit(inst.opcode, inst.words);
                }
            }
            op::DECORATE if is_helper(ty) => {}
            op::VARIABLE if is_helper(result) => {}
            op::ENTRY_POINT => {
                let mut operands = inst.words.to_vec();
                operands.retain(|id| !is_helper(*id));
                out.emit(inst.opcode, &operands);
            }
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                // naga makes this a constant, which it then refuses in a function.
                for inst in source.iter().filter(|inst| inst.opcode == UNDEFINED) {
                    out.emit(CONSTANT_NULL, inst.words);
                }
                if helper.is_some() {
                    let boolean = source.iter().find(|inst| inst.opcode == TYPE_BOOL)?;
                    let boolean = boolean.operand(0);
                    let (never, signature, label) = (out.id(), out.id(), out.id());
                    out.emit(CONSTANT_FALSE, &[boolean, never]);
                    out.emit(op::TYPE_FUNCTION, &[signature, boolean]);
                    let function = [boolean, is_helper_invocation, 0, signature];
                    out.emit(op::FUNCTION, &function);
                    out.emit(op::LABEL, &[label]);
                    out.emit(RETURN_VALUE, &[never]);
                    out.emit(FUNCTION_END, &[]);
                }
                out.emit(inst.opcode, inst.words);
            }
            UNDEFINED => {}
            op::LOAD if is_helper(inst.operand(2)) => {
                out.emit(op::FUNCTION_CALL, &[ty, result, is_helper_invocation]);
            }
            // The sign of the divisor, where a remainder has the dividend's.
            MODULO => {
                let (value, by) = (inst.operand(2), inst.operand(3));
                let rest = out.value(REMAINDER, ty, &[value, by]);
                let above = out.value(ADD, ty, &[rest, by]);
                out.emit(REMAINDER, &[ty, result, above, by]);
            }
            // The first or last bit set: naga gives the result the operand's type.
            op::EXT_INST if matches!(inst.operand(3), 73..=75) => {
                let from = *made.get(&inst.operand(4))?;
                let operands = inst.words.get(2..)?;
                if from == ty {
                    out.emit(inst.opcode, inst.words);
                } else {
                    let bit = out.value(op::EXT_INST, from, operands);
                    out.emit(BITCAST, &[ty, result, bit]);
                }
            }
            // Operations over a subgroup: naga panics when their operand is from
            // inside a loop that ended, unless something used it here before.
            334..=339 | 345..=364 => {
                let at = if inst.opcode < 349 { 3 } else { 4 };
                let mut operands = inst.words.to_vec();
                let operand = operands.get_mut(at)?;
                let is_true = |made: &Instruction<'_>| {
                    made.opcode == CONSTANT_TRUE && made.operand(1) == inst.operand(at)
                };
                if !source.iter().any(is_true) {
                    *operand = out.value(COPY_OBJECT, *made.get(operand)?, &[*operand]);
                }
                out.emit(inst.opcode, &operands);
            }
            COPY_LOGICAL => {
                let from = inst.operand(2);
                let value = (from, *made.get(&from)?);
                let copy = copy_logical(&mut out, &types, &counts, value, ty)?;
                out.emit(COPY_OBJECT, &[ty, result, copy]);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The module with each `OpGroupNonUniformBallotBitCount` made of bit operations.
/// A ballot has one word that counts: Apple's GPUs run 32 invocations at once.
fn count_ballots(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_INT: u32 = 21;
    const CONSTANT: u32 = 43;
    const SUBTRACT: u32 = 130;
    const SHIFT_LEFT: u32 = 196;
    const AND: u32 = 199;
    const COUNT_BITS: u32 = 205;
    const BALLOT_BIT_COUNT: u32 = 342;
    const INPUT: u32 = 1;
    const BUILT_IN: u32 = 11;
    const FLAT: u32 = 14;
    const SUBGROUP_LOCAL_INVOCATION: u32 = 41;
    const REDUCE: u32 = 0;
    const INCLUSIVE: u32 = 1;
    let source = instructions(words)?;
    if !source.iter().any(|inst| inst.opcode == BALLOT_BIT_COUNT) {
        return None;
    }
    let is_index = |inst: &&Instruction<'_>| {
        inst.opcode == op::DECORATE
            && inst.operand(1) == BUILT_IN
            && inst.operand(2) == SUBGROUP_LOCAL_INVOCATION
    };
    let declared = source.iter().find(is_index).map(|inst| inst.operand(0));
    let word = source
        .iter()
        .find(|inst| inst.opcode == TYPE_INT && inst.words.get(1..) == Some(&[32, 0]))?
        .operand(0);

    let mut out = writer(words)?;
    let index = declared.unwrap_or_else(|| out.id());
    let (pointer, one, two) = (out.id(), out.id(), out.id());
    let (mut decorated, mut in_functions) = (declared.is_some(), false);
    for inst in &source {
        match inst.opcode {
            op::ENTRY_POINT if declared.is_none() => {
                out.emit(inst.opcode, &[inst.words, &[index]].concat());
            }
            op::DECORATE if !std::mem::replace(&mut decorated, true) => {
                out.emit(op::DECORATE, &[index, BUILT_IN, SUBGROUP_LOCAL_INVOCATION]);
                out.emit(op::DECORATE, &[index, FLAT]);
                out.emit(inst.opcode, inst.words);
            }
            op::FUNCTION if !std::mem::replace(&mut in_functions, true) => {
                out.emit(CONSTANT, &[word, one, 1]);
                out.emit(CONSTANT, &[word, two, 2]);
                if declared.is_none() {
                    out.emit(op::TYPE_POINTER, &[pointer, INPUT, word]);
                    out.emit(op::VARIABLE, &[pointer, index, INPUT]);
                }
                out.emit(inst.opcode, inst.words);
            }
            BALLOT_BIT_COUNT => {
                let (ty, result) = (inst.operand(0), inst.operand(1));
                let (group, ballot) = (inst.operand(3), inst.operand(4));
                let mut bits = out.value(op::COMPOSITE_EXTRACT, word, &[ballot, 0]);
                if group != REDUCE {
                    // The invocations before this one, with it or without.
                    let first = if group == INCLUSIVE { two } else { one };
                    let own = out.value(op::LOAD, word, &[index]);
                    let bit = out.value(SHIFT_LEFT, word, &[first, own]);
                    let before = out.value(SUBTRACT, word, &[bit, one]);
                    bits = out.value(AND, word, &[bits, before]);
                }
                out.emit(COUNT_BITS, &[ty, result, bits]);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// How many operands of `opcode`, from the first, are ids of values: enough for
/// everything that can take a scalar. The others may be plain numbers.
fn value_operands(opcode: u32) -> usize {
    match opcode {
        // Switch, BranchConditional, ReturnValue.
        250 | 251 | 254 => 1,
        op::STORE => 2,
        // Calls, chains, composites, arithmetic, comparisons, Phi.
        op::FUNCTION_CALL | op::ACCESS_CHAIN | 66 | op::COMPOSITE_CONSTRUCT | 109..=205 | 245 => {
            usize::MAX
        }
        _ => 0,
    }
}

/// The module with its `OpSpecConstantOp`s worked out where they are used: naga
/// has constants that a pipeline sets, but no operations between them outside a
/// function.
fn inline_constant_operations(words: &[u32]) -> Option<Vec<u32>> {
    let source = instructions(words)?;
    let operations: Vec<_> = source
        .iter()
        .filter(|inst| inst.opcode == op::SPEC_CONSTANT_OP)
        .collect();
    if operations.is_empty() {
        return None;
    }
    let mut out = writer(words)?;
    // The id of each operation in the function being written.
    let mut here: HashMap<u32, u32> = HashMap::default();
    let mut at_start = false;
    for inst in &source {
        match inst.opcode {
            op::SPEC_CONSTANT_OP => continue,
            op::FUNCTION => {
                here.clear();
                at_start = true;
            }
            // Variables come first in a function.
            op::FUNCTION_PARAMETER | op::LABEL | op::VARIABLE => {}
            _ if std::mem::replace(&mut at_start, false) => {
                for operation in &operations {
                    let mut operands = operation.words.get(3..)?.to_vec();
                    for operand in &mut operands {
                        *operand = here.get(operand).copied().unwrap_or(*operand);
                    }
                    let id = out.value(operation.operand(2), operation.operand(0), &operands);
                    here.insert(operation.operand(1), id);
                }
            }
            _ => {}
        }
        let mut operands = inst.words.to_vec();
        for operand in operands.iter_mut().take(value_operands(inst.opcode)) {
            *operand = here.get(operand).copied().unwrap_or(*operand);
        }
        out.emit(inst.opcode, &operands);
    }
    finished(out)
}

/// The second component of a texel that stands for an atomic operation on one:
/// this, plus the operation's place in [`atomic_function`].
const ATOMIC_MARK: u32 = 0x5749_4500;

/// The operation a texel marked by [`mark_atomics`] stands for.
pub(super) fn atomic_function(mark: u32) -> Option<naga::AtomicFunction> {
    use naga::AtomicFunction as F;
    Some(match mark.checked_sub(ATOMIC_MARK)? {
        // The opcodes from `OpAtomicIAdd` on.
        0 => F::Add,
        1 => F::Subtract,
        2 | 3 => F::Min,
        4 | 5 => F::Max,
        6 => F::And,
        7 => F::InclusiveOr,
        8 => F::ExclusiveOr,
        _ => return None,
    })
}

/// The module where an atomic operation on a texel is a write of a marked texel,
/// for naga has the operation but does not read it from SPIR-V. The module it
/// makes then gets the operation back.
///
/// shortcut: a result that is used is read just before the operation, so another
/// invocation can come in between; naga's operation has no result.
fn mark_atomics(words: &[u32]) -> Option<Vec<u32>> {
    const CONSTANT: u32 = 43;
    const TEXEL_POINTER: u32 = 60;
    const IMAGE_READ: u32 = 98;
    const IMAGE_STORAGE: u32 = 11;
    const ATOMIC_ADD: u32 = 234;
    const ATOMIC_XOR: u32 = 242;
    let source = instructions(words)?;
    let made = value_types(&source);
    // Each pointer to a texel: the image variable and the coordinates.
    let texels: HashMap<u32, (u32, u32)> = source
        .iter()
        .filter(|inst| inst.opcode == TEXEL_POINTER)
        .map(|inst| (inst.operand(1), (inst.operand(2), inst.operand(3))))
        .collect();
    let is_marked = |inst: &Instruction<'_>| {
        (ATOMIC_ADD..=ATOMIC_XOR).contains(&inst.opcode) && texels.contains_key(&inst.operand(2))
    };
    let first = source.iter().find(|inst| is_marked(inst))?;
    let scalar = first.operand(0);
    let used: HashSet<u32> = source
        .iter()
        .flat_map(|inst| inst.words.iter().take(value_operands(inst.opcode)))
        .copied()
        .collect();
    let pointees: HashMap<u32, u32> = source
        .iter()
        .filter(|inst| inst.opcode == op::TYPE_POINTER)
        .map(|inst| (inst.operand(0), inst.operand(2)))
        .collect();

    let mut out = writer(words)?;
    let vector = out.id();
    let mut marks: HashMap<u32, u32> = HashMap::default();
    for inst in &source {
        match inst.opcode {
            op::FUNCTION if marks.is_empty() => {
                out.emit(op::TYPE_VECTOR, &[vector, scalar, 4]);
                for opcode in ATOMIC_ADD..=ATOMIC_XOR {
                    let mark = ATOMIC_MARK + (opcode - ATOMIC_ADD);
                    marks.insert(opcode, out.value(CONSTANT, scalar, &[mark]));
                }
                out.emit(inst.opcode, inst.words);
            }
            TEXEL_POINTER => {}
            op::TYPE_POINTER if inst.operand(1) == IMAGE_STORAGE => {}
            _ if is_marked(inst) => {
                if inst.operand(0) != scalar {
                    return None;
                }
                let (image, coordinate) = *texels.get(&inst.operand(2))?;
                let mark = *marks.get(&inst.opcode)?;
                let ty = *pointees.get(made.get(&image)?)?;
                let image = out.value(op::LOAD, ty, &[image]);
                if used.contains(&inst.operand(1)) {
                    let texel = out.value(IMAGE_READ, vector, &[image, coordinate]);
                    let operands = [scalar, inst.operand(1), texel, 0];
                    out.emit(op::COMPOSITE_EXTRACT, &operands);
                }
                let texel = [inst.operand(5), mark, mark, mark];
                let texel = out.value(op::COMPOSITE_CONSTRUCT, vector, &texel);
                out.emit(op::IMAGE_WRITE, &[image, coordinate, texel]);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The module where a vector the workgroup shares, or each of an array of them,
/// is an array of its components when an atomic operation reaches one of those:
/// neither naga nor Metal has an atomic component.
///
/// shortcut: only vectors in shared memory, reached from the function that uses
/// them; one in a buffer needs its layout kept, add it once a shader has one.
fn split_atomic_vectors(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_ARRAY: u32 = 28;
    const CONSTANT: u32 = 43;
    const WORKGROUP: u32 = 4;
    /// `OpAtomicLoad` to `OpAtomicXor`; only the store has no result.
    const ATOMICS: std::ops::RangeInclusive<u32> = 227..=242;
    const ATOMIC_STORE: u32 = 228;
    let source = instructions(words)?;
    let types: HashMap<u32, &Instruction<'_>> = source
        .iter()
        .filter(|inst| matches!(inst.opcode, op::TYPE_VECTOR | TYPE_ARRAY | op::TYPE_POINTER))
        .map(|inst| (inst.operand(0), inst))
        .collect();
    // Each shared variable made of vectors: the vector, and the length of the
    // array when it is in one.
    let shared: HashMap<u32, (&Instruction<'_>, Option<u32>)> = source
        .iter()
        .filter(|inst| inst.opcode == op::VARIABLE && inst.operand(2) == WORKGROUP)
        .filter_map(|inst| {
            let held = types.get(&types.get(&inst.operand(0))?.operand(2))?;
            let (vector, length) = match held.opcode {
                TYPE_ARRAY => (*types.get(&held.operand(1))?, Some(held.operand(2))),
                _ => (*held, None),
            };
            (vector.opcode == op::TYPE_VECTOR).then_some((inst.operand(1), (vector, length)))
        })
        .collect();
    // Each pointer into one: the variable, and whether it is to a component.
    let mut pointers: HashMap<u32, (u32, bool)> = HashMap::default();
    for inst in source.iter().filter(|inst| inst.opcode == op::ACCESS_CHAIN) {
        if let Some((_, length)) = shared.get(&inst.operand(2)) {
            let indices = inst.words.len().checked_sub(3)?;
            let component = indices > usize::from(length.is_some());
            pointers.insert(inst.operand(1), (inst.operand(2), component));
        }
    }
    let split: HashSet<u32> = source
        .iter()
        .filter(|inst| ATOMICS.contains(&inst.opcode))
        .filter_map(|inst| {
            let at = if inst.opcode == ATOMIC_STORE { 0 } else { 2 };
            let (variable, component) = pointers.get(&inst.operand(at))?;
            component.then_some(*variable)
        })
        .collect();
    if split.is_empty() {
        return None;
    }

    let mut out = writer(words)?;
    // The pointers to a component and to all of them, and the indices, by
    // variable.
    let mut made: HashMap<u32, (u32, u32, Vec<u32>)> = HashMap::default();
    for inst in &source {
        // The variable a load or a store takes a whole vector of.
        let whole = |pointer: u32| match pointers.get(&pointer) {
            Some((variable, false)) if split.contains(variable) => Some(*variable),
            None if split.contains(&pointer) => Some(pointer),
            _ => None,
        };
        match inst.opcode {
            op::VARIABLE if split.contains(&inst.operand(1)) => {
                let (vector, length) = shared.get(&inst.operand(1))?;
                let (scalar, count) = (vector.operand(1), vector.operand(2));
                let mut indices = Vec::new();
                for index in 0..count {
                    indices.push(out.value(CONSTANT, scalar, &[index]));
                }
                let count = out.value(CONSTANT, scalar, &[count]);
                let mut define = |opcode, operands: &[u32]| {
                    let id = out.id();
                    out.emit(opcode, &[&[id], operands].concat());
                    id
                };
                let parts = define(TYPE_ARRAY, &[scalar, count]);
                let to_one = define(op::TYPE_POINTER, &[WORKGROUP, scalar]);
                let to_all = define(op::TYPE_POINTER, &[WORKGROUP, parts]);
                let ty = match length {
                    Some(length) => {
                        let array = define(TYPE_ARRAY, &[parts, *length]);
                        define(op::TYPE_POINTER, &[WORKGROUP, array])
                    }
                    None => to_all,
                };
                out.emit(inst.opcode, &[ty, inst.operand(1), WORKGROUP]);
                made.insert(inst.operand(1), (to_one, to_all, indices));
            }
            op::ACCESS_CHAIN if whole(inst.operand(1)).is_some() => {
                let (_, to_all, _) = made.get(&inst.operand(2))?;
                let rest = inst.words.get(1..)?;
                out.emit(inst.opcode, &[&[*to_all], rest].concat());
            }
            op::LOAD if let Some(variable) = whole(inst.operand(2)) => {
                let (vector, _) = shared.get(&variable)?;
                let (to_one, _, indices) = made.get(&variable)?;
                let mut vector_of = vec![inst.operand(0), inst.operand(1)];
                for index in indices {
                    let one = out.value(op::ACCESS_CHAIN, *to_one, &[inst.operand(2), *index]);
                    vector_of.push(out.value(op::LOAD, vector.operand(1), &[one]));
                }
                out.emit(op::COMPOSITE_CONSTRUCT, &vector_of);
            }
            op::STORE if let Some(variable) = whole(inst.operand(0)) => {
                let (vector, _) = shared.get(&variable)?;
                let (to_one, _, indices) = made.get(&variable)?;
                for (place, index) in (0..).zip(indices) {
                    let from = [inst.operand(1), place];
                    let value = out.value(op::COMPOSITE_EXTRACT, vector.operand(1), &from);
                    let one = out.value(op::ACCESS_CHAIN, *to_one, &[inst.operand(0), *index]);
                    out.emit(op::STORE, &[one, value]);
                }
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The module where an element of an array of images is read and written by a
/// function that takes the one image: naga does neither through an index.
fn lend_elements(words: &[u32]) -> Option<Vec<u32>> {
    const TYPE_VOID: u32 = 19;
    const IMAGE_FETCH: u32 = 95;
    const IMAGE_READ: u32 = 98;
    const RETURN: u32 = 253;
    const RETURN_VALUE: u32 = 254;
    const FUNCTION_END: u32 = 56;
    let source = instructions(words)?;
    let images = Images::new(&source);
    let made = value_types(&source);
    let elements: HashSet<u32> = source
        .iter()
        .filter(|inst| {
            inst.opcode == op::ACCESS_CHAIN && images.pointers.contains(&inst.operand(0))
        })
        .map(|inst| inst.operand(1))
        .collect();
    // Each image loaded from one: its type and the element.
    let loads: HashMap<u32, (u32, u32)> = source
        .iter()
        .filter(|inst| inst.opcode == op::LOAD && elements.contains(&inst.operand(2)))
        .map(|inst| (inst.operand(1), (inst.operand(0), inst.operand(2))))
        .collect();
    // Where such an instruction has its image.
    let place = |inst: &Instruction<'_>| {
        let at = match inst.opcode {
            IMAGE_FETCH | IMAGE_READ => 2,
            op::IMAGE_WRITE => 0,
            _ => return None,
        };
        loads.contains_key(&inst.operand(at)).then_some(at)
    };
    let void = source.iter().find(|inst| inst.opcode == TYPE_VOID)?;
    let void = void.operand(0);

    // One function for each: they are small, and Metal's compiler inlines them.
    let mut out = writer(words)?;
    let mut later = Writer {
        words: Vec::new(),
        next: 0,
    };
    let mut functions = Vec::new();
    for inst in &source {
        let Some(at) = place(inst) else {
            continue;
        };
        let (image_type, element) = *loads.get(&inst.operand(at))?;
        let returned = if at == 0 { void } else { inst.operand(0) };
        // The element, then the coordinates and what else has a type. The fourth
        // word of a read, or of a write, says which operands follow.
        let mut arguments = vec![element];
        let mut types = vec![*made.get(&element)?];
        let mut parameters = vec![out.id()];
        let mut body = inst.words.to_vec();
        for (index, operand) in body.iter_mut().enumerate().skip(at + 1) {
            if index == at + if at == 0 { 3 } else { 2 } {
                continue;
            }
            arguments.push(*operand);
            types.push(*made.get(operand)?);
            *operand = out.id();
            parameters.push(*operand);
        }
        let (ty, function) = (out.id(), out.id());
        let (label, image, value) = (out.id(), out.id(), out.id());
        functions.push((ty, function, returned, types.clone(), arguments));
        later.emit(op::FUNCTION, &[returned, function, 0, ty]);
        for (ty, id) in types.iter().zip(&parameters) {
            later.emit(op::FUNCTION_PARAMETER, &[*ty, *id]);
        }
        later.emit(op::LABEL, &[label]);
        later.emit(op::LOAD, &[image_type, image, *parameters.first()?]);
        *body.get_mut(at)? = image;
        if at == 0 {
            later.emit(inst.opcode, &body);
            later.emit(RETURN, &[]);
        } else {
            *body.get_mut(1)? = value;
            later.emit(inst.opcode, &body);
            later.emit(RETURN_VALUE, &[value]);
        }
        later.emit(FUNCTION_END, &[]);
    }
    if functions.is_empty() {
        return None;
    }

    let mut in_functions = false;
    let mut next = functions.iter();
    for inst in &source {
        if inst.opcode == op::FUNCTION && !std::mem::replace(&mut in_functions, true) {
            for (ty, _, returned, types, _) in &functions {
                out.emit(op::TYPE_FUNCTION, &[&[*ty, *returned], &types[..]].concat());
            }
        }
        if let Some(at) = place(inst) {
            let (_, function, returned, _, arguments) = next.next()?;
            let result = if at == 0 { out.id() } else { inst.operand(1) };
            let call = [&[*returned, result, *function], &arguments[..]].concat();
            out.emit(op::FUNCTION_CALL, &call);
        } else {
            out.emit(inst.opcode, inst.words);
        }
    }
    out.words.extend(later.words);
    finished(out)
}

/// The images of a module, and how its functions pass them on.
struct Images {
    /// The types of pointers to one image.
    pointers: HashSet<u32>,
    /// Each function's parameters: type and id.
    parameters: HashMap<u32, Vec<(u32, u32)>>,
    /// Each function's return type.
    returns: HashMap<u32, u32>,
}

impl Images {
    fn new(source: &[Instruction<'_>]) -> Self {
        let mut found = Self {
            pointers: HashSet::default(),
            parameters: HashMap::default(),
            returns: HashMap::default(),
        };
        let mut images = HashSet::default();
        let mut function = 0;
        for inst in source {
            match inst.opcode {
                op::TYPE_IMAGE => {
                    images.insert(inst.operand(0));
                }
                op::TYPE_POINTER
                    if inst.operand(1) == UNIFORM_CONSTANT && images.contains(&inst.operand(2)) =>
                {
                    found.pointers.insert(inst.operand(0));
                }
                op::FUNCTION => {
                    function = inst.operand(1);
                    found.returns.insert(function, inst.operand(0));
                    found.parameters.insert(function, Vec::new());
                }
                op::FUNCTION_PARAMETER => {
                    let parameters = found.parameters.entry(function).or_default();
                    parameters.push((inst.operand(0), inst.operand(1)));
                }
                _ => {}
            }
        }
        found
    }

    /// Declare the type of `function` again, with other parameter types.
    fn retype(&self, out: &mut Writer, function: u32, parameters: &[u32]) -> Option<u32> {
        let id = out.id();
        let returned = *self.returns.get(&function)?;
        out.emit(op::TYPE_FUNCTION, &[&[id, returned], parameters].concat());
        Some(id)
    }
}

/// The module where a function that is given an element of an array of images is
/// given its index instead. naga follows an image to its variable only through
/// one access, or one call.
///
/// shortcut: the calls of the function must all index the same array, and the
/// function not pass the image on; copy the function per array when a program
/// needs more.
fn pass_indices(words: &[u32]) -> Option<Vec<u32>> {
    let source = instructions(words)?;
    let images = Images::new(&source);
    // Each element pointer: its type, its array and its index.
    let elements: HashMap<u32, (u32, u32, u32)> = source
        .iter()
        .filter(|inst| {
            inst.opcode == op::ACCESS_CHAIN
                && inst.words.len() == 4
                && images.pointers.contains(&inst.operand(0))
        })
        .map(|inst| {
            let (pointer, id) = (inst.operand(0), inst.operand(1));
            (id, (pointer, inst.operand(2), inst.operand(3)))
        })
        .collect();
    let mut index_types: HashMap<u32, u32> = elements.values().map(|e| (e.2, 0)).collect();
    // Constants, loads and whatever else makes an index name their type first.
    for inst in source.iter().filter(|inst| inst.words.len() > 2) {
        if let Some(ty) = index_types.get_mut(&inst.operand(1))
            && !matches!(inst.opcode, op::DECORATE | op::MEMBER_DECORATE | op::STORE)
        {
            *ty = inst.operand(0);
        }
    }
    // The array behind each such parameter, and the type of the index.
    let mut changed: HashMap<u32, (u32, u32, u32)> = HashMap::default();
    for call in source.iter().filter(|i| i.opcode == op::FUNCTION_CALL) {
        let parameters = images.parameters.get(&call.operand(2))?;
        for ((_, parameter), argument) in parameters.iter().zip(call.words.get(3..)?) {
            let Some((pointer, array, index)) = elements.get(argument) else {
                if changed.contains_key(parameter) {
                    return None;
                }
                continue;
            };
            let place = (*pointer, *array, *index_types.get(index)?);
            if *changed.entry(*parameter).or_insert(place) != place {
                return None;
            }
        }
    }
    if changed.is_empty() {
        return None;
    }

    let mut out = writer(words)?;
    let mut types: Option<HashMap<u32, u32>> = None;
    for inst in &source {
        match inst.opcode {
            op::FUNCTION => {
                if types.is_none() {
                    let mut made = HashMap::default();
                    for (function, parameters) in &images.parameters {
                        if parameters.iter().any(|(_, id)| changed.contains_key(id)) {
                            let list: Vec<u32> = parameters
                                .iter()
                                .map(|(ty, id)| changed.get(id).map_or(*ty, |place| place.2))
                                .collect();
                            made.insert(*function, images.retype(&mut out, *function, &list)?);
                        }
                    }
                    types = Some(made);
                }
                let mut operands = inst.words.to_vec();
                if let Some(ty) = types.as_ref()?.get(&inst.operand(1)) {
                    *operands.get_mut(3)? = *ty;
                }
                out.emit(inst.opcode, &operands);
            }
            op::FUNCTION_PARAMETER if changed.contains_key(&inst.operand(1)) => {
                let (_, _, index) = changed.get(&inst.operand(1))?;
                out.emit(inst.opcode, &[*index, inst.operand(1)]);
            }
            op::LOAD if changed.contains_key(&inst.operand(2)) => {
                let (pointer, array, _) = *changed.get(&inst.operand(2))?;
                let element = out.value(op::ACCESS_CHAIN, pointer, &[array, inst.operand(2)]);
                out.emit(op::LOAD, &[inst.operand(0), inst.operand(1), element]);
            }
            op::FUNCTION_CALL => {
                let parameters = images.parameters.get(&inst.operand(2))?;
                let mut operands = inst.words.to_vec();
                for ((_, id), argument) in parameters.iter().zip(operands.iter_mut().skip(3)) {
                    if changed.contains_key(id) {
                        *argument = elements.get(argument)?.2;
                    }
                }
                out.emit(inst.opcode, &operands);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}

/// The module where an image that is both compared against a depth and read for
/// its value is two images. Metal's shaders have a type for each, and naga gives
/// a variable one of them.
fn split_comparisons(words: &[u32]) -> Option<Vec<u32>> {
    #[derive(Clone, Copy, Default, PartialEq)]
    struct Uses {
        compared: bool,
        read: bool,
    }
    let source = instructions(words)?;
    let images = Images::new(&source);
    // What is sampled by an instruction with a depth to compare against.
    let compared: HashSet<u32> = source
        .iter()
        .filter(|inst| matches!(inst.opcode, 89 | 90 | 93 | 94 | 97))
        .map(|inst| inst.operand(2))
        .collect();
    if compared.is_empty() {
        return None;
    }
    let is_compared = |inst: &Instruction<'_>| {
        inst.opcode == op::SAMPLED_IMAGE && compared.contains(&inst.operand(1))
    };
    let mut uses: HashMap<u32, Uses> = source
        .iter()
        .filter(|inst| {
            matches!(inst.opcode, op::VARIABLE | op::FUNCTION_PARAMETER)
                && images.pointers.contains(&inst.operand(0))
        })
        .map(|inst| (inst.operand(1), Uses::default()))
        .collect();
    // Each loaded image, its type and where it is from.
    let loads: HashMap<u32, (u32, u32)> = source
        .iter()
        .filter(|inst| inst.opcode == op::LOAD && uses.contains_key(&inst.operand(2)))
        .map(|inst| (inst.operand(1), (inst.operand(0), inst.operand(2))))
        .collect();
    for inst in &source {
        if matches!(inst.opcode, op::LOAD | op::NAME | op::DECORATE) {
            continue;
        }
        // The image is the third word of everything that uses one, and the first
        // of a write.
        let image = if inst.opcode == op::IMAGE_WRITE { 0 } else { 2 };
        if let Some((_, from)) = loads.get(&inst.operand(image))
            && let Some(uses) = uses.get_mut(from)
        {
            if is_compared(inst) {
                uses.compared = true;
            } else {
                uses.read = true;
            }
        }
    }
    let calls: Vec<_> = source
        .iter()
        .filter(|inst| inst.opcode == op::FUNCTION_CALL)
        .collect();
    loop {
        let before = uses.clone();
        for call in &calls {
            let parameters = images.parameters.get(&call.operand(2))?;
            for ((_, parameter), argument) in parameters.iter().zip(call.words.get(3..)?) {
                let inside = uses.get(parameter).copied().unwrap_or_default();
                if let Some(uses) = uses.get_mut(argument) {
                    uses.compared |= inside.compared;
                    uses.read |= inside.read;
                }
            }
        }
        if uses == before {
            break;
        }
    }
    let mut out = writer(words)?;
    let mut halves: HashMap<u32, u32> = HashMap::default();
    for inst in &source {
        if matches!(inst.opcode, op::VARIABLE | op::FUNCTION_PARAMETER)
            && uses
                .get(&inst.operand(1))
                .is_some_and(|uses| uses.compared && uses.read)
        {
            halves.insert(inst.operand(1), out.id());
        }
    }
    if halves.is_empty() {
        return None;
    }

    let mut types: Option<HashMap<u32, u32>> = None;
    for inst in &source {
        match inst.opcode {
            op::VARIABLE | op::FUNCTION_PARAMETER => {
                out.emit(inst.opcode, inst.words);
                if let Some(half) = halves.get(&inst.operand(1)) {
                    let mut operands = inst.words.to_vec();
                    *operands.get_mut(1)? = *half;
                    out.emit(inst.opcode, &operands);
                }
            }
            op::ENTRY_POINT => {
                // As for the samplers: too many ids do no harm.
                let mut operands = inst.words.to_vec();
                operands.extend(inst.words.iter().filter_map(|id| halves.get(id)).copied());
                out.emit(inst.opcode, &operands);
            }
            op::DECORATE => {
                out.emit(inst.opcode, inst.words);
                if let Some(half) = halves.get(&inst.operand(0)) {
                    let mut operands = inst.words.to_vec();
                    *operands.first_mut()? = *half;
                    if inst.operand(1) == decoration::BINDING {
                        *operands.get_mut(2)? |= DEPTH_HALF;
                    }
                    out.emit(inst.opcode, &operands);
                }
            }
            op::FUNCTION => {
                if types.is_none() {
                    let mut made = HashMap::default();
                    for (function, parameters) in &images.parameters {
                        if parameters.iter().any(|(_, id)| halves.contains_key(id)) {
                            let mut list = Vec::new();
                            for (ty, id) in parameters {
                                let count = if halves.contains_key(id) { 2 } else { 1 };
                                list.extend(std::iter::repeat_n(*ty, count));
                            }
                            made.insert(*function, images.retype(&mut out, *function, &list)?);
                        }
                    }
                    types = Some(made);
                }
                let mut operands = inst.words.to_vec();
                if let Some(ty) = types.as_ref()?.get(&inst.operand(1)) {
                    *operands.get_mut(3)? = *ty;
                }
                out.emit(inst.opcode, &operands);
            }
            op::FUNCTION_CALL => {
                let parameters = images.parameters.get(&inst.operand(2))?;
                let mut operands = inst.words.get(..3)?.to_vec();
                for ((_, id), argument) in parameters.iter().zip(inst.words.get(3..)?) {
                    let half = halves.get(argument).copied().unwrap_or(*argument);
                    let uses = uses.get(id).copied().unwrap_or_default();
                    if halves.contains_key(id) {
                        operands.extend([*argument, half]);
                    } else {
                        operands.push(if uses.compared { half } else { *argument });
                    }
                }
                out.emit(inst.opcode, &operands);
            }
            op::SAMPLED_IMAGE if is_compared(inst) => {
                let mut operands = inst.words.to_vec();
                if let Some((ty, from)) = loads.get(&inst.operand(2))
                    && let Some(half) = halves.get(from)
                {
                    *operands.get_mut(2)? = out.value(op::LOAD, *ty, &[*half]);
                }
                out.emit(inst.opcode, &operands);
            }
            _ => out.emit(inst.opcode, inst.words),
        }
    }
    finished(out)
}
