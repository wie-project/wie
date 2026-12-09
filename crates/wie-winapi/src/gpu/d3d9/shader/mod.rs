//! D3D9 shader bytecode → WGSL, for the programmable stages of the
//! `WIE_D3D9=gpu` path.
//!
//! # Why translate the bytecode instead of running the interpreter
//!
//! `WIE_D3D9=gpu` renders with Metal, and the route to it is WGSL: `naga`
//! translates the module into Metal shading language. The
//! fixed-function path generates one module per [`PipelineKey`]; a *programmable*
//! draw needs the guest's own shader there instead. So the tokenized shader
//! (`d3d9_shader::ParsedShader`) is translated to a WGSL **body** — a struct
//! declaration plus one function per subroutine and one entry function — once
//! per created shader object, and the module generator (`gpu::d3d9::wgsl`) wraps
//! that body in the fixed-function affixes it already emits (vertex attributes,
//! the clip-space remap, the alpha test, fog).
//!
//! Splitting body from wrapper is what makes the translation cacheable: a body
//! depends on the bytecode alone, never on render state, so it is generated once
//! in `CreateVertexShader`/`CreatePixelShader` and stored on the shader record.
//!
//! # The reference is the CPU interpreter, not real hardware
//!
//! Every formula here mirrors `d3d9_render/{vs,ps,operand,flow}.rs`, quirks
//! included (each is called out where it is emitted). Where the CPU interpreter
//! and the D3D9 documentation disagree, the interpreter wins: it is the oracle
//! the GPU path is compared against.
//!
//! # Control flow
//!
//! D3D9 bytecode control flow is already structured — `if`/`else`/`endif`,
//! `loop`/`endloop` and `rep`/`endrep` nest properly — so blocks map one-for-one
//! onto WGSL `if`/`else` and `loop`/`break`. `call`/`label`/`ret` become WGSL
//! functions taking the register file by pointer; D3D9 forbids recursion, so a
//! shader whose call graph cycles is rejected (and the device falls back) rather
//! than emitted as a WGSL validation error.
//!
//! Anything that cannot be lowered faithfully — a block structure that is not
//! well nested, a predicated flow-control instruction, a recursive call graph —
//! returns `Err` and sends the device to the CPU renderer with one `WARN`.

use std::sync::Arc;

use crate::d3d9_shader::{
    D3DDECLUSAGE_COLOR, D3DDECLUSAGE_TEXCOORD, D3DSPC_EQ, D3DSPC_GE, D3DSPC_GT, D3DSPC_LE,
    D3DSPC_LT, D3DSPC_NE, ParsedShader, PsInstruction, PsOp, RegType, Semantic, ShaderKind,
    ShaderProgram,
};

mod operand;
mod ops;

/// Why a shader has no GPU translation. The device falls back to the CPU renderer
/// with one `WARN` naming it (`gpu::d3d9::fall_back`).
pub(crate) type ShaderResult<T> = Result<T, &'static str>;

/// The register-file sizes (`d3d9_render/vs.rs`'s contract, Shader Model 3.0's
/// counts — a vs_2_x/ps_2_x shader simply reaches fewer of them).
const VS_TEMP_COUNT: usize = 32;
/// `v0..v15` — the FVF stream inputs.
const VS_INPUT_COUNT: usize = 16;
/// `oPos`/`oFog`/`oPts`.
const VS_RASTOUT_COUNT: usize = 3;
/// `oD0`/`oD1`.
const VS_ATTROUT_COUNT: usize = 2;
/// `oT0..oT7` (vs_2_x) / `o0..o11` (vs_3_0).
const VS_TEXCRDOUT_COUNT: usize = 12;
/// `i0..i15`/`aL` — the integer registers.
const VS_LOOP_COUNT: usize = 16;
/// The pixel stage's temp registers `r0..r31`.
const PS_TEMP_COUNT: usize = 32;
/// The pixel stage's input registers `v0..v15`.
const PS_INPUT_COUNT: usize = 16;
/// `t0..t7` — the pixel stage's texture-coordinate registers.
const PS_TEXCOORD_COUNT: usize = 8;

/// The constant files' sizes (the tokenizer's contract).
const VS_CONST: i32 = 256;
const PS_CONST: i32 = 256;

