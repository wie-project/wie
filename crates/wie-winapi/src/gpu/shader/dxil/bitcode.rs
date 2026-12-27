//! The LLVM 3.7 bitstream: blocks, abbreviations, records, types, symbols and
//! metadata.
//!
//! # The encoding, in one paragraph
//!
//! The stream starts with `BC C0 DE` and is then a sequence of *abbreviated
//! entries*. An entry id below four is a builtin — `END_BLOCK`,
//! `ENTER_SUBBLOCK`, `DEFINE_ABBREV`, `UNABBREV_RECORD` — and any larger id names
//! an abbreviation the enclosing block defined, which says how each operand of
//! the following record is encoded: a literal (not read at all), a fixed-width
//! bitfield, a variable-width (`vbr`) field of `width`-bit groups, an array
//! repeated as many times as the first operand says, a 6-bit character, or a
//! length-prefixed blob. A subblock declares its length in 32-bit words, so a
//! reader can always step over one it does not understand — which is how this
//! reader ignores parameter attributes, debug locations, use lists and the rest.
//!
//! # What it keeps
//!
//! The type table, the value symbol table (so a call's callee resolves to
//! `dx.op.storeOutput`), the function bodies in record form, and the metadata
//! graph, because `dx.entryPoints` is a metadata node.

use std::collections::HashMap;

use super::super::ShaderError;

/// The bitcode magic.
pub(super) const MAGIC: &[u8] = b"BC\xc0\xde";

/// Builtin abbreviation ids.
const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const DEFINE_ABBREV: u64 = 2;
const UNABBREV_RECORD: u64 = 3;
/// The first id a block-defined abbreviation can take.
const FIRST_ABBREV: usize = 4;

/// The block ids this reader keeps.
const BLOCKINFO_BLOCK: u64 = 0;
const MODULE_BLOCK: u64 = 8;
const CONSTANTS_BLOCK: u64 = 11;
const FUNCTION_BLOCK: u64 = 12;
const VALUE_SYMTAB_BLOCK: u64 = 14;
const METADATA_BLOCK: u64 = 15;
const TYPE_BLOCK: u64 = 17;

/// `BLOCKINFO_CODE_SETBID`.
const BLOCKINFO_CODE_SETBID: u64 = 1;

/// `MODULE_CODE_*`.
const MODULE_CODE_GLOBALVAR: u64 = 7;
const MODULE_CODE_FUNCTION: u64 = 8;
const MODULE_CODE_ALIAS: u64 = 9;

/// `TYPE_CODE_*`.
const TYPE_CODE_VOID: u64 = 2;
const TYPE_CODE_FLOAT: u64 = 3;
const TYPE_CODE_DOUBLE: u64 = 4;
const TYPE_CODE_INTEGER: u64 = 7;
const TYPE_CODE_POINTER: u64 = 8;
const TYPE_CODE_HALF: u64 = 10;
const TYPE_CODE_ARRAY: u64 = 11;
const TYPE_CODE_VECTOR: u64 = 12;
const TYPE_CODE_METADATA: u64 = 16;
const TYPE_CODE_STRUCT_ANON: u64 = 18;
const TYPE_CODE_STRUCT_NAMED: u64 = 20;
const TYPE_CODE_FUNCTION: u64 = 21;
const TYPE_CODE_FUNCTION_OLD: u64 = 9;

/// `VST_CODE_ENTRY`.
const VST_CODE_ENTRY: u64 = 1;

/// `CST_CODE_*` (the constants this front end folds).
const CST_CODE_NULL: u64 = 2;
const CST_CODE_UNDEF: u64 = 3;
const CST_CODE_INTEGER: u64 = 4;
const CST_CODE_WIDE_INTEGER: u64 = 5;
const CST_CODE_FLOAT: u64 = 6;
const CST_CODE_AGGREGATE: u64 = 7;

/// `METADATA_*`.
const METADATA_STRING: u64 = 1;
const METADATA_NODE: u64 = 3;
const METADATA_DISTINCT_NODE: u64 = 5;
const METADATA_NAMED_NODE: u64 = 10;

