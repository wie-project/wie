//! HLSL → SM 4.0/5.0 code generation, and the container it lands in.
//!
//! # Registers
//!
//! Every value the shader computes lives in a temp (`r#`), allocated one per
//! expression node and never reused. That costs registers and buys the property
//! this compiler needs most: a value cannot be clobbered by the statement that
//! follows it, so the generator never has to reason about lifetimes. Inputs are
//! `v#`, outputs `o#`, `cbuffer` members `cb#[]`, resources `t#`/`s#`/`u#`.
//!
//! # Control flow
//!
//! WIE's DXBC front end stops decoding at the first `ret`, so a shader may carry
//! exactly one, at the very end. `return` and `continue` are therefore compiled
//! into a small uniform structure rather than into `ret` and a bare `break`:
//!
//! ```text
//!   loop                        ; the function's wrapper
//!     loop                      ; one iteration of a guest loop
//!       <cond>                  ; breakc_z, for while/for
//!       loop                    ; the body, exactly once
//!         …                     ; continue → break; break → flag = 1; break
//!         break
//!       endloop
//!       breakc_nz return_flag   ; a return unwinds every level
//!       breakc_nz break_flag    ; this loop's break
//!       <increment>
//!     endloop
//!     breakc_nz return_flag
//!   endloop
//!   mov o0.xyzw, ret_slot0
//!   ret
//! ```
//!
//! The inner once-loop is what makes `continue` mean "run the increment": the
//! body breaks out of it and the increment follows. Each loop level owns its own
//! `break_flag` temp, so a break in an inner loop cannot unwind an outer one.
//!
//! # What is refused, and why refusing beats guessing
//!
//! `switch`, local arrays, UAV *buffer* access (as opposed to typed-UAV stores),
//! `ddx`/`ddy`, and recursion have no lowering here. Each is a [`Diagnostic`]
//! naming it: a shader compiled to something that computes a different number is
//! worse for the emulator than one that fails with a message.

use super::ast::{
    Declaration, Expr, Function, Object, Scalar, Semantic, Stmt, TranslationUnit, Type,
};
use super::chunks::{
    self, BindingRecord, CBufferRecord, MemberRecord, ResourceRecord, SigElement, TypeRecord,
    VariableRecord, dimension, input_type, variable_type,
};
use super::container;
use super::diag::Diagnostic;
use super::sm4::{Asm, IDENTITY, Operand, Reg, opcode};

/// The shader stage a target profile names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Vertex,
    Pixel,
    Compute,
}

impl Stage {
    /// The `D3D11_SHADER_VERSION_TYPE` written into the program token and `RDEF`.
    pub(super) const fn program_type(self) -> u32 {
        match self {
            Self::Pixel => 0,
            Self::Vertex => 1,
            Self::Compute => 5,
        }
    }
}

/// A target profile: `vs_4_0`, `ps_5_0`, `cs_5_0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) stage: Stage,
    pub(super) major: u8,
    pub(super) minor: u8,
}

impl Target {
    /// Parse a profile name.
    ///
    /// # Errors
    ///
    /// A profile this compiler does not emit: anything before 4.0, anything after
    /// 5.1, and the stages Metal has no counterpart for.
    pub(super) fn parse(profile: &str) -> Result<Self, String> {
        let folded = profile.trim().to_ascii_lowercase();
        let (stage, version) = if let Some(rest) = folded.strip_prefix("vs_") {
            (Stage::Vertex, rest)
        } else if let Some(rest) = folded.strip_prefix("ps_") {
            (Stage::Pixel, rest)
        } else if let Some(rest) = folded.strip_prefix("cs_") {
            (Stage::Compute, rest)
        } else if folded.starts_with("gs_") {
            return Err(format!(
                "`{profile}` is a geometry-shader profile; WIE has no geometry stage"
            ));
        } else if folded.starts_with("hs_") || folded.starts_with("ds_") {
            return Err(format!(
                "`{profile}` is a tessellation profile; WIE emulates tessellation on the CPU"
            ));
        } else {
            return Err(format!("`{profile}` is not a shader profile"));
        };
        let (major, minor) = version
            .split_once('_')
            .ok_or_else(|| format!("`{profile}` is not a shader profile: expected `vs_5_0`"))?;
        let major = major
            .parse::<u8>()
            .map_err(|_| format!("`{profile}` has no shader model"))?;
        let minor = minor
            .parse::<u8>()
            .map_err(|_| format!("`{profile}` has no shader model"))?;
        if major < 2 {
            return Err(format!(
                "`{profile}` is a shader model 1 profile; the earliest emitted is `vs_2_0`"
            ));
        }
        if major > 5 {
            return Err(format!(
                "`{profile}` is shader model {major}.x, which is DXIL rather than DXBC"
            ));
        }
        Ok(Self {
            stage,
            major,
            minor,
        })
    }

    /// The version token's low half: `(major << 4) | minor`.
    pub(super) const fn version_word(self) -> u32 {
        ((self.major as u32) << 4) | (self.minor as u32)
    }

    /// The program chunk tag: `SHEX` for 5.x, `SHDR` for 4.x.
    pub(super) const fn program_tag(self) -> [u8; 4] {
        if self.major >= 5 {
            container::TAG_SHEX
        } else {
            container::TAG_SHDR
        }
    }
}

/// The mask covering `lanes` components.
pub(super) fn mask_of(lanes: u8) -> u8 {
    match lanes {
        0 => 0,
        1 => 1,
        2 => 3,
        3 => 7,
        _ => 0xF,
    }
}

/// One operand a value is read as.
#[derive(Clone, Copy, Debug)]
pub(super) struct Src {
    pub(super) reg: Reg,
    pub(super) swizzle: [u8; 4],
    pub(super) lanes: u8,
    pub(super) ty: Scalar,
}

impl Src {
    /// The same read, narrowed to `lanes` components.
    pub(super) fn narrowed(self, lanes: u8) -> Self {
        Self { lanes, ..self }
    }

    /// The same read, widened to `lanes` components by broadcasting lane 0.
    pub(super) fn widened(self, lanes: u8) -> Self {
        if self.lanes == lanes {
            return self;
        }
        if self.lanes <= 1 {
            return Self {
                swizzle: [self.swizzle[0]; 4],
                lanes,
                ..self
            };
        }
        Self { lanes, ..self }
    }

    /// The operand token(s) for this read.
    pub(super) fn operand(self) -> Operand {
        if matches!(self.reg, Reg::Immediate(_)) {
            Operand::read(self.reg)
        } else {
            Operand::read_swizzled(self.reg, self.swizzle)
        }
    }
}

/// A value: a vector/scalar, a matrix, or a struct.
#[derive(Clone, Debug)]
pub(super) enum Value {
    Vector(Src),
    Matrix {
        columns: Vec<Src>,
        rows: u8,
        ty: Scalar,
    },
    Structure(Vec<(String, Value)>),
}

impl Value {
    /// The value as a vector read.
    pub(super) fn vector(&self) -> Option<Src> {
        match self {
            Self::Vector(src) => Some(*src),
            _ => None,
        }
    }
}

/// A declared name: a local, a parameter, a `cbuffer` member, or a resource.
#[derive(Clone, Debug)]
pub(super) enum Var {
    Vector {
        temp: u32,
        lanes: u8,
        ty: Scalar,
    },
    Matrix {
        columns: Vec<u32>,
        rows: u8,
        ty: Scalar,
    },
    ConstantMatrix {
        buffer: u32,
        register: u32,
        rows: u8,
        columns: u8,
        ty: Scalar,
    },
    Structure(Vec<(String, Var)>),
    Constant {
        buffer: u32,
        register: u32,
        component: u8,
        lanes: u8,
        ty: Scalar,
    },
    Input {
        register: u32,
        lanes: u8,
        ty: Scalar,
    },
    SystemValue(Reg),
    Resource {
        texture: Option<u32>,
        sampler: Option<u32>,
        shape: TexShape,
    },
}