/// The CPU interpreter's per-execution instruction budget
/// (`d3d9_render/flow.rs`'s `MAX_SHADER_STEPS`). The GPU path counts loop
/// iterations against it so a guest shader cannot wedge the device.
const MAX_SHADER_STEPS: u32 = 1_000_000;

/// The arithmetic helpers a translated body may call, for the module generator
/// to append once (a two-stage module would otherwise define them twice).
#[must_use]
pub(crate) fn helpers() -> String {
    ops::nrm_helper() + &ops::sincos_helper()
}

/// A pair of source operands as WGSL expressions.
type SourcePair = (String, String);

/// Translate a created shader's tokens into the WGSL body for its stage.
///
/// The text declares the stage's register-file struct and one entry function
/// (`vs_program`/`ps_program`); `gpu::d3d9::wgsl` appends it to the generated
/// module, which supplies the uniform block and the sampler bindings.
/// The GPU translation of one created shader: its cache key and body.
///
/// Called from `CreateVertexShader`/`CreatePixelShader`, so translation happens
/// exactly once per shader object and never on a draw's path.
#[must_use]
pub(crate) fn program(bytecode: &[u32], parsed: &ParsedShader) -> ShaderProgram {
    ShaderProgram {
        hash: bytecode_hash(bytecode),
        body: program_body(parsed).map(Arc::from),
    }
}

pub(crate) fn program_body(parsed: &ParsedShader) -> ShaderResult<String> {
    let mut translator = Translator::new(parsed);
    translator.discover()?;
    translator.translate()
}

/// A content hash of the shader bytecode: the pipeline cache key a translated
/// shader is cached under (never 0, which means "no shader bound").
#[must_use]
pub(crate) fn bytecode_hash(bytecode: &[u32]) -> u64 {
    // FNV-1a 64 over the token stream.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for token in bytecode {
        for byte in token.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    if hash == 0 { 1 } else { hash }
}

/// One subroutine the shader calls: the `label`'s body, emitted as a WGSL
/// function over the register file.
struct Subroutine {
    /// The label number (`label l#`).
    label: u16,
    /// The first instruction of the body (`label` pc + 1).
    start: usize,
    /// The pc of the body's terminating `ret` (or the shader's `end`).
    end: usize,
    /// The labels this body calls, for the recursion check.
    calls: Vec<u16>,
}

/// What ended a walked block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The `end` token, or the end of the instruction list.
    End,
    /// An `else`.
    Else,
    /// An `endif`.
    EndIf,
    /// An `endloop`.
    EndLoop,
    /// An `endrep`.
    EndRep,
    /// A `ret` in a subroutine body.
    Ret,
}

/// How a walked block ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// The requested terminator was reached: execution continues after it.
    Fell,
    /// A `break` or `ret` was emitted, and the rest of the block skipped.
    Terminated,
}

/// The emitted module section for one shader, plus the state the walk needs.
struct Translator<'a> {
    parsed: &'a ParsedShader,
    /// The emitted WGSL, subroutines first.
    out: String,
    /// The current indent depth, in four-space steps.
    depth: usize,
    /// The instruction cursor.
    pc: usize,
    /// `label l#` → the label instruction's pc.
    labels: Vec<(u16, usize)>,
    /// The called labels, in first-call order.
    subroutines: Vec<Subroutine>,
    /// The unique-name counter for the loop locals.
    next_id: usize,
}

impl<'a> Translator<'a> {
    fn new(parsed: &'a ParsedShader) -> Self {
        Self {
            parsed,
            out: String::new(),
            depth: 0,
            pc: 0,
            labels: Vec::new(),
            subroutines: Vec::new(),
            next_id: 0,
        }
    }

    // ── emission helpers ───────────────────────────────────────────────

    fn line(&mut self, text: &str) {
        for _ in 0..self.depth {
            self.out.push_str("    ");
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    fn open(&mut self, text: &str) {
        self.line(text);
        self.depth = self.depth.saturating_add(1);
    }

    fn close(&mut self, text: &str) {
        self.depth = self.depth.saturating_sub(1);
        self.line(text);
    }

    fn dedent_close(&mut self, text: &str) {
        self.depth = self.depth.saturating_sub(1);
        self.line(text);
    }

    /// A fresh suffix for the locals of one nested block.
    fn next_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// The next instruction token, or `None` past the end of the stream.
    fn peek(&self) -> Option<&'a PsInstruction> {
        self.parsed.instructions.get(self.pc)
    }

    fn stage_prefix(&self) -> &'static str {
        match self.parsed.kind {
            ShaderKind::Vertex => "vs",
            ShaderKind::Pixel => "ps",
        }
    }