/// `FUNC_CODE_*` (the ones a lowering reads).
pub(super) const FUNC_CODE_DECLAREBLOCKS: u64 = 1;
pub(super) const FUNC_CODE_INST_BINOP: u64 = 2;
pub(super) const FUNC_CODE_INST_CAST: u64 = 3;
pub(super) const FUNC_CODE_INST_CMP: u64 = 9;
pub(super) const FUNC_CODE_INST_RET: u64 = 10;
pub(super) const FUNC_CODE_INST_LOAD: u64 = 20;
pub(super) const FUNC_CODE_INST_STORE: u64 = 24;
pub(super) const FUNC_CODE_INST_CALL: u64 = 34;

/// One record: its code and its operands, the code included as operand zero —
/// which is LLVM's own convention.
#[derive(Clone, Debug, Default)]
pub(super) struct Record {
    pub values: Vec<u64>,
    /// Blob payloads, in stream order.
    pub blobs: Vec<Vec<u8>>,
}

impl Record {
    /// The record's code.
    pub(super) fn code(&self) -> u64 {
        self.value(0)
    }

    /// Operand `index`, or zero when the record is shorter.
    pub(super) fn value(&self, index: usize) -> u64 {
        self.values.get(index).copied().unwrap_or(0)
    }

    /// Operands `[from..]` as a string: the `char6`/byte form LLVM writes for
    /// symbol names.
    pub(super) fn text_from(&self, from: usize) -> String {
        let mut out = String::new();
        for value in self.values.iter().skip(from) {
            match u8::try_from(*value) {
                Ok(0) | Err(_) => break,
                Ok(byte) => {
                    if byte.is_ascii_graphic() || byte == b' ' {
                        out.push(char::from(byte));
                    } else {
                        break;
                    }
                }
            }
        }
        out
    }
}

/// A type from the module's `TYPE_BLOCK`.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Type {
    Void,
    Float,
    Half,
    Double,
    Integer(u32),
    Pointer(Box<Type>),
    Vector(u32, Box<Type>),
    Array(u64, Box<Type>),
    Struct(Vec<Type>),
    Function(Box<Type>, Vec<Type>),
    Metadata,
}

impl Type {}

/// One metadata operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MdOperand {
    /// `null`.
    Null,
    /// A reference to metadata node `n`.
    Node(u64),
    /// A plain number.
    Number(u64),
}

/// The module's metadata graph.
#[derive(Debug, Default)]
pub(super) struct Metadata {
    /// `MDString` nodes, by id.
    pub strings: HashMap<u64, String>,
    /// `MDNode` operands, by id.
    pub nodes: HashMap<u64, Vec<MdOperand>>,
    /// Named metadata (for example `dx.entryPoints`), by name.
    pub named: HashMap<String, Vec<u64>>,
}

impl Metadata {
    /// The text of a string node.
    ///
    /// Id zero is a real metadata id: `null` is the operand value `0`, while node
    /// zero is the reference `1`, so the two never collide.
    pub(super) fn string(&self, id: u64) -> Option<&str> {
        self.strings.get(&id).map(String::as_str)
    }

    /// The operands of a node.
    pub(super) fn node(&self, id: u64) -> Option<&[MdOperand]> {
        self.nodes.get(&id).map(Vec::as_slice)
    }

    /// The operands of a node, with metadata references resolved one level.
    ///
    /// A node operand that is itself a reference to a string yields the string's
    /// text; anything else is returned as the raw operand. This is the shape
    /// every `dx.entryPoints` walk needs.
    pub(super) fn resolved(&self, id: u64) -> Vec<Resolved> {
        let mut out = Vec::new();
        let Some(operands) = self.node(id) else {
            return out;
        };
        for operand in operands {
            out.push(match operand {
                MdOperand::Null => Resolved::Null,
                MdOperand::Number(value) => Resolved::Number(*value),
                MdOperand::Node(inner) => {
                    if let Some(text) = self.string(*inner) {
                        Resolved::String(text.to_string())
                    } else {
                        Resolved::Node(*inner)
                    }
                }
            });
        }
        out
    }
}