/// The shape of a texture binding.
#[derive(Clone, Copy, Debug)]
pub(super) struct TexShape {
    pub(super) dimensions: u8,
    pub(super) cube: bool,
    pub(super) arrayed: bool,
    pub(super) read_write: bool,
}

impl TexShape {
    /// The `D3D_SRV_DIMENSION` this shape binds as.
    pub(super) const fn dimension(self) -> u32 {
        match (self.dimensions, self.cube, self.arrayed) {
            (1, _, false) => dimension::TEXTURE1D,
            (1, _, true) => dimension::TEXTURE1DARRAY,
            (3, _, false) => dimension::TEXTURE3D,
            (3, _, true) => dimension::TEXTURE3D,
            (2, true, false) => dimension::TEXTURECUBE,
            (2, true, true) => dimension::TEXTURECUBEARRAY,
            (2, false, false) => dimension::TEXTURE2D,
            _ => dimension::TEXTURE2DARRAY,
        }
    }

    /// A `SamplerState`'s shape, which names no texture of its own.
    pub(super) const fn sampler() -> Self {
        Self {
            dimensions: 2,
            cube: false,
            arrayed: false,
            read_write: false,
        }
    }
}

/// Where an assignment lands.
#[derive(Clone, Copy, Debug)]
pub(super) enum Place {
    /// `lanes` lanes of `temp`: value lane `k` reads and writes the component
    /// `map[k]`, so `.z` is one lane mapping to component 2 and a whole vector
    /// maps lane to component one-for-one.
    Temp {
        temp: u32,
        ty: Scalar,
        lanes: u8,
        map: [u8; 4],
    },
    /// `register[coord] = value` on a typed UAV.
    UavStore { register: u32, coord: Src },
}

/// One open loop.
#[derive(Clone, Copy, Debug)]
pub(super) struct LoopFrame {
    break_flag: u32,
}

/// One output signature slot and the temp that fills it.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReturnSlot {
    temp: u32,
    lanes: u8,
}

/// Where a `return` statement lands.
#[derive(Clone, Debug)]
pub(super) enum ReturnTarget {
    /// The entry point: fill the output slots and leave the wrapper loop.
    Entry,
    /// An inlined helper: fill its result and leave its own wrapper loop.
    Inline { result: Var, loop_depth: usize },
}

/// The generator for one entry point.
pub(super) struct Gen<'a> {
    pub(super) unit: &'a TranslationUnit,
    pub(super) target: Target,
    pub(super) entry: &'a Function,
    pub(super) declarations: Asm,
    pub(super) body: Asm,
    pub(super) next_temp: u32,
    pub(super) next_input: u32,
    pub(super) next_output: u32,
    pub(super) scopes: Vec<Vec<(String, Var)>>,
    pub(super) globals: Vec<(String, Var)>,
    /// `static` globals, which live in temps: zeroed before the body runs.
    pub(super) statics: Vec<Var>,
    /// `(variable, expression)` pairs a `static` global is initialized from.
    pub(super) static_inits: Vec<(Var, Expr)>,
    pub(super) inputs: Vec<SigElement>,
    pub(super) outputs: Vec<SigElement>,
    pub(super) cbuffers: Vec<CBufferRecord>,
    pub(super) bindings: Vec<BindingRecord>,
    pub(super) loops: Vec<LoopFrame>,
    pub(super) returns: Vec<ReturnTarget>,
    pub(super) return_slots: Vec<ReturnSlot>,
    pub(super) return_flag: u32,
    pub(super) numthreads: [u32; 3],
    pub(super) inlining: Vec<String>,
}