    fn regs_type(&self) -> &'static str {
        match self.parsed.kind {
            ShaderKind::Vertex => "VsRegs",
            ShaderKind::Pixel => "PsRegs",
        }
    }

    // ── discovery: labels, subroutine bodies, recursion ────────────────

    /// Collect the labels and the subroutines this shader calls.
    fn discover(&mut self) -> ShaderResult<()> {
        for (pc, instr) in self.parsed.instructions.iter().enumerate() {
            if instr.op == PsOp::Label
                && let Some(dst) = &instr.dst
            {
                self.labels.push((dst.reg_num, pc));
            }
        }
        let called: Vec<u16> = self
            .parsed
            .instructions
            .iter()
            .filter(|instr| matches!(instr.op, PsOp::Call | PsOp::CallNz))
            .map(instr_label)
            .collect();
        for label in called {
            if self.subroutines.iter().any(|sub| sub.label == label) {
                continue;
            }
            let start = self
                .labels
                .iter()
                .find(|(reg, _)| *reg == label)
                .map(|(_, pc)| pc.saturating_add(1))
                .ok_or("a shader that calls a label it never declares")?;
            let end = subroutine_end(&self.parsed.instructions, start)?;
            let calls = callees(&self.parsed.instructions, start, end);
            self.subroutines.push(Subroutine {
                label,
                start,
                end,
                calls,
            });
        }
        self.check_recursion()
    }

    /// Reject a call graph that cycles anywhere reachable from the entry point.
    ///
    /// WGSL forbids recursion and D3D9 bytecode cannot express it, so a cycle
    /// means malformed bytecode: the device falls back to the CPU renderer rather
    /// than emitting a module naga would reject.
    fn check_recursion(&self) -> ShaderResult<()> {
        let mut roots: Vec<u16> = Vec::new();
        for instr in &self.parsed.instructions {
            if matches!(instr.op, PsOp::Call | PsOp::CallNz) {
                let label = instr_label(instr);
                if !roots.contains(&label) && self.subroutine_index(label).is_some() {
                    roots.push(label);
                }
            }
        }
        for root in roots {
            let mut visiting: Vec<u16> = Vec::new();
            self.walk_calls(root, &mut visiting)?;
        }
        Ok(())
    }

    fn walk_calls(&self, label: u16, visiting: &mut Vec<u16>) -> ShaderResult<()> {
        if visiting.contains(&label) {
            return Err("a shader whose subroutines call each other in a cycle");
        }
        visiting.push(label);
        let calls = self
            .subroutines
            .iter()
            .find(|sub| sub.label == label)
            .map(|sub| sub.calls.clone())
            .unwrap_or_default();
        for next in calls {
            self.walk_calls(next, visiting)?;
        }
        let _ = visiting.pop();
        Ok(())
    }

    /// The subroutine index a `call` targets.
    fn subroutine_index(&self, label: u16) -> Option<usize> {
        self.subroutines.iter().position(|sub| sub.label == label)
    }

    // ── top level ─────────────────────────────────────────────────────

    fn translate(&mut self) -> ShaderResult<String> {
        for index in 0..self.subroutines.len() {
            self.emit_subroutine(index)?;
        }
        self.emit_main()?;
        let head = self.structs();
        Ok(head + &self.out)
    }

    /// The stage's struct declarations, the constant-register accessors and the
    /// two arithmetic helpers.
    fn structs(&self) -> String {
        let mut text = String::new();
        match self.parsed.kind {
            ShaderKind::Vertex => {
                text.push_str("struct VsRegs {\n");
                text.push_str("    temp: array<vec4<f32>, ");
                text.push_str(&VS_TEMP_COUNT.to_string());
                text.push_str(">,\n    addr: vec4<f32>,\n    pred: vec4<f32>,\n");
                text.push_str("    rast: array<vec4<f32>, ");
                text.push_str(&VS_RASTOUT_COUNT.to_string());
                text.push_str(">,\n    attr: array<vec4<f32>, ");
                text.push_str(&VS_ATTROUT_COUNT.to_string());
                text.push_str(">,\n    tcrd: array<vec4<f32>, ");
                text.push_str(&VS_TEXCRDOUT_COUNT.to_string());
                text.push_str(">,\n    counter: array<vec4<i32>, ");
                text.push_str(&VS_LOOP_COUNT.to_string());
                text.push_str(">,\n    steps: u32,\n};\n\n");
                text.push_str("struct VsProgramOut {\n    pos: vec4<f32>,\n");
                text.push_str("    color: vec4<f32>,\n    uv: vec2<f32>,\n};\n\n");
                text.push_str(&constant_accessor(
                    "u.vs_c",
                    VS_CONST,
                    "fn vs_const(index: i32) -> vec4<f32> {\n",
                ));
            }
            ShaderKind::Pixel => {
                text.push_str("struct PsRegs {\n");
                text.push_str("    temp: array<vec4<f32>, ");
                text.push_str(&PS_TEMP_COUNT.to_string());
                text.push_str(">,\n    input: array<vec4<f32>, ");
                text.push_str(&PS_INPUT_COUNT.to_string());
                text.push_str(">,\n    tc: array<vec4<f32>, ");
                text.push_str(&PS_TEXCOORD_COUNT.to_string());
                text.push_str(">,\n    out0: vec4<f32>,\n    pred: vec4<f32>,\n");
                // `vPos` / `vFace` — the `dcl`-declared misc fragment inputs.
                text.push_str("    vpos: vec4<f32>,\n    vface: vec4<f32>,\n");
                text.push_str("    counter: array<vec4<i32>, ");
                text.push_str(&VS_LOOP_COUNT.to_string());
                text.push_str(">,\n    steps: u32,\n};\n\n");
                text.push_str(&constant_accessor(
                    "u.ps_c",
                    PS_CONST,
                    "fn ps_const(index: i32) -> vec4<f32> {\n",
                ));
            }
        }
        text
    }

    /// Emit one subroutine as a WGSL function over the register file.
    fn emit_subroutine(&mut self, index: usize) -> ShaderResult<()> {
        let Some(sub) = self.subroutines.get(index) else {
            return Ok(());
        };
        let (start, end, label) = (sub.start, sub.end, sub.label);
        self.line(&format!(
            "// subroutine l{label}\nfn {}_sub_{label}(r: ptr<function, {}>) {{",
            self.stage_prefix(),
            self.regs_type()
        ));
        self.depth = self.depth.saturating_add(1);
        self.pc = start;
        if start < end {
            self.walk(&[Stop::Ret, Stop::End])?;
        }
        self.depth = self.depth.saturating_sub(1);
        self.line("}");
        self.line("");
        Ok(())
    }

    /// Emit the stage's entry function (`vs_program` / `ps_program`).
    fn emit_main(&mut self) -> ShaderResult<()> {
        match self.parsed.kind {
            ShaderKind::Vertex => {
                self.line(&format!(
                    "fn vs_program(v: array<vec4<f32>, {VS_INPUT_COUNT}>) -> VsProgramOut {{"
                ));
                self.depth = self.depth.saturating_add(1);
                self.line("var r: VsRegs;");
                for slot in 0..VS_LOOP_COUNT {
                    self.line(&format!("r.counter[{slot}] = u.vs_i[{slot}];"));
                }
                self.pc = 0;
                self.walk(&[Stop::End])?;
                self.line("var out: VsProgramOut;");
                // A vs_3_0 shader names its outputs by semantic; a vs_2_x
                // shader writes the dedicated `oPos`/`oD0`/`oT0` files.
                let outputs = self.parsed.vertex_outputs();
                self.line(&format!(
                    "out.pos = {};",
                    vertex_output(&outputs.position, "r.tcrd", "r.rast[0]")
                ));
                self.line(&format!(
                    "out.color = {};",
                    vertex_output(&outputs.color, "r.tcrd", "r.attr[0]")
                ));
                self.line(&format!(
                    "out.uv = {}.xy;",
                    vertex_output(&outputs.texcoord, "r.tcrd", "r.tcrd[0]")
                ));
                self.line("return out;");
                self.depth = self.depth.saturating_sub(1);
                self.line("}");
            }
            ShaderKind::Pixel => {
                self.line(
                    "fn ps_program(v0: vec4<f32>, v1: vec4<f32>, tc0: vec4<f32>, vpos: \
                     vec4<f32>, vface: f32) -> vec4<f32> {",
                );
                self.depth = self.depth.saturating_add(1);
                self.line("var r: PsRegs;");
                // The `v#` inputs are the registers the shader declared; a
                // ps_2_x shader declares none and keeps the `v0`/`v1` mapping.
                let inputs = self.parsed.pixel_inputs();
                if inputs.semantics.iter().all(Option::is_none) {
                    self.line("r.input[0] = v0;");
                    self.line("r.input[1] = v1;");
                } else {
                    for slot in 0..PS_INPUT_COUNT {
                        let Some(value) =
                            declared_input_expr(inputs.semantic(slot))
                        else {
                            continue;
                        };
                        self.line(&format!("r.input[{slot}] = {value};"));
                    }
                }
                self.line("r.tc[0] = tc0;");
                // `t1..t7` read `(0, 0, 0, 1)` — the CPU interpreter's constants.
                for slot in 1..PS_TEXCOORD_COUNT {
                    self.line(&format!("r.tc[{slot}] = vec4<f32>(0.0, 0.0, 0.0, 1.0);"));
                }
                // `dcl vPos` / `dcl vFace` gate the misc inputs, as the CPU
                // interpreter does: an undeclared register stays zero.
                if inputs.v_pos {
                    self.line("r.vpos = vpos;");
                }
                if inputs.v_face {
                    self.line("r.vface = vec4<f32>(vface);");
                }
                self.pc = 0;
                self.walk(&[Stop::End])?;
                self.line("return r.out0;");
                self.depth = self.depth.saturating_sub(1);
                self.line("}");
            }
        }
        Ok(())
    }

    // ── block walking ──────────────────────────────────────────────────

    /// Emit instructions until one of `stops` (or the end of the stream).
    fn walk(&mut self, stops: &[Stop]) -> ShaderResult<(Stop, Flow)> {
        loop {
            let Some(instr) = self.peek() else {
                return Ok((Stop::End, Flow::Fell));
            };
            let instr = instr.clone();
            self.pc = self.pc.saturating_add(1);
            // `end` terminates the whole shader, whatever block it is in.
            if instr.op == PsOp::End {
                return Ok((Stop::End, Flow::Fell));
            }
            if let Some(stop) = block_stop(instr.op) {
                if stops.contains(&stop) {
                    return Ok((stop, Flow::Fell));
                }
                return Err("a shader whose flow-control blocks are not well nested");
            }
            if instr.predicated && is_flow_control(instr.op) {
                // The CPU interpreter skips a predicated flow instruction
                // outright, which would desynchronise the block structure the
                // translation is built from.
                return Err("a predicated flow-control instruction");
            }
            match instr.op {
                PsOp::If | PsOp::Ifc => {
                    if self.emit_if(&instr)? == Flow::Terminated {
                        let stop = self.skip_until(stops)?;
                        return Ok((stop, Flow::Terminated));
                    }
                }
                PsOp::Loop => self.emit_loop(&instr)?,
                PsOp::Rep => self.emit_rep(&instr)?,
                PsOp::Break => {
                    self.line("break;");
                    let stop = self.skip_until(stops)?;
                    return Ok((stop, Flow::Terminated));
                }
                PsOp::BreakC | PsOp::BreakP => {
                    let condition = if instr.op == PsOp::BreakC {
                        let (a, b) = self.read_pair(&instr)?;
                        compare_scalar(&a, &b, instr.control)
                    } else {
                        let source = self.read_source(&instr, 0)?;
                        format!("({source}).x != 0.0")
                    };
                    self.line(&format!("if ({condition}) {{ break; }}"));
                }
                PsOp::Ret => {
                    if stops.contains(&Stop::Ret) {
                        self.line("return;");
                        return Ok((Stop::Ret, Flow::Fell));
                    }
                    // A top-level `ret` pops an empty call stack in the CPU
                    // interpreter and falls through.
                }
                PsOp::Call | PsOp::CallNz => self.emit_call(&instr)?,
                PsOp::Label | PsOp::Def | PsOp::DefB | PsOp::DefI | PsOp::Dcl | PsOp::Nop => {}
                _ => self.emit_arithmetic(&instr)?,
            }
        }
    }

    /// Consume instructions without emitting code, until one of `stops`.
    ///
    /// Used for the unreachable tail of a block a `break`/`ret` terminated: those
    /// statements would be dead code, but the block structure still has to be
    /// walked so the enclosing braces balance.
    fn skip_until(&mut self, stops: &[Stop]) -> ShaderResult<Stop> {
        let mut open = 0_usize;
        loop {
            let Some(instr) = self.peek() else {
                return Ok(Stop::End);
            };
            let op = instr.op;
            self.pc = self.pc.saturating_add(1);
            if op == PsOp::End {
                return Ok(Stop::End);
            }
            match op {
                PsOp::If | PsOp::Ifc | PsOp::Loop | PsOp::Rep => {
                    open = open.saturating_add(1);
                }
                PsOp::EndIf | PsOp::EndLoop | PsOp::EndRep => {
                    if open > 0 {
                        open = open.saturating_sub(1);
                    } else if let Some(stop) = block_stop(op)
                        && stops.contains(&stop)
                    {
                        return Ok(stop);
                    }
                }
                PsOp::Else => {
                    if open == 0 && stops.contains(&Stop::Else) {
                        return Ok(Stop::Else);
                    }
                }
                PsOp::Ret if open == 0 && stops.contains(&Stop::Ret) => return Ok(Stop::Ret),
                PsOp::Ret => {}
                _ => {}
            }
        }
    }

    /// `if`/`ifc` … `else` … `endif`, as a WGSL `if`/`else`.
    fn emit_if(&mut self, instr: &PsInstruction) -> ShaderResult<Flow> {
        let condition = match instr.op {
            PsOp::Ifc => {
                let (a, b) = self.read_pair(instr)?;
                compare_scalar(&a, &b, instr.control)
            }
            // `if bN`: the condition operand rides the destination slot.
            _ => {
                let Some(cond) = &instr.dst else {
                    return Err("an if without a condition operand");
                };
                let value = self.read_expr(cond);
                format!("({value}).x != 0.0")
            }
        };
        self.open(&format!("if ({condition}) {{"));
        let (stop, true_flow) = self.walk(&[Stop::Else, Stop::EndIf])?;
        if stop != Stop::Else {
            self.close("}");
            return Ok(Flow::Fell);
        }
        self.dedent_close("} else {");
        self.depth = self.depth.saturating_add(1);
        let else_flow = if true_flow == Flow::Terminated {
            // The true branch always breaks or returns, so the false branch is
            // unreachable: consume its tokens, emit nothing.
            let _ = self.skip_until(&[Stop::EndIf])?;
            Flow::Terminated
        } else {
            self.walk(&[Stop::EndIf])?.1
        };
        self.dedent_close("}");
        if true_flow == Flow::Terminated && else_flow == Flow::Terminated {
            Ok(Flow::Terminated)
        } else {
            Ok(Flow::Fell)
        }
    }

    /// `loop iN, cI` … `endloop`, as a WGSL `loop` with its counter in a local.
    fn emit_loop(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        let counter = self.loop_register(instr)?;
        let spec = self.read_source_i32(instr, 0)?;
        let id = self.next_id();
        self.line(&format!("let loop_spec_{id} = {spec};"));
        self.line(&format!("var loop_value_{id} = loop_spec_{id}.x;"));
        // `aU` is the iteration count; the CPU interpreter clamps it to one so
        // the body always runs at least once.
        self.line(&format!("var loop_left_{id} = max(loop_spec_{id}.y, 1);"));
        self.line(&format!("let loop_step_{id} = loop_spec_{id}.z;"));
        self.line(&self.counter_store(counter, &format!("loop_value_{id}")));
        self.open("loop {");
        let (_, flow) = self.walk(&[Stop::EndLoop])?;
        if flow == Flow::Fell {
            self.line(&format!(
                "loop_value_{id} = loop_value_{id} + loop_step_{id};"
            ));
            self.line(&format!("loop_left_{id} = loop_left_{id} - 1;"));
            let store = self.counter_store(counter, &format!("loop_value_{id}"));
            self.line(&store);
            let over_budget = self.step_budget(id);
            self.line(&format!(
                "if (loop_left_{id} <= 0 || {over_budget}) {{ break; }}"
            ));
        }
        self.close("}");
        Ok(())
    }

    /// `rep iN, cI` … `endrep`, as a WGSL `loop` over the repeat count.
    fn emit_rep(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        let counter = self.loop_register(instr)?;
        let spec = self.read_source_i32(instr, 0)?;
        let id = self.next_id();
        self.line(&format!("let rep_count_{id} = max(({spec}).x, 1);"));
        // The CPU interpreter stores the repeat count in `iN.x` once and never
        // decrements it (unlike real D3D9), so the shader sees a constant.
        self.line(&self.counter_store(counter, &format!("rep_count_{id}")));
        self.line(&format!("var rep_left_{id} = rep_count_{id};"));
        self.open("loop {");
        let (_, flow) = self.walk(&[Stop::EndRep])?;
        if flow == Flow::Fell {
            self.line(&format!("rep_left_{id} = rep_left_{id} - 1;"));
            let over_budget = self.step_budget(id);
            self.line(&format!(
                "if (rep_left_{id} <= 0 || {over_budget}) {{ break; }}"
            ));
        }
        self.close("}");
        Ok(())
    }

    /// Emit the step-budget guard a loop tail needs, and return its local name.
    fn step_budget(&mut self, id: usize) -> String {
        self.line("r.steps = r.steps + 1u;");
        let name = format!("over_budget_{id}");
        self.line(&format!("let {name} = r.steps > {MAX_SHADER_STEPS}u;"));
        name
    }

    /// The WGSL statement that stores `value` in the block's counter register.
    ///
    /// The vertex stage keeps one `int4` per `iN` and writes `.x`; the pixel
    /// stage keeps a single flat vector and ignores the register number, which is
    /// what `d3d9_render/ps.rs`'s `loop_regs` does.
    fn counter_store(&self, index: usize, value: &str) -> String {
        format!("r.counter[{index}].x = {value};")
    }

    /// The `iN` index a `loop`/`rep` writes its counter to.
    fn loop_register(&self, instr: &PsInstruction) -> ShaderResult<usize> {
        let Some(dst) = &instr.dst else {
            return Err("a loop without a counter register");
        };
        if !matches!(dst.reg_type, RegType::Loop | RegType::AddrLoop) {
            return Err("a loop counter that is not an integer register");
        }
        let index = usize::from(dst.reg_num);
        if index >= VS_LOOP_COUNT {
            return Err("a loop counter outside i0..i15");
        }
        Ok(index)
    }

    /// `call l#` / `callnz l#, bN`, as a WGSL function call.
    fn emit_call(&mut self, instr: &PsInstruction) -> ShaderResult<()> {
        let label = instr_label(instr);
        if self.subroutine_index(label).is_none() {
            // The CPU interpreter falls through an undefined label.
            return Ok(());
        }
        let call = format!("{}_sub_{label}(&r);", self.stage_prefix());
        if instr.op == PsOp::CallNz {
            let condition = self.read_source(instr, 1)?;
            self.line(&format!("if (({condition}).x != 0.0) {{ {call} }}"));
        } else {
            self.line(&call);
        }
        Ok(())
    }
}