/// A metadata operand after one level of resolution.
#[derive(Clone, Debug)]
pub(super) enum Resolved {
    Null,
    Number(u64),
    String(String),
    Node(u64),
}

/// One entry of a function's `CONSTANTS_BLOCK`.
#[derive(Clone, Debug)]
pub(super) enum Constant {
    Float(f32),
    Int(u32),
    /// A four-lane integer aggregate: how LLVM writes a vector constant.
    Aggregate(Vec<u32>),
}

/// One function's body.
#[derive(Debug, Default)]
pub(super) struct FunctionBody {
    /// The value id the module gave this function.
    pub global_id: u64,
    /// The instruction records, in order.
    pub records: Vec<Record>,
    /// The function's constants, in the order the body numbers them.
    pub constants: Vec<Constant>,
}

/// A decoded bitcode module.
#[derive(Debug, Default)]
pub(super) struct Module {
    pub types: Vec<Type>,
    /// Value id → symbol name.
    pub names: HashMap<u64, String>,
    pub metadata: Metadata,
    /// Function bodies, in module order.
    pub functions: Vec<FunctionBody>,
}

impl Module {
    /// The name of the value `id`.
    pub(super) fn name_of(&self, id: u64) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }
}

/// Read a whole bitstream.
pub(super) fn read(bytes: &[u8]) -> Result<Module, ShaderError> {
    if !bytes.starts_with(MAGIC) {
        return Err(ShaderError::NotBitcode);
    }
    let mut bits = Bits::new(bytes);
    bits.read(32)?;
    let mut reader = Reader::new();
    let mut module = Module::default();
    reader.read_stream(&mut bits, &mut module)?;
    Ok(module)
}

/// A bit-level cursor.
struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    /// Read `width` bits, least-significant first.
    fn read(&mut self, width: u32) -> Result<u64, ShaderError> {
        let mut value = 0u64;
        for bit in 0..width {
            let index = self.position.saturating_add(bit as usize);
            let byte = self
                .bytes
                .get(index / 8)
                .copied()
                .ok_or_else(|| truncated("bitfield"))?;
            let set = (byte >> (index % 8)) & 1;
            value |= u64::from(set) << bit;
        }
        self.position = self.position.saturating_add(width as usize);
        Ok(value)
    }

    /// Read a variable-width field: a group of `width` bits carries `width - 1`
    /// payload bits, and its high bit says another group follows.
    fn read_vbr(&mut self, width: u32) -> Result<u64, ShaderError> {
        if !(2..=32).contains(&width) {
            return Err(malformed("a `vbr` field outside 2..=32 bits"));
        }
        let payload = width - 1;
        let mask = (1u64 << payload) - 1;
        let high = 1u64 << payload;
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let group = self.read(width)?;
            if shift >= 64 {
                return Err(malformed("a `vbr` field longer than 64 bits"));
            }
            value |= (group & mask) << shift;
            if group & high == 0 {
                return Ok(value);
            }
            shift = shift.saturating_add(payload);
        }
    }

    /// Skip to the next 32-bit boundary.
    fn align32(&mut self) {
        let remainder = self.position % 32;
        if remainder != 0 {
            self.position = self.position.saturating_add(32 - remainder);
        }
    }

    /// Read `count` bytes at a 32-bit boundary.
    fn blob(&mut self, count: usize) -> Result<Vec<u8>, ShaderError> {
        self.align32();
        let start = self.position / 8;
        let end = start.saturating_add(count);
        let bytes = self
            .bytes
            .get(start..end)
            .ok_or_else(|| truncated("blob"))?
            .to_vec();
        self.position = self.position.saturating_add(count.saturating_mul(8));
        self.align32();
        Ok(bytes)
    }

    /// Whether the cursor has run past the end of the stream.
    fn at_end(&self) -> bool {
        self.position >= self.bytes.len().saturating_mul(8)
    }
}

fn truncated(what: &str) -> ShaderError {
    malformed(format!("bitstream ended inside a {what}"))
}