/// Compile `entry` of `unit` for `target`.
///
/// # Errors
///
/// The entry point is missing, a parameter has no semantic, the shader uses a
/// construct in the list of refusals, or the shader is not HLSL this compiler
/// understands.
pub(super) fn compile(
    unit: &TranslationUnit,
    entry: &str,
    target: Target,
    flags: u32,
) -> Result<Vec<u8>, Diagnostic> {
    let function = unit.function(entry).ok_or_else(|| {
        Diagnostic::new(
            "<source>",
            0,
            0,
            format!("the entry point `{entry}` is not defined"),
        )
    })?;
    let mut compiler = Gen {
        unit,
        target,
        entry: function,
        declarations: Asm::default(),
        body: Asm::default(),
        next_temp: 0,
        next_input: 0,
        next_output: 0,
        scopes: vec![Vec::new()],
        globals: Vec::new(),
        statics: Vec::new(),
        static_inits: Vec::new(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        cbuffers: Vec::new(),
        bindings: Vec::new(),
        loops: Vec::new(),
        returns: vec![ReturnTarget::Entry],
        return_slots: Vec::new(),
        return_flag: 0,
        numthreads: unit.numthreads.unwrap_or([1, 1, 1]),
        inlining: Vec::new(),
    };
    compiler.allocate_resources()?;
    compiler.allocate_inputs()?;
    compiler.allocate_outputs()?;
    compiler.emit_body()?;
    compiler.assemble(flags)
}

// ── instruction helpers ─────────────────────────────────────────────────────

impl Gen<'_> {
    pub(super) fn temp(&mut self) -> u32 {
        let temp = self.next_temp;
        self.next_temp = self.next_temp.saturating_add(1);
        temp
    }

    pub(super) fn error(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic::new("<source>", 0, 0, message)
    }

    /// A four-lane float constant.
    pub(super) fn imm(&mut self, lanes: [f32; 4]) -> Src {
        self.imm_bits(lanes.map(f32::to_bits), Scalar::Float)
    }

    /// A four-lane constant read as `ty`.
    pub(super) fn imm_bits(&mut self, lanes: [u32; 4], ty: Scalar) -> Src {
        Src {
            reg: Reg::Immediate(lanes),
            swizzle: IDENTITY,
            lanes: 4,
            ty,
        }
    }

    /// One instruction with an explicit destination mask.
    pub(super) fn emit(&mut self, op: u32, extra: u32, operands: &[Operand]) {
        self.body.instruction(op, extra, operands);
    }

    /// `dest = a <op> b` over `max(a.lanes, b.lanes)` lanes.
    pub(super) fn op2(&mut self, op: u32, a: Src, b: Src, ty: Scalar) -> Src {
        let lanes = a.lanes.max(b.lanes);
        let dest = self.temp();
        let a = a.widened(lanes).operand();
        let b = b.widened(lanes).operand();
        self.emit(
            op,
            0,
            &[Operand::write(Reg::Temp(dest), mask_of(lanes)), a, b],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes,
            ty,
        }
    }

    /// The low half of `a * b`; the high one goes nowhere.
    pub(super) fn imul(&mut self, a: Src, b: Src) -> Src {
        let lanes = a.lanes.max(b.lanes);
        let dest = self.temp();
        self.emit(
            opcode::IMUL,
            0,
            &[
                Operand::write(Reg::Null, 0),
                Operand::write(Reg::Temp(dest), mask_of(lanes)),
                a.widened(lanes).operand(),
                b.widened(lanes).operand(),
            ],
        );
        self.result(dest, lanes, Scalar::Int)
    }

    /// The sine and the cosine of `a`.
    pub(super) fn sincos(&mut self, a: Src) -> (Src, Src) {
        let (sine, cosine) = (self.temp(), self.temp());
        self.emit(
            opcode::SINCOS,
            0,
            &[
                Operand::write(Reg::Temp(sine), mask_of(a.lanes)),
                Operand::write(Reg::Temp(cosine), mask_of(a.lanes)),
                a.operand(),
            ],
        );
        (
            self.result(sine, a.lanes, Scalar::Float),
            self.result(cosine, a.lanes, Scalar::Float),
        )
    }

    /// What an instruction left in `dest`.
    fn result(&self, dest: u32, lanes: u8, ty: Scalar) -> Src {
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes,
            ty,
        }
    }

    /// `dest = op a`.
    pub(super) fn op1(&mut self, op: u32, a: Src, ty: Scalar) -> Src {
        let dest = self.temp();
        self.emit(
            op,
            0,
            &[
                Operand::write(Reg::Temp(dest), mask_of(a.lanes)),
                a.operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: a.lanes,
            ty,
        }
    }

    /// `dest = op a`, clamped to `[0, 1]` by the instruction's `_sat` bit.
    pub(super) fn op1_saturated(&mut self, op: u32, a: Src) -> Src {
        let dest = self.temp();
        self.emit(
            op,
            super::sm4::SATURATE,
            &[
                Operand::write(Reg::Temp(dest), mask_of(a.lanes)),
                a.operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: a.lanes,
            ty: Scalar::Float,
        }
    }

    /// `dest = a * b + c`.
    pub(super) fn mad(&mut self, a: Src, b: Src, c: Src, ty: Scalar) -> Src {
        let lanes = a.lanes.max(b.lanes).max(c.lanes);
        let dest = self.temp();
        self.emit(
            opcode::MAD,
            0,
            &[
                Operand::write(Reg::Temp(dest), mask_of(lanes)),
                a.widened(lanes).operand(),
                b.widened(lanes).operand(),
                c.widened(lanes).operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes,
            ty,
        }
    }

    /// `dest = cond != 0 ? yes : no`.
    pub(super) fn movc(&mut self, cond: Src, yes: Src, no: Src) -> Src {
        let lanes = yes.lanes.max(no.lanes);
        let dest = self.temp();
        self.emit(
            opcode::MOVC,
            0,
            &[
                Operand::write(Reg::Temp(dest), mask_of(lanes)),
                cond.operand(),
                yes.widened(lanes).operand(),
                no.widened(lanes).operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes,
            ty: Scalar::Float,
        }
    }

    /// `dest = dot(a, b)` splatted into every lane, as SM4's `dp*` writes it.
    pub(super) fn dot(&mut self, a: Src, b: Src, lanes: u8) -> Src {
        let op = match lanes {
            1 => opcode::MUL,
            2 => opcode::DP2,
            3 => opcode::DP3,
            _ => opcode::DP4,
        };
        let dest = self.temp();
        let width = if lanes == 1 { 1 } else { 4 };
        self.emit(
            op,
            0,
            &[
                Operand::write(Reg::Temp(dest), mask_of(width)),
                a.widened(lanes).operand(),
                b.widened(lanes).operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: width,
            ty: Scalar::Float,
        }
    }

    /// A copy of `a` in a fresh temp.
    pub(super) fn copy(&mut self, a: Src) -> Src {
        let dest = self.temp();
        self.emit(
            opcode::MOV,
            0,
            &[
                Operand::write(Reg::Temp(dest), mask_of(a.lanes)),
                a.operand(),
            ],
        );
        Src {
            reg: Reg::Temp(dest),
            swizzle: IDENTITY,
            lanes: a.lanes,
            ty: a.ty,
        }
    }

    /// `a` as a float value.
    pub(super) fn as_float(&mut self, a: Src) -> Src {
        match a.ty {
            Scalar::Float => a,
            Scalar::Int => self.op1(opcode::ITOF, a, Scalar::Float),
            Scalar::Uint => self.op1(opcode::UTOF, a, Scalar::Float),
            Scalar::Bool => a,
        }
    }

    /// `a` as an integer value.
    pub(super) fn as_int(&mut self, a: Src, ty: Scalar) -> Src {
        match (a.ty, ty) {
            (Scalar::Float, Scalar::Int) => self.op1(opcode::FTOI, a, Scalar::Int),
            (Scalar::Float, _) => self.op1(opcode::FTOU, a, Scalar::Uint),
            (Scalar::Int, Scalar::Uint) | (Scalar::Uint, Scalar::Int) => self.copy(a).with_ty(ty),
            (Scalar::Bool, _) => a,
            _ => a.with_ty(ty),
        }
    }
}

impl Src {
    /// The same read, retyped.
    pub(super) fn with_ty(self, ty: Scalar) -> Self {
        Self { ty, ..self }
    }
}

impl Gen<'_> {
    // ── resource layout ─────────────────────────────────────────────────────

    /// Assign every `cbuffer`, texture, sampler and UAV its register, lay the
    /// constant buffers out, and register each member under its HLSL name.
    fn allocate_resources(&mut self) -> Result<(), Diagnostic> {
        let mut slots: Vec<(String, u32)> = Vec::new();
        let mut next_slot = 0u32;
        for buffer in &self.unit.cbuffers {
            let slot = match buffer.register {
                Some(explicit) => explicit.index,
                None => {
                    while slots.iter().any(|(_, used)| *used == next_slot) {
                        next_slot = next_slot.saturating_add(1);
                    }
                    let slot = next_slot;
                    next_slot = next_slot.saturating_add(1);
                    slot
                }
            };
            slots.push((buffer.name.clone(), slot));
        }

        let mut uniforms: Vec<&Declaration> = Vec::new();
        let mut textures: Vec<(String, u32, TexShape)> = Vec::new();
        let mut typed_uavs: Vec<(String, u32, TexShape)> = Vec::new();
        let mut samplers: Vec<(String, u32)> = Vec::new();
        let mut buffers: Vec<(String, u32, bool)> = Vec::new();
        let mut texture_registers: Vec<u32> = Vec::new();
        let mut sampler_registers: Vec<u32> = Vec::new();
        let mut uav_registers: Vec<u32> = Vec::new();
        for declaration in &self.unit.globals {
            // A `static` global is mutable shader state, not a `cbuffer` member:
            // it lives in temps, zeroed before the body runs. An array of them
            // has no temp representation here and keeps the uniform layout.
            if declaration.is_static && declaration.array.is_none() {
                let var = self.declare(&declaration.ty)?;
                if let Some(init) = &declaration.init {
                    self.static_inits.push((var.clone(), init.clone()));
                }
                self.statics.push(var.clone());
                self.globals.push((declaration.name.clone(), var));
                continue;
            }
            match &declaration.ty {
                Type::Object(Object::Texture {
                    dimensions,
                    cube,
                    arrayed,
                    read_write,
                }) => {
                    let shape = TexShape {
                        dimensions: *dimensions,
                        cube: *cube,
                        arrayed: *arrayed,
                        read_write: *read_write,
                    };
                    if *read_write {
                        let register = free_register(declaration, &uav_registers);
                        uav_registers.push(register);
                        typed_uavs.push((declaration.name.clone(), register, shape));
                    } else {
                        let register = free_register(declaration, &texture_registers);
                        texture_registers.push(register);
                        textures.push((declaration.name.clone(), register, shape));
                    }
                }
                Type::Object(Object::Sampler { legacy }) => {
                    let register = free_register(declaration, &sampler_registers);
                    sampler_registers.push(register);
                    samplers.push((declaration.name.clone(), register));
                    if legacy.implies_texture() {
                        // A legacy `sampler2D` binds a texture at its own index.
                        textures.push((
                            declaration.name.clone(),
                            register,
                            TexShape {
                                dimensions: legacy.dimensions(),
                                cube: legacy.cube(),
                                arrayed: false,
                                read_write: false,
                            },
                        ));
                    }
                }
                Type::Object(Object::Buffer { read_write, .. }) => {
                    let register = free_register(declaration, &uav_registers);
                    uav_registers.push(register);
                    buffers.push((declaration.name.clone(), register, *read_write));
                }
                _ => uniforms.push(declaration),
            }
        }

        // `$Globals` takes the lowest slot no explicit `cbuffer` claimed.
        let mut globals_slot = 0u32;
        while slots.iter().any(|(_, used)| *used == globals_slot) {
            globals_slot = globals_slot.saturating_add(1);
        }
        if !uniforms.is_empty() {
            let mut variables = Vec::new();
            let mut offset = 0u32;
            for declaration in &uniforms {
                self.layout_variable(declaration, globals_slot, &mut offset, &mut variables, "")?;
            }
            self.push_cbuffer("$Globals", globals_slot, variables);
        }
        for buffer in &self.unit.cbuffers {
            let slot = slots
                .iter()
                .find(|(name, _)| name == &buffer.name)
                .map_or(0, |(_, slot)| *slot);
            let mut variables = Vec::new();
            let mut offset = 0u32;
            for member in &buffer.members {
                let path = format!("{}.", buffer.name);
                self.layout_variable(member, slot, &mut offset, &mut variables, &path)?;
            }
            self.push_cbuffer(&buffer.name, slot, variables);
        }

        for (name, register, shape) in textures {
            // A legacy sampler and its implied texture share a register, and the
            // texture entry carries both bindings.
            let with_sampler = samplers
                .iter()
                .any(|(sampler, index)| sampler == &name && *index == register);
            self.bindings.push(BindingRecord {
                name: name.clone(),
                kind: input_type::TEXTURE,
                return_type: 1,
                dimension: shape.dimension(),
                samples: 0,
                bind_point: register,
                bind_count: 1,
                flags: 0,
                space: 0,
            });
            self.declarations.extended_declaration(
                opcode::DCL_RESOURCE,
                &[resource_dimension(shape.dimension())],
                0,
                &[Operand::write(Reg::Resource(register), 0xF)],
            );
            match self
                .globals
                .iter_mut()
                .find(|(declared, _)| *declared == name)
            {
                Some((_, Var::Resource { sampler, .. })) => *sampler = Some(register),
                _ => self.globals.push((
                    name,
                    Var::Resource {
                        texture: Some(register),
                        sampler: if with_sampler { Some(register) } else { None },
                        shape,
                    },
                )),
            }
        }
        for (name, register) in &samplers {
            self.bindings.push(BindingRecord {
                name: name.clone(),
                kind: input_type::SAMPLER,
                return_type: 0,
                dimension: 0,
                samples: 0,
                bind_point: *register,
                bind_count: 1,
                flags: 0,
                space: 0,
            });
            self.declarations.declaration(
                opcode::DCL_SAMPLER,
                0,
                &[Operand::write(Reg::Sampler(*register), 0xF)],
            );
            match self
                .globals
                .iter_mut()
                .find(|(declared, _)| declared == name)
            {
                Some((_, Var::Resource { sampler, .. })) => *sampler = Some(*register),
                _ => self.globals.push((
                    name.clone(),
                    Var::Resource {
                        texture: None,
                        sampler: Some(*register),
                        shape: TexShape::sampler(),
                    },
                )),
            }
        }
        for (name, register, shape) in &typed_uavs {
            self.bindings.push(BindingRecord {
                name: name.clone(),
                kind: input_type::UAV_RWTYPED,
                return_type: 1,
                dimension: shape.dimension(),
                samples: 0,
                bind_point: *register,
                bind_count: 1,
                flags: 0,
                space: 0,
            });
            self.declarations.extended_declaration(
                opcode::DCL_UAV_TYPED,
                &[resource_dimension(shape.dimension())],
                0,
                &[Operand::write(Reg::Uav(*register), 0xF)],
            );
            self.globals.push((
                name.clone(),
                Var::Resource {
                    texture: Some(*register),
                    sampler: None,
                    shape: *shape,
                },
            ));
        }
        for (name, register, read_write) in &buffers {
            self.bindings.push(BindingRecord {
                name: name.clone(),
                kind: if *read_write {
                    input_type::UAV_RWSTRUCTURED
                } else {
                    input_type::STRUCTURED
                },
                return_type: 0,
                dimension: dimension::BUFFER,
                samples: 0,
                bind_point: *register,
                bind_count: 1,
                flags: 0,
                space: 0,
            });
            // Buffer access is one of the refusals: the variable exists so a
            // reference to it fails where it is written, naming the construct,
            // rather than as an undefined name.
            self.globals.push((
                name.clone(),
                Var::Resource {
                    texture: None,
                    sampler: None,
                    shape: TexShape {
                        dimensions: 1,
                        cube: false,
                        arrayed: false,
                        read_write: true,
                    },
                },
            ));
        }
        Ok(())
    }

    /// Record one constant buffer and its `dcl_constantbuffer`.
    fn push_cbuffer(&mut self, name: &str, slot: u32, variables: Vec<VariableRecord>) {
        let size = variables
            .iter()
            .map(|variable| variable.offset.saturating_add(variable.size))
            .max()
            .unwrap_or(0)
            .max(1)
            .div_ceil(16)
            .saturating_mul(16);
        let registers = size / 16;
        self.declarations.declaration(
            opcode::DCL_CONSTANT_BUFFER,
            0,
            &[Operand::write(
                Reg::Constant {
                    buffer: slot,
                    register: registers,
                },
                0xF,
            )],
        );
        self.cbuffers.push(CBufferRecord {
            name: name.to_string(),
            size,
            variables,
        });
        self.bindings.push(BindingRecord {
            name: name.to_string(),
            kind: input_type::CBUFFER,
            return_type: 0,
            dimension: 0,
            samples: 0,
            bind_point: slot,
            bind_count: 1,
            flags: 0,
            space: 0,
        });
    }

    /// Lay one declaration into buffer `slot` at `offset`.
    fn layout_variable(
        &mut self,
        declaration: &Declaration,
        slot: u32,
        offset: &mut u32,
        variables: &mut Vec<VariableRecord>,
        path: &str,
    ) -> Result<(), Diagnostic> {
        if let Some(length) = declaration.array {
            for index in 0..length.max(1) {
                let mut element = declaration.clone();
                element.array = None;
                element.name = format!("{}[{index}]", declaration.name);
                self.layout_variable(&element, slot, offset, variables, path)?;
            }
            return Ok(());
        }
        if let Type::Struct(name) = &declaration.ty {
            let fields = self
                .unit
                .structure(name)
                .map(|declaration| declaration.fields.clone())
                .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
            let inner = format!("{path}{}.", declaration.name);
            // A struct occupies whole registers, as HLSL lays it out.
            *offset = offset.div_ceil(16).saturating_mul(16);
            for field in &fields {
                self.layout_variable(field, slot, offset, variables, &inner)?;
            }
            return Ok(());
        }
        let registers = declaration.ty.registers();
        let lanes = declaration.ty.lanes();
        let size = registers.saturating_mul(16);
        if registers > 1 {
            *offset = offset.div_ceil(16).saturating_mul(16);
        } else if (*offset % 16).saturating_add(size) > 16 {
            *offset = offset.saturating_add(16 - (*offset % 16));
        }
        let start = *offset;
        let name = format!("{path}{}", declaration.name);
        // The reflection record carries the name as the buffer declares it; the
        // qualified path is what the symbol table holds.
        let record_name = name.strip_prefix(path).unwrap_or(&name).to_string();
        let var = if registers > 1 {
            Var::ConstantMatrix {
                buffer: slot,
                register: start / 16,
                rows: lanes,
                columns: u8::try_from(registers).unwrap_or(1),
                ty: declaration.ty.scalar(),
            }
        } else {
            Var::Constant {
                buffer: slot,
                register: start / 16,
                component: u8::try_from((start % 16) / 4).unwrap_or(0),
                lanes,
                ty: declaration.ty.scalar(),
            }
        };
        self.globals.push((name.clone(), var));
        variables.push(VariableRecord {
            name: record_name,
            offset: start,
            size,
            ty: self.type_record(&declaration.ty),
        });
        *offset = start.saturating_add(size);
        Ok(())
    }

    /// The reflection type record for `ty`.
    fn type_record(&self, ty: &Type) -> TypeRecord {
        let code = match ty.scalar() {
            Scalar::Float => variable_type::FLOAT,
            Scalar::Int => variable_type::INT,
            Scalar::Uint => variable_type::UINT,
            Scalar::Bool => variable_type::BOOL,
        };
        match ty {
            Type::Void => TypeRecord::default(),
            Type::Scalar(_) => TypeRecord::scalar(code),
            Type::Vector(_, lanes) => TypeRecord::vector(code, u32::from(*lanes)),
            Type::Matrix(_, rows, columns) => {
                TypeRecord::matrix(code, u32::from(*rows), u32::from(*columns))
            }
            Type::Struct(name) => TypeRecord {
                class: chunks::variable_class::STRUCTURE,
                ty: variable_type::VOID,
                rows: 1,
                columns: 1,
                elements: 1,
                offset: 0,
                name: name.clone(),
                members: self
                    .unit
                    .structure(name)
                    .map(|declaration| {
                        declaration
                            .fields
                            .iter()
                            .map(|field| MemberRecord {
                                name: field.name.clone(),
                                offset: 0,
                                ty: self.type_record(&field.ty),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            },
            Type::Object(object) => TypeRecord {
                class: chunks::variable_class::OBJECT,
                ty: match object {
                    Object::Texture { cube: true, .. } => variable_type::TEXTURECUBEARRAY,
                    Object::Texture { arrayed: true, .. } => variable_type::TEXTURE2DARRAY,
                    Object::Texture { .. } => variable_type::TEXTURE2D,
                    Object::Sampler { .. } => variable_type::TEXTURE2D,
                    Object::Buffer {
                        structured: true,
                        read_write: true,
                        ..
                    } => variable_type::RWSTRUCTURED_BUFFER,
                    Object::Buffer {
                        read_write: true, ..
                    } => variable_type::RWBUFFER,
                    Object::Buffer { .. } => variable_type::STRUCTURED_BUFFER,
                },
                rows: 1,
                columns: 1,
                elements: 1,
                ..TypeRecord::default()
            },
        }
    }

    // ── signatures ──────────────────────────────────────────────────────────

    /// Declare one input register (or compute system value) per entry parameter
    /// and build `ISGN`.
    fn allocate_inputs(&mut self) -> Result<(), Diagnostic> {
        let mut flattened: Vec<(String, Type, Option<Semantic>)> = Vec::new();
        for parameter in &self.entry.params {
            match &parameter.ty {
                Type::Struct(name) => {
                    let fields = self
                        .unit
                        .structure(name)
                        .map(|declaration| declaration.fields.clone())
                        .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
                    for field in fields {
                        flattened.push((
                            format!("{}.{}", parameter.name, field.name),
                            field.ty.clone(),
                            field.semantic.clone(),
                        ));
                    }
                }
                ty => flattened.push((
                    parameter.name.clone(),
                    ty.clone(),
                    parameter.semantic.clone(),
                )),
            }
        }
        for (path, ty, semantic) in flattened {
            let semantic = semantic
                .ok_or_else(|| self.error(format!("the parameter `{path}` has no semantic")))?;
            if self.target.stage == Stage::Compute
                && let Some(space) = compute_system_value(&semantic)
            {
                self.globals.push((path, Var::SystemValue(space)));
                continue;
            }
            let register = self.next_input;
            self.next_input = self.next_input.saturating_add(1);
            let lanes = ty.lanes();
            self.inputs.push(SigElement {
                name: semantic.name.clone(),
                index: semantic.index,
                system_value: semantic.system_value(),
                component_type: ty.scalar().component_type(),
                register,
                mask: mask_of(lanes),
            });
            self.declarations.declaration(
                opcode::DCL_INPUT,
                0,
                &[Operand::write(Reg::Input(register), mask_of(lanes))],
            );
            self.globals.push((
                path,
                Var::Input {
                    register,
                    lanes,
                    ty: ty.scalar(),
                },
            ));
        }
        if self.target.stage == Stage::Compute {
            let [x, y, z] = self.numthreads;
            // Three `imm32` operands, one per dimension, as `dcl_thread_group`
            // takes them.
            self.declarations.declaration(
                opcode::DCL_THREAD_GROUP,
                0,
                &[
                    Operand::read(Reg::ImmediateWord(x)),
                    Operand::read(Reg::ImmediateWord(y)),
                    Operand::read(Reg::ImmediateWord(z)),
                ],
            );
        }
        Ok(())
    }

    /// Declare the output registers and the temps their values are collected in.
    fn allocate_outputs(&mut self) -> Result<(), Diagnostic> {
        let mut fields: Vec<(String, Type, Option<Semantic>)> = Vec::new();
        match &self.entry.ret {
            Type::Void => {}
            Type::Struct(name) => {
                let declaration = self
                    .unit
                    .structure(name)
                    .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
                for field in &declaration.fields {
                    fields.push((field.name.clone(), field.ty.clone(), field.semantic.clone()));
                }
            }
            ty => fields.push((String::new(), ty.clone(), self.entry.ret_semantic.clone())),
        }
        for (name, ty, semantic) in fields {
            let semantic = semantic.ok_or_else(|| {
                self.error(format!(
                    "the output `{}` has no semantic",
                    if name.is_empty() { "value" } else { &name }
                ))
            })?;
            let register = self.next_output;
            self.next_output = self.next_output.saturating_add(1);
            let lanes = ty.lanes();
            self.outputs.push(SigElement {
                name: semantic.name.clone(),
                index: semantic.index,
                system_value: semantic.system_value(),
                component_type: ty.scalar().component_type(),
                register,
                mask: mask_of(lanes),
            });
            self.declarations.declaration(
                opcode::DCL_OUTPUT,
                0,
                &[Operand::write(Reg::Output(register), mask_of(lanes))],
            );
            let temp = self.temp();
            self.return_slots.push(ReturnSlot { temp, lanes });
        }
        Ok(())
    }

    // ── body ────────────────────────────────────────────────────────────────

    /// Emit the entry point's body, the wrapper loop, the output stores and the
    /// single `ret`.
    fn emit_body(&mut self) -> Result<(), Diagnostic> {
        self.return_flag = self.temp();
        self.set_flag(self.return_flag);
        for index in 0..self.return_slots.len() {
            let Some(slot) = self.return_slots.get(index).copied() else {
                continue;
            };
            let zero = self.imm([0.0, 0.0, 0.0, 0.0]);
            self.emit(
                opcode::MOV,
                0,
                &[
                    Operand::write(Reg::Temp(slot.temp), mask_of(slot.lanes)),
                    zero.operand(),
                ],
            );
        }
        let statics = std::mem::take(&mut self.statics);
        for var in &statics {
            self.zero_var(var);
        }
        let static_inits = std::mem::take(&mut self.static_inits);
        for (var, init) in &static_inits {
            let value = self.eval(init)?;
            self.store_var(var, &value)?;
        }
        self.body.declaration(opcode::LOOP, 0, &[]);
        let entry = self.entry;
        let body = entry.body.clone();
        self.statements(&body)?;
        self.body.declaration(opcode::BREAK, 0, &[]);
        self.body.declaration(opcode::ENDLOOP, 0, &[]);
        for index in 0..self.return_slots.len() {
            let Some(slot) = self.return_slots.get(index).copied() else {
                continue;
            };
            let register = u32::try_from(index).unwrap_or(0);
            self.emit(
                opcode::MOV,
                0,
                &[
                    Operand::write(Reg::Output(register), mask_of(slot.lanes)),
                    Operand::read(Reg::Temp(slot.temp)),
                ],
            );
        }
        self.body.declaration(opcode::RET, 0, &[]);
        Ok(())
    }

    /// `temp.x = 1`, the shape every flag write takes.
    fn set_flag(&mut self, temp: u32) {
        let one = self.imm_bits([1, 0, 0, 0], Scalar::Uint);
        self.emit(
            opcode::MOV,
            0,
            &[Operand::write(Reg::Temp(temp), 1), one.operand()],
        );
    }

    pub(super) fn statements(&mut self, body: &[Stmt]) -> Result<(), Diagnostic> {
        for statement in body {
            self.statement(statement)?;
        }
        Ok(())
    }

    fn statement(&mut self, statement: &Stmt) -> Result<(), Diagnostic> {
        match statement {
            Stmt::Decl { ty, name, init } => {
                let var = self.declare(ty)?;
                if let Some(init) = init {
                    let value = self.eval(init)?;
                    self.store_var(&var, &value)?;
                }
                self.bind(name, var);
            }
            Stmt::Assign { target, op, value } => {
                let place = self.place(target)?;
                let src = match op {
                    None => self
                        .eval(value)?
                        .vector()
                        .ok_or_else(|| self.error("a matrix or struct cannot be assigned here"))?,
                    Some(op) => {
                        let current = self.read_place(place)?;
                        let right = self.eval(value)?.vector().ok_or_else(|| {
                            self.error("a compound assignment needs a scalar or vector")
                        })?;
                        self.apply_binary(*op, current, right)?
                    }
                };
                self.write_place(place, src);
            }
            Stmt::Expr(expression) => {
                drop(self.eval(expression)?);
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let condition = self.condition(cond)?;
                self.body
                    .declaration(opcode::IF, super::sm4::TEST_NONZERO, &[condition.operand()]);
                self.scopes.push(Vec::new());
                self.statements(then_body)?;
                self.scopes.pop();
                if !else_body.is_empty() {
                    self.body.declaration(opcode::ELSE, 0, &[]);
                    self.scopes.push(Vec::new());
                    self.statements(else_body)?;
                    self.scopes.pop();
                }
                self.body.declaration(opcode::ENDIF, 0, &[]);
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
            } => {
                self.scopes.push(Vec::new());
                if let Some(init) = init {
                    self.statement(init)?;
                }
                self.body.declaration(opcode::LOOP, 0, &[]);
                if let Some(cond) = cond {
                    self.break_unless(cond)?;
                }
                self.loop_body(body, step.as_deref())?;
                self.body.declaration(opcode::ENDLOOP, 0, &[]);
                self.return_check();
                self.scopes.pop();
            }
            Stmt::While { cond, body } => {
                self.body.declaration(opcode::LOOP, 0, &[]);
                self.break_unless(cond)?;
                self.loop_body(body, None)?;
                self.body.declaration(opcode::ENDLOOP, 0, &[]);
                self.return_check();
            }
            Stmt::DoWhile { body, cond } => {
                self.body.declaration(opcode::LOOP, 0, &[]);
                self.loop_body(body, None)?;
                self.break_unless(cond)?;
                self.body.declaration(opcode::ENDLOOP, 0, &[]);
                self.return_check();
            }
            Stmt::Return(value) => {
                let target = self.returns.last().cloned();
                match target {
                    Some(ReturnTarget::Entry) => {
                        if let Some(value) = value {
                            let value = self.eval(value)?;
                            self.write_return(&value)?;
                        }
                        self.set_flag(self.return_flag);
                        self.body.declaration(opcode::BREAK, 0, &[]);
                    }
                    Some(ReturnTarget::Inline { result, loop_depth }) => {
                        if self.loops.len() > loop_depth {
                            return Err(self.error(
                                "`return` inside a loop of a helper function is not supported",
                            ));
                        }
                        if let Some(value) = value {
                            let value = self.eval(value)?;
                            self.store_var(&result, &value)?;
                        }
                        self.body.declaration(opcode::BREAK, 0, &[]);
                    }
                    None => return Err(self.error("`return` outside a function")),
                }
            }
            Stmt::Discard => {
                self.body.declaration(opcode::DISCARD, 0, &[]);
            }
            Stmt::Break => {
                let flag = self.loops.last().map(|frame| frame.break_flag);
                let Some(flag) = flag else {
                    return Err(self.error("`break` outside a loop"));
                };
                self.set_flag(flag);
                self.body.declaration(opcode::BREAK, 0, &[]);
            }
            Stmt::Continue => {
                if self.loops.is_empty() {
                    return Err(self.error("`continue` outside a loop"));
                }
                // Break out of the once-loop; the increment follows it.
                self.body.declaration(opcode::BREAK, 0, &[]);
            }
            Stmt::Block(body) => {
                self.scopes.push(Vec::new());
                self.statements(body)?;
                self.scopes.pop();
            }
        }
        Ok(())
    }

    /// One loop body: the once-loop, the unwind checks, and the increment.
    fn loop_body(&mut self, body: &[Stmt], step: Option<&Stmt>) -> Result<(), Diagnostic> {
        let break_flag = self.temp();
        self.loops.push(LoopFrame { break_flag });
        self.body.declaration(opcode::LOOP, 0, &[]);
        self.scopes.push(Vec::new());
        self.statements(body)?;
        self.scopes.pop();
        self.body.declaration(opcode::BREAK, 0, &[]);
        self.body.declaration(opcode::ENDLOOP, 0, &[]);
        self.loops.pop();
        self.body.declaration(
            opcode::BREAKC,
            0,
            &[Operand::read(Reg::Temp(self.return_flag))],
        );
        self.body
            .declaration(opcode::BREAKC, 0, &[Operand::read(Reg::Temp(break_flag))]);
        if let Some(step) = step {
            self.statement(step)?;
        }
        Ok(())
    }

    /// After a loop: leave the enclosing loop when the loop returned.
    fn return_check(&mut self) {
        self.body.declaration(
            opcode::BREAKC,
            0,
            &[Operand::read(Reg::Temp(self.return_flag))],
        );
    }

    /// Break out of the loop unless `cond` holds.
    fn break_unless(&mut self, cond: &Expr) -> Result<(), Diagnostic> {
        let value = self.eval(cond)?;
        let value = value
            .vector()
            .ok_or_else(|| self.error("a loop condition must be a scalar or vector"))?;
        let zero = self.imm([0.0; 4]);
        let value = self.as_float(value);
        let mask = self.op2(opcode::NE, value, zero, Scalar::Uint);
        // `breakc` without the nonzero test breaks when the operand is zero.
        self.body.declaration(opcode::BREAKC, 0, &[mask.operand()]);
        Ok(())
    }

    /// A condition as an all-ones/zero lane mask, for `if_nz`.
    pub(super) fn condition(&mut self, cond: &Expr) -> Result<Src, Diagnostic> {
        let value = self.eval(cond)?;
        let value = value
            .vector()
            .ok_or_else(|| self.error("a condition must be a scalar or vector"))?;
        let zero = self.imm_bits([0; 4], Scalar::Uint);
        let value = self.as_float(value);
        Ok(self.op2(opcode::NE, value, zero, Scalar::Uint))
    }

    /// Copy the returned value into the output slots.
    fn write_return(&mut self, value: &Value) -> Result<(), Diagnostic> {
        match value {
            Value::Structure(fields) => {
                for (index, (_, field)) in fields.iter().enumerate() {
                    let Some(slot) = self.return_slots.get(index).copied() else {
                        return Err(
                            self.error("the returned struct has more fields than the output")
                        );
                    };
                    let src = field
                        .vector()
                        .ok_or_else(|| self.error("a nested struct cannot be returned"))?;
                    self.emit(
                        opcode::MOV,
                        0,
                        &[
                            Operand::write(Reg::Temp(slot.temp), mask_of(slot.lanes)),
                            src.widened(slot.lanes).operand(),
                        ],
                    );
                }
                Ok(())
            }
            Value::Vector(src) => {
                let Some(slot) = self.return_slots.first().copied() else {
                    return Ok(());
                };
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(slot.temp), mask_of(slot.lanes)),
                        src.widened(slot.lanes).operand(),
                    ],
                );
                Ok(())
            }
            Value::Matrix { .. } => Err(self.error("a matrix cannot be returned from a shader")),
        }
    }

    // ── scopes ──────────────────────────────────────────────────────────────

    pub(super) fn bind(&mut self, name: &str, var: Var) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.push((name.to_string(), var));
        }
    }

    /// Look `path` up in the innermost scope that has it.
    ///
    /// Two HLSL scoping rules are resolved here rather than at each use site:
    /// a dotted path walks the fields of a struct-typed variable (`out.uv`), and
    /// a `cbuffer` member is visible by its bare name as well as by its
    /// qualified one (`tint` for `Material.tint`).
    pub(super) fn lookup(&self, path: &str) -> Option<Var> {
        if let Some(var) = self.lookup_qualified(path) {
            return Some(var);
        }
        if let Some((head, rest)) = path.split_once('.') {
            let mut var = self
                .lookup_qualified(head)
                .or_else(|| self.lookup_member(head))?;
            for field in rest.split('.') {
                let Var::Structure(entries) = var else {
                    return None;
                };
                var = entries.into_iter().find(|(name, _)| name == field)?.1;
            }
            return Some(var);
        }
        self.lookup_member(path)
    }

    /// The first scope, innermost first, that declares `name` exactly.
    fn lookup_qualified(&self, name: &str) -> Option<Var> {
        for scope in self.scopes.iter().rev() {
            if let Some((_, var)) = scope.iter().rev().find(|(entry, _)| entry == name) {
                return Some(var.clone());
            }
        }
        self.globals
            .iter()
            .find(|(entry, _)| entry == name)
            .map(|(_, var)| var.clone())
    }

    /// A `cbuffer` member by its bare name: `tint` for `Material.tint`.
    ///
    /// Two buffers that both declare the name are ambiguous, which `d3dcompiler`
    /// reports as an error; the first is chosen here.
    fn lookup_member(&self, name: &str) -> Option<Var> {
        let suffix = format!(".{name}");
        self.globals
            .iter()
            .find(|(entry, _)| entry.ends_with(&suffix))
            .map(|(_, var)| var.clone())
    }

    /// Declare a local of `ty` under `name`, returning the variable.
    pub(super) fn declare(&mut self, ty: &Type) -> Result<Var, Diagnostic> {
        Ok(match ty {
            Type::Scalar(scalar) => Var::Vector {
                temp: self.temp(),
                lanes: 1,
                ty: *scalar,
            },
            Type::Vector(scalar, lanes) => Var::Vector {
                temp: self.temp(),
                lanes: *lanes,
                ty: *scalar,
            },
            Type::Matrix(scalar, rows, columns) => {
                let mut temps = Vec::new();
                for _ in 0..*columns {
                    temps.push(self.temp());
                }
                Var::Matrix {
                    columns: temps,
                    rows: *rows,
                    ty: *scalar,
                }
            }
            Type::Struct(name) => {
                let fields = self
                    .unit
                    .structure(name)
                    .map(|declaration| declaration.fields.clone())
                    .ok_or_else(|| self.error(format!("unknown struct `{name}`")))?;
                let mut entries = Vec::new();
                for field in &fields {
                    let var = self.declare(&field.ty)?;
                    entries.push((field.name.clone(), var));
                }
                Var::Structure(entries)
            }
            Type::Object(_) | Type::Void => {
                return Err(self.error("this type cannot be declared inside a function"));
            }
        })
    }

    /// Store `value` into `var`.
    pub(super) fn store_var(&mut self, var: &Var, value: &Value) -> Result<(), Diagnostic> {
        match (var, value) {
            (Var::Vector { temp, lanes, ty }, Value::Vector(src)) => {
                let src = self.as_kind(*src, *ty);
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(*temp), mask_of(*lanes)),
                        src.widened(*lanes).operand(),
                    ],
                );
                Ok(())
            }
            (
                Var::Matrix { columns, rows, ty },
                Value::Matrix {
                    columns: source, ..
                },
            ) => {
                for (index, column) in source.iter().enumerate() {
                    let Some(temp) = columns.get(index) else {
                        break;
                    };
                    let column = self.as_kind(*column, *ty);
                    self.emit(
                        opcode::MOV,
                        0,
                        &[
                            Operand::write(Reg::Temp(*temp), mask_of(*rows)),
                            column.widened(*rows).operand(),
                        ],
                    );
                }
                Ok(())
            }
            (Var::Structure(fields), Value::Structure(values)) => {
                for (index, (_, field)) in fields.iter().enumerate() {
                    let Some((_, value)) = values.get(index) else {
                        break;
                    };
                    self.store_var(field, value)?;
                }
                Ok(())
            }
            _ => Err(self.error("the initializer does not match the declared type")),
        }
    }

    /// Zero every lane of a `static` global's temps.
    fn zero_var(&mut self, var: &Var) {
        match var {
            Var::Vector { temp, lanes, .. } => {
                let zero = self.imm([0.0; 4]);
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(*temp), mask_of(*lanes)),
                        zero.operand(),
                    ],
                );
            }
            Var::Matrix { columns, rows, .. } => {
                for column in columns {
                    let zero = self.imm([0.0; 4]);
                    self.emit(
                        opcode::MOV,
                        0,
                        &[
                            Operand::write(Reg::Temp(*column), mask_of(*rows)),
                            zero.operand(),
                        ],
                    );
                }
            }
            Var::Structure(fields) => {
                for (_, field) in fields {
                    self.zero_var(field);
                }
            }
            _ => {}
        }
    }

    /// `src` read as `ty`'s interpretation, converting numerically when needed.
    pub(super) fn as_kind(&mut self, src: Src, ty: Scalar) -> Src {
        if src.ty == ty {
            return src;
        }
        match ty {
            Scalar::Float => self.as_float(src),
            ty => self.as_int(src, ty),
        }
    }

    // ── assignment targets ──────────────────────────────────────────────────

    /// Resolve an assignment target.
    pub(super) fn place(&mut self, target: &Expr) -> Result<Place, Diagnostic> {
        if let Some(path) = path_of(target)
            && let Some(var) = self.lookup(&path)
            && let Var::Vector { temp, lanes, ty } = var
        {
            return Ok(Place::Temp {
                temp,
                ty,
                lanes,
                map: IDENTITY,
            });
        }
        if let Expr::Field(base, field) = target
            && let Some(path) = path_of(base)
            && let Some(Var::Vector { temp, ty, .. }) = self.lookup(&path)
        {
            let components = swizzle_components(field)?;
            let lanes = u8::try_from(components.len()).unwrap_or(4);
            let mut map = [0u8; 4];
            for (lane, component) in components.iter().enumerate() {
                map[lane] = *component;
            }
            return Ok(Place::Temp {
                temp,
                ty,
                lanes,
                map,
            });
        }
        if let Expr::Index(base, coord) = target
            && let Some(path) = path_of(base)
            && let Some(Var::Resource {
                texture: Some(register),
                shape,
                ..
            }) = self.lookup(&path)
            && shape.read_write
        {
            let coord = self.eval(coord)?;
            let coord = coord
                .vector()
                .ok_or_else(|| self.error("a UAV index must be a scalar or vector"))?;
            return Ok(Place::UavStore { register, coord });
        }
        Err(self.error("this expression cannot be assigned to"))
    }

    /// The current value of a place.
    pub(super) fn read_place(&mut self, place: Place) -> Result<Src, Diagnostic> {
        match place {
            Place::Temp {
                temp,
                ty,
                lanes,
                map,
            } => Ok(Src {
                reg: Reg::Temp(temp),
                swizzle: map,
                lanes,
                ty,
            }),
            Place::UavStore { .. } => Err(self.error("a UAV store cannot be read")),
        }
    }

    /// Store `value` into a place.
    pub(super) fn write_place(&mut self, place: Place, value: Src) {
        match place {
            Place::Temp {
                temp,
                ty,
                lanes,
                map,
            } => {
                let mut mask = 0u8;
                let mut dest_swizzle = IDENTITY;
                for lane in 0..lanes {
                    let component = map[usize::from(lane)];
                    mask |= 1 << component;
                    dest_swizzle[usize::from(component)] = lane;
                }
                let value = self.as_kind(value, ty);
                let value = value.widened(lanes);
                // A one-lane value fills every mapped lane; otherwise value
                // lane `lane` lands in the component `map[lane]`, which is the
                // destination swizzle the masked `mov` reads.
                let read = if value.lanes == 1 {
                    [0u8; 4]
                } else {
                    dest_swizzle
                };
                self.emit(
                    opcode::MOV,
                    0,
                    &[
                        Operand::write(Reg::Temp(temp), mask),
                        Operand::read_swizzled(value.reg, read),
                    ],
                );
            }
            Place::UavStore { register, coord } => {
                self.body.declaration(
                    opcode::STORE_UAV_TYPED,
                    0,
                    &[
                        Operand::write(Reg::Uav(register), 0xF),
                        coord.operand(),
                        value.operand(),
                    ],
                );
            }
        }
    }

    // ── assembly ────────────────────────────────────────────────────────────

    /// Wrap the instruction stream in its declarations and the container.
    fn assemble(self, flags: u32) -> Result<Vec<u8>, Diagnostic> {
        let mut program = Asm::default();
        program.push_words(self.declarations.words());
        let temps = self.next_temp.min(4095);
        program.declaration(opcode::DCL_TEMPS, temps << 11, &[]);
        program.push_words(self.body.words());
        let words = program.into_words();
        if words.len() > 0x400 {
            // Not a hard format limit, but a 1024-instruction shader in this
            // compiler's one-temp-per-value style means the guest's source is far
            // larger than the profile was designed for.
            tracing::debug!(
                instructions = words.len(),
                "D3DCompile produced a long shader"
            );
        }
        let version = (self.target.stage.program_type() << 16) | self.target.version_word();
        let program_chunk = chunks::program(version, &words);
        let isgn = chunks::signature(&self.inputs);
        let osgn = chunks::signature(&self.outputs);
        let rdef = chunks::resources(&ResourceRecord {
            program_type: self.target.stage.program_type(),
            major: self.target.major,
            minor: self.target.minor,
            flags,
            cbuffers: self.cbuffers,
            bindings: self.bindings,
        });
        let chunks: Vec<([u8; 4], Vec<u8>)> = vec![
            (container::TAG_ISGN, isgn),
            (container::TAG_OSGN, osgn),
            (container::TAG_RDEF, rdef),
            (self.target.program_tag(), program_chunk),
        ];
        let borrowed: Vec<([u8; 4], &[u8])> = chunks
            .iter()
            .map(|(tag, payload)| (*tag, payload.as_slice()))
            .collect();
        Ok(container::build(&borrowed))
    }
}