/// The WGSL lvalue a vs_3_0 `o#` output channel reads, or the vs_2_x file's
/// slot when the shader declared no such semantic.
fn vertex_output(index: &Option<u16>, file: &str, fallback: &str) -> String {
    match index {
        Some(index) if usize::from(*index) < VS_TEXCRDOUT_COUNT => format!("{file}[{index}]"),
        _ => fallback.to_string(),
    }
}

/// The WGSL expression a `ps_3_0` `v#` register reads, from its declared
/// semantic — `d3d9_render/ps.rs`'s `declared_input`, expression for
/// expression. `None` means the register stays zero.
fn declared_input_expr(semantic: Option<Semantic>) -> Option<String> {
    match semantic {
        Some(semantic) if semantic.usage == D3DDECLUSAGE_TEXCOORD => Some(
            if semantic.usage_index == 0 {
                "tc0"
            } else {
                "vec4<f32>(0.0, 0.0, 0.0, 1.0)"
            }
            .to_string(),
        ),
        Some(semantic) if semantic.usage == D3DDECLUSAGE_COLOR => Some(
            if semantic.usage_index == 0 {
                "v0"
            } else {
                "vec4<f32>(0.0)"
            }
            .to_string(),
        ),
        _ => None,
    }
}

/// The constant-file accessor: a relative read is clamped exactly the way the CPU
/// interpreter's `effective_index` + bounded `fetch` clamps it (a negative index
/// reads `c0`, an index past the file reads zero).
fn constant_accessor(array: &str, size: i32, head: &str) -> String {
    let mut text = String::from(head);
    text.push_str("    if (index < 0) { return ");
    text.push_str(array);
    text.push_str("[0]; }\n    if (index > ");
    text.push_str(&(size - 1).to_string());
    text.push_str(") { return vec4<f32>(0.0); }\n    return ");
    text.push_str(array);
    text.push_str("[index];\n}\n\n");
    text
}