fn malformed(what: impl Into<String>) -> ShaderError {
    ShaderError::Malformed { what: what.into() }
}

/// One operand of an abbreviation.
#[derive(Clone, Debug)]
enum Operand {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    Array(Box<Operand>),
    Char6,
    Blob,
}

/// One abbreviation: how a record's operands are encoded.
#[derive(Clone, Debug, Default)]
struct Abbrev {
    operands: Vec<Operand>,
}

/// A block being assembled.
struct Block {
    id: u64,
    records: Vec<Record>,
    blocks: Vec<Block>,
}

/// The reader's cross-block state.
struct Reader {
    /// `BLOCKINFO_BLOCK`'s per-block-id abbreviations, so a later block of that
    /// id starts with them.
    block_info: HashMap<u64, Vec<Abbrev>>,
}

impl Reader {
    fn new() -> Self {
        Self {
            block_info: HashMap::new(),
        }
    }

    /// Read the stream's top-level blocks into `module`.
    fn read_stream(&mut self, bits: &mut Bits<'_>, module: &mut Module) -> Result<(), ShaderError> {
        let mut abbreviations = initial_abbreviations();
        while !bits.at_end() {
            let id = bits.read_vbr(8)?;
            match id {
                END_BLOCK => {}
                ENTER_SUBBLOCK => {
                    if let Some(block) = self.read_subblock(bits)? {
                        self.load_block(&block, module)?;
                    }
                }
                DEFINE_ABBREV => abbreviations.push(read_abbreviation(bits)?),
                // A record cannot appear at the top level; consume-and-ignore is
                // friendlier than refusing a stream that is merely unusual.
                _ => {
                    let index = usize::try_from(id).unwrap_or(0);
                    if let Some(abbreviation) = abbreviations.get(index).cloned() {
                        // A record outside any block: read it to keep the cursor
                        // in step, then drop it.
                        read_record(bits, &abbreviation)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Read one subblock, returning it unless it was the `BLOCKINFO` block,
    /// whose contents are abbreviations for other blocks.
    fn read_subblock(&mut self, bits: &mut Bits<'_>) -> Result<Option<Block>, ShaderError> {
        let id = bits.read_vbr(8)?;
        let length = bits.read_vbr(4)?;
        bits.align32();
        let end = bits
            .position
            .saturating_add(usize::try_from(length).unwrap_or(0).saturating_mul(32));
        let mut abbreviations = self
            .block_info
            .get(&id)
            .cloned()
            .unwrap_or_else(initial_abbreviations);
        let mut block = Block {
            id,
            records: Vec::new(),
            blocks: Vec::new(),
        };
        // `BLOCKINFO_BLOCK` carries a `SETBID` record that redirects the
        // abbreviations that follow.
        let mut blockinfo_target: Option<u64> = None;
        while bits.position < end {
            let entry = bits.read_vbr(8)?;
            match entry {
                END_BLOCK => break,
                ENTER_SUBBLOCK => {
                    if let Some(child) = self.read_subblock(bits)? {
                        block.blocks.push(child);
                    }
                }
                DEFINE_ABBREV => {
                    let abbreviation = read_abbreviation(bits)?;
                    match (id, blockinfo_target) {
                        (BLOCKINFO_BLOCK, Some(target)) => self
                            .block_info
                            .entry(target)
                            .or_insert_with(initial_abbreviations)
                            .push(abbreviation),
                        (BLOCKINFO_BLOCK, None) => {}
                        _ => abbreviations.push(abbreviation),
                    }
                }
                UNABBREV_RECORD => {
                    let record = read_unabbreviated(bits)?;
                    if id == BLOCKINFO_BLOCK && record.code() == BLOCKINFO_CODE_SETBID {
                        blockinfo_target = Some(record.value(1));
                    } else if id != BLOCKINFO_BLOCK {
                        block.records.push(record);
                    }
                }
                other => {
                    let index = usize::try_from(other)
                        .map_err(|_| malformed("an abbreviation id past `usize`"))?;
                    if index < FIRST_ABBREV {
                        return Err(malformed("an unknown builtin abbreviation"));
                    }
                    let abbreviation = abbreviations
                        .get(index)
                        .ok_or_else(|| malformed("an undefined abbreviation"))?;
                    let record = read_record(bits, abbreviation)?;
                    if id != BLOCKINFO_BLOCK {
                        block.records.push(record);
                    }
                }
            }
        }
        bits.position = end;
        if id == BLOCKINFO_BLOCK {
            return Ok(None);
        }
        Ok(Some(block))
    }

    /// Store one block's contents in `module`.
    fn load_block(&mut self, block: &Block, module: &mut Module) -> Result<(), ShaderError> {
        if block.id == MODULE_BLOCK {
            // Value numbering: globals first, then functions, then aliases.
            let global_count = block
                .records
                .iter()
                .filter(|record| record.code() == MODULE_CODE_GLOBALVAR)
                .count() as u64;
            let mut function_index = 0u64;
            for record in &block.records {
                match record.code() {
                    MODULE_CODE_FUNCTION => {
                        module.functions.push(FunctionBody {
                            global_id: global_count.saturating_add(function_index),
                            records: Vec::new(),
                            constants: Vec::new(),
                        });
                        function_index = function_index.saturating_add(1);
                    }
                    MODULE_CODE_ALIAS => {
                        // An alias is a value, so it moves the numbering even
                        // though nothing here uses one.
                        function_index = function_index.saturating_add(1);
                    }
                    _ => {}
                }
            }
            let mut next = 0usize;
            for child in &block.blocks {
                match child.id {
                    TYPE_BLOCK => load_types(child, module),
                    VALUE_SYMTAB_BLOCK => load_symbols(child, module),
                    METADATA_BLOCK => load_metadata(child, module),
                    FUNCTION_BLOCK => {
                        if let Some(function) = module.functions.get_mut(next) {
                            function.records = child.records.clone();
                            for nested in &child.blocks {
                                if nested.id == CONSTANTS_BLOCK {
                                    function.constants = load_constants(nested);
                                }
                            }
                        }
                        next = next.saturating_add(1);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// The builtin abbreviations that exist before any `DEFINE_ABBREV`.
fn initial_abbreviations() -> Vec<Abbrev> {
    // Ids 0..4 are the builtins and are never looked up as abbreviations; the
    // placeholders keep a `DEFINE_ABBREV`'s id equal to its index.
    vec![Abbrev::default(); FIRST_ABBREV]
}

/// Read one `DEFINE_ABBREV` body.
fn read_abbreviation(bits: &mut Bits<'_>) -> Result<Abbrev, ShaderError> {
    let count = bits.read_vbr(5)?;
    let mut operands = Vec::new();
    for _ in 0..count {
        if bits.read(1)? == 1 {
            operands.push(Operand::Literal(bits.read_vbr(8)?));
            continue;
        }
        let encoding = bits.read(3)?;
        operands.push(match encoding {
            // Fixed width.
            1 => Operand::Fixed(bits.read_vbr(5)?.clamp(1, 32) as u32),
            // Variable width.
            2 => Operand::Vbr(bits.read_vbr(5)?.clamp(1, 32) as u32),
            // Array of the operand that follows; the count comes from the
            // record's first operand.
            3 => Operand::Array(Box::new(Operand::Char6)),
            4 => Operand::Char6,
            5 => Operand::Blob,
            other => return Err(malformed(format!("abbreviation encoding {other}"))),
        });
    }
    Ok(Abbrev { operands })
}

/// Read one `UNABBREV_RECORD`.
fn read_unabbreviated(bits: &mut Bits<'_>) -> Result<Record, ShaderError> {
    let code = bits.read_vbr(6)?;
    let count = bits.read_vbr(6)?;
    let mut values = vec![code];
    for _ in 0..count {
        values.push(bits.read_vbr(6)?);
    }
    Ok(Record {
        values,
        blobs: Vec::new(),
    })
}

/// Decode one record from an abbreviation.
fn read_record(bits: &mut Bits<'_>, abbreviation: &Abbrev) -> Result<Record, ShaderError> {
    let mut record = Record::default();
    let mut pending: Option<&Operand> = None;
    for operand in &abbreviation.operands {
        match operand {
            Operand::Array(element) => {
                // The count is the record's first operand; an array in the first
                // slot has no count to read, so the stream carries one.
                let count = match record.values.first() {
                    Some(count) => *count,
                    None => bits.read_vbr(6)?,
                };
                for index in 0..count {
                    if index == 0 && record.values.is_empty() {
                        // Keep the count as operand zero so `code()` stays the
                        // abbreviation's literal when there is one.
                        record.values.push(count);
                    }
                    match element.as_ref() {
                        Operand::Char6 => record.values.push(bits.read(6)?),
                        Operand::Fixed(width) => record.values.push(bits.read(*width)?),
                        Operand::Vbr(width) => record.values.push(bits.read_vbr(*width)?),
                        _ => return Err(malformed("an unsupported array element")),
                    }
                }
            }
            Operand::Literal(value) => record.values.push(*value),
            Operand::Fixed(width) => record.values.push(bits.read(*width)?),
            Operand::Vbr(width) => record.values.push(bits.read_vbr(*width)?),
            Operand::Char6 => record.values.push(bits.read(6)?),
            Operand::Blob => {
                let length = usize::try_from(bits.read_vbr(6)?)
                    .map_err(|_| malformed("an impossibly long blob"))?;
                record.blobs.push(bits.blob(length)?);
            }
        }
        pending = None;
    }
    let _ = pending;
    Ok(record)
}

/// Decode a `CONSTANTS_BLOCK`: each record numbers one value.
///
/// `SETTYPE` only switches the interpretation of what follows, so it consumes no
/// value id; everything else does.
fn load_constants(block: &Block) -> Vec<Constant> {
    let mut constants = Vec::new();
    for record in &block.records {
        let constant = match record.code() {
            // `NULL` and `UNDEF` are zero-valued slots in D3D's terms, and
            // `SETTYPE` binds no value.
            CST_CODE_NULL | CST_CODE_UNDEF => Constant::Int(0),
            CST_CODE_INTEGER => match record.value(1) {
                0 => Constant::Int(0),
                value => Constant::Int(u32::try_from(value).unwrap_or(0)),
            },
            CST_CODE_FLOAT => Constant::Float(f32::from_bits(record.value(1) as u32)),
            CST_CODE_WIDE_INTEGER => {
                let lanes = record
                    .values
                    .iter()
                    .skip(2)
                    .map(|value| u32::try_from(*value).unwrap_or(0))
                    .collect();
                Constant::Aggregate(lanes)
            }
            CST_CODE_AGGREGATE => {
                let lanes = record
                    .values
                    .iter()
                    .skip(1)
                    .map(|value| u32::try_from(*value).unwrap_or(0))
                    .collect();
                Constant::Aggregate(lanes)
            }
            // Anything else is a constant expression this front end does not
            // fold; it takes a slot so the numbering stays right.
            _ => Constant::Int(0),
        };
        constants.push(constant);
    }
    constants
}

/// Store a `TYPE_BLOCK`'s types, ids being record order.
fn load_types(block: &Block, module: &mut Module) {
    // A named struct's name arrives as a `STRUCT_NAME` record immediately before
    // the `STRUCT_NAMED` it belongs to; the name is not needed for lowering, so
    // it is consumed and dropped.
    for record in &block.records {
        let ty = match record.code() {
            TYPE_CODE_VOID => Type::Void,
            TYPE_CODE_FLOAT => Type::Float,
            TYPE_CODE_HALF => Type::Half,
            TYPE_CODE_DOUBLE => Type::Double,
            TYPE_CODE_INTEGER => Type::Integer(u32::try_from(record.value(1)).unwrap_or(32)),
            TYPE_CODE_POINTER => Type::Pointer(Box::new(resolve(module, record.value(1)))),
            TYPE_CODE_VECTOR => Type::Vector(
                u32::try_from(record.value(1)).unwrap_or(1),
                Box::new(resolve(module, record.value(2))),
            ),
            TYPE_CODE_ARRAY => {
                Type::Array(record.value(1), Box::new(resolve(module, record.value(2))))
            }
            TYPE_CODE_STRUCT_ANON => Type::Struct(
                record
                    .values
                    .iter()
                    .skip(2)
                    .map(|index| resolve(module, *index))
                    .collect(),
            ),
            TYPE_CODE_STRUCT_NAMED => Type::Struct(
                record
                    .values
                    .iter()
                    .skip(2)
                    .map(|index| resolve(module, *index))
                    .collect(),
            ),
            TYPE_CODE_FUNCTION_OLD => Type::Function(
                Box::new(resolve(module, record.value(2))),
                record
                    .values
                    .iter()
                    .skip(3)
                    .map(|index| resolve(module, *index))
                    .collect(),
            ),
            TYPE_CODE_FUNCTION => Type::Function(
                Box::new(resolve(module, record.value(1))),
                record
                    .values
                    .iter()
                    .skip(2)
                    .map(|index| resolve(module, *index))
                    .collect(),
            ),
            TYPE_CODE_METADATA => Type::Metadata,
            // `NUMENTRY` and `STRUCT_NAME` occupy no type id.
            _ => continue,
        };
        module.types.push(ty);
    }
}

/// A type id resolved against what has been read so far.
///
/// Types are emitted in dependency order by LLVM, so a reference is normally
/// already present; a forward reference degrades to `Void` rather than failing a
/// translation over a type the lowering would not have used.
fn resolve(module: &Module, index: u64) -> Type {
    usize::try_from(index)
        .ok()
        .and_then(|index| module.types.get(index))
        .cloned()
        .unwrap_or(Type::Void)
}

/// Store a `VALUE_SYMTAB_BLOCK`'s names.
fn load_symbols(block: &Block, module: &mut Module) {
    for record in &block.records {
        if record.code() != VST_CODE_ENTRY {
            continue;
        }
        // The first operand is `(value id << 1) | has_name`.
        let packed = record.value(1);
        let id = packed >> 1;
        if packed & 1 == 0 {
            continue;
        }
        let name = record.text_from(2);
        if !name.is_empty() {
            module.names.insert(id, name);
        }
    }
}

/// Store a `METADATA_BLOCK`'s strings, nodes and named metadata.
fn load_metadata(block: &Block, module: &mut Module) {
    // Metadata ids are implicit: each string or node record takes the next one,
    // in record order, starting at zero. An operand reference is `(id << 1) | 1`,
    // which is what keeps node 0 distinct from `null`.
    let mut next_id = 0u64;
    for record in &block.records {
        match record.code() {
            METADATA_STRING => {
                let mut text = String::new();
                for value in record.values.iter().skip(1) {
                    if let Ok(byte) = u8::try_from(*value) {
                        if byte == 0 {
                            break;
                        }
                        text.push(char::from(byte));
                    }
                }
                module.metadata.strings.insert(next_id, text);
                next_id = next_id.saturating_add(1);
            }
            METADATA_NODE | METADATA_DISTINCT_NODE => {
                let operands = record
                    .values
                    .iter()
                    .skip(1)
                    .map(|value| decode_md(*value))
                    .collect();
                module.metadata.nodes.insert(next_id, operands);
                next_id = next_id.saturating_add(1);
            }
            METADATA_NAMED_NODE => {
                let mut name: Option<u64> = None;
                for value in record.values.iter().skip(1) {
                    if let MdOperand::Node(id) = decode_md(*value) {
                        match name.take() {
                            Some(key) => {
                                let text = module
                                    .metadata
                                    .strings
                                    .get(&key)
                                    .cloned()
                                    .unwrap_or_default();
                                module.metadata.named.entry(text).or_default().push(id);
                            }
                            None => name = Some(id),
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Decode one metadata operand reference.
fn decode_md(value: u64) -> MdOperand {
    match value {
        0 => MdOperand::Null,
        packed if packed & 1 == 1 => MdOperand::Node(packed >> 1),
        packed => MdOperand::Number(packed >> 1),
    }
}
