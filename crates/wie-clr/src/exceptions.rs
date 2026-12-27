//! Exception dispatch, unwinding, and the type-name queries cast checks need.
//!
//! A throw unwinds across frames: each frame is asked for a `catch` that matches
//! the exception, then for a `finally`/`fault` that must run on the way out, and
//! is popped when it has neither. Handlers are entered by moving the frame's
//! instruction pointer, because handler code lives in the same method body.

use crate::cil::{ExceptionKind, Operand};
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::metadata::{CodedToken, Metadata, table};
use crate::types::{ClrType, ClrValue, FieldSignature};
use crate::vm::{ClrVm, Control, HostBridge};

impl<H: HostBridge> ClrVm<H> {
    // ── exceptions ───────────────────────────────────────────────────────────

    pub(crate) fn throw(&mut self, _operand: &Operand) -> Result<(), Control> {
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(self.raise("System.NullReferenceException", "throw of a null reference"));
        };
        Err(Control::Guest(id))
    }

    pub(crate) fn rethrow(&mut self) -> Result<(), Control> {
        match self.current_exception {
            Some(exception) => Err(Control::Guest(exception)),
            None => Err(Control::Error(ClrError::cil(
                "rethrow outside a catch handler",
            ))),
        }
    }

    pub(crate) fn leave(&mut self, operand: &Operand) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        let target = u32::try_from(target)
            .map_err(|_| Control::Error(ClrError::cil("leave target is negative")))?;

        // A `leave` out of a protected region runs that region's `finally` first.
        let pending = {
            let frame = self.frame()?;
            let offset = frame.last_offset;
            frame
                .body
                .clauses
                .iter()
                .enumerate()
                .find(|(index, clause)| {
                    clause.covers(offset)
                        && clause.runs_on_unwind()
                        && !frame.finished_finallys.contains(index)
                })
                .map(|(index, clause)| (index, *clause))
        };

        let resume = {
            let frame = self.frame_mut()?;
            let index = frame.body.instruction_index(target).ok_or_else(|| {
                Control::Error(ClrError::cil(format!(
                    "leave target {target:#x} is not an instruction boundary"
                )))
            })?;
            frame.stack.clear();
            index
        };

        match pending {
            Some((index, clause)) => {
                let handler = self
                    .frame()?
                    .body
                    .instruction_index(clause.handler_offset)
                    .ok_or_else(|| {
                        Control::Error(ClrError::cil(format!(
                            "finally handler offset {:#x} is not an instruction",
                            clause.handler_offset
                        )))
                    })?;
                let frame = self.frame_mut()?;
                frame.finished_finallys.push(index);
                frame.ip = handler;
                frame.last_offset = clause.handler_offset;
                frame.resume_ip = Some(resume);
                frame.unwinding = None;
            }
            None => {
                self.frame_mut()?.ip = resume;
            }
        }
        Ok(())
    }

    pub(crate) fn end_finally(&mut self) -> Result<(), Control> {
        // `endfinally` closes one handler: either the exception keeps unwinding
        // in the frames below, or execution resumes at the saved `leave` target.
        let (unwinding, resume) = {
            let frame = self.frame_mut()?;
            (frame.unwinding.take(), frame.resume_ip.take())
        };
        if let Some(exception) = unwinding {
            self.pop_frame();
            return Err(Control::Guest(exception));
        }
        if let Some(resume) = resume {
            self.frame_mut()?.ip = resume;
        }
        Ok(())
    }

    /// Find and enter the handler for `exception`, popping frames that cannot
    /// handle it.
    pub(crate) fn dispatch_exception(&mut self, exception: GcId) -> ClrResult<()> {
        self.current_exception = Some(exception);
        loop {
            if self.frames.is_empty() {
                return Err(ClrError::UnhandledException(
                    self.describe_exception(exception),
                ));
            }
            let decision = self.decide_exception(exception)?;
            match decision {
                Decision::Catch(clause) => {
                    let ip = self
                        .frame()?
                        .body
                        .instruction_index(clause.handler_offset)
                        .ok_or_else(|| {
                            ClrError::cil(format!(
                                "catch handler offset {:#x} is not an instruction",
                                clause.handler_offset
                            ))
                        })?;
                    let frame = self
                        .frames
                        .last_mut()
                        .ok_or_else(|| ClrError::stack("catch handler with no frame to run in"))?;
                    frame.stack.clear();
                    frame.ip = ip;
                    frame.last_offset = clause.handler_offset;
                    frame.resume_ip = None;
                    frame.unwinding = None;
                    frame.stack.push(ClrValue::ObjectRef(exception));
                    return Ok(());
                }
                Decision::Finally(index, clause) => {
                    let ip = self
                        .frame()?
                        .body
                        .instruction_index(clause.handler_offset)
                        .ok_or_else(|| {
                            ClrError::cil(format!(
                                "finally handler offset {:#x} is not an instruction",
                                clause.handler_offset
                            ))
                        })?;
                    let frame = self.frames.last_mut().ok_or_else(|| {
                        ClrError::stack("finally handler with no frame to run in")
                    })?;
                    frame.stack.clear();
                    frame.ip = ip;
                    frame.last_offset = clause.handler_offset;
                    frame.resume_ip = None;
                    frame.unwinding = Some(exception);
                    frame.finished_finallys.push(index);
                    return Ok(());
                }
                Decision::Propagate => {
                    self.pop_frame();
                }
            }
        }
    }

    /// Pick the handler for `exception` in the current frame, if any.
    fn decide_exception(&self, exception: GcId) -> ClrResult<Decision> {
        let frame = self.frame()?;
        let offset = frame.last_offset;
        // A typed catch wins over a `finally` in the same protected region.
        for clause in &frame.body.clauses {
            if !clause.covers(offset) {
                continue;
            }
            let ExceptionKind::Catch(type_token) = clause.kind else {
                continue;
            };
            if self.exception_matches(exception, type_token)? {
                return Ok(Decision::Catch(*clause));
            }
        }
        for (index, clause) in frame.body.clauses.iter().enumerate() {
            if clause.covers(offset)
                && clause.runs_on_unwind()
                && !frame.finished_finallys.contains(&index)
            {
                return Ok(Decision::Finally(index, *clause));
            }
        }
        Ok(Decision::Propagate)
    }

    /// Whether `exception` is assignable to the catch clause's class token.
    fn exception_matches(&self, exception: GcId, type_token: u32) -> ClrResult<bool> {
        let coded = CodedToken::type_def_or_ref(type_token)?;
        let target = if coded.is_null() {
            "System.Exception".to_owned()
        } else {
            let module = self.frames.last().map_or(0, |frame| frame.method.module);
            self.module(module)?.metadata()?.type_name_of(coded)?
        };
        let actual = self.object_type_name(exception)?;
        Ok(self.type_is_assignable(&actual, &target))
    }

    /// A human-readable `Type: message` for an unhandled exception.
    pub(crate) fn describe_exception(&self, exception: GcId) -> String {
        let type_name = self
            .object_type_name(exception)
            .unwrap_or_else(|_| "System.Exception".to_owned());
        let message = self
            .heap
            .try_get(exception)
            .and_then(ClrObject::fields)
            .and_then(|fields| fields.first())
            .and_then(ClrValue::as_object)
            .and_then(|id| self.string_value(id))
            .unwrap_or("")
            .to_owned();
        format!("{type_name}: {message}")
    }

    /// The type name of an object.
    pub(crate) fn object_type_name(&self, id: GcId) -> ClrResult<String> {
        let object = self.heap.get(id)?;
        Ok(match object {
            ClrObject::String(_) => "System.String".to_owned(),
            ClrObject::Array(_) => "System.Array".to_owned(),
            ClrObject::Boxed(value) => match value {
                ClrValue::Bool(_) => "System.Boolean".to_owned(),
                ClrValue::Char(_) => "System.Char".to_owned(),
                ClrValue::I4(_) => "System.Int32".to_owned(),
                ClrValue::I8(_) => "System.Int64".to_owned(),
                ClrValue::R4(_) => "System.Single".to_owned(),
                ClrValue::R8(_) => "System.Double".to_owned(),
                _ => "System.ValueType".to_owned(),
            },
            ClrObject::Instance { type_id, .. } => self
                .type_name(*type_id)
                .map_or_else(|| "System.Object".to_owned(), str::to_owned),
        })
    }

    /// Whether a value of type `actual` satisfies `target`, walking the base
    /// chain across every loaded module.
    pub(crate) fn type_is_assignable(&self, actual: &str, target: &str) -> bool {
        if actual == target || target == "System.Object" {
            return true;
        }
        let mut current = actual.to_owned();
        for _ in 0..32 {
            let mut base = None;
            for loaded in &self.modules {
                let Ok(metadata) = loaded.metadata() else {
                    continue;
                };
                let Ok(Some(type_def)) = metadata.find_type_def(&current) else {
                    continue;
                };
                if let Ok(Some(name)) = metadata.extends_name(type_def) {
                    base = Some(name);
                }
                break;
            }
            let Some(base) = base else {
                return false;
            };
            if base == target {
                return true;
            }
            current = base;
        }
        false
    }

    pub(crate) fn is_assignable(&self, id: GcId, target: &str) -> ClrResult<bool> {
        let actual = self.object_type_name(id)?;
        Ok(self.type_is_assignable(&actual, target))
    }

    /// Resolve a `TypeDefOrRef` token to a full type name.
    pub(crate) fn type_name_from_token(&self, token_value: u32) -> Result<String, Control> {
        let module = self.current_module()?;
        let coded = CodedToken::type_def_or_ref(token_value & 0x00FF_FFFF)?;
        Ok(self.module(module)?.metadata()?.type_name_of(coded)?)
    }

    /// The slot index of a `Field` token inside an instance of its owner.
    pub(crate) fn field_index(&self, module: usize, token_value: u32) -> Result<usize, Control> {
        if token_value >> 24 != u32::from(table::FIELD) {
            return Err(Control::Error(ClrError::type_error(format!(
                "token {token_value:#010x} is not a Field token"
            ))));
        }
        let metadata = self.module(module)?.metadata()?;
        let (_, index) = metadata
            .field_owner(token_value & 0x00FF_FFFF)?
            .ok_or_else(|| {
                Control::Error(ClrError::not_found(format!(
                    "field token {token_value:#010x} has no owner"
                )))
            })?;
        Ok(usize::try_from(index).unwrap_or(0))
    }

    /// Allocate a managed exception object and turn it into an unwind request.
    pub(crate) fn raise(&mut self, type_name: &str, message: &str) -> Control {
        let message_id = self.allocate_string(message);
        let type_id = self.type_id_for(type_name);
        let object = self.heap.allocate(ClrObject::Instance {
            type_id,
            fields: vec![ClrValue::ObjectRef(message_id)],
        });
        Control::Guest(object)
    }
}

/// What exception dispatch should do with the current frame.
pub(crate) enum Decision {
    Catch(crate::cil::ExceptionClause),
    Finally(usize, crate::cil::ExceptionClause),
    Propagate,
}

/// A field's declared type.
pub(crate) fn field_type(metadata: &Metadata<'_>, row: u32) -> ClrResult<ClrType> {
    let field = metadata.field(row)?;
    Ok(FieldSignature::parse(field.signature, metadata)?.field_type)
}