/// The `call`/`callnz` label: the first source operand, or the destination.
fn instr_label(instr: &PsInstruction) -> u16 {
    instr
        .srcs
        .first()
        .or(instr.dst.as_ref())
        .map_or(0, |op| op.reg_num)
}

/// The stop a block-terminating opcode is.
fn block_stop(op: PsOp) -> Option<Stop> {
    match op {
        PsOp::Else => Some(Stop::Else),
        PsOp::EndIf => Some(Stop::EndIf),
        PsOp::EndLoop => Some(Stop::EndLoop),
        PsOp::EndRep => Some(Stop::EndRep),
        _ => None,
    }
}

/// Whether an opcode moves control flow, so a predicated one cannot be lowered.
fn is_flow_control(op: PsOp) -> bool {
    matches!(
        op,
        PsOp::If
            | PsOp::Ifc
            | PsOp::Else
            | PsOp::EndIf
            | PsOp::Loop
            | PsOp::EndLoop
            | PsOp::Rep
            | PsOp::EndRep
            | PsOp::Break
            | PsOp::BreakC
            | PsOp::BreakP
            | PsOp::Call
            | PsOp::CallNz
            | PsOp::Label
            | PsOp::Ret
    )
}

/// The `ret` (or `end`) that closes a subroutine body starting at `start`.
fn subroutine_end(instructions: &[PsInstruction], start: usize) -> ShaderResult<usize> {
    let mut open = 0_usize;
    for (offset, instr) in instructions.iter().enumerate().skip(start) {
        match instr.op {
            PsOp::End => return Ok(offset),
            PsOp::If | PsOp::Ifc | PsOp::Loop | PsOp::Rep => {
                open = open.saturating_add(1);
            }
            PsOp::EndIf | PsOp::EndLoop | PsOp::EndRep => {
                open = open.saturating_sub(1);
            }
            PsOp::Ret if open == 0 => return Ok(offset),
            _ => {}
        }
    }
    Err("a subroutine with no ret")
}