/// The register a resource declaration binds to: its explicit `register(…)`, or
/// the lowest index in its class not already taken.
fn free_register(declaration: &Declaration, taken: &[u32]) -> u32 {
    if let Some(register) = declaration.register {
        return register.index;
    }
    let mut register = 0u32;
    while taken.contains(&register) {
        register = register.saturating_add(1);
    }
    register
}

/// The chained extended token word a `dcl_resource`/`dcl_uav_typed` carries its
/// `D3D_SRV_DIMENSION` in: `D3D11_SB_EXTENDED_OPCODE_RESOURCE_DIM` is kind 2 in
/// the low six bits, with the dimension above it.
fn resource_dimension(dimension: u32) -> u32 {
    2 | ((dimension & 0x1F) << 6)
}

/// The compute system value a semantic names.
fn compute_system_value(semantic: &Semantic) -> Option<Reg> {
    match semantic.name.as_str() {
        "SV_DISPATCHTHREADID" => Some(Reg::ThreadId),
        "SV_GROUPID" => Some(Reg::GroupId),
        "SV_GROUPTHREADID" => Some(Reg::GroupIdInGroup),
        "SV_GROUPINDEX" => Some(Reg::GroupIndex),
        _ => None,
    }
}

/// Flatten `a.b.c` / `a[x]`-free expressions into a dotted name.
pub(super) fn path_of(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Ident(name) => Some(name.clone()),
        Expr::Field(base, field) => Some(format!("{}.{field}", path_of(base)?)),
        _ => None,
    }
}

/// The components a swizzle names: `.xyz`, `.rgba`, `.stpq`, or one letter.
pub(super) fn swizzle_components(field: &str) -> Result<Vec<u8>, Diagnostic> {
    let mut components = Vec::new();
    for character in field.chars() {
        let component = match character {
            'x' | 'r' | 's' => 0u8,
            'y' | 'g' | 't' => 1,
            'z' | 'b' | 'p' => 2,
            'w' | 'a' | 'q' => 3,
            other => {
                return Err(Diagnostic::new(
                    "<source>",
                    0,
                    0,
                    format!("`{other}` is not a swizzle component"),
                ));
            }
        };
        components.push(component);
    }
    if components.is_empty() || components.len() > 4 {
        return Err(Diagnostic::new(
            "<source>",
            0,
            0,
            format!("`{field}` is not a swizzle"),
        ));
    }
    Ok(components)
}