/// The labels called between `start` and `end`.
fn callees(instructions: &[PsInstruction], start: usize, end: usize) -> Vec<u16> {
    let mut calls = Vec::new();
    for instr in instructions.get(start..end).unwrap_or_default() {
        if matches!(instr.op, PsOp::Call | PsOp::CallNz) {
            let label = instr_label(instr);
            if !calls.contains(&label) {
                calls.push(label);
            }
        }
    }
    calls
}

/// A `vec4<bool>` comparison for the `D3DSPC_*` control of `setp`.
fn compare_vector(a: &str, b: &str, control: u8) -> String {
    match control {
        D3DSPC_GT => format!("(({a}) > ({b}))"),
        D3DSPC_EQ => format!("(({a}) == ({b}))"),
        D3DSPC_GE => format!("(({a}) >= ({b}))"),
        D3DSPC_LT => format!("(({a}) < ({b}))"),
        D3DSPC_NE => format!("(({a}) != ({b}))"),
        D3DSPC_LE => format!("(({a}) <= ({b}))"),
        // RESERVED0/RESERVED1 never compare true (the CPU interpreter's `_` arm).
        _ => "vec4<bool>(false)".to_string(),
    }
}

/// The scalar (`.x`) form of [`compare_vector`], for `ifc`/`breakc`.
fn compare_scalar(a: &str, b: &str, control: u8) -> String {
    match control {
        D3DSPC_GT => format!("({a}).x > ({b}).x"),
        D3DSPC_EQ => format!("({a}).x == ({b}).x"),
        D3DSPC_GE => format!("({a}).x >= ({b}).x"),
        D3DSPC_LT => format!("({a}).x < ({b}).x"),
        D3DSPC_NE => format!("({a}).x != ({b}).x"),
        D3DSPC_LE => format!("({a}).x <= ({b}).x"),
        _ => "false".to_string(),
    }
}
